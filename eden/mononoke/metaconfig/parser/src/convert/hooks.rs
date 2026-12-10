/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Bookmark rules and hook definitions, the hook config forms that layer.
//!
//! They replace the old `bookmarks` and `hooks` fields. Both forms parse into
//! the same `BookmarkParams` and `HookParams`, so code reads those, never the
//! raw fields. Specs keep the old fields until repos/common/spec_forms.cinc
//! allows the new ones, and the old fields go once every spec is converted.

use std::collections::BTreeMap;
use std::collections::HashSet;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use bookmarks_types::BookmarkKey;
use metaconfig_types::BookmarkOrRegex;
use metaconfig_types::BookmarkParams;
use metaconfig_types::BookmarkPattern;
use metaconfig_types::BookmarkRuleMatcher;
use metaconfig_types::ComparableRegex;
use metaconfig_types::HookConfig;
use metaconfig_types::HookParams;
use repos::RawBookmarkMatcher;
use repos::RawBookmarkRule;
use repos::RawHookDefinition;

use crate::convert::Convert;

/// The bookmark params and hooks of `bookmark_rules` and `hook_definitions`,
/// with the old-form `old_bookmarks` after the rules. Rules may attach hooks of
/// the old `hooks` field too.
pub(crate) fn convert_bookmark_rules(
    rules: Option<BTreeMap<String, RawBookmarkRule>>,
    definitions: Option<BTreeMap<String, RawHookDefinition>>,
    old_hooks: &[HookParams],
    old_bookmarks: Vec<BookmarkParams>,
) -> Result<(Vec<BookmarkParams>, Vec<HookParams>)> {
    let mut hooks = Vec::new();
    let mut disabled = HashSet::new();
    for (name, definition) in definitions.unwrap_or_default() {
        ensure!(
            !old_hooks.iter().any(|hook| hook.name == name),
            "Hook {name} is in both hooks and hook_definitions"
        );
        if definition.enabled == Some(false) {
            disabled.insert(name);
            continue;
        }
        hooks.push(
            convert_hook_definition(&name, definition)
                .with_context(|| format!("Invalid definition of hook {name}"))?,
        );
    }

    let defined: HashSet<String> = hooks
        .iter()
        .chain(old_hooks)
        .map(|hook| hook.name.clone())
        .collect();
    let rules = rules
        .unwrap_or_default()
        .into_iter()
        .map(|(label, rule)| {
            convert_bookmark_rule(&label, rule, &defined, &disabled)
                .with_context(|| format!("Invalid bookmark rule {label}"))
        })
        .collect::<Result<Vec<_>>>()?;
    // A disabled definition turns its hook off wherever it is attached.
    let old_bookmarks = old_bookmarks.into_iter().map(|mut params| {
        params.hooks.retain(|hook| !disabled.contains(hook));
        params
    });
    Ok((rules.into_iter().chain(old_bookmarks).collect(), hooks))
}

fn convert_hook_definition(name: &str, definition: RawHookDefinition) -> Result<HookParams> {
    let bypasses = definition
        .bypasses
        .unwrap_or_default()
        .into_iter()
        .enumerate()
        .map(|(index, condition)| {
            condition
                .convert()
                .with_context(|| format!("Invalid bypass condition {index}"))
        })
        .collect::<Result<_>>()?;
    Ok(HookParams {
        name: name.to_owned(),
        implementation: definition.implementation.unwrap_or_else(|| name.to_owned()),
        config: HookConfig {
            bypasses,
            options: definition.options_json,
            log_only: definition.log_only.unwrap_or_default(),
            prerequisite: definition.prerequisite.unwrap_or_default(),
            name: name.to_owned(),
            messages: definition
                .messages
                .unwrap_or_default()
                .into_iter()
                .collect(),
            ..Default::default()
        },
    })
}

fn convert_bookmark_rule(
    label: &str,
    rule: RawBookmarkRule,
    defined: &HashSet<String>,
    disabled: &HashSet<String>,
) -> Result<BookmarkParams> {
    ensure!(
        label.starts_with(|c: char| c.is_ascii_lowercase())
            && label
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
        "Labels are lowercase letters, digits and underscores, starting with a letter"
    );
    let includes = patterns(rule.includes)?;
    if includes.is_empty() {
        tracing::warn!("Bookmark rule {label} has no includes, so it applies to no bookmark");
    }
    let mut hooks = Vec::new();
    for (hook, attached) in rule.hooks.unwrap_or_default() {
        if !attached || disabled.contains(&hook) {
            continue;
        }
        ensure!(defined.contains(&hook), "Hook {hook} is not defined");
        hooks.push(hook);
    }
    Ok(BookmarkParams {
        bookmark: BookmarkOrRegex::Rule(BookmarkRuleMatcher {
            includes,
            excludes: patterns(rule.excludes)?,
        }),
        hooks,
        only_fast_forward: rule.only_fast_forward.unwrap_or_default(),
        // A bookmark's first matching `rewrite_dates` wins, and rules go first,
        // so any matching rule that preserves dates keeps them.
        rewrite_dates: rule
            .pushrebase_preserves_dates
            .filter(|preserves| *preserves)
            .map(|_| false),
        allowed_users: rule.allowed_users.map(ComparableRegex::new).transpose()?,
        allowed_hipster_group: rule.allowed_hipster_group,
        ensure_ancestor_of: rule.ensure_ancestor_of.map(BookmarkKey::new).transpose()?,
    })
}

fn patterns(matchers: Option<Vec<RawBookmarkMatcher>>) -> Result<Vec<BookmarkPattern>> {
    matchers
        .unwrap_or_default()
        .into_iter()
        .map(|matcher| match matcher {
            RawBookmarkMatcher::name(name) => Ok(BookmarkPattern::Name(BookmarkKey::new(name)?)),
            RawBookmarkMatcher::regex(regex) => BookmarkPattern::full_match_regex(&regex)
                .with_context(|| format!("Invalid bookmark regex {regex}")),
            RawBookmarkMatcher::UnknownField(field) => {
                bail!("Unknown bookmark matcher {field}")
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use maplit::btreemap;
    use mononoke_macros::mononoke;
    use repos::RawHookBypassCondition;

    use super::*;

    fn rule(includes: &[&str], excludes: &[&str], hooks: &[(&str, bool)]) -> RawBookmarkRule {
        let regexes = |patterns: &[&str]| {
            Some(
                patterns
                    .iter()
                    .map(|pattern| RawBookmarkMatcher::regex(pattern.to_string()))
                    .collect(),
            )
        };
        RawBookmarkRule {
            includes: regexes(includes),
            excludes: regexes(excludes),
            hooks: Some(
                hooks
                    .iter()
                    .map(|(hook, attached)| (hook.to_string(), *attached))
                    .collect(),
            ),
            ..Default::default()
        }
    }

    fn matches(params: &BookmarkParams, bookmark: &str) -> bool {
        params
            .bookmark
            .matches(&BookmarkKey::new(bookmark).unwrap())
    }

    #[mononoke::test]
    fn test_bookmark_rules() -> Result<()> {
        let old_hooks = vec![HookParams {
            name: "old".to_owned(),
            implementation: "old".to_owned(),
            config: Default::default(),
        }];
        let (bookmarks, hooks) = convert_bookmark_rules(
            Some(btreemap! {
                "all".to_owned() => rule(
                    &[".*"],
                    &[],
                    &[("limit", true), ("off", true), ("old", true), ("cancelled", false)],
                ),
                "protected".to_owned() => RawBookmarkRule {
                    only_fast_forward: Some(true),
                    pushrebase_preserves_dates: Some(true),
                    ..rule(&[".*"], &["scratch/.*"], &[])
                },
            }),
            Some(btreemap! {
                "limit".to_owned() => RawHookDefinition {
                    implementation: Some("limit_filesize".to_owned()),
                    options_json: Some(r#"{"limits": []}"#.to_owned()),
                    bypasses: Some(vec![RawHookBypassCondition {
                        commit_message: Some("@allow-large-files".to_owned()),
                        ..Default::default()
                    }]),
                    prerequisite: Some(true),
                    ..Default::default()
                },
                "off".to_owned() => RawHookDefinition {
                    enabled: Some(false),
                    ..Default::default()
                },
            }),
            &old_hooks,
            vec![BookmarkParams {
                bookmark: BookmarkOrRegex::Bookmark(BookmarkKey::new("master")?),
                hooks: vec!["off".to_owned(), "old".to_owned()],
                only_fast_forward: false,
                rewrite_dates: None,
                allowed_users: None,
                allowed_hipster_group: None,
                ensure_ancestor_of: None,
            }],
        )?;

        assert_eq!(hooks.len(), 1);
        assert_eq!(hooks[0].name, "limit");
        assert_eq!(hooks[0].implementation, "limit_filesize");
        assert_eq!(hooks[0].config.bypasses.len(), 1);
        assert!(hooks[0].config.prerequisite);

        let [all, protected, master] = &bookmarks[..] else {
            panic!("expected two rules and the old entry, got {bookmarks:?}");
        };
        assert_eq!(
            master.hooks,
            vec!["old"],
            "a disabled definition is off in old-form entries too"
        );
        assert_eq!(all.hooks, vec!["limit", "old"]);
        assert_eq!(all.rewrite_dates, None);
        assert!(matches(all, "scratch/x"));
        assert!(protected.only_fast_forward);
        assert_eq!(protected.rewrite_dates, Some(false));
        assert!(matches(protected, "master"));
        assert!(!matches(protected, "scratch/x"));
        assert!(matches(protected, "my/scratch/x"));
        Ok(())
    }

    // A rule with no includes, which is how a layer turns a preset's rule off,
    // applies to no bookmark.
    #[mononoke::test]
    fn test_rule_without_includes_matches_nothing() -> Result<()> {
        let (bookmarks, _) = convert_bookmark_rules(
            Some(btreemap! {"off".to_owned() => rule(&[], &[], &[])}),
            None,
            &[],
            Vec::new(),
        )?;
        assert!(!matches(&bookmarks[0], "master"));
        Ok(())
    }

    #[mononoke::test]
    fn test_invalid_bookmark_rules() {
        let error = |rules, definitions, old_hooks: &[HookParams]| {
            format!(
                "{:#}",
                convert_bookmark_rules(Some(rules), Some(definitions), old_hooks, Vec::new())
                    .expect_err("invalid")
            )
        };
        let defined = || btreemap! {"limit".to_owned() => RawHookDefinition::default()};

        let message = error(
            btreemap! {"all".to_owned() => rule(&[".*"], &[], &[("missing", true)])},
            defined(),
            &[],
        );
        assert!(message.contains("Hook missing is not defined"), "{message}");

        let message = error(
            btreemap! {"Release-1".to_owned() => rule(&[".*"], &[], &[])},
            defined(),
            &[],
        );
        assert!(message.contains("Labels are lowercase"), "{message}");

        let message = error(
            btreemap! {"all".to_owned() => rule(&["("], &[], &[])},
            defined(),
            &[],
        );
        assert!(message.contains("Invalid bookmark regex ("), "{message}");

        let old = HookParams {
            name: "limit".to_owned(),
            implementation: "limit".to_owned(),
            config: Default::default(),
        };
        let message = error(btreemap! {}, defined(), &[old]);
        assert!(
            message.contains("in both hooks and hook_definitions"),
            "{message}"
        );
    }
}
