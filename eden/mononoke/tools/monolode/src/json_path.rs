/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Dotted paths into JSON documents, as `config get|set` and `acls get|set`
//! take them.

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use serde_json::Value;

/// A dotted key's steps, one string per step (an array index as its
/// number). Steps are separated by `.`. A key that is more than letters,
/// digits, `_` and `-` goes in brackets as a quoted string, as in
/// `services["clusterops.fbservices"]`. The quoted string is a JSON string,
/// so `\"` and `\\` stand for a quote and a backslash. An array index may be
/// written `a[0]` or `a.0`. This is the config's `ConfigPath` text form, which
/// `path_text` prints.
pub(crate) fn key_parts(key: &str) -> Result<Vec<String>> {
    parse_parts(key).map_err(|reason| {
        anyhow!(
            "invalid key {key}: {reason}; write a key that is more than letters, digits, `_` and `-` \
             in brackets as a quoted string, such as a[\"b.c\"]"
        )
    })
}

fn parse_parts(key: &str) -> Result<Vec<String>, String> {
    let mut parts = Vec::new();
    let mut rest = key;
    while !rest.is_empty() {
        if let Some(inside) = rest.strip_prefix('[') {
            let (part, after) = if inside.starts_with('"') {
                quoted(inside)?
            } else {
                let end = inside.find(']').ok_or("a `[` is not closed")?;
                let index = &inside[..end];
                index
                    .parse::<usize>()
                    .map_err(|_| format!("[{index}] is neither a quoted key nor an array index"))?;
                (index.to_owned(), &inside[end..])
            };
            rest = after.strip_prefix(']').ok_or("a `[` is not closed")?;
            parts.push(part);
        } else {
            let name = match rest.strip_prefix('.') {
                Some(name) if !parts.is_empty() => name,
                None if parts.is_empty() => rest,
                _ => return Err(format!("`{rest}` does not start with `.` or `[`")),
            };
            let end = name.find(['.', '[']).unwrap_or(name.len());
            let part = &name[..end];
            if part.is_empty() {
                return Err("a name is missing".to_owned());
            }
            if part.contains([']', '"']) {
                return Err(format!("`{part}` needs brackets and quotes"));
            }
            parts.push(part.to_owned());
            rest = &name[end..];
        }
    }
    if parts.is_empty() {
        return Err("it names no value".to_owned());
    }
    Ok(parts)
}

/// The quoted key, a JSON string, at the start of `text`, and the text after
/// it.
fn quoted(text: &str) -> Result<(String, &str), String> {
    let mut keys = serde_json::Deserializer::from_str(text).into_iter::<String>();
    match keys.next() {
        Some(Ok(key)) => Ok((key, &text[keys.byte_offset()..])),
        Some(Err(e)) => Err(format!("a quoted key is not a JSON string ({e})")),
        None => Err("a quoted key is not closed".to_owned()),
    }
}

/// Whether `part` can be written without brackets.
fn is_plain(part: &str) -> bool {
    !part.is_empty()
        && part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// `path` (a key's text form) with the step `part` added.
pub(crate) fn push_part(path: &str, part: &str) -> String {
    match (path.is_empty(), is_plain(part)) {
        (true, true) => part.to_owned(),
        (false, true) => format!("{path}.{part}"),
        (_, false) => format!("{path}[{}]", Value::String(part.to_owned())),
    }
}

/// The text form of `parts`, which `key_parts` reads back as the same
/// parts: plain names and numbers bare, any other key quoted in brackets.
pub(crate) fn path_text(parts: &[impl AsRef<str>]) -> String {
    parts
        .iter()
        .fold(String::new(), |path, part| push_part(&path, part.as_ref()))
}

/// A `key=value` pair split at the first `=` outside the key's quoted
/// strings, so a quoted key may hold `=` too.
pub(crate) fn split_pair(pair: &str) -> Option<(&str, &str)> {
    let mut in_quotes = false;
    let mut escaped = false;
    let at = pair.char_indices().find_map(|(at, c)| {
        match (in_quotes, escaped, c) {
            (true, true, _) => escaped = false,
            (true, false, '\\') => escaped = true,
            (_, false, '"') => in_quotes = !in_quotes,
            (false, _, '=') => return Some(at),
            _ => {}
        }
        None
    })?;
    Some((&pair[..at], &pair[at + 1..]))
}

pub(crate) fn dotted_get<'a>(mut value: &'a Value, key: &str) -> Result<&'a Value> {
    for part in &key_parts(key)? {
        value = match value {
            Value::Object(map) => map
                .get(part.as_str())
                .ok_or_else(|| anyhow!("no key {part} (at {key})"))?,
            Value::Array(items) => {
                let idx: usize = part
                    .parse()
                    .with_context(|| format!("{part} is not an array index (at {key})"))?;
                items
                    .get(idx)
                    .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?
            }
            _ => bail!("cannot descend into a scalar at {part} (at {key})"),
        };
    }
    Ok(value)
}

pub(crate) fn dotted_set(value: &mut Value, key: &str, new_value: Value) -> Result<()> {
    let parts = key_parts(key)?;
    let mut cur = value;
    for part in &parts[..parts.len() - 1] {
        if cur.is_null() {
            // An unset optional struct: setting a field inside it sets it.
            *cur = Value::Object(Default::default());
        }
        cur = match cur {
            Value::Object(map) => map
                .entry(part.clone())
                .or_insert_with(|| Value::Object(Default::default())),
            Value::Array(items) => {
                let idx: usize = part
                    .parse()
                    .with_context(|| format!("{part} is not an array index (at {key})"))?;
                items
                    .get_mut(idx)
                    .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?
            }
            _ => bail!("cannot descend into a scalar at {part} (at {key})"),
        };
    }
    let last = &parts[parts.len() - 1];
    if cur.is_null() {
        *cur = Value::Object(Default::default());
    }
    match cur {
        Value::Object(map) => {
            map.insert(last.clone(), new_value);
            Ok(())
        }
        Value::Array(items) => {
            let idx: usize = last
                .parse()
                .with_context(|| format!("{last} is not an array index (at {key})"))?;
            let slot = items
                .get_mut(idx)
                .ok_or_else(|| anyhow!("array index {idx} out of range (at {key})"))?;
            *slot = new_value;
            Ok(())
        }
        _ => bail!("cannot set a key on a scalar (at {key})"),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn keys_in_brackets_hold_any_text() {
        assert_eq!(
            key_parts(r#"foo["aa\".\\]"]"#).unwrap(),
            ["foo", r#"aa".\]"#],
            "a quoted key is a JSON string"
        );
        assert_eq!(
            key_parts(r#"a["b.c"][2].d-e.0["\u00e9\n"]"#).unwrap(),
            ["a", "b.c", "2", "d-e", "0", "\u{e9}\n"],
            "JSON's escapes keep their meaning"
        );
        for bad in [
            "",
            "a.",
            "a..b",
            ".a",
            "a[",
            "a[x]",
            r#"a["b"#,
            "a]b",
            r#"a"b"#,
            r#"a["b"]c"#,
            r#"a["\]"]"#,
        ] {
            assert!(key_parts(bad).is_err(), "{bad:?} is not a key");
        }
    }

    #[test]
    fn pairs_split_at_the_first_equals_outside_quoted_keys() {
        assert_eq!(split_pair("a.b=c=d"), Some(("a.b", "c=d")));
        assert_eq!(
            split_pair(r#"svc["a=b"].x=1"#),
            Some((r#"svc["a=b"].x"#, "1"))
        );
        assert_eq!(
            split_pair(r#"a["q\"=\\"]=v"#),
            Some((r#"a["q\"=\\"]"#, "v")),
            "escaped quotes and backslashes stay inside the key"
        );
        assert_eq!(
            key_parts(split_pair(r#"svc["a=b"].x=1"#).unwrap().0).unwrap(),
            ["svc", "a=b", "x"]
        );
        assert_eq!(split_pair("no-value"), None);
        assert_eq!(split_pair(r#"a["b=c"]"#), None);
    }

    #[test]
    fn printed_paths_read_back() {
        for parts in [
            vec!["services", "clusterops.fbservices", "0"],
            vec!["a b", "", "[x]", r#"q"uote"#, "back\\slash", "\u{e9}\n"],
            vec!["plain-name_1"],
        ] {
            let text = path_text(&parts);
            assert_eq!(key_parts(&text).unwrap(), parts, "{text} reads back");
        }
        assert_eq!(path_text(&["a", "b.c", "0"]), r#"a["b.c"].0"#);
    }

    #[test]
    fn dotted_keys_are_set_and_read() {
        let mut doc = json!({"repos": {}});
        dotted_set(
            &mut doc,
            r#"repos["my.repo"].actions.read"#,
            json!(["USER:a"]),
        )
        .unwrap();
        assert_eq!(
            doc,
            json!({"repos": {"my.repo": {"actions": {"read": ["USER:a"]}}}})
        );
        assert_eq!(
            dotted_get(&doc, r#"repos["my.repo"].actions.read[0]"#).unwrap(),
            &json!("USER:a")
        );
        assert!(
            dotted_get(&doc, "repos.my.repo").is_err(),
            "unquoted, the dot separates steps"
        );
    }
}
