/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::path::Path;

use anyhow::Context;
use anyhow::Result;
use edenfs_error::EdenFsError;
use serde::Deserialize;
use serde::Deserializer;
use serde::Serialize;
use stack_config::StackConfig;
use tracing::Level;
use tracing::event;
use tracing::trace;

#[derive(Serialize, Deserialize, StackConfig, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Core {
    #[stack(default, merge = "merge_option")]
    eden_directory: Option<String>,
}

#[derive(Serialize, Deserialize, StackConfig, Debug, Default)]
#[serde(rename_all = "kebab-case")]
pub struct PrefetchProfiles {
    #[stack(default, merge = "merge_option")]
    pub prefetching_enabled: Option<bool>,

    #[stack(merge = "merge_table", default)]
    #[serde(flatten)]
    pub other: toml::value::Table,
}

#[derive(Serialize, Deserialize, StackConfig, Debug)]
#[serde(rename_all = "kebab-case")]
pub struct Redirections {
    #[stack(default)]
    pub darwin_redirection_type: String,

    #[stack(default)]
    pub redirect_fixup_deletable_paths: Vec<String>,

    #[stack(merge = "merge_table", default)]
    #[serde(flatten)]
    pub other: toml::value::Table,
}

impl Default for Redirections {
    fn default() -> Self {
        Redirections {
            darwin_redirection_type: "apfs".to_string(),
            redirect_fixup_deletable_paths: vec![],
            other: Default::default(),
        }
    }
}

/// The `[config]` section. A key without a field goes to `other`.
#[derive(Serialize, Deserialize, StackConfig, Debug, Default)]
#[serde(rename_all = "kebab-case")]
pub struct Config {
    #[stack(default, merge = "merge_option")]
    #[serde(default, deserialize_with = "deserialize_config_bool")]
    pub edenconfig_read_state_dir: Option<bool>,

    #[stack(default, merge = "merge_option")]
    #[serde(default, deserialize_with = "deserialize_config_bool")]
    pub enable_config_manager: Option<bool>,

    #[stack(default, merge = "merge_option")]
    #[serde(default, deserialize_with = "deserialize_config_bool")]
    pub config_manager_dry_run: Option<bool>,

    #[stack(merge = "merge_table", default)]
    #[serde(flatten)]
    pub other: toml::value::Table,
}

impl Config {
    /// Returns true when `edenconfig-read-state-dir` is true,
    /// `enable-config-manager` is true and `config-manager-dry-run` is false.
    /// When a key is not set, `config-manager-dry-run` counts as true and the
    /// other two keys count as false.
    fn reads_state_dir(&self) -> bool {
        self.edenconfig_read_state_dir.unwrap_or(false)
            && self.enable_config_manager.unwrap_or(false)
            && !self.config_manager_dry_run.unwrap_or(true)
    }
}

#[derive(Serialize, Deserialize, StackConfig, Debug)]
pub struct EdenFsConfig {
    #[stack(nested)]
    pub core: Core,

    #[stack(nested)]
    pub config: Config,

    #[stack(nested)]
    #[serde(rename = "prefetch-profiles")]
    pub prefetch_profiles: PrefetchProfiles,

    #[stack(nested)]
    pub redirections: Redirections,

    #[stack(merge = "merge_table", default)]
    #[serde(flatten)]
    /// A catch-all field for unused configuration fields. If you need
    /// to use any configurations, define them above instead of reading from
    /// this field.
    pub other: toml::value::Table,
}

/// Deserializes a TOML bool, or the string `"true"` or `"false"`, to
/// `Some(bool)`. For any other value, writes a `WARN` log line and returns
/// `T::from(None)`. `T` is `Option<bool>`, or the type of the same field in a
/// config layer.
fn deserialize_config_bool<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: From<Option<bool>>,
{
    let value = toml::Value::deserialize(deserializer)?;
    let parsed = match &value {
        toml::Value::Boolean(value) => Some(*value),
        toml::Value::String(value) if value == "true" => Some(true),
        toml::Value::String(value) if value == "false" => Some(false),
        _ => {
            event!(Level::WARN, ?value, "Config value is not a bool, ignored");
            None
        }
    };
    Ok(T::from(parsed))
}

fn merge_option<T>(lhs: &mut Option<T>, rhs: Option<T>) {
    if let Some(rhs) = rhs {
        lhs.replace(rhs);
    }
}

fn merge_table(lhs: &mut toml::value::Table, rhs: toml::value::Table) {
    for (key, value) in rhs.into_iter() {
        if let Some(lhs_value) = lhs.get_mut(&key) {
            // Key exists
            if let (Some(lhs_table), true) = (lhs_value.as_table_mut(), value.is_table()) {
                // Both value are table, we merge them
                // SAFETY: unwrap here is guaranteed by `value.is_table()`. This
                // is awkward because try_into will consume the value, making
                // the else-clause not able to use it later.
                merge_table(lhs_table, value.try_into::<toml::value::Table>().unwrap());
            } else {
                // Otherwise, either the values are not table type, or they have
                // different types. In both case we prefer rhs value.
                *lhs_value = value;
            }
        } else {
            // Key does not exist in lhs
            lhs.insert(key, value);
        }
    }
}

fn load_path(loader: &mut EdenFsConfigLoader, path: &Path) -> Result<()> {
    let content = String::from_utf8(std::fs::read(path)?)?;
    trace!(?content, ?path, "Loading config");
    loader.load(toml::from_str(&content)?);
    Ok(())
}

fn load_system(loader: &mut EdenFsConfigLoader, etc_dir: &Path) -> Result<()> {
    load_path(loader, &etc_dir.join("edenfs.rc"))
}

fn load_system_rcs(loader: &mut EdenFsConfigLoader, etc_dir: &Path) -> Result<()> {
    let rcs_dir = etc_dir.join("config.d");
    let entries = std::fs::read_dir(&rcs_dir)
        .with_context(|| format!("Unable to read configuration from {rcs_dir:?}"))?;

    for rc in entries {
        let rc = match rc {
            Ok(rc) => rc,
            Err(e) => {
                event!(
                    Level::INFO,
                    "Unable to read configuration, skipped: {:?}",
                    e
                );
                continue;
            }
        };
        let name = rc.file_name();
        let name = if let Some(name) = name.to_str() {
            name
        } else {
            continue;
        };

        if name.starts_with('.') || !name.ends_with(".toml") {
            continue;
        }

        if let Err(e) = load_path(loader, &rc.path()) {
            event!(
                Level::DEBUG,
                "Not able to load '{}': {:?}",
                rc.path().display(),
                e
            );
        }
    }

    Ok(())
}

const DYNAMIC_CONFIG_FILE: &str = "edenfs_dynamic.rc";

fn load_dynamic(loader: &mut EdenFsConfigLoader, dynamic_config_path: &Path) -> Result<()> {
    load_path(loader, dynamic_config_path)
}

pub fn load_user(loader: &mut EdenFsConfigLoader, home_dir: &Path) -> Result<()> {
    let home_rc = home_dir.join(".edenrc");
    load_path(loader, &home_rc)
}

/// Loads the EdenFS config from the system, dynamic and user config files.
///
/// First loads the config with `<etc_eden_dir>/edenfs_dynamic.rc` as the
/// dynamic config file. When this config turns on
/// `config:edenconfig-read-state-dir` and write mode, and
/// `<config_dir>/config/edenfs_dynamic.rc` exists, loads the config again with
/// that file as the dynamic config file.
///
/// * `etc_eden_dir` - the system config directory, for example `/etc/eden`
/// * `config_dir` - the EdenFS state directory
/// * `home_dir` - the home directory that contains `.edenrc`
///
/// Returns the merged config, or the error of the config build.
pub fn load_config(
    etc_eden_dir: &Path,
    config_dir: &Path,
    home_dir: Option<&Path>,
) -> Result<EdenFsConfig, EdenFsError> {
    let etc_config = load_config_with_dynamic(
        etc_eden_dir,
        &etc_eden_dir.join(DYNAMIC_CONFIG_FILE),
        home_dir,
    )?;
    let state_dir_file = config_dir.join("config").join(DYNAMIC_CONFIG_FILE);
    if !etc_config.config.reads_state_dir() || !file_exists(&state_dir_file) {
        return Ok(etc_config);
    }

    event!(Level::DEBUG, state_dir_file = ?state_dir_file, "Loading the state directory dynamic config");
    load_config_with_dynamic(etc_eden_dir, &state_dir_file, home_dir)
}

/// Returns true if a file exists at `path`. Writes a `WARN` log line and
/// returns false when the check fails.
fn file_exists(path: &Path) -> bool {
    path.try_exists().unwrap_or_else(|e| {
        event!(Level::WARN, path = ?path, "Unable to check the config file: {:?}", e);
        false
    })
}

/// Loads the config from the system config files in `etc_eden_dir`,
/// `dynamic_config_path` and `<home_dir>/.edenrc`. Skips a file that it cannot
/// read or parse. Skips the user config when `home_dir` is `None`.
///
/// A later file overrides an earlier file. The order is the `config.d` files,
/// `edenfs.rc`, `dynamic_config_path`, then `.edenrc`.
fn load_config_with_dynamic(
    etc_eden_dir: &Path,
    dynamic_config_path: &Path,
    home_dir: Option<&Path>,
) -> Result<EdenFsConfig, EdenFsError> {
    let mut loader = EdenFsConfig::loader();

    if let Err(e) = load_system_rcs(&mut loader, etc_eden_dir) {
        event!(
            Level::INFO,
            etc_eden_dir = ?etc_eden_dir,
            "Unable to load system RC configurations, skipped: {:?}",
            e
        );
    } else {
        event!(Level::DEBUG, "System RC configurations loaded");
    }

    if let Err(e) = load_system(&mut loader, etc_eden_dir) {
        event!(
            Level::INFO,
            etc_eden_dir = ?etc_eden_dir,
            "Unable to load system configuration, skipped: {:?}",
            e
        );
    } else {
        event!(Level::DEBUG, "System configuration loaded");
    }

    if let Err(e) = load_dynamic(&mut loader, dynamic_config_path) {
        event!(
            Level::INFO,
            dynamic_config_path = ?dynamic_config_path,
            "Unable to load dynamic configuration, skipped: {:?}",
            e
        );
    } else {
        event!(Level::DEBUG, "Dynamic configuration loaded");
    }

    if let Some(home) = home_dir {
        if let Err(e) = load_user(&mut loader, home) {
            event!(Level::INFO, home = ?home, "Unable to load user configuration, skipped: {:?}", e);
        } else {
            event!(Level::DEBUG, "User configuration loaded");
        }
    } else {
        event!(
            Level::INFO,
            "Unable to find home dir. User configuration is not loaded."
        );
    }

    loader.build().map_err(EdenFsError::ConfigurationError)
}

#[cfg(test)]
mod tests {
    use std::fmt::Display;
    use std::path::PathBuf;

    use tempfile::TempDir;
    use tracing_test::traced_test;

    use super::*;

    /// An etc eden directory, a state directory and a home directory in a
    /// temporary directory.
    struct ConfigDirs {
        _temp: TempDir,
        etc_eden_dir: PathBuf,
        config_dir: PathBuf,
        home_dir: PathBuf,
    }

    impl ConfigDirs {
        fn new() -> Self {
            let temp = tempfile::tempdir().expect("should create a temp dir");
            let etc_eden_dir = temp.path().join("etc_eden");
            let config_dir = temp.path().join("state");
            let home_dir = temp.path().join("home");
            std::fs::create_dir_all(&etc_eden_dir).expect("should create the etc eden dir");
            std::fs::create_dir_all(config_dir.join("config"))
                .expect("should create the config dir in the state dir");
            std::fs::create_dir_all(&home_dir).expect("should create the home dir");
            Self {
                _temp: temp,
                etc_eden_dir,
                config_dir,
                home_dir,
            }
        }

        fn write_system_file(&self, content: &str) {
            std::fs::write(self.etc_eden_dir.join("edenfs.rc"), content)
                .expect("should write the system config");
        }

        fn write_config_d_file(&self, name: &str, content: &str) {
            let config_d = self.etc_eden_dir.join("config.d");
            std::fs::create_dir_all(&config_d).expect("should create the config.d dir");
            std::fs::write(config_d.join(name), content).expect("should write the config.d file");
        }

        fn write_state_dir_file(&self) {
            self.write_state_dir_file_with(&reader_switch(true, false, "state-dir"));
        }

        fn write_state_dir_file_with(&self, content: &str) {
            std::fs::write(
                self.config_dir.join("config").join(DYNAMIC_CONFIG_FILE),
                content,
            )
            .expect("should write the state directory file");
        }

        fn write_user_file(&self, content: &str) {
            std::fs::write(self.home_dir.join(".edenrc"), content)
                .expect("should write the user config file");
        }

        fn write_etc_dynamic_file(&self, content: &str) {
            std::fs::write(self.etc_eden_dir.join(DYNAMIC_CONFIG_FILE), content)
                .expect("should write the etc eden file");
        }

        fn load(&self) -> EdenFsConfig {
            load_config(&self.etc_eden_dir, &self.config_dir, Some(&self.home_dir))
                .expect("should load the config")
        }
    }

    /// Returns a config file with `config_lines` in its `[config]` section and
    /// `test.source = source`.
    fn config_file(config_lines: &str, source: &str) -> String {
        format!("[config]\n{config_lines}[test]\nsource = '{source}'\n")
    }

    /// Returns a config file that sets `edenconfig-read-state-dir`,
    /// `enable-config-manager = true`, `config-manager-dry-run` and
    /// `test.source`.
    fn reader_switch(read_state_dir: impl Display, dry_run: bool, source: &str) -> String {
        config_file(
            &format!(
                "edenconfig-read-state-dir = {read_state_dir}\nenable-config-manager = true\nconfig-manager-dry-run = {dry_run}\n"
            ),
            source,
        )
    }

    /// Returns `test.source` of `config`.
    fn source(config: &EdenFsConfig) -> Option<&str> {
        config
            .other
            .get("test")
            .and_then(|table| table.get("source"))
            .and_then(|value| value.as_str())
    }

    /// Loads each TOML text in `layers`, in order.
    fn load_layers(layers: &[&str]) -> EdenFsConfig {
        let mut loader = EdenFsConfig::loader();
        for layer in layers {
            loader.load(toml::from_str(layer).expect("should parse the config layer"));
        }
        loader.build().expect("should build the config")
    }

    #[test]
    fn test_config_reads_bool_values() {
        let config = load_layers(&[
            "[config]\nedenconfig-read-state-dir = true\nenable-config-manager = false\n",
        ])
        .config;
        assert_eq!(config.edenconfig_read_state_dir, Some(true));
        assert_eq!(config.enable_config_manager, Some(false));
        assert_eq!(
            config.config_manager_dry_run, None,
            "a key that is not set should be None"
        );
    }

    #[test]
    fn test_config_reads_string_values() {
        let config = load_layers(&[
            "[config]\nedenconfig-read-state-dir = 'true'\nenable-config-manager = 'true'\nconfig-manager-dry-run = 'false'\n",
        ])
        .config;
        assert_eq!(config.edenconfig_read_state_dir, Some(true));
        assert_eq!(config.enable_config_manager, Some(true));
        assert_eq!(config.config_manager_dry_run, Some(false));
    }

    #[test]
    fn test_config_ignores_a_value_that_is_not_a_bool() {
        let config = load_layers(&[
            "[config]\nenable-config-manager = true\nconfig-manager-dry-run = false\n",
            "[config]\nenable-config-manager = 'maybe'\nconfig-manager-dry-run = 1\n",
        ])
        .config;
        assert_eq!(
            config.enable_config_manager,
            Some(true),
            "'maybe' should not replace the value of the lower layer"
        );
        assert_eq!(
            config.config_manager_dry_run,
            Some(false),
            "1 should not replace the value of the lower layer"
        );
    }

    #[test]
    fn test_config_value_that_is_not_a_bool_is_not_set() {
        let config = load_layers(&["[config]\nedenconfig-read-state-dir = 'maybe'\n"]).config;
        assert_eq!(config.edenconfig_read_state_dir, None);
    }

    #[test]
    fn test_config_merges_layers() {
        let config = load_layers(&[
            "[config]\nedenconfig-read-state-dir = true\nenable-config-manager = true\nconfig-manager-dry-run = true\na = '1'\n[config.sub]\nx = 1\n",
            "[config]\nedenconfig-read-state-dir = false\nconfig-manager-dry-run = 'false'\nb = '2'\n[config.sub]\ny = 2\n",
            "[test]\nsource = 'a layer without a config section'\n",
        ])
        .config;
        assert_eq!(config.edenconfig_read_state_dir, Some(false));
        assert_eq!(
            config.enable_config_manager,
            Some(true),
            "a layer that does not set the key should keep the value of the lower layer"
        );
        assert_eq!(config.config_manager_dry_run, Some(false));
        assert_eq!(config.other["a"].as_str(), Some("1"));
        assert_eq!(config.other["b"].as_str(), Some("2"));
        assert_eq!(config.other["sub"]["x"].as_integer(), Some(1));
        assert_eq!(config.other["sub"]["y"].as_integer(), Some(2));
    }

    #[test]
    fn test_config_keeps_other_keys_in_its_own_table() {
        let config =
            load_layers(&["[config]\nenable-config-manager = true\nother-key = 'value'\n"]);
        assert_eq!(
            config
                .config
                .other
                .get("other-key")
                .and_then(|value| value.as_str()),
            Some("value")
        );
        assert!(
            config.other.get("config").is_none(),
            "the catch-all table should not have the config section"
        );
    }

    #[test]
    fn test_config_prints_string_values_as_bools() {
        let config = load_layers(&[
            "[config]\nenable-config-manager = 'true'\nconfig-manager-dry-run = 'maybe'\n",
        ]);
        let printed: toml::Table =
            toml::from_str(&toml::to_string(&config).expect("should print the config"))
                .expect("should parse the printed config");
        assert_eq!(
            printed["config"]["enable-config-manager"].as_bool(),
            Some(true)
        );
        assert!(
            printed["config"].get("config-manager-dry-run").is_none(),
            "a value that is not a bool should not be printed"
        );
    }

    #[test]
    fn test_switch_off_reads_etc_dynamic_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(false, false, "etc-eden"));
        dirs.write_state_dir_file();
        assert_eq!(source(&dirs.load()), Some("etc-eden"));
    }

    #[test]
    fn test_switch_on_and_write_mode_reads_state_dir_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&format!(
            "{}[etc-only]\nloaded = true\n",
            reader_switch(true, false, "etc-eden")
        ));
        dirs.write_state_dir_file();
        let config = dirs.load();
        assert_eq!(source(&config), Some("state-dir"));
        assert!(
            config.other.get("etc-only").is_none(),
            "the config should not have the values of the etc eden file"
        );
    }

    #[test]
    fn test_string_switch_reads_state_dir_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch("'true'", false, "etc-eden"));
        dirs.write_state_dir_file();
        assert_eq!(source(&dirs.load()), Some("state-dir"));
    }

    #[test]
    fn test_switch_on_and_dry_run_reads_etc_dynamic_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(true, true, "etc-eden"));
        dirs.write_state_dir_file();
        assert_eq!(source(&dirs.load()), Some("etc-eden"));
    }

    #[test]
    fn test_switch_on_without_state_dir_file_reads_etc_dynamic_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(true, false, "etc-eden"));
        assert_eq!(source(&dirs.load()), Some("etc-eden"));
    }

    #[test]
    fn test_no_etc_dynamic_file_ignores_state_dir_file() {
        let dirs = ConfigDirs::new();
        dirs.write_state_dir_file();
        assert_eq!(
            source(&dirs.load()),
            None,
            "the switch in the state directory file should have no effect"
        );
    }

    #[test]
    fn test_user_config_turns_off_switch() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(true, false, "etc-eden"));
        dirs.write_state_dir_file();
        dirs.write_user_file("[config]\nedenconfig-read-state-dir = false\n");
        assert_eq!(source(&dirs.load()), Some("etc-eden"));
    }

    #[test]
    fn test_config_manager_off_or_unset_key_reads_etc_dynamic_file() {
        for config_lines in [
            "enable-config-manager = true\nconfig-manager-dry-run = false\n",
            "edenconfig-read-state-dir = true\nconfig-manager-dry-run = false\n",
            "edenconfig-read-state-dir = true\nenable-config-manager = false\nconfig-manager-dry-run = false\n",
            "edenconfig-read-state-dir = true\nenable-config-manager = true\n",
        ] {
            let dirs = ConfigDirs::new();
            dirs.write_etc_dynamic_file(&config_file(config_lines, "etc-eden"));
            dirs.write_state_dir_file();
            assert_eq!(source(&dirs.load()), Some("etc-eden"), "{config_lines}");
        }
    }

    #[test]
    fn test_state_dir_file_cannot_turn_off_switch() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(true, false, "etc-eden"));
        dirs.write_state_dir_file_with(&reader_switch(false, true, "state-dir"));
        assert_eq!(source(&dirs.load()), Some("state-dir"));
    }

    #[test]
    fn test_state_dir_file_that_does_not_parse_is_still_chosen() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file(&reader_switch(true, false, "etc-eden"));
        dirs.write_state_dir_file_with("[test\n");
        assert_eq!(
            source(&dirs.load()),
            None,
            "the config should not have the values of the etc eden file"
        );
    }

    #[test]
    fn test_load_config_reads_etc_dynamic_file() {
        let dirs = ConfigDirs::new();
        dirs.write_etc_dynamic_file("[test]\nsource = 'etc-eden'\n");
        assert_eq!(
            source(&dirs.load()),
            Some("etc-eden"),
            "the config should have the value of the etc eden file"
        );
    }

    #[test]
    fn test_load_config_reads_user_file_last() {
        let dirs = ConfigDirs::new();
        dirs.write_system_file("[test]\nsource = 'system'\n");
        dirs.write_etc_dynamic_file("[test]\nsource = 'etc-eden'\n");
        std::fs::write(dirs.home_dir.join(".edenrc"), "[test]\nsource = 'user'\n")
            .expect("should write the user config");

        assert_eq!(
            source(&dirs.load()),
            Some("user"),
            "the user file should override the system file and the etc eden file"
        );
        let config = load_config(&dirs.etc_eden_dir, &dirs.config_dir, None)
            .expect("should load the config");
        assert_eq!(
            source(&config),
            Some("etc-eden"),
            "the user file should be skipped when home_dir is None"
        );
    }

    #[test]
    fn test_load_config_reads_system_file_after_config_d_files() {
        let dirs = ConfigDirs::new();
        dirs.write_system_file("[test]\nsource = 'system'\n");
        dirs.write_config_d_file("b.toml", "[test]\nsource = 'config.d'\n");

        assert_eq!(
            source(&dirs.load()),
            Some("system"),
            "the system file should override the config.d files"
        );
    }

    #[test]
    #[traced_test]
    fn test_load_config_with_dynamic_logs_the_given_path_when_it_fails() {
        let dirs = ConfigDirs::new();
        dirs.write_system_file("[test]\nsource = 'system'\n");
        let given = dirs.home_dir.join("given.rc");
        load_config_with_dynamic(&dirs.etc_eden_dir, &given, Some(&dirs.home_dir))
            .expect("should load the config");

        let expected_field = format!("dynamic_config_path={given:?}");
        logs_assert(|lines: &[&str]| {
            let line = lines
                .iter()
                .find(|line| line.contains("Unable to load dynamic configuration"))
                .ok_or_else(|| "no log line for the dynamic config file".to_string())?;
            if !line.contains("INFO") || !line.contains(&expected_field) {
                return Err(format!(
                    "expected an INFO line with {expected_field}: {line}"
                ));
            }
            if line.contains("etc_eden_dir") {
                return Err(format!("the line should not have etc_eden_dir: {line}"));
            }
            Ok(())
        });
    }

    #[test]
    fn test_load_config_with_dynamic_reads_the_given_file() {
        let dirs = ConfigDirs::new();
        dirs.write_system_file("[test]\nsource = 'system'\n");
        dirs.write_etc_dynamic_file("[test]\nsource = 'etc-eden'\n");
        let given = dirs.home_dir.join("given.rc");
        let load = || {
            load_config_with_dynamic(&dirs.etc_eden_dir, &given, Some(&dirs.home_dir))
                .expect("should load the config")
        };

        assert_eq!(
            source(&load()),
            Some("system"),
            "a missing dynamic file should be skipped"
        );
        std::fs::write(&given, "[test\n").expect("should write the given file");
        assert_eq!(
            source(&load()),
            Some("system"),
            "a dynamic file that does not parse should be skipped"
        );
        std::fs::write(&given, "[test]\nsource = 'given'\n").expect("should write the given file");
        assert_eq!(
            source(&load()),
            Some("given"),
            "the config should have the value of the given file"
        );
    }

    #[test]
    fn test_unknown_telemetry_settings_are_preserved_and_merged() {
        let mut loader = EdenFsConfig::loader();
        loader.load(
            toml::from_str(
                "[telemetry]\nscribe-cat = 'original'\n[telemetry.extra]\nfirst = true\n",
            )
            .unwrap(),
        );
        loader.load(
            toml::from_str(
                "[telemetry]\nscribe-cat = 'override'\n[telemetry.extra]\nsecond = true\n",
            )
            .unwrap(),
        );

        let config = loader.build().unwrap();
        let serialized = toml::Value::try_from(config).unwrap();
        assert_eq!(
            serialized["telemetry"]["scribe-cat"].as_str(),
            Some("override")
        );
        assert_eq!(
            serialized["telemetry"]["extra"]["first"].as_bool(),
            Some(true)
        );
        assert_eq!(
            serialized["telemetry"]["extra"]["second"].as_bool(),
            Some(true)
        );
    }
}
