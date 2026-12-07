/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::Error;
use anyhow::anyhow;
use changesets_creation::save_changesets;
use commit_transformation::create_source_to_target_multi_mover;
use context::CoreContext;
use maplit::btreemap;
use megarepo_config::MergeMode;
use megarepo_config::MononokeMegarepoConfigs;
use megarepo_config::SourceRevision;
use megarepo_config::SyncConfigVersion;
use megarepo_config::Target;
use megarepo_config::TestMononokeMegarepoConfigs;
use megarepo_mapping::CommitRemappingState;
use megarepo_mapping::MegarepoMapping;
use megarepo_mapping::Source;
use megarepo_mapping::SourceMappingRules;
use megarepo_mapping::SourceName;
use megarepo_mapping::SyncTargetConfig;
use metaconfig_types::RepoConfig;
use metaconfig_types::RepoConfigArc;
use mononoke_api::Mononoke;
use mononoke_api::MononokeRepo;
use mononoke_api::Repo;
use mononoke_types::ChangesetId;
use mononoke_types::RepositoryId;
use repo_identity::RepoIdentityRef;
use test_repo_factory::TestRepoFactory;
use tests_utils::CreateCommitContext;
use tests_utils::bookmark;
use tests_utils::list_working_copy_utf8;
use tests_utils::resolve_cs_id;

use crate::common::save_sync_target_config_in_changeset;

pub struct MegarepoTest<R> {
    pub repo: R,
    pub megarepo_mapping: Arc<MegarepoMapping>,
    pub mononoke: Arc<Mononoke<R>>,
    pub configs_storage: TestMononokeMegarepoConfigs,
}

impl MegarepoTest<Repo> {
    pub async fn new(ctx: &CoreContext) -> Result<Self, Error> {
        Self::new_with_config_override(ctx, |_| {}).await
    }

    pub async fn new_with_config_override(
        ctx: &CoreContext,
        config_override: impl FnOnce(&mut RepoConfig),
    ) -> Result<Self, Error> {
        let id = RepositoryId::new(0);
        let mut factory = TestRepoFactory::new(ctx.fb)?;
        factory.with_id(id).with_config_override(config_override);
        let megarepo_mapping = factory.megarepo_mapping();
        let repo: Repo = factory.build().await?;
        let mononoke =
            Arc::new(Mononoke::new_test(vec![("repo".to_string(), repo.clone())]).await?);
        let configs_storage = TestMononokeMegarepoConfigs::new();

        Ok(Self {
            repo,
            megarepo_mapping,
            mononoke,
            configs_storage,
        })
    }
}

impl<R: MononokeRepo> MegarepoTest<R> {
    pub fn repo_id(&self) -> RepositoryId {
        self.repo.repo_identity().id()
    }

    pub fn target(&self, bookmark: String) -> Target {
        Target {
            repo_id: self.repo_id().id() as i64,
            bookmark,
        }
    }

    pub async fn prepare_initial_commit_in_target(
        &self,
        ctx: &CoreContext,
        version: &SyncConfigVersion,
        target: &Target,
    ) -> Result<ChangesetId, Error> {
        let repo_config = self.repo.repo_config_arc();

        let initial_config = self
            .configs_storage
            .get_config_by_version(ctx.clone(), repo_config, target.clone(), version.clone())
            .await?;

        let mut init_target_cs = CreateCommitContext::new_root(ctx, &self.repo);

        let mut remapping_state = btreemap! {};
        for source in &initial_config.sources {
            let mover = create_source_to_target_multi_mover(source.mapping.clone())?;
            let init_source_cs_id = match &source.revision {
                SourceRevision::bookmark(bookmark) => {
                    resolve_cs_id(ctx, &self.repo, bookmark.clone()).await?
                }
                SourceRevision::hash(hash) => {
                    let cs_id = ChangesetId::from_bytes(hash)?;
                    resolve_cs_id(ctx, &self.repo, cs_id).await?
                }
                _ => {
                    unimplemented!()
                }
            };
            let source_wc = list_working_copy_utf8(ctx, &self.repo, init_source_cs_id).await?;

            for (file, content) in source_wc {
                let target_files = mover.multi_move_path(&file)?;
                for target_file in target_files {
                    init_target_cs = init_target_cs.add_file(target_file, content.clone());
                }
            }
            remapping_state.insert(
                SourceName::new(source.source_name.clone()),
                init_source_cs_id,
            );
        }

        let mut init_target_cs = init_target_cs.create_commit_object().await?;
        let remapping_state = CommitRemappingState::new(
            remapping_state,
            initial_config.version.clone(),
            Some(target.bookmark.to_owned()),
        );
        remapping_state
            .save_in_changeset(ctx, &self.repo, &mut init_target_cs)
            .await?;
        save_sync_target_config_in_changeset(ctx, &self.repo, &initial_config, &mut init_target_cs)
            .await?;
        let init_target_cs = init_target_cs.freeze()?;
        let init_target_cs_id = init_target_cs.get_changeset_id();
        save_changesets(ctx, &self.repo, vec![init_target_cs]).await?;

        bookmark(ctx, &self.repo, target.bookmark.clone())
            .set_to(init_target_cs_id)
            .await?;
        Ok(init_target_cs_id)
    }
}

pub struct SyncTargetConfigBuilder {
    repo_id: RepositoryId,
    target: Target,
    version: SyncConfigVersion,
    sources: Vec<Source>,
}

impl SyncTargetConfigBuilder {
    pub fn new(repo_id: RepositoryId, target: Target, version: SyncConfigVersion) -> Self {
        Self {
            repo_id,
            target,
            version,
            sources: vec![],
        }
    }

    pub fn source_builder(self, source_name: SourceName) -> SourceVersionBuilder {
        SourceVersionBuilder::new(source_name, self.repo_id, self)
    }

    pub fn add_source(&mut self, source: Source) {
        self.sources.push(source)
    }

    pub fn build(self, configs_storage: &mut TestMononokeMegarepoConfigs) {
        let (target, version) = (self.target.clone(), self.version.clone());
        let config = self.no_storage_build();
        configs_storage.add((target, version), config);
    }

    pub fn no_storage_build(self) -> SyncTargetConfig {
        SyncTargetConfig {
            target: self.target,
            sources: self.sources,
            version: self.version,
        }
    }
}

pub struct SourceVersionBuilder {
    source_name: SourceName,
    git_repo_name: String,
    default_prefix: Option<String>,
    source_bookmark: Option<String>,
    source_changeset: Option<ChangesetId>,
    repo_id: RepositoryId,
    config_builder: SyncTargetConfigBuilder,
    linkfiles: BTreeMap<String, String>,
    copyfiles: BTreeMap<String, String>,
    merge_mode: Option<MergeMode>,
}

impl SourceVersionBuilder {
    pub fn new(
        source_name: SourceName,
        repo_id: RepositoryId,
        config_builder: SyncTargetConfigBuilder,
    ) -> Self {
        Self {
            source_name: source_name.clone(),
            // This field won't be used much in tests, so just set to the same
            // value as source_name
            git_repo_name: source_name.to_string(),
            default_prefix: None,
            source_bookmark: None,
            source_changeset: None,
            repo_id,
            config_builder,
            linkfiles: BTreeMap::new(),
            copyfiles: BTreeMap::new(),
            merge_mode: None,
        }
    }

    pub fn set_prefix_bookmark_to_source_name(mut self) -> Self {
        self.default_prefix = Some(self.source_name.0.clone());
        self.source_bookmark = Some(self.source_name.0.clone());
        self
    }

    #[allow(unused)]
    pub fn default_prefix(mut self, default_prefix: impl ToString) -> Self {
        self.default_prefix = Some(default_prefix.to_string());
        self
    }

    #[allow(unused)]
    pub fn bookmark(mut self, bookmark: impl ToString) -> Self {
        self.source_bookmark = Some(bookmark.to_string());
        self
    }

    pub fn source_changeset(mut self, cs_id: ChangesetId) -> Self {
        self.source_changeset = Some(cs_id);
        self
    }

    pub fn linkfile<S1: ToString, S2: ToString>(mut self, src: S1, dst: S2) -> Self {
        self.linkfiles.insert(dst.to_string(), src.to_string());
        self
    }

    pub fn copyfile<S1: ToString, S2: ToString>(mut self, src: S1, dst: S2) -> Self {
        self.copyfiles.insert(src.to_string(), dst.to_string());
        self
    }

    pub fn merge_mode(mut self, mode: MergeMode) -> Self {
        self.merge_mode = Some(mode);
        self
    }

    pub fn build_source(mut self) -> Result<SyncTargetConfigBuilder, Error> {
        let source_revision = match (self.source_bookmark, self.source_changeset) {
            (Some(_), Some(_)) => {
                return Err(anyhow!("both source bookmark and changeset are specified"));
            }
            (Some(source_bookmark), None) => SourceRevision::bookmark(source_bookmark),
            (None, Some(source_changeset)) => {
                SourceRevision::hash(Vec::from(source_changeset.as_ref()))
            }
            (None, None) => {
                return Err(anyhow!(
                    "neither source bookmark nor source commit were set"
                ));
            }
        };

        let default_prefix = self
            .default_prefix
            .ok_or_else(|| anyhow!("default prefix is not set"))?;

        let mut overrides = BTreeMap::new();
        for (src, dest) in self.copyfiles.into_iter() {
            let src_root_relative = Path::new(&default_prefix).join(&src);
            overrides.insert(
                src.clone(),
                vec![src_root_relative.to_str().unwrap().to_string(), dest],
            );
        }
        let source = Source {
            source_name: self.source_name.to_string(),
            repo_id: self.repo_id.id() as i64,
            name: self.git_repo_name,
            revision: source_revision,
            mapping: SourceMappingRules {
                default_prefix,
                linkfiles: self.linkfiles,
                overrides,
            },
            merge_mode: self.merge_mode,
        };
        self.config_builder.add_source(source);
        Ok(self.config_builder)
    }
}
