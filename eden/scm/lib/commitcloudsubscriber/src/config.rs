/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::PathBuf;

use serde::Deserialize;

mod defaults {
    use std::path::PathBuf;

    /// Important! Have to be in sync with commitcloudutil.py
    /// Unix:
    ///    returns the value of the 'HOME' environment variable
    ///    if it is set and not equal to the empty string
    /// Windows:
    ///    returns the value of the 'APPDATA' environment variable
    ///    if it is set and not equal to the empty string
    fn home_dir_os() -> Option<PathBuf> {
        let var = {
            #[cfg(not(target_os = "windows"))]
            {
                "HOME"
            }
            #[cfg(target_os = "windows")]
            {
                "APPDATA"
            }
        };
        match ::std::env::var_os(var) {
            Some(ref val) if !val.is_empty() => Some(val),
            _ => None,
        }
        .map(PathBuf::from)
    }

    pub fn connected_subscribers_path() -> Option<PathBuf> {
        home_dir_os()
    }

    pub fn user_token_path() -> Option<PathBuf> {
        home_dir_os()
    }

    pub fn cloudsync_retries() -> u32 {
        2
    }

    pub fn tcp_receiver_port() -> u16 {
        15432
    }

    pub fn polling_client_cert() -> bool {
        true
    }
}

/// Struct for decoding Commit Cloud configuration from TOML.
/// Each field has default implementation, meaning that it doesn't have to be present in TOML.

#[derive(Debug, Deserialize)]
pub struct CommitCloudConfig {
    /// Endpoint for legacy Commit Cloud notification polling, used when a
    /// subscribed repository's config does not enable SLAPI polling.
    #[serde(default)]
    pub polling_update_url: Option<String>,

    /// Per-host opt-out for the legacy poller's client certificate. The
    /// certificate is presented only when this is true (the default) and the
    /// repository config `commitcloud.legacy-poller-client-cert` turns it on.
    #[serde(default = "defaults::polling_client_cert")]
    pub polling_client_cert: bool,

    /// Path to the directory containing current connected subscribers
    /// This is an optional override, see logic for the default location
    /// Subscriber is a simple ini file containing repo_name, repo_root and workspace
    /// Filename for a subscriber can be any, just make it unique
    /// Mercurial is responsible for adding/removing subscribers into this folder when necessary
    /// This should be in sync with `hg cloud join` and `hg cloud leave` commands
    /// Have to be in sync with 'connected_subscribers_path' option in mercurial config if defined
    #[serde(default = "defaults::connected_subscribers_path")]
    pub connected_subscribers_path: Option<PathBuf>,

    /// Path to the directory containing .commitcloudrc file with OAuth token
    /// that is valid for Server-Sent Events Commit Cloud endpoint and Http endpoint
    /// This is an optional override, see logic for the default location
    /// Have to be in sync with 'user_token_path' option in mercurial config if defined
    /// Macos default storage to token is keychain
    #[serde(default = "defaults::user_token_path")]
    pub user_token_path: Option<PathBuf>,

    /// Number of retries when we trigger `hg cloud sync`
    #[serde(default = "defaults::cloudsync_retries")]
    pub cloudsync_retries: u32,

    /// Tcp port to run a receiver
    /// This is a simple receiver working on tcp socket
    #[serde(default = "defaults::tcp_receiver_port")]
    pub tcp_receiver_port: u16,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subscriber::WorkspaceSubscriberService;

    #[test]
    fn service_does_not_require_legacy_endpoint() -> anyhow::Result<()> {
        let mut config: CommitCloudConfig = toml::from_str("")?;
        config.connected_subscribers_path = Some(PathBuf::from("unused"));
        assert!(
            WorkspaceSubscriberService::new(&config)?
                .polling_update_url
                .is_none()
        );

        config.polling_update_url = Some("https://legacy.example/poll".to_owned());
        assert_eq!(
            WorkspaceSubscriberService::new(&config)?.polling_update_url,
            config.polling_update_url,
        );
        Ok(())
    }

    #[test]
    fn polling_client_cert_defaults_on_and_can_be_turned_off() -> anyhow::Result<()> {
        let config: CommitCloudConfig = toml::from_str("")?;
        assert!(
            config.polling_client_cert,
            "on unless the TOML turns it off"
        );
        let config: CommitCloudConfig = toml::from_str("polling_client_cert = false")?;
        assert!(!config.polling_client_cert);
        Ok(())
    }
}
