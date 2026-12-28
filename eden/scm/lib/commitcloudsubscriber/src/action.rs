/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::path::Path;
use std::process::Command;
use std::process::Stdio;
use std::time::Instant;

use anyhow::Result;
use log::error;
use log::info;

use crate::error::*;

pub struct CloudSyncTrigger;

impl CloudSyncTrigger {
    pub fn fire<P: AsRef<Path>>(
        sid: &String,
        path: P,
        retries: u32,
        version: Option<u64>,
        workspace: String,
        reason: String,
    ) -> Result<()> {
        let mut workspace_args = vec!["--raw-workspace-name".to_owned(), workspace];
        if let Some(version) = version {
            workspace_args.append(&mut vec![
                "--workspace-version".to_owned(),
                version.to_string(),
            ]);
        }
        for i in 0..retries {
            let now = Instant::now();
            let mut command = Command::new("hg");
            command
                .current_dir(&path)
                .env(identity::default().env_name("PLAIN").as_ref(), "hint")
                .env(
                    "SL_LOG",
                    std::env::var_os("SL_LOG").unwrap_or_else(|| "clienttelemetry=info".into()),
                )
                .env("SAPLING_CLIENT_ENTRY_POINT", "scm_daemon")
                .args(vec!["cloud", "sync"])
                .arg("--check-autosync-enabled")
                .arg("--use-bgssh")
                .arg("--best-effort")
                .args(&workspace_args)
                .args(vec!["--reason", &reason])
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            crate::util::hide_console_window(&mut command);
            let child = command.spawn()?; // do not retry if failed to start

            info!(
                "{} Fire `hg cloud sync` attempt {}, spawned process id '{}'",
                sid,
                i,
                child.id()
            );

            let output = child.wait_with_output()?;

            info!(
                "{} stdout: \n{}",
                sid,
                String::from_utf8_lossy(&output.stdout).trim()
            );
            info!(
                "{} stderr: \n{}",
                sid,
                String::from_utf8_lossy(&output.stderr).trim()
            );
            let end = now.elapsed();
            info!(
                "{} Cloud Sync time: {} sec {} ms",
                sid,
                end.as_secs(),
                end.subsec_nanos() as u64 / 1_000_000
            );
            if !output.status.success() {
                error!("{} Process exited with: {}", sid, output.status);
                if i == retries - 1 {
                    return Err(ErrorKind::CommitCloudHgCloudSyncError(format!(
                        "process exited with: {}, retry later",
                        output.status
                    ))
                    .into());
                }
            } else {
                info!("{sid} Cloud Sync was successful");
                return Ok(());
            }
        }
        Ok(())
    }
}
