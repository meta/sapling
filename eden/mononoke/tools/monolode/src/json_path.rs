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

/// A dotted key's segments. Array elements may be written `a[0]` (as
/// `config get` prints them) or `a.0`.
pub(crate) fn key_parts(key: &str) -> Vec<String> {
    key.replace('[', ".")
        .replace(']', "")
        .split('.')
        .map(str::to_owned)
        .collect()
}

pub(crate) fn dotted_get<'a>(mut value: &'a Value, key: &str) -> Result<&'a Value> {
    for part in &key_parts(key) {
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
    let parts = key_parts(key);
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
