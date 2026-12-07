/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use anyhow::Context;
use anyhow::Result;
use arc_swap::ArcSwap;
use async_trait::async_trait;
use serde::Deserialize;
use serde::Serialize;
use sha2::Digest;
use sha2::Sha256;

use crate::AclProvider;
use crate::BoxMembershipChecker;
use crate::BoxPermissionChecker;
use crate::MembershipChecker;
use crate::MononokeIdentitySet;
use crate::PermissionChecker;

#[derive(Default)]
pub struct InternalAclProvider {
    acls: Arc<ArcSwap<Acls>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Acls {
    #[serde(default)]
    pub repos: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub repo_regions: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub tiers: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub workspaces: HashMap<String, Arc<Acl>>,

    #[serde(default)]
    pub groups: HashMap<String, Arc<MononokeIdentitySet>>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Acl {
    pub actions: HashMap<String, MononokeIdentitySet>,
}

pub struct AclMembershipChecker {
    group: Arc<MononokeIdentitySet>,
}

#[async_trait]
impl MembershipChecker for AclMembershipChecker {
    async fn is_member(&self, identities: &MononokeIdentitySet) -> bool {
        !self.group.is_disjoint(identities)
    }
}

/// Re-reads an ACL file on request, for tools and tests that wait for an
/// edit to apply. Nothing else re-reads it after startup.
pub struct AclFileReloader {
    path: PathBuf,
    acls: Arc<ArcSwap<Acls>>,
    /// The SHA-256 of the content the ACLs in force were parsed from. Held
    /// for the whole reload, so concurrent reloads apply the latest read.
    hash: Mutex<String>,
}

/// The ACLs a provider reading a file uses after a reload.
#[derive(Debug)]
pub struct AclFileState {
    /// The SHA-256, in hex, of the file content they were parsed from.
    pub hash: String,
    /// Why the file's current content is not in use, when it is not.
    pub rejected: Option<anyhow::Error>,
}

impl AclFileReloader {
    /// Re-reads the file now. Blocks on file I/O.
    pub fn reload(&self) -> AclFileState {
        let mut hash = self
            .hash
            .lock()
            .expect("should not be poisoned: nothing panics while holding it");
        let rejected = match read_acls(&self.path) {
            Ok((acls, content_hash)) => {
                self.acls.store(Arc::new(acls));
                *hash = content_hash;
                None
            }
            Err(e) => Some(e.context("The previous ACLs stay in force")),
        };
        AclFileState {
            hash: hash.clone(),
            rejected,
        }
    }
}

/// The ACLs in a file, with the SHA-256 of its content.
fn read_acls(path: &Path) -> Result<(Acls, String)> {
    let content =
        std::fs::read(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let acls = serde_json::from_slice(&content)
        .with_context(|| format!("{} does not parse", path.display()))?;
    Ok((acls, sha256_hex(&content)))
}

fn sha256_hex(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub struct AclPermissionChecker {
    acl: Arc<Acl>,
}

#[async_trait]
impl PermissionChecker for AclPermissionChecker {
    async fn check_set(&self, identities: &MononokeIdentitySet, actions: &[&str]) -> bool {
        for action in actions {
            // AclChecker uses the first action that exists
            if let Some(granted) = self.acl.actions.get(*action) {
                return !granted.is_disjoint(identities);
            }
        }
        // If none of the actions were present, the check fails.
        false
    }
}

impl InternalAclProvider {
    pub fn new(acls: Acls) -> Arc<dyn AclProvider> {
        Arc::new(InternalAclProvider {
            acls: Arc::new(ArcSwap::from_pointee(acls)),
        })
    }

    /// ACLs from a JSON file, read once.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Arc<dyn AclProvider>> {
        Ok(Self::from_file_with_reloader(path)?.0)
    }

    /// [`Self::from_file`], with a reloader that re-reads the file on request.
    pub fn from_file_with_reloader(
        path: impl AsRef<Path>,
    ) -> Result<(Arc<dyn AclProvider>, AclFileReloader)> {
        let path = path.as_ref();
        let (acls, hash) = read_acls(path)?;
        let acls = Arc::new(ArcSwap::from_pointee(acls));
        let reloader = AclFileReloader {
            path: path.to_path_buf(),
            acls: acls.clone(),
            hash: Mutex::new(hash),
        };
        Ok((Arc::new(InternalAclProvider { acls }), reloader))
    }
}

#[async_trait]
impl AclProvider for InternalAclProvider {
    async fn repo_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(Box::new(AclPermissionChecker {
            acl: self
                .acls
                .load()
                .repos
                .get(name)
                .cloned()
                .unwrap_or_default(),
        }))
    }

    async fn repo_region_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(Box::new(AclPermissionChecker {
            acl: self
                .acls
                .load()
                .repo_regions
                .get(name)
                .cloned()
                .unwrap_or_default(),
        }))
    }

    async fn tier_acl(&self, name: &str) -> Result<BoxPermissionChecker> {
        Ok(Box::new(AclPermissionChecker {
            acl: self
                .acls
                .load()
                .tiers
                .get(name)
                .cloned()
                .unwrap_or_default(),
        }))
    }

    async fn commitcloud_workspace_acl(
        &self,
        name: &str,
        _create_with_owner: &Option<MononokeIdentitySet>,
    ) -> Result<Option<BoxPermissionChecker>> {
        Ok(Some(Box::new(AclPermissionChecker {
            acl: self
                .acls
                .load()
                .workspaces
                .get(name)
                .cloned()
                .unwrap_or_default(),
        })))
    }

    async fn group(&self, name: &str) -> Result<BoxMembershipChecker> {
        Ok(Box::new(AclMembershipChecker {
            group: self
                .acls
                .load()
                .groups
                .get(name)
                .cloned()
                .unwrap_or_default(),
        }))
    }

    async fn admin_group(&self) -> Result<BoxMembershipChecker> {
        self.group("admin").await
    }

    async fn reviewers_group(&self) -> Result<BoxMembershipChecker> {
        self.group("reviewers").await
    }
}

#[cfg(test)]
mod test {
    use fbinit::FacebookInit;
    use mononoke_macros::mononoke;

    use super::*;

    fn ids(ids: &[&str]) -> Result<MononokeIdentitySet> {
        let mut set = MononokeIdentitySet::new();
        for id in ids {
            set.insert(id.parse()?);
        }
        Ok(set)
    }

    #[mononoke::fbinit_test]
    async fn json_acls(_fb: FacebookInit) -> Result<()> {
        let json = r#"
            {
                "repos": {
                    "repo1": {
                        "actions": {
                            "read": ["USER:user1"]
                        }
                    }
                },
                "groups": {
                    "users": [
                        "USER:user1",
                        "USER:user2"
                    ]
                }
            }
        "#;
        let acls = serde_json::from_str(json)?;
        let prov = InternalAclProvider::new(acls);
        let users_group = prov.group("users").await?;
        assert!(users_group.is_member(&ids(&["USER:user1"])?).await);
        assert!(!users_group.is_member(&ids(&["USER:impostor"])?).await);
        let repo1 = prov.repo_acl("repo1").await?;
        assert!(
            repo1
                .check_set(&ids(&["IP:localhost", "USER:user1"])?, &["access", "read"])
                .await
        );
        assert!(
            !repo1
                .check_set(&ids(&["IP:localhost", "USER:impostor"])?, &["read"])
                .await
        );
        assert!(
            !repo1
                .check_set(&ids(&["IP:localhost", "USER:user1"])?, &["write"])
                .await
        );
        Ok(())
    }

    async fn can_read(prov: &Arc<dyn AclProvider>, user: &str) -> Result<bool> {
        Ok(prov
            .repo_acl("repo")
            .await?
            .check_set(&ids(&[&format!("USER:{user}")])?, &["read"])
            .await)
    }

    fn acls_granting(user: &str) -> String {
        format!(r#"{{"repos": {{"repo": {{"actions": {{"read": ["USER:{user}"]}}}}}}}}"#)
    }

    #[mononoke::fbinit_test]
    async fn acl_file_is_read_again_only_on_reload(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, acls_granting("user1"))?;
        let (prov, reloader) = InternalAclProvider::from_file_with_reloader(&path)?;
        assert!(can_read(&prov, "user1").await?);
        assert!(!can_read(&prov, "user2").await?);

        std::fs::write(&path, acls_granting("user2"))?;
        assert!(
            can_read(&prov, "user1").await?,
            "an edit waits for a reload"
        );
        let edited = reloader.reload();
        assert!(edited.rejected.is_none(), "{:?}", edited.rejected);
        assert_eq!(edited.hash, sha256_hex(acls_granting("user2").as_bytes()));
        assert!(
            can_read(&prov, "user2").await?,
            "the reload applies the edit"
        );
        assert!(!can_read(&prov, "user1").await?, "the old grant is gone");

        std::fs::write(&path, "not json")?;
        let broken = reloader.reload();
        assert_eq!(
            broken.hash, edited.hash,
            "an edit that does not parse keeps the previous ACLs"
        );
        let rejected = broken.rejected.expect("the edit is rejected");
        assert!(
            format!("{rejected:#}").contains("does not parse"),
            "{rejected:#}"
        );
        assert!(can_read(&prov, "user2").await?);

        std::fs::remove_file(&path)?;
        let missing = reloader.reload();
        assert_eq!(missing.hash, edited.hash, "a missing file keeps them too");
        assert!(missing.rejected.is_some(), "the read is rejected");
        assert!(can_read(&prov, "user2").await?);
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn acl_file_that_does_not_parse_at_startup_is_an_error(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("acls.json");
        std::fs::write(&path, "not json")?;
        assert!(InternalAclProvider::from_file(&path).is_err());
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn missing_acl_file_is_an_error(_fb: FacebookInit) -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(InternalAclProvider::from_file(dir.path().join("missing.json")).is_err());
        Ok(())
    }
}
