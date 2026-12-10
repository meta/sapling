/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeSet;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use async_trait::async_trait;
use blobstore::Blobstore;
use blobstore::LoadableError;
use cached_config::ConfigHandle;
use cached_config::ConfigStore;
use context::CoreContext;
use futures::stream;
use futures::stream::StreamExt;
use futures::stream::TryStreamExt;
use mononoke_types::Blob;
use mononoke_types::BlobstoreKey;
use mononoke_types::BlobstoreValue;
use mononoke_types::RedactionKeyList;
use mononoke_types::typed_hash::RedactionKeyListId;
use redaction_set::RedactionSets;
use reloader::Loader;
use reloader::Reloader;
use sha2::Digest;
use sha2::Sha256;
use tracing::debug;

use crate::RedactionConfigBlobstore;

#[derive(Clone, Debug)]
pub struct RedactedMetadata {
    pub task: String,
    pub log_only: bool,
}

#[derive(Debug, Clone)]
pub enum RedactedBlobs {
    FromConfigerator(Arc<ConfigeratorRedactedBlobs>),
    FromHashMapForTests(Arc<HashMap<String, RedactedMetadata>>),
}

/// The redaction data in use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactionState {
    /// The SHA-256, in hex, of the version of the redaction sets it was loaded
    /// from: for redaction sets read from a file, the file's content.
    pub hash: String,
    /// How many blobstore keys it redacts.
    pub keys: usize,
}

impl RedactedBlobs {
    pub fn redacted(&self) -> Arc<HashMap<String, RedactedMetadata>> {
        match self {
            Self::FromConfigerator(conf) => conf.get_map(),
            Self::FromHashMapForTests(hash_map) => hash_map.clone(),
        }
    }

    /// The redaction data in use, if it comes from redaction sets in a config
    /// store.
    pub fn state(&self) -> Option<RedactionState> {
        match self {
            Self::FromConfigerator(conf) => conf.state(),
            Self::FromHashMapForTests(_) => None,
        }
    }

    /// Loads the redaction sets the config handle holds now, and the key
    /// lists they name, and returns once that data is in use. On an error the
    /// previous data stays in use. The handle is only as fresh as its store:
    /// re-read the store first to pick up an edit at once.
    pub async fn reload_now(&self) -> Result<()> {
        match self {
            Self::FromConfigerator(conf) => conf.0.reload_now().await,
            Self::FromHashMapForTests(_) => Ok(()),
        }
    }

    pub async fn from_configerator(
        store: &ConfigStore,
        config_path: &str,
        ctx: CoreContext,
        blobstore: Arc<RedactionConfigBlobstore>,
    ) -> Result<Self, Error> {
        let handle = store
            .get_config_handle(config_path.to_string())
            .with_context(|| format!("redaction sets not found at {config_path}"))?;
        Ok(Self::FromConfigerator(Arc::new(
            ConfigeratorRedactedBlobs::new(ctx, handle, blobstore).await?,
        )))
    }
}

#[derive(Debug)]
struct InnerConfig {
    #[allow(dead_code)]
    raw_config: Arc<RedactionSets>,
    map: Arc<HashMap<String, RedactedMetadata>>,
    /// The SHA-256, in hex, of the config version `raw_config` was read at, if
    /// it came from a config store.
    version_hash: Option<String>,
}

#[derive(Debug)]
pub struct ConfigeratorRedactedBlobs(Reloader<InnerConfig>);

struct InnerConfigLoader {
    ctx: CoreContext,
    handle: ConfigHandle<RedactionSets>,
    blobstore: Arc<RedactionConfigBlobstore>,
    last: Option<LoadedConfig>,
}

/// What the last load read, so a load whose redaction sets are unchanged does
/// not fetch their key lists again.
struct LoadedConfig {
    version: Option<String>,
    config: Arc<RedactionSets>,
    map: Arc<HashMap<String, RedactedMetadata>>,
}
impl InnerConfigLoader {
    fn new(
        ctx: CoreContext,
        handle: ConfigHandle<RedactionSets>,
        blobstore: Arc<RedactionConfigBlobstore>,
    ) -> Self {
        Self {
            ctx,
            handle,
            blobstore,
            last: None,
        }
    }
}

#[async_trait]
impl Loader<InnerConfig> for InnerConfigLoader {
    async fn load(&mut self) -> Result<Option<InnerConfig>> {
        let (config, version) = self.handle.get_with_version();
        let version = version.map(|info| info.version);
        let same_sets =
            |last: &LoadedConfig| Arc::ptr_eq(&last.config, &config) || *last.config == *config;
        let map = match &self.last {
            // Without versions, only the content tells whether it changed.
            Some(last) if version.is_some() && last.version == version => return Ok(None),
            Some(last) if version.is_none() && same_sets(last) => return Ok(None),
            // A new version with the same redaction sets, such as a
            // whitespace edit, keeps the keys and reports the new version.
            Some(last) if same_sets(last) => last.map.clone(),
            _ => {
                InnerConfig::new(config.clone(), &self.ctx, &self.blobstore)
                    .await?
                    .map
            }
        };
        self.last = Some(LoadedConfig {
            version: version.clone(),
            config: config.clone(),
            map: map.clone(),
        });
        Ok(Some(InnerConfig {
            raw_config: config,
            map,
            version_hash: version.map(|version| hex::encode(Sha256::digest(version.as_bytes()))),
        }))
    }
}

impl ConfigeratorRedactedBlobs {
    async fn new(
        ctx: CoreContext,
        handle: ConfigHandle<RedactionSets>,
        blobstore: Arc<RedactionConfigBlobstore>,
    ) -> Result<Self> {
        let loader = InnerConfigLoader::new(ctx.clone(), handle, blobstore);
        let reloader =
            Reloader::reload_periodically(ctx, || std::time::Duration::from_mins(1), loader)
                .await?;

        Ok(ConfigeratorRedactedBlobs(reloader))
    }

    fn get_map(&self) -> Arc<HashMap<String, RedactedMetadata>> {
        self.0.load().map.clone()
    }

    fn state(&self) -> Option<RedactionState> {
        let inner = self.0.load();
        Some(RedactionState {
            hash: inner.version_hash.clone()?,
            keys: inner.map.len(),
        })
    }
}

impl InnerConfig {
    async fn new(
        config: Arc<RedactionSets>,
        ctx: &CoreContext,
        blobstore: &dyn Blobstore,
    ) -> Result<Self> {
        debug!("Reloading redacted config from configerator");
        let map: HashMap<String, RedactedMetadata> = stream::iter(
            config
                .all_redactions
                .iter()
                .map(|redaction| async move {
                    let keylist_id = RedactionKeyListId::from_str(&redaction.id)
                        .with_context(|| format!("Invalid keylist id: {}", redaction.id))?;
                    let keylist = load(ctx, keylist_id, &blobstore)
                        .await
                        .with_context(|| format!("Keylist with id {} not found", redaction.id))?;
                    let keys_with_metadata = keylist
                        .keys
                        .into_iter()
                        .map(|key| {
                            (
                                key,
                                RedactedMetadata {
                                    task: redaction.reason.clone(),
                                    log_only: !redaction.enforce,
                                },
                            )
                        })
                        .collect::<Vec<_>>();

                    Result::<_, Error>::Ok(keys_with_metadata)
                })
                // If we don't collect, it triggers a compile bug P421135476
                .collect::<Vec<_>>(),
        )
        .buffer_unordered(100)
        .try_collect::<Vec<Vec<_>>>()
        .await?
        .into_iter()
        .flatten()
        .fold(
            HashMap::<String, (BTreeSet<String>, bool)>::new(),
            |mut map, (key, metadata)| {
                let (tasks, log_only) = map.entry(key).or_insert_with(|| (BTreeSet::new(), true));
                tasks.insert(metadata.task);
                *log_only &= metadata.log_only;
                map
            },
        )
        .into_iter()
        .map(|(key, (tasks, log_only))| {
            let task = tasks.into_iter().collect::<Vec<_>>().join(", ");
            (key, RedactedMetadata { task, log_only })
        })
        .collect();
        Ok(Self {
            raw_config: config,
            map: Arc::new(map),
            version_hash: None,
        })
    }
}

pub async fn load<'a, B: Blobstore>(
    ctx: &'a CoreContext,
    keylist_id: RedactionKeyListId,
    blobstore: &'a B,
) -> Result<RedactionKeyList, LoadableError> {
    let blobstore_key = keylist_id.blobstore_key();
    let get = blobstore.get(ctx, &blobstore_key);

    let bytes = get
        .await?
        .ok_or(LoadableError::Missing(blobstore_key.clone()))?;

    let blob: Blob<RedactionKeyListId> = Blob::new(keylist_id, bytes.into_raw_bytes());

    <RedactionKeyList as BlobstoreValue>::from_blob(blob).map_err(LoadableError::Error)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use blobstore::Blobstore;
    use cached_config::ModificationTime;
    use cached_config::TestSource;
    use context::CoreContext;
    use fbinit::FacebookInit;
    use memblob::Memblob;
    use mononoke_macros::mononoke;
    use mononoke_types::BlobstoreKey;
    use mononoke_types::BlobstoreValue;
    use mononoke_types::RedactionKeyList;
    use redaction_set::RedactionSet;
    use redaction_set::RedactionSets;
    use scuba_ext::MononokeScubaSampleBuilder;

    use super::*;
    use crate::RedactedBlobstore;
    use crate::RedactedBlobstoreConfig;

    async fn store_keylist(
        ctx: &CoreContext,
        bs: &RedactionConfigBlobstore,
        keys: &[&str],
    ) -> Result<String> {
        let blob = RedactionKeyList {
            keys: keys.iter().map(|k| k.to_string()).collect(),
        }
        .into_blob();
        let id = *blob.id();
        bs.put(ctx, id.blobstore_key(), blob.into()).await?;
        Ok(id.to_string())
    }

    async fn metadata_for(
        ctx: &CoreContext,
        bs: &RedactionConfigBlobstore,
        sets: Vec<RedactionSet>,
        key: &str,
    ) -> Result<(String, bool)> {
        let config = Arc::new(RedactionSets {
            all_redactions: sets,
        });
        let inner = InnerConfig::new(config, ctx, bs).await?;
        let meta = inner.map.get(key).expect("key must be redacted");
        Ok((meta.task.clone(), meta.log_only))
    }

    const SETS_PATH: &str = "scm/mononoke/redaction/redaction_sets";

    /// Redaction sets in the JSON a config store holds, enforcing each
    /// `(reason, key list id)`.
    fn sets_json(sets: &[(&str, &str)]) -> String {
        let sets: Vec<String> = sets
            .iter()
            .map(|(reason, id)| {
                format!(r#"{{"reason": "{reason}", "id": "{id}", "enforce": true}}"#)
            })
            .collect();
        format!(r#"{{"all_redactions": [{}]}}"#, sets.join(", "))
    }

    fn sha256_hex(data: &str) -> String {
        hex::encode(Sha256::digest(data.as_bytes()))
    }

    /// Publishes `content` as the redaction sets, versioned by its content as
    /// a file source versions it.
    fn publish(source: &TestSource, content: &str, timestamp: u64) {
        source.insert_config_with_version(
            SETS_PATH,
            content,
            ModificationTime::UnixTimestamp(timestamp),
            content,
        );
        source.insert_to_refresh(SETS_PATH.to_string());
    }

    #[mononoke::fbinit_test]
    async fn reload_now_applies_a_redaction_sets_edit(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bs = Arc::new(RedactionConfigBlobstore::new(
            Arc::new(Memblob::default()) as Arc<dyn Blobstore>
        ));
        let first = store_keylist(&ctx, &bs, &["a"]).await?;
        let second = store_keylist(&ctx, &bs, &["b", "c"]).await?;
        let unstored = RedactionKeyList {
            keys: vec!["unstored".to_string()],
        }
        .into_blob()
        .id()
        .to_string();

        let source = Arc::new(TestSource::new());
        let v1 = sets_json(&[("T1", &first)]);
        publish(&source, &v1, 0);
        // Polled hourly, so only a forced update reads an edit.
        let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
        let redacted =
            RedactedBlobs::from_configerator(&store, SETS_PATH, ctx.clone(), bs.clone()).await?;
        let first_state = RedactionState {
            hash: sha256_hex(&v1),
            keys: 1,
        };
        assert_eq!(redacted.state(), Some(first_state));

        let v2 = sets_json(&[("T1", &first), ("T2", &second)]);
        publish(&source, &v2, 1);
        store.force_update_configs();
        assert!(
            !redacted.redacted().contains_key("c"),
            "nothing reloads before the interval"
        );
        redacted.reload_now().await?;
        let second_state = RedactionState {
            hash: sha256_hex(&v2),
            keys: 3,
        };
        assert_eq!(redacted.state(), Some(second_state.clone()));
        let blob = RedactedBlobstore::new(
            Memblob::default(),
            RedactedBlobstoreConfig::new(
                Some(Arc::new(redacted.clone())),
                MononokeScubaSampleBuilder::with_discard(),
            ),
        );
        assert!(
            blob.get(&ctx, "c").await.is_err(),
            "a key the edit redacts is denied once reload_now returns"
        );

        publish(&source, &sets_json(&[("T3", &unstored)]), 2);
        store.force_update_configs();
        let err = redacted
            .reload_now()
            .await
            .expect_err("a set naming a key list that is not stored fails to load");
        assert!(
            format!("{err:#}").contains("not found"),
            "the error names the key list: {err:#}"
        );
        assert_eq!(
            redacted.state(),
            Some(second_state),
            "a failed reload keeps the previous redaction data"
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn reload_now_reports_a_new_version_of_the_same_sets(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bs = Arc::new(RedactionConfigBlobstore::new(
            Arc::new(Memblob::default()) as Arc<dyn Blobstore>
        ));
        let id = store_keylist(&ctx, &bs, &["a"]).await?;
        let source = Arc::new(TestSource::new());
        let content = sets_json(&[("T1", &id)]);
        publish(&source, &content, 0);
        let store = ConfigStore::new(source.clone(), Duration::from_secs(3600), None);
        let redacted =
            RedactedBlobs::from_configerator(&store, SETS_PATH, ctx.clone(), bs.clone()).await?;

        let reformatted = format!("{content}\n");
        publish(&source, &reformatted, 1);
        store.force_update_configs();
        redacted.reload_now().await?;
        assert_eq!(
            redacted.state(),
            Some(RedactionState {
                hash: sha256_hex(&reformatted),
                keys: 1,
            })
        );
        Ok(())
    }

    #[mononoke::fbinit_test]
    async fn overlapping_redaction_sets_merge(fb: FacebookInit) -> Result<()> {
        let ctx = CoreContext::test_mock(fb);
        let bs = RedactionConfigBlobstore::new(Arc::new(Memblob::default()) as Arc<dyn Blobstore>);

        // Two key lists that both contain "k".
        let id_enforced = store_keylist(&ctx, &bs, &["k"]).await?;
        let id_log_only = store_keylist(&ctx, &bs, &["k", "other"]).await?;

        let enforced = RedactionSet {
            reason: "T1 enforced".to_string(),
            id: id_enforced,
            enforce: true,
        };
        let log_only = RedactionSet {
            reason: "T2 log only".to_string(),
            id: id_log_only,
            enforce: false,
        };

        // Whatever the order of the sets, the key enforced by T1 stays enforced and the
        // merged entry names both sets.
        let a = metadata_for(&ctx, &bs, vec![enforced.clone(), log_only.clone()], "k").await?;
        let b = metadata_for(&ctx, &bs, vec![log_only.clone(), enforced.clone()], "k").await?;

        // "k" is enforced by T1, so it is enforced (log_only == false) in both orders, and the
        // task lists both sets in a fixed order.
        let expected = ("T1 enforced, T2 log only".to_string(), false);
        assert_eq!(
            (&a, &b),
            (&expected, &expected),
            "an enforced key stays enforced, with the same metadata, regardless of order"
        );

        // And the observable effect: a get of the enforced key is denied.
        let config = Arc::new(RedactionSets {
            all_redactions: vec![enforced, log_only],
        });
        let inner = InnerConfig::new(config, &ctx, &bs).await?;
        let redacted = RedactedBlobs::FromHashMapForTests(inner.map.clone());
        let blob = RedactedBlobstore::new(
            Memblob::default(),
            RedactedBlobstoreConfig::new(
                Some(Arc::new(redacted)),
                MononokeScubaSampleBuilder::with_discard(),
            ),
        );
        assert!(blob.get(&ctx, "k").await.is_err());
        Ok(())
    }
}
