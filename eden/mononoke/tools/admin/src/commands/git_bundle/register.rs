/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::slice;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use anyhow::ensure;
use bundle_uri::Bundle;
use bundle_uri::GitBundleUriRef;
use clap::Args;
use context::CoreContext;
use mononoke_app::MononokeApp;
use mononoke_app::args::RepoArgs;
use repo_identity::RepoIdentityRef;

use super::Repo;

/// The width of the bundle metadata table's text columns.
const MAX_FIELD_LEN: usize = 255;

/// Args for registering an existing Git bundle for bundle-uri
#[derive(Args)]
pub struct RegisterArgs {
    /// The Mononoke repo the bundle was created from
    #[clap(flatten)]
    repo: RepoArgs,
    /// Where the bundle is stored, as the repo's bundle-uri config locates it: a file path
    /// for bundles served from the local filesystem, a Manifold path otherwise
    #[clap(long, value_parser = parse_handle)]
    handle: String,
    /// The bundle's ID in the bundle lists advertised to clients: letters, digits, `-` and `_`
    #[clap(long, value_parser = parse_fingerprint)]
    fingerprint: String,
    /// When the bundle's generation started, in seconds since the Unix epoch. The bundle
    /// generator replaces bundles older than its cadence
    #[clap(long, default_value_t = 0, value_parser = parse_generation_start_timestamp)]
    generation_start_timestamp: u64,
}

pub async fn register_bundle_uri(
    ctx: &CoreContext,
    app: &MononokeApp,
    args: RegisterArgs,
) -> Result<()> {
    let repo: Repo = app
        .open_repo(&args.repo)
        .await
        .context("Failed to open repo")?;
    let bundle = Bundle {
        handle: args.handle,
        fingerprint: args.fingerprint,
        in_bundle_list_order: 1,
        generation_start_timestamp: args.generation_start_timestamp,
    };

    let bundle_list_num = register(ctx, &repo, &bundle).await?;
    println!(
        "Registered bundle {} (fingerprint {}) as bundle list {} of repo {}",
        bundle.handle,
        bundle.fingerprint,
        bundle_list_num,
        repo.repo_identity.name()
    );
    Ok(())
}

/// Records `bundle` as the only bundle of a new bundle list, which becomes the one
/// advertised to clients, and returns that list's number.
async fn register(
    ctx: &CoreContext,
    repo: &(impl GitBundleUriRef + RepoIdentityRef),
    bundle: &Bundle,
) -> Result<u64> {
    let repo_name = repo.repo_identity().name();
    let newest = repo
        .git_bundle_uri()
        .get_latest_bundle_list_from_primary(ctx)
        .await
        .with_context(|| format!("Failed to read the bundle lists of repo {repo_name}"))?;
    if let Some(newest) = newest
        && let [only] = newest.bundles.as_slice()
        && only.handle == bundle.handle
        && only.fingerprint == bundle.fingerprint
    {
        bail!(
            "Bundle {} (fingerprint {}) is already the newest bundle list ({}) of repo {}",
            bundle.handle,
            bundle.fingerprint,
            newest.bundle_list_num,
            repo_name
        );
    }

    repo.git_bundle_uri()
        .add_new_bundles(ctx, slice::from_ref(bundle))
        .await
        .with_context(|| {
            format!(
                "Failed to register bundle {} for repo {}",
                bundle.handle, repo_name
            )
        })
}

fn parse_handle(handle: &str) -> Result<String> {
    ensure!(!handle.is_empty(), "the handle must not be empty");
    ensure!(
        handle.len() <= MAX_FIELD_LEN,
        "the handle must be at most {MAX_FIELD_LEN} bytes long"
    );
    Ok(handle.to_string())
}

/// Clients read the fingerprint from `bundle.bundle_<fingerprint>.uri=<url>` lines.
fn parse_fingerprint(fingerprint: &str) -> Result<String> {
    ensure!(!fingerprint.is_empty(), "the fingerprint must not be empty");
    ensure!(
        fingerprint.len() <= MAX_FIELD_LEN,
        "the fingerprint must be at most {MAX_FIELD_LEN} bytes long"
    );
    ensure!(
        fingerprint
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "the fingerprint may only contain letters, digits, `-` and `_`"
    );
    Ok(fingerprint.to_string())
}

fn parse_generation_start_timestamp(timestamp: &str) -> Result<u64> {
    let timestamp: u64 = timestamp
        .parse()
        .context("the timestamp must be a whole number of seconds")?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("the system clock is before the Unix epoch")?
        .as_secs();
    ensure!(
        timestamp <= now,
        "the timestamp {timestamp} is in the future"
    );
    Ok(timestamp)
}

#[cfg(test)]
mod tests {
    use bundle_uri::BundleList;
    use bundle_uri::GitBundleUri;
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;
    use repo_identity::RepoIdentity;
    use test_repo_factory::TestRepoFactory;

    use super::*;

    #[facet::container]
    struct TestRepo {
        #[facet]
        repo_identity: RepoIdentity,
        #[facet]
        git_bundle_uri: dyn GitBundleUri,
    }

    fn bundle(handle: &str, fingerprint: &str) -> Bundle {
        Bundle {
            handle: handle.to_string(),
            fingerprint: fingerprint.to_string(),
            in_bundle_list_order: 1,
            generation_start_timestamp: 0,
        }
    }

    fn handles_by_list(lists: &[BundleList]) -> Vec<(u64, Vec<&str>)> {
        lists
            .iter()
            .map(|list| {
                (
                    list.bundle_list_num,
                    list.bundles.iter().map(|b| b.handle.as_str()).collect(),
                )
            })
            .collect()
    }

    /// Each registration becomes the newest bundle list, holding just that bundle.
    #[mononoke::fbinit_test]
    async fn test_register_adds_newest_bundle_list(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = TestRepoFactory::new(fb)?.build().await?;

        assert_eq!(register(&ctx, &repo, &bundle("/b/1", "fp1")).await?, 1);
        assert_eq!(register(&ctx, &repo, &bundle("/b/2", "fp2")).await?, 2);

        let lists = repo.git_bundle_uri.get_bundle_lists(&ctx).await?;
        assert_eq!(
            handles_by_list(&lists),
            vec![(2, vec!["/b/2"]), (1, vec!["/b/1"])]
        );
        Ok(())
    }

    /// Registering the newest bundle again fails and records nothing, while a bundle
    /// rewritten in place (same handle, new fingerprint) and an older bundle register.
    #[mononoke::fbinit_test]
    async fn test_register_rejects_the_newest_bundle_again(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let repo: TestRepo = TestRepoFactory::new(fb)?.build().await?;
        register(&ctx, &repo, &bundle("/b/1", "fp1")).await?;

        let err = register(&ctx, &repo, &bundle("/b/1", "fp1"))
            .await
            .expect_err("registering the newest bundle again must fail");
        assert!(
            err.to_string()
                .contains("already the newest bundle list (1)"),
            "{err}"
        );
        assert_eq!(repo.git_bundle_uri.get_bundle_lists(&ctx).await?.len(), 1);

        assert_eq!(register(&ctx, &repo, &bundle("/b/1", "fp2")).await?, 2);
        assert_eq!(register(&ctx, &repo, &bundle("/b/1", "fp1")).await?, 3);
        Ok(())
    }

    #[mononoke::test]
    fn test_parse_fingerprint() {
        assert!(parse_fingerprint("bundle_fingerprint").is_ok());
        assert!(parse_fingerprint("0a1B-c_d").is_ok());
        let too_long = "f".repeat(MAX_FIELD_LEN + 1);
        for bad in ["", "a=b", "a b", "a.b", "a\nb", too_long.as_str()] {
            assert!(parse_fingerprint(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[mononoke::test]
    fn test_parse_handle() {
        assert!(parse_handle("/tmp/repo.bundle").is_ok());
        assert!(
            parse_handle("").is_err(),
            "an empty handle must be rejected"
        );
        assert!(
            parse_handle(&"h".repeat(MAX_FIELD_LEN + 1)).is_err(),
            "a handle wider than the column must be rejected"
        );
    }

    #[mononoke::test]
    fn test_parse_generation_start_timestamp() {
        assert_eq!(parse_generation_start_timestamp("0").ok(), Some(0));
        let far_future = u64::MAX.to_string();
        for bad in ["", "-1", "1.5", far_future.as_str()] {
            assert!(
                parse_generation_start_timestamp(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
    }
}
