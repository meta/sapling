/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! `config get|set|edit`: inspect and modify the Deployment and the
//! per-repo RepoSpecs. Every write is validated with metaconfig_parser
//! before it lands, and running servers pick RepoSpec changes up
//! through the config reconcile loop, so no restart is needed for them.
//!
//! `config get -R <repo>` prints the repo's *effective* config: the
//! RepoSpec layered over the preset it names, resolved the way the
//! servers resolve it. `--raw` shows the RepoSpec as written instead.
//! Output is dotted `path = value` lines with enum values and enum map
//! keys named (the global `--json` flag prints JSON); on a terminal,
//! values the repo sets itself are bold and preset-derived ones dimmed.
//! `get` and `set` accept enum names in keys and values.
//!
//! Keys that do not exist in the config schema are errors, for `get`,
//! `set` and `edit` alike, including fields inside object values: a
//! typo must not read as "unset", and a field the parser would silently
//! ignore must not look written.

mod enums;

use std::collections::HashMap;
use std::io::IsTerminal;
use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use metaconfig_parser::Presets;
use metaconfig_parser::layering::ConfigPath;
use metaconfig_parser::layering::ConfigSource;
use metaconfig_parser::layering::PathSegment;
use metaconfig_parser::layering::Provenance;
use serde_json::Value;

use self::enums::EnumSlots;
use crate::config;
use crate::deployment::DeploymentLock;
use crate::deployment::LocalDeployment;

#[derive(clap::Subcommand)]
pub(crate) enum Commands {
    /// Print the Deployment, a RepoSpec, or values from them
    Get(GetArgs),
    /// Set values (key=value) in the Deployment or a RepoSpec
    Set(SetArgs),
    /// Open the Deployment or a RepoSpec in $EDITOR; validated on save
    Edit(EditArgs),
}

#[derive(clap::Args)]
pub(crate) struct GetArgs {
    /// Repo to read; the Deployment when omitted
    #[arg(short = 'R', long)]
    repo: Option<String>,
    /// Show a repo's RepoSpec as written, not its effective config
    #[arg(long)]
    raw: bool,
    /// Dotted paths to print; everything when omitted
    keys: Vec<String>,
}

#[derive(clap::Args)]
pub(crate) struct SetArgs {
    /// Repo to modify; the Deployment when omitted
    #[arg(short = 'R', long)]
    repo: Option<String>,
    /// Wait until running services have applied the RepoSpec change
    #[arg(long)]
    wait: bool,
    /// Seconds to wait with --wait
    #[arg(long, default_value_t = 60, requires = "wait")]
    timeout: u64,
    /// key=value pairs; values are JSON, bare words are strings
    #[arg(required = true, value_name = "KEY=VALUE")]
    pairs: Vec<String>,
}

#[derive(clap::Args)]
pub(crate) struct EditArgs {
    /// Repo to edit; the Deployment when omitted
    #[arg(short = 'R', long)]
    repo: Option<String>,
}

/// Which document a command addresses: the Deployment manifest, or a
/// repo's RepoSpec within it.
enum Target {
    Deployment,
    Repo(String),
}

impl Target {
    fn of(repo: &Option<String>, manifest: &Value) -> Result<Self> {
        match repo {
            None => Ok(Self::Deployment),
            Some(repo) => {
                if config::repo_names(manifest).contains(repo) {
                    Ok(Self::Repo(repo.clone()))
                } else {
                    bail!("repo {repo} does not exist in this local deployment")
                }
            }
        }
    }

    fn path(&self, deployment: &LocalDeployment) -> std::path::PathBuf {
        match self {
            Self::Deployment => deployment.deployment_path(),
            Self::Repo(repo) => config::repo_spec_path(&deployment.config_dir(), repo),
        }
    }
}

/// A dotted key's segments. Array elements may be written `a[0]` (as
/// `config get` prints them) or `a.0`.
fn key_parts(key: &str) -> Vec<String> {
    key.replace('[', ".")
        .replace(']', "")
        .split('.')
        .map(str::to_owned)
        .collect()
}

fn dotted_get<'a>(mut value: &'a Value, key: &str) -> Result<&'a Value> {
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

fn dotted_set(value: &mut Value, key: &str, new_value: Value) -> Result<()> {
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

/// The RepoSpecs of the repos `manifest` lists; a listed repo without a
/// readable RepoSpec is an error.
fn all_specs(config_dir: &Path, manifest: &Value) -> Result<Vec<Value>> {
    config::repo_names(manifest)
        .iter()
        .map(|name| {
            config::read_json(&config::repo_spec_path(config_dir, name))
                .with_context(|| format!("repo {name} has no readable RepoSpec"))
        })
        .collect()
}

/// The keys a document may contain, as a JSON skeleton built from the
/// generated config types: every field, with optionals present. Used to
/// reject keys that do not exist in the schema at all.
fn skeleton(target: &Target) -> Result<Value> {
    let mut skeleton = match target {
        Target::Deployment => serde_json::to_value(repos::Deployment::default())?,
        Target::Repo(_) => serde_json::to_value(repos::RepoSpec::default())?,
    };
    if let Target::Repo(_) = target {
        // RepoSpec.repo_config is optional, so its skeleton shape comes
        // from RawRepoConfig itself, whatever the default serialises as.
        skeleton["repo_config"] = serde_json::to_value(repos::RawRepoConfig::default())?;
    }
    Ok(skeleton)
}

/// Structural first pass: reject a key whose path leaves the skeleton.
/// Descending into a map (an empty object in the skeleton) or past a
/// scalar or null stops it: the skeleton cannot say what lives there.
fn check_key_structure(skeleton: &Value, key: &str) -> Result<()> {
    let mut node = skeleton;
    for part in &key_parts(key) {
        match node {
            Value::Object(map) if map.is_empty() => return Ok(()),
            Value::Object(map) => {
                node = map
                    .get(part.as_str())
                    .ok_or_else(|| anyhow!("config has no key {key}"))?;
            }
            Value::Array(_) => {
                part.parse::<usize>()
                    .with_context(|| format!("{part} is not an array index (at {key})"))?;
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

/// Whether `doc` still deserializes as `target`'s config type, and if so
/// what it serializes back to.
fn deserializes(target: &Target, doc: Value) -> Result<Option<Value>> {
    let round_tripped = match target {
        Target::Deployment => {
            serde_json::from_value::<repos::Deployment>(doc).map(serde_json::to_value)
        }
        Target::Repo(_) => serde_json::from_value::<repos::RepoSpec>(doc).map(serde_json::to_value),
    };
    match round_tripped {
        Ok(value) => Ok(Some(value?)),
        Err(_) => Ok(None),
    }
}

/// Reject a dotted key that names no field of `doc`'s config type.
///
/// Optional structs default to null, so the structural pass cannot see
/// inside them. The key is then set to null in a copy of `doc` and the
/// copy round-tripped through the generated type: deserializing drops
/// unknown fields, while a known optional field comes back as null. A
/// copy that no longer deserializes means either a known field that
/// cannot be null, or a path running through a scalar; only the first
/// sits in something that deserializes from an empty object.
fn check_key(target: &Target, doc: &Value, key: &str) -> Result<()> {
    check_key_structure(&skeleton(target)?, key)?;
    let parts = key_parts(key);
    let parent = parts[..parts.len() - 1].join(".");
    let last = &parts[parts.len() - 1];
    if let (Ok(index), false) = (last.parse::<usize>(), parent.is_empty())
        && let Ok(Value::Array(items)) = dotted_get(doc, &parent)
    {
        check_key(target, doc, &parent)?;
        return if index < items.len() {
            Ok(())
        } else {
            bail!(
                "config has no key {key}: {parent} has {} elements",
                items.len()
            )
        };
    }
    // A path the document already holds after a round trip is a real
    // field. This covers union variants, which the probe below cannot.
    if let Some(round_tripped) = deserializes(target, doc.clone())?
        && dotted_get(&round_tripped, key).is_ok()
    {
        return Ok(());
    }
    let mut probe = doc.clone();
    dotted_set(&mut probe, key, Value::Null)?;
    let known = match deserializes(target, probe)? {
        Some(round_tripped) => dotted_get(&round_tripped, key).is_ok(),
        None if parent.is_empty() => true,
        None => {
            let mut parent_probe = doc.clone();
            dotted_set(
                &mut parent_probe,
                &parent,
                Value::Object(Default::default()),
            )?;
            deserializes(target, parent_probe)?.is_some()
        }
    };
    if known {
        Ok(())
    } else {
        bail!("config has no key {key}")
    }
}

/// A key no config type names: a struct drops it when deserializing,
/// while a map rejects its null value.
const MAP_PROBE_KEY: &str = "monolode_map_probe";

/// For reads: reject a key that runs through a map entry `doc` does not
/// hold. `check_key` accepts any name inside a map, as `set` may add
/// entries, but reading an absent one would print null for a typo such
/// as `presets.hgg`.
fn check_map_entries(target: &Target, doc: &Value, key: &str) -> Result<()> {
    let parts = key_parts(key);
    let held = (1..=parts.len())
        .take_while(|n| dotted_get(doc, &parts[..*n].join(".")).is_ok())
        .count();
    if held == 0 || held == parts.len() {
        return Ok(());
    }
    let prefix = parts[..held].join(".");
    if !matches!(dotted_get(doc, &prefix)?, Value::Object(_) | Value::Null) {
        return Ok(());
    }
    let mut probe = doc.clone();
    dotted_set(
        &mut probe,
        &format!("{prefix}.{MAP_PROBE_KEY}"),
        Value::Null,
    )?;
    match deserializes(target, probe)? {
        Some(_) => Ok(()),
        None => bail!(
            "config has no key {key}: {prefix} has no entry {}",
            parts[held]
        ),
    }
}

/// Paths in `doc` that its round trip through the config type dropped.
fn dropped_keys(doc: &Value, round_tripped: &Value, path: &str, out: &mut Vec<String>) {
    match (doc, round_tripped) {
        (Value::Object(map), Value::Object(kept)) => {
            for (key, value) in map {
                let path = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match kept.get(key) {
                    Some(kept_value) => dropped_keys(value, kept_value, &path, out),
                    None => out.push(path),
                }
            }
        }
        (Value::Array(items), Value::Array(kept)) => {
            for (idx, (value, kept_value)) in items.iter().zip(kept).enumerate() {
                dropped_keys(value, kept_value, &format!("{path}[{idx}]"), out);
            }
        }
        _ => {}
    }
}

/// Reject a whole document that does not deserialize as `target`'s config
/// type, or that holds fields the type does not have. Deserializing drops
/// unknown fields silently, so one inside an object value or an edited
/// file would otherwise be written and then ignored.
fn check_doc(target: &Target, doc: &Value) -> Result<()> {
    let round_tripped = match target {
        Target::Deployment => {
            serde_json::to_value(serde_json::from_value::<repos::Deployment>(doc.clone())?)?
        }
        Target::Repo(_) => {
            serde_json::to_value(serde_json::from_value::<repos::RepoSpec>(doc.clone())?)?
        }
    };
    let mut dropped = Vec::new();
    dropped_keys(doc, &round_tripped, "", &mut dropped);
    if dropped.is_empty() {
        Ok(())
    } else {
        bail!("config has no key {}", dropped.join(", "))
    }
}

/// After a change to a RepoSpec, copy the repo's previous values into the
/// fields the change forced the RepoSpec to set: fields that are not
/// optional in the schema, inside a struct the change makes the RepoSpec
/// set. A RepoSpec cannot leave them unset, so they would arrive as their
/// defaults and override the preset's values.
///
/// A workaround until repo config structs have only optional fields
/// (T292398771); then there are no such fields.
fn keep_inherited(before: &Value, doc: &mut Value, effective: Effective<'_>) -> Result<()> {
    let already = forced_fields(before)?;
    let added: Vec<Vec<String>> = forced_fields(doc)?
        .into_iter()
        .filter(|path| !already.contains(path))
        .collect();
    if added.is_empty() {
        return Ok(());
    }
    // Resolved only now, so a change that forces no field works on a
    // RepoSpec that does not resolve.
    let inherited = effective(before)?;
    for path in added {
        let Some(value) = value_at(&inherited, &path).filter(|value| !value.is_null()) else {
            continue;
        };
        let (field, parents) = path.split_last().expect("a field path is never empty");
        parents
            .iter()
            .try_fold(&mut *doc, |node, key| node.get_mut(key.as_str()))
            .and_then(Value::as_object_mut)
            .ok_or_else(|| anyhow!("{} is not set in the RepoSpec", parents.join(".")))?
            .insert(field.clone(), value.clone());
    }
    Ok(())
}

/// The paths of the fields under `repo_config` that `doc`, a RepoSpec,
/// leaves unset but that come back from its round trip through the config
/// type: those of a struct it sets that are not optional in the schema.
fn forced_fields(doc: &Value) -> Result<Vec<Vec<String>>> {
    let typed = serde_json::to_value(serde_json::from_value::<repos::RepoSpec>(doc.clone())?)?;
    let mut out = Vec::new();
    if let (Some(set), Some(typed)) = (doc.get("repo_config"), typed.get("repo_config")) {
        added_keys(set, typed, &mut vec!["repo_config".to_owned()], &mut out);
    }
    Ok(out)
}

/// The paths of the values `typed` holds that `set` leaves unset. Lists are
/// not searched: a layer replaces a list whole, so nothing in one is
/// inherited.
fn added_keys(set: &Value, typed: &Value, path: &mut Vec<String>, out: &mut Vec<Vec<String>>) {
    let (Value::Object(set), Value::Object(typed)) = (set, typed) else {
        return;
    };
    for (key, value) in typed.iter().filter(|(_, value)| !value.is_null()) {
        path.push(key.clone());
        match set.get(key) {
            None | Some(Value::Null) => out.push(path.clone()),
            Some(set_value) => added_keys(set_value, value, path, out),
        }
        path.pop();
    }
}

/// The value at `path`, a list of object keys, in `doc`.
fn value_at<'a>(doc: &'a Value, path: &[String]) -> Option<&'a Value> {
    path.iter()
        .try_fold(doc, |node, key| node.get(key.as_str()))
}

/// Resolves a RepoSpec, as it stands, into the repo's effective document.
type Effective<'a> = &'a dyn Fn(&Value) -> Result<Value>;

/// Apply `key=value` pairs to `doc` in order. The document must fit its
/// schema to begin with, and each value must leave it valid before the
/// next key is checked, so a bad value is reported against its own key
/// rather than a later one or a fault already in the document. For a
/// RepoSpec, `effective` gives the repo's effective document, which fields
/// a value forces the RepoSpec to set take their values from.
fn apply_pairs(
    target: &Target,
    doc: &mut Value,
    pairs: &[String],
    effective: Option<Effective<'_>>,
) -> Result<Vec<String>> {
    check_doc(target, doc)
        .context("the config already does not fit its schema; correct it with `config edit`")?;
    let slots = enum_slots(target);
    let mut applied = Vec::new();
    for pair in pairs {
        let (key, raw) = pair
            .split_once('=')
            .ok_or_else(|| anyhow!("expected key=value, got {pair}"))?;
        let stored = stored_key(&slots, key)?;
        check_key(target, doc, &stored)?;
        let mut value: Value =
            serde_json::from_str(raw).unwrap_or_else(|_| Value::String(raw.to_owned()));
        slots
            .names_to_numbers(&mut key_parts(&stored), &mut value)
            .with_context(|| format!("invalid value for {key}"))?;
        let before = doc.clone();
        dotted_set(doc, &stored, value)?;
        check_doc(target, doc).with_context(|| format!("invalid value for {key}: {raw}"))?;
        if let Some(effective) = effective {
            keep_inherited(&before, doc, effective)?;
        }
        applied.push(key.to_owned());
    }
    Ok(applied)
}

/// The enum places of the document `target` names.
fn enum_slots(target: &Target) -> EnumSlots {
    match target {
        Target::Deployment => EnumSlots::deployment(),
        Target::Repo(_) => EnumSlots::repo_spec(),
    }
}

/// A dotted key as the document stores it: enum map keys given by name
/// become their numbers.
fn stored_key(slots: &EnumSlots, key: &str) -> Result<String> {
    Ok(slots.numeric_key(&key_parts(key))?.join("."))
}

/// The path of `parts` (a stored key) in `doc`: a number under a list is an
/// index, anywhere else a key.
fn config_path(doc: &Value, parts: &[String]) -> ConfigPath {
    let mut path = ConfigPath::new();
    let mut node = Some(doc);
    for part in parts {
        path = match (node, part.parse::<usize>()) {
            (Some(Value::Array(items)), Ok(index)) => {
                node = items.get(index);
                path.index(index)
            }
            (current, _) => {
                node = current.and_then(|value| value.get(part.as_str()));
                path.key(part.clone())
            }
        };
    }
    path
}

/// A repo's effective document: its RepoSpec with `repo_config`
/// replaced by the layered (preset, then spec, then tier override)
/// resolution the servers perform, plus which layer set each value.
fn effective_repo(
    tier: &str,
    manifest: &Value,
    repo: &str,
    spec_doc: Value,
) -> Result<(Value, Provenance)> {
    let spec: repos::RepoSpec = serde_json::from_value(spec_doc.clone())
        .with_context(|| format!("RepoSpec for {repo} does not deserialize"))?;
    let deployment_typed: repos::Deployment =
        serde_json::from_value(manifest.clone()).context("Deployment does not deserialize")?;
    let storage: HashMap<String, repos::RawStorageConfig> =
        deployment_typed.storage.clone().into_iter().collect();
    let presets: Presets = deployment_typed
        .presets
        .clone()
        .unwrap_or_default()
        .into_iter()
        .collect();
    let resolved = metaconfig_parser::config::resolve_repo_spec_with_provenance(
        &spec,
        tier,
        &storage,
        Some(&presets),
    )
    .with_context(|| format!("resolving the effective config for {repo}"))?;
    let mut doc = spec_doc;
    doc["repo_config"] = serde_json::to_value(&resolved.config.value)?;
    Ok((doc, resolved.config.provenance))
}

fn render_scalar(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Null => "null".to_owned(),
        other => other.to_string(),
    }
}

/// One printed line: its path as the document stores it (for
/// provenance), its path as printed (enum map keys named), and its value
/// as printed (enum values named).
struct Leaf {
    path: ConfigPath,
    shown: String,
    text: String,
}

fn join(path: &str, key: &str) -> String {
    if path.is_empty() {
        key.to_owned()
    } else {
        format!("{path}.{key}")
    }
}

/// Flatten a document (or subtree) at `at` into `path = value` leaves.
fn leaves(
    value: &Value,
    at: &mut Vec<String>,
    (path, shown): (&ConfigPath, &str),
    slots: &EnumSlots,
    out: &mut Vec<Leaf>,
) {
    match value {
        Value::Object(map) if !map.is_empty() => {
            for (key, child) in map {
                at.push(key.clone());
                let name = slots.key_name(at).unwrap_or(key);
                leaves(
                    child,
                    at,
                    (&path.clone().key(key.clone()), &join(shown, name)),
                    slots,
                    out,
                );
                at.pop();
            }
        }
        Value::Array(items) if !items.is_empty() => {
            for (idx, child) in items.iter().enumerate() {
                at.push(idx.to_string());
                let (path, shown) = (path.clone().index(idx), format!("{shown}[{idx}]"));
                leaves(child, at, (&path, &shown), slots, out);
                at.pop();
            }
        }
        _ => out.push(Leaf {
            path: path.clone(),
            shown: shown.to_owned(),
            text: slots
                .value_name(at, value)
                .map_or_else(|| render_scalar(value), str::to_owned),
        }),
    }
}

/// Style one rendered line by where its value came from (effective
/// repo views only): the repo's own values bold, preset-derived dimmed.
fn styled(leaf: &Leaf, provenance: Option<&Provenance>, tty: bool) -> String {
    let line = format!("{} = {}", leaf.shown, leaf.text);
    if !tty {
        return line;
    }
    let Some(provenance) = provenance else {
        return line;
    };
    // Provenance covers `repo_config`, with paths relative to it.
    let [PathSegment::Key(top), inside @ ..] = leaf.path.segments() else {
        return line;
    };
    if top != "repo_config" {
        return line;
    }
    let path = inside
        .iter()
        .cloned()
        .fold(ConfigPath::new(), |path, segment| match segment {
            PathSegment::Key(key) => path.key(key),
            PathSegment::Index(index) => path.index(index),
        });
    match provenance.source(&path) {
        ConfigSource::Spec => format!("\x1b[1m{line}\x1b[0m"),
        ConfigSource::Preset(_) => format!("\x1b[2m{line}\x1b[0m"),
        _ => line,
    }
}

/// The working copy `config edit` edits instead of the live file, and a
/// snapshot of the live file the edit started from.
fn edit_paths(path: &std::path::Path) -> (std::path::PathBuf, std::path::PathBuf) {
    (
        path.with_extension("tmpedit"),
        path.with_extension("tmpedit.base"),
    )
}

/// Start editing `path`: copy it to a working copy, or resume the copy an
/// earlier failed edit kept. Resuming is refused if the live file changed
/// since that edit began, so saving it cannot discard the newer change.
fn begin_edit(path: &std::path::Path) -> Result<std::path::PathBuf> {
    let (tmp, base) = edit_paths(path);
    if tmp.exists() {
        let live = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        if std::fs::read(&base).ok().as_deref() != Some(live.as_slice()) {
            bail!(
                "{} changed since the edit kept at {} began; merge that edit by hand, or delete it to start afresh",
                path.display(),
                tmp.display()
            );
        }
        eprintln!("resuming kept edit at {}", tmp.display());
    } else {
        for copy in [&tmp, &base] {
            std::fs::copy(path, copy)
                .with_context(|| format!("copying {} for editing", path.display()))?;
        }
    }
    Ok(tmp)
}

/// Finish an edit of `path`. A failed edit keeps its working copy:
/// validation failures are typically a typo away from correct.
fn end_edit(path: &std::path::Path, failed: bool) {
    let (tmp, base) = edit_paths(path);
    if failed {
        eprintln!("edited copy kept at {}", tmp.display());
    } else {
        std::fs::remove_file(&tmp).ok();
        std::fs::remove_file(&base).ok();
    }
}

pub(crate) fn run(
    deployment: &LocalDeployment,
    command: Commands,
    json_output: bool,
) -> Result<()> {
    let read_manifest = || config::read_json(&deployment.deployment_path());
    match command {
        Commands::Get(args) => {
            let manifest = read_manifest()?;
            let target = Target::of(&args.repo, &manifest)?;
            let (doc, provenance) = match &target {
                Target::Deployment => (manifest, None),
                Target::Repo(repo) => {
                    let spec_doc = config::read_json(&target.path(deployment))?;
                    if args.raw {
                        (spec_doc, None)
                    } else {
                        let (doc, provenance) = effective_repo(
                            &deployment.state.deployment,
                            &manifest,
                            repo,
                            spec_doc,
                        )?;
                        (doc, Some(provenance))
                    }
                }
            };
            let slots = enum_slots(&target);
            // Each key as typed, and as the document stores it.
            let keys: Vec<(&str, String)> = args
                .keys
                .iter()
                .map(|key| Ok((key.as_str(), stored_key(&slots, key)?)))
                .collect::<Result<_>>()?;
            // Check against the document printed, so any path it prints,
            // preset-derived list elements included, can be passed back.
            // A raw read skips the schema check: it shows the file as
            // written, including a RepoSpec that no longer deserializes.
            if !args.raw {
                for (_, stored) in &keys {
                    check_key(&target, &doc, stored)?;
                    check_map_entries(&target, &doc, stored)?;
                }
            }
            if json_output {
                if args.keys.is_empty() {
                    println!("{}", serde_json::to_string_pretty(&doc)?);
                } else {
                    let selected: serde_json::Map<String, Value> = keys
                        .iter()
                        .map(|(key, stored)| {
                            let value = dotted_get(&doc, stored).cloned().unwrap_or(Value::Null);
                            (key.to_string(), value)
                        })
                        .collect();
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&Value::Object(selected))?
                    );
                }
                return Ok(());
            }
            let tty = std::io::stdout().is_terminal();
            let provenance = provenance.as_ref().filter(|_| !args.raw);
            let mut out = Vec::new();
            if keys.is_empty() {
                leaves(
                    &doc,
                    &mut Vec::new(),
                    (&ConfigPath::new(), ""),
                    &slots,
                    &mut out,
                );
            } else {
                for (key, stored) in &keys {
                    let value = dotted_get(&doc, stored).cloned().unwrap_or(Value::Null);
                    let mut at = key_parts(stored);
                    let path = config_path(&doc, &at);
                    leaves(&value, &mut at, (&path, key), &slots, &mut out);
                }
            }
            for leaf in &out {
                println!("{}", styled(leaf, provenance, tty));
            }
            Ok(())
        }
        Commands::Set(args) => {
            // Held through `--wait` too, so no other command changes the
            // config or restarts a service before the services report
            // applying this edit.
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let manifest = read_manifest()?;
            let target = Target::of(&args.repo, &manifest)?;
            if args.wait && matches!(target, Target::Deployment) {
                bail!("services read the Deployment at startup; restart them instead of --wait");
            }
            let path = target.path(deployment);
            let mut doc = config::read_json(&path)?;
            let effective = |repo: &str, spec: &Value| -> Result<Value> {
                let (effective, _) =
                    effective_repo(&deployment.state.deployment, &manifest, repo, spec.clone())
                        .context("the RepoSpec does not resolve; correct it with `config edit`")?;
                Ok(effective)
            };
            let effective_for_repo = match &target {
                Target::Deployment => None,
                Target::Repo(repo) => Some(move |spec: &Value| effective(repo, spec)),
            };
            let applied = apply_pairs(
                &target,
                &mut doc,
                &args.pairs,
                effective_for_repo.as_ref().map(|f| f as Effective<'_>),
            )?;
            // Validate the whole local deployment config, not just the
            // edited document.
            match &target {
                Target::Deployment => {
                    // The specs the edited Deployment lists are the ones
                    // the servers will load.
                    let specs = all_specs(&deployment.config_dir(), &doc)?;
                    config::validate(&doc, &specs)?;
                    config::write_json_atomic(&path, &doc)?;
                    for key in &applied {
                        println!("set {key} in the Deployment");
                    }
                }
                Target::Repo(repo) => {
                    let mut specs = all_specs(&deployment.config_dir(), &manifest)?;
                    for s in &mut specs {
                        if s["repo_name"].as_str() == Some(repo.as_str()) {
                            *s = doc.clone();
                        }
                    }
                    config::validate(&manifest, &specs)?;
                    config::write_json_atomic(&path, &doc)?;
                    for key in &applied {
                        println!("set {key} in the RepoSpec for {repo}");
                    }
                    if args.wait {
                        let reloaded = crate::reload::reload_running(
                            deployment,
                            &["config".to_owned()],
                            std::time::Duration::from_secs(args.timeout),
                        )?;
                        for line in crate::reload::summary(&reloaded) {
                            println!("{line}");
                        }
                    }
                }
            }
            Ok(())
        }
        Commands::Edit(args) => {
            let _lock = DeploymentLock::acquire(&deployment.dir)?;
            let manifest = read_manifest()?;
            let target = Target::of(&args.repo, &manifest)?;
            let path = target.path(deployment);
            let editor = std::env::var("EDITOR").unwrap_or_else(|_| "vi".to_owned());
            // Edit a copy and only replace the live document once the
            // result validates, so a bad edit cannot leave an invalid
            // config where reconcile and the next start will read it.
            // $EDITOR goes through sh: values like `code --wait` name a
            // program plus arguments, not a single program.
            let tmp = begin_edit(&path)?;
            let status = std::process::Command::new("sh")
                .args(["-c", &format!("{editor} \"$@\""), "sh"])
                .arg(&tmp)
                .status()
                .with_context(|| format!("running editor {editor}"));
            let result = (|| -> Result<()> {
                let status = status?;
                if !status.success() {
                    bail!("editor exited with {status}; config unchanged");
                }
                let edited = config::read_json(&tmp)?;
                check_doc(&target, &edited)
                    .context("edited config does not fit its schema; unchanged")?;
                match &target {
                    Target::Deployment => {
                        let specs = all_specs(&deployment.config_dir(), &edited)?;
                        config::validate(&edited, &specs)
                            .context("edited Deployment does not validate; unchanged")?;
                    }
                    Target::Repo(repo) => {
                        let mut specs = all_specs(&deployment.config_dir(), &manifest)?;
                        for s in &mut specs {
                            if s["repo_name"].as_str() == Some(repo.as_str()) {
                                *s = edited.clone();
                            }
                        }
                        config::validate(&manifest, &specs)
                            .context("edited RepoSpec does not validate; unchanged")?;
                    }
                }
                config::write_json_atomic(&path, &edited)?;
                println!("config updated and validated");
                Ok(())
            })();
            end_edit(&path, result.is_err());
            result
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dotted_paths() {
        let mut doc = serde_json::json!({"a": {"b": [1, 2, {"c": true}]}});
        assert_eq!(dotted_get(&doc, "a.b.2.c").unwrap(), &Value::Bool(true));
        dotted_set(&mut doc, "a.b.0", Value::from(9)).unwrap();
        assert_eq!(dotted_get(&doc, "a.b.0").unwrap(), &Value::from(9));
        dotted_set(&mut doc, "a.new.deep", Value::from("x")).unwrap();
        assert_eq!(
            dotted_get(&doc, "a.new.deep").unwrap(),
            &Value::String("x".into())
        );
        assert!(dotted_get(&doc, "a.missing").is_err());
    }

    #[test]
    fn schema_keys() {
        let repo = Target::Repo("repo".to_owned());
        let spec = config::hg_repo_spec("repo", 1);
        // Real keys, including ones under optional structs the spec does
        // not set.
        for key in [
            "repo_config.lfs.threshold",
            "default_commit_identity_scheme",
            "t_shirt_size",
            "preset",
        ] {
            check_key(&repo, &spec, key).unwrap_or_else(|e| panic!("{key} should exist: {e}"));
        }
        // Keys that do not exist at all must fail, at any depth: the
        // spec-top-level `lfs` and a typo inside an optional struct were
        // both written and then silently ignored by the parser.
        for key in [
            "lfs.threshold",
            "repo_config.bogus",
            "repo_config.lfs.thrshold",
            "repo_config.lfs.threshold.x",
            "repo_id.x",
            "bogus",
        ] {
            assert!(
                check_key(&repo, &spec, key).is_err(),
                "{key} should not exist"
            );
        }
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        for key in [
            "presets.hg.derived_data_config",
            "presets.hg.derived_data_config.types.unodes.regenerations.r1.state",
            // Array elements, in the form `config get` prints them and dotted.
            "common.trusted_parties_allowlist[0]",
            "common.trusted_parties_allowlist.0",
        ] {
            check_key(&Target::Deployment, &deployment, key)
                .unwrap_or_else(|e| panic!("{key} should exist: {e}"));
        }
        assert!(
            check_key(
                &Target::Deployment,
                &deployment,
                "common.trusted_parties_allowlist[999]"
            )
            .is_err(),
            "an index past the end names nothing"
        );
        for key in ["bogus", "presets.hg.bogus"] {
            assert!(
                check_key(&Target::Deployment, &deployment, key).is_err(),
                "{key} should not exist"
            );
        }
    }

    fn render(doc: &Value, slots: &EnumSlots) -> Vec<Leaf> {
        let mut out = Vec::new();
        leaves(
            doc,
            &mut Vec::new(),
            (&ConfigPath::new(), ""),
            slots,
            &mut out,
        );
        out
    }

    #[test]
    fn leaves_render_enums_and_paths() {
        let doc = serde_json::json!({
            "repo_config": {"lfs": {"threshold": 1000}},
            "default_commit_identity_scheme": 2,
        });
        let printed: Vec<(String, String)> = render(&doc, &EnumSlots::repo_spec())
            .into_iter()
            .map(|leaf| (leaf.shown, leaf.text))
            .collect();
        assert_eq!(
            printed,
            vec![
                ("default_commit_identity_scheme".to_owned(), "HG".to_owned()),
                ("repo_config.lfs.threshold".to_owned(), "1000".to_owned()),
            ]
        );

        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let out = render(&deployment, &EnumSlots::deployment());
        assert!(
            out.iter()
                .any(|leaf| leaf.shown == "services.COMMAND.legacy_tier"
                    && leaf.path == ConfigPath::from_keys(["services", "1", "legacy_tier"])),
            "enum map keys print by name, while provenance uses the stored path"
        );
        assert!(
            out.iter()
                .any(|leaf| leaf.shown == "service_groups.local[1]" && leaf.text == "SLAPI_SERVER"),
            "enum values in lists print by name"
        );
    }

    #[test]
    fn set_accepts_enum_names() {
        let repo = Target::Repo("repo".to_owned());
        let mut spec = config::hg_repo_spec("repo", 1);
        apply_pairs(
            &repo,
            &mut spec,
            &["default_commit_identity_scheme=GIT".to_owned()],
            None,
        )
        .expect("a named enum value");
        assert_eq!(spec["default_commit_identity_scheme"], 3);

        let mut deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        apply_pairs(
            &Target::Deployment,
            &mut deployment,
            &["services.SCS_SERVER.legacy_tier=other".to_owned()],
            None,
        )
        .expect("an enum map key given by name");
        assert_eq!(deployment["services"]["3"]["legacy_tier"], "other");
    }

    #[test]
    fn set_keeps_the_preset_values_of_a_struct_it_changes() {
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let repo = Target::Repo("repo".to_owned());
        let mut spec = config::hg_repo_spec("repo", 1);
        let effective = |spec: &Value| {
            effective_repo("test", &deployment, "repo", spec.clone())
                .expect("effective config")
                .0
        };
        let preset_concurrency =
            effective(&spec)["repo_config"]["filestore"]["concurrency"].clone();
        assert_ne!(preset_concurrency, 0, "the preset sets a concurrency");

        apply_pairs(
            &repo,
            &mut spec,
            &[
                "repo_config.filestore.chunk_size=10".to_owned(),
                "repo_config.lfs.threshold=1000".to_owned(),
            ],
            Some(&|spec: &Value| Ok(effective(spec))),
        )
        .expect("set one field of each struct");
        let after = effective(&spec);
        assert_eq!(after["repo_config"]["filestore"]["chunk_size"], 10);
        assert_eq!(
            after["repo_config"]["filestore"]["concurrency"], preset_concurrency,
            "the struct's other field keeps the preset's value, not its default"
        );
        assert_eq!(after["repo_config"]["lfs"]["threshold"], 1000);
        assert_eq!(
            spec["repo_config"]["filestore"],
            serde_json::json!({"chunk_size": 10, "concurrency": preset_concurrency}),
            "only the field the schema does not let the RepoSpec leave unset is copied"
        );
        assert_eq!(
            spec["repo_config"]["lfs"],
            serde_json::json!({"threshold": 1000}),
            "a struct of optional fields copies nothing"
        );
        assert!(
            spec["repo_config"].get("storage_config").is_none(),
            "nothing outside the changed structs is copied into the RepoSpec"
        );
    }

    #[test]
    fn set_leaves_the_rest_of_a_struct_of_optional_fields_inherited() {
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let repo = Target::Repo("repo".to_owned());
        let mut spec = config::hg_repo_spec("repo", 1);
        let effective = |spec: &Value| {
            effective_repo("test", &deployment, "repo", spec.clone())
                .expect("effective config")
                .0
        };
        let types = |doc: &Value| doc["repo_config"]["derived_data_config"]["types"].clone();
        let preset_types = types(&effective(&spec));
        assert!(
            preset_types.get("inferred_copy_from").is_none(),
            "the preset leaves inferred_copy_from out"
        );

        apply_pairs(
            &repo,
            &mut spec,
            &["repo_config.derived_data_config.types.inferred_copy_from.regenerations.r1.state=ENABLED"
                .to_owned()],
            Some(&|spec: &Value| Ok(effective(spec))),
        )
        .expect("enable a derived data type");
        assert_eq!(
            spec["repo_config"]["derived_data_config"],
            serde_json::json!({"types": {"inferred_copy_from": {"regenerations": {"r1": {"state": 8}}}}}),
            "the RepoSpec sets only the field being changed"
        );
        let after = types(&effective(&spec));
        for (name, settings) in preset_types.as_object().expect("types map") {
            assert_eq!(
                &after[name], settings,
                "the preset's {name} is still inherited"
            );
        }
        assert!(after.get("inferred_copy_from").is_some());
    }

    #[test]
    fn set_resolves_the_repo_only_for_a_field_it_must_fill() {
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let repo = Target::Repo("repo".to_owned());
        let mut spec = config::hg_repo_spec("repo", 1);
        spec["preset"] = Value::String("missing".to_owned());
        let effective = |spec: &Value| -> Result<Value> {
            let (effective, _) = effective_repo("test", &deployment, "repo", spec.clone())
                .context("the RepoSpec does not resolve; correct it with `config edit`")?;
            Ok(effective)
        };

        for key in [
            "default_commit_identity_scheme=GIT",
            "repo_config.lfs.threshold=1000",
        ] {
            apply_pairs(
                &repo,
                &mut spec.clone(),
                &[key.to_owned()],
                Some(&effective),
            )
            .unwrap_or_else(|e| panic!("{key} forces no field, so needs nothing resolved: {e:#}"));
        }

        let err = apply_pairs(
            &repo,
            &mut spec,
            &["repo_config.filestore.chunk_size=10".to_owned()],
            Some(&effective),
        )
        .expect_err("filling the filestore concurrency needs the preset");
        assert!(
            format!("{err:#}").contains("correct it with `config edit`"),
            "{err:#}"
        );
    }

    #[test]
    fn kept_edit_resumes_only_while_the_live_file_is_unchanged() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("repo.json");
        std::fs::write(&path, "{\"a\": 1}").expect("write spec");
        let tmp = begin_edit(&path).expect("fresh edit");
        std::fs::write(&tmp, "{\"a\": 2}").expect("edit");
        end_edit(&path, true);

        assert_eq!(
            begin_edit(&path).expect("resume"),
            tmp,
            "an unchanged spec resumes"
        );
        std::fs::write(&path, "{\"a\": 3}").expect("newer change");
        assert!(
            begin_edit(&path).is_err(),
            "resuming would overwrite the newer change to the live spec"
        );
        end_edit(&path, false);
        assert!(!tmp.exists(), "a finished edit removes its working copy");
    }

    #[test]
    fn printed_array_paths_round_trip() {
        let mut doc = serde_json::json!({"a": {"b": [1, 2]}});
        assert_eq!(dotted_get(&doc, "a.b[1]").unwrap(), &Value::from(2));
        dotted_set(&mut doc, "a.b[0]", Value::from(9)).unwrap();
        assert_eq!(dotted_get(&doc, "a.b.0").unwrap(), &Value::from(9));
    }

    #[test]
    fn get_accepts_every_path_it_prints() {
        let repo = Target::Repo("repo".to_owned());
        let manifest = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let spec = config::hg_repo_spec("repo", 1);
        let (effective, _) =
            effective_repo("test", &manifest, "repo", spec).expect("effective config");
        for (target, doc) in [(&repo, &effective), (&Target::Deployment, &manifest)] {
            let slots = enum_slots(target);
            for leaf in render(doc, &slots) {
                let stored = stored_key(&slots, &leaf.shown)
                    .unwrap_or_else(|e| panic!("{} is printed but not accepted: {e}", leaf.shown));
                check_key(target, doc, &stored)
                    .unwrap_or_else(|e| panic!("{} is printed but rejected: {e}", leaf.shown));
            }
        }
        // Preset values are only in the effective view.
        check_key(
            &repo,
            &effective,
            "repo_config.derived_data_config.types.unodes.regenerations.r1.state",
        )
        .expect("a preset value");
    }

    #[test]
    fn set_blames_a_bad_value_on_its_own_key() {
        let repo = Target::Repo("repo".to_owned());
        let mut spec = config::hg_repo_spec("repo", 1);
        let err = apply_pairs(
            &repo,
            &mut spec,
            &[
                "repo_config.lfs.threshold=abc".to_owned(),
                "repo_config.infinitepush.allow_writes=true".to_owned(),
            ],
            None,
        )
        .expect_err("threshold is a number");
        let err = format!("{err:#}");
        assert!(
            err.contains("invalid value for repo_config.lfs.threshold"),
            "{err}"
        );
        assert!(!err.contains("has no key"), "{err}");

        let mut spec = config::hg_repo_spec("repo", 1);
        apply_pairs(
            &repo,
            &mut spec,
            &[
                "repo_config.lfs.threshold=1000".to_owned(),
                "repo_config.infinitepush.allow_writes=true".to_owned(),
            ],
            None,
        )
        .expect("both keys and values are valid");
        assert_eq!(spec["repo_config"]["lfs"]["threshold"], 1000);

        // A fault already in the document is reported as such, not as a
        // bad value for the valid key being set.
        let mut spec = config::hg_repo_spec("repo", 1);
        spec["bogus"] = Value::from(1);
        let err = apply_pairs(
            &repo,
            &mut spec,
            &["repo_config.lfs.threshold=1000".to_owned()],
            None,
        )
        .expect_err("the spec already holds an unknown field");
        let err = format!("{err:#}");
        assert!(err.contains("already does not fit its schema"), "{err}");
        assert!(err.contains("config has no key bogus"), "{err}");
        assert!(!err.contains("invalid value for"), "{err}");
    }

    #[test]
    fn get_rejects_absent_map_entries() {
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        for key in ["presets.hgg", "presets.hgg.lfs", "storage.bogus"] {
            assert!(
                check_map_entries(&Target::Deployment, &deployment, key).is_err(),
                "{key} names an absent map entry"
            );
        }
        for key in ["presets.hg", "presets.hg.lfs", "presets.hg.lfs.threshold"] {
            check_key(&Target::Deployment, &deployment, key)
                .and_then(|()| check_map_entries(&Target::Deployment, &deployment, key))
                .unwrap_or_else(|e| panic!("{key} should be readable: {e}"));
        }

        let repo = Target::Repo("repo".to_owned());
        let (effective, _) =
            effective_repo("test", &deployment, "repo", config::hg_repo_spec("repo", 1))
                .expect("effective config");
        let types = "repo_config.derived_data_config.types";
        check_map_entries(&repo, &effective, &format!("{types}.unodes"))
            .expect("an entry the preset sets");
        assert!(
            check_map_entries(&repo, &effective, &format!("{types}.no_such_type")).is_err(),
            "an entry nobody set"
        );
    }

    #[test]
    fn deployment_specs_come_from_its_own_repo_list() {
        let dir = tempfile::tempdir().expect("tempdir");
        config::write_json_atomic(
            &config::repo_spec_path(dir.path(), "repo"),
            &config::hg_repo_spec("repo", 1),
        )
        .expect("write spec");
        let mut deployment = config::empty_deployment(dir.path(), "test");
        deployment["repos"] = serde_json::json!([{"repo_name": "repo", "repo_id": 1}]);
        assert_eq!(
            all_specs(dir.path(), &deployment)
                .expect("one listed spec")
                .len(),
            1
        );

        deployment["repos"]
            .as_array_mut()
            .expect("repos is a list")
            .push(serde_json::json!({"repo_name": "nospec", "repo_id": 2}));
        let err = all_specs(dir.path(), &deployment).expect_err("nospec has no RepoSpec");
        assert!(
            format!("{err:#}").contains("repo nospec has no readable RepoSpec"),
            "{err:#}"
        );
    }

    #[test]
    fn unknown_fields_inside_values_are_rejected() {
        let repo = Target::Repo("repo".to_owned());
        let spec = config::hg_repo_spec("repo", 1);
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        check_doc(&repo, &spec).expect("generated RepoSpec has only known fields");
        check_doc(&repo, &config::git_repo_spec("gitrepo", 1))
            .expect("generated git RepoSpec has only known fields");
        check_doc(&Target::Deployment, &deployment)
            .expect("generated Deployment has only known fields");

        let err = apply_pairs(
            &repo,
            &mut spec.clone(),
            &[r#"repo_config.lfs={"thrshold": 1000}"#.to_owned()],
            None,
        )
        .expect_err("misspelt field inside an object value");
        assert!(
            format!("{err:#}").contains("config has no key repo_config.lfs.thrshold"),
            "{err:#}"
        );

        // `config edit` saves go through the same check.
        let mut edited = spec;
        edited["repo_config"] = serde_json::json!({"lfs": {"threshold": 1, "bogus": 2}});
        let err = check_doc(&repo, &edited).expect_err("unknown field in an edit");
        assert!(
            err.to_string()
                .contains("config has no key repo_config.lfs.bogus"),
            "{err}"
        );
        let mut edited = deployment;
        edited["presets"]["hg"]["bogus"] = Value::from(1);
        assert!(check_doc(&Target::Deployment, &edited).is_err());
    }

    #[test]
    fn styling_follows_where_repo_config_values_come_from() {
        let deployment = config::empty_deployment(std::path::Path::new("/tmp/d"), "test");
        let mut spec = config::hg_repo_spec("repo", 1);
        spec["repo_config"] = serde_json::json!({
            "lfs": {"threshold": 1000},
            "metadata_logger_config": {"bookmarks": ["main"]},
        });
        let (effective, provenance) =
            effective_repo("test", &deployment, "repo", spec).expect("effective config");
        let slots = EnumSlots::repo_spec();
        // How `config get -R repo <key>` prints the key on a terminal.
        let line = |key: &str| {
            let stored = stored_key(&slots, key).expect("a valid key");
            let value = dotted_get(&effective, &stored).cloned().expect("a set key");
            let mut at = key_parts(&stored);
            let path = config_path(&effective, &at);
            let mut out = Vec::new();
            leaves(&value, &mut at, (&path, key), &slots, &mut out);
            styled(&out[0], Some(&provenance), true)
        };
        assert_eq!(
            line("repo_config.lfs.threshold"),
            "\x1b[1mrepo_config.lfs.threshold = 1000\x1b[0m",
            "the repo's own value is bold"
        );
        assert_eq!(
            line("repo_config.storage_config"),
            "\x1b[2mrepo_config.storage_config = repodata\x1b[0m",
            "a preset value is dimmed"
        );
        let element = "repo_config.metadata_logger_config.bookmarks[0]";
        assert_eq!(
            line(element),
            format!("\x1b[1m{element} = main\x1b[0m"),
            "a list element named by index keeps its styling"
        );
    }
}
