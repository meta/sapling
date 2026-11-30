/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Show the storage engine an org's repos are created on.

use std::io::Write;

use anyhow::Result;
use scs_client_raw::thrift;
use serde::Serialize;

use crate::ScscApp;
use crate::render::Render;

#[derive(clap::Parser)]
/// Show the storage engine an org's repos are created on, as the answering
/// SCS task has it loaded
pub(super) struct CommandArgs {
    /// Repo portal org slug
    #[clap(long)]
    org: String,
}

#[derive(Serialize)]
struct OrgStorageConfigOutput {
    storage_config: Option<String>,
    manifest_version: Option<String>,
}

impl Render for OrgStorageConfigOutput {
    type Args = CommandArgs;

    fn render(&self, args: &Self::Args, w: &mut dyn Write) -> Result<()> {
        match &self.storage_config {
            Some(storage_config) => writeln!(w, "Storage config: {storage_config}")?,
            None => writeln!(
                w,
                "Storage config: none loaded for org {} by the answering task",
                args.org
            )?,
        }
        if let Some(manifest_version) = &self.manifest_version {
            writeln!(w, "Manifest version: {manifest_version}")?;
        }
        Ok(())
    }

    fn render_json(&self, _args: &Self::Args, w: &mut dyn Write) -> Result<()> {
        Ok(serde_json::to_writer(w, self)?)
    }
}

pub(super) async fn run(app: ScscApp, args: CommandArgs) -> Result<()> {
    let params = thrift::OrgStorageConfigParams {
        org: args.org.clone(),
        ..Default::default()
    };
    let response = app
        .get_connection(None)
        .await?
        .org_storage_config(&params)
        .await?;
    app.target
        .render_one(
            &args,
            OrgStorageConfigOutput {
                storage_config: response.storage_config,
                manifest_version: response.manifest_version,
            },
        )
        .await
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    fn rendered(output: &OrgStorageConfigOutput) -> String {
        let args = CommandArgs {
            org: "wiki".to_string(),
        };
        let mut text = Vec::new();
        output.render(&args, &mut text).expect("render to a Vec");
        String::from_utf8(text).expect("rendered text is UTF-8")
    }

    #[mononoke::test]
    fn test_render_loaded_engine() {
        let output = OrgStorageConfigOutput {
            storage_config: Some("org_wiki".to_string()),
            manifest_version: Some("42".to_string()),
        };
        assert_eq!(
            rendered(&output),
            "Storage config: org_wiki\nManifest version: 42\n"
        );
    }

    #[mononoke::test]
    fn test_render_engine_not_loaded() {
        let output = OrgStorageConfigOutput {
            storage_config: None,
            manifest_version: None,
        };
        assert_eq!(
            rendered(&output),
            "Storage config: none loaded for org wiki by the answering task\n",
            "an unset manifest version prints no line"
        );
    }
}
