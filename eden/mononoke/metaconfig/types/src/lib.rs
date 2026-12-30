/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Contains structures describing configuration of the entire repo. Those structures are
//! deserialized from TOML files from metaconfig repo

#![deny(missing_docs)]

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::num::NonZeroU64;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::path::PathBuf;
use std::str;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use anyhow::Context;
use anyhow::Error;
use anyhow::Result;
use anyhow::anyhow;
use anyhow::bail;
use ascii::AsciiString;
use bookmarks_types::BookmarkKey;
use derive_more::From;
use derive_more::Into;
use mononoke_types::BonsaiChangeset;
use mononoke_types::ChangesetId;
use mononoke_types::DerivableType;
use mononoke_types::DerivedDataRegeneration;
use mononoke_types::NonRootMPath;
use mononoke_types::PrefixTrie;
use mononoke_types::RepositoryId;
use mononoke_types::hash::GitSha1;
use mononoke_types::path::MPath;
use mysql_common::value::convert::FromValue;
use parking_lot::RwLock;
use permission_checker::MononokeIdentity;
use regex::Regex;
use rusoto_core::Region;
use scuba::ScubaValue;
use serde_derive::Deserialize;
use sql::mysql;
use sql::mysql_async::FromValueError;
use sql::mysql_async::Value;
use strum::EnumIter;
use strum::IntoEnumIterator;

static KNOWN_REGEXES: LazyLock<RwLock<HashMap<String, Arc<Regex>>>> =
    LazyLock::new(|| RwLock::new(HashMap::new()));

/// A Regex that can be compared against other Regexes.
///
/// Regexes are compared using the string they were constructed from.  This is not
/// a semantic comparison, so Regexes that are functionally equivalent may compare
/// as different if they were constructed from different specifications.
#[derive(Debug, Clone)]
pub struct ComparableRegex(Arc<Regex>);

impl ComparableRegex {
    /// Create a regex based on the input string and wrap it in a `ComparableRegex`
    /// wrapper for comparison.
    pub fn new<S: AsRef<str> + std::string::ToString>(regex_str: S) -> Result<ComparableRegex> {
        let mut known_regexes = KNOWN_REGEXES.write();
        if let Some(regex) = known_regexes.get(regex_str.as_ref()) {
            Ok(ComparableRegex(regex.clone()))
        } else {
            let regex = Arc::new(Regex::new(regex_str.as_ref())?);
            known_regexes.insert(regex_str.to_string(), regex.clone());
            Ok(ComparableRegex(regex))
        }
    }

    /// Extract the inner Regex from the wrapper.
    pub fn into_inner(self) -> Arc<Regex> {
        self.0
    }
}

impl From<Arc<Regex>> for ComparableRegex {
    fn from(regex: Arc<Regex>) -> ComparableRegex {
        ComparableRegex(regex)
    }
}

impl Deref for ComparableRegex {
    type Target = Regex;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl PartialEq for ComparableRegex {
    fn eq(&self, other: &Self) -> bool {
        self.as_str().eq(other.as_str())
    }
}

impl Eq for ComparableRegex {}

/// Structure representing general purpose identity.
#[derive(Clone, Default, Debug, Eq, PartialEq, Hash)]
pub struct Identity {
    /// Type of this identity.
    pub id_type: String,
    /// Associated data for this identity.
    pub id_data: String,
}

/// Configuration for how blobs are redacted
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RedactionConfig {
    /// Which blobstore should be used to fetch the redacted key lists
    pub blobstore: BlobConfig,
    /// Configerator location where RedactionSets object is stored
    pub redaction_sets_location: String,
}

/// Configuration for the async requests system
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AsyncRequestsConfig {
    /// The database used for the queue table
    pub db_config: Option<DatabaseConfig>,
    /// The blobstore used for request params and response
    pub blobstore: Option<BlobConfig>,
}

/// Configuration for all repos
#[facet::facet]
#[derive(Clone, Default, Debug, Eq, PartialEq)]
pub struct CommonConfig {
    /// Hipster tier that is permitted to act as a trusted proxy.
    pub trusted_parties_hipster_tier: Option<String>,
    /// Identities that act as trusted proxies.
    pub trusted_parties_allowlist: Vec<Identity>,
    /// Identities that are permitted to access all repos.
    pub global_allowlist: Vec<Identity>,
    /// Parent category to use for load limiting
    pub loadlimiter_category: Option<String>,
    /// Params for logging censored blobstore accesses
    pub censored_scuba_params: CensoredScubaParams,
    /// Whether to enable the control API over HTTP. At this time, this is only meant to be used in
    /// tests.
    pub enable_http_control_api: bool,
    /// Where the tier's redaction sets are. `None` means the tier has no
    /// redaction, so only repos with redaction disabled can be served.
    pub redaction_config: Option<RedactionConfig>,
    /// Service identity for internal Mononoke services. `None` means there is
    /// none: no CAT verifies and no request counts as internal.
    pub internal_identity: Option<Identity>,
    /// Upper bound in bytes for the RSS memory that can be utilized by Mononoke GRit
    /// server for serving packfile stream
    pub git_memory_upper_bound: Option<u64>,
    /// Scuba table to dump edenapi requests to (for replay).
    pub edenapi_dumper_scuba_table: Option<String>,
    /// Configuration for the async requests system.
    pub async_requests_config: AsyncRequestsConfig,
    /// Repo name prefix for RL Land Service push diversion.
    pub rl_land_service_repo_prefix: Option<String>,
    /// Repo-name marker -> manifest repo, routing diverted pushes to the
    /// manifest repo named in their submit_manifest_land request.
    pub multi_repo_land_manifest_repos: BTreeMap<String, String>,
    /// Manifest repo name -> the manifest format it holds. A manifest repo
    /// absent here is [`ManifestFormatKind::Aosp`].
    pub multi_repo_land_manifest_formats: BTreeMap<String, ManifestFormatKind>,
    /// Manifest repo name -> where its pinned manifest lives, relative to the
    /// repo root. A manifest repo absent here uses its format's default.
    pub multi_repo_land_pinned_manifest_paths: BTreeMap<String, String>,
    /// Scribe category of the process-wide bookmark event fan-out reader.
    /// Local warm bookmark caches follow bookmark moves from it when it is
    /// set, and poll the bookmarks table when it is `None`.
    pub bookmark_events_category: Option<String>,
    /// The Perforce servers p4_sync imports from, by the alias repos name in
    /// `p4_source.server_alias`.
    pub p4_servers: BTreeMap<String, P4ServerConfig>,
}

impl CommonConfig {
    /// The manifest repo `multi_repo_land_manifest_repos` routes `repo_name`
    /// to, if any.
    ///
    /// A marker ending in `/` matches every repo whose name contains it (`aosp/`
    /// takes `aosp/platform/build` and `oculus/aosp/vendor/oculus`); any other
    /// marker names one repo exactly, so `zephyrproject-rtos/zephyr` does not
    /// take `zephyrproject-rtos/zephyr-lang-rust`. Longest matching marker wins;
    /// a repo appearing as a value IS a manifest repo and routes to itself.
    pub fn multi_repo_land_manifest_repo(&self, repo_name: &str) -> Option<&str> {
        let repos = &self.multi_repo_land_manifest_repos;
        if let Some(manifest) = repos.values().find(|manifest| *manifest == repo_name) {
            return Some(manifest);
        }
        repos
            .iter()
            .filter(|(marker, _)| {
                if marker.ends_with('/') {
                    repo_name.contains(marker.as_str())
                } else {
                    repo_name == marker.as_str()
                }
            })
            .max_by_key(|(marker, _)| marker.len())
            .map(|(_, manifest)| manifest.as_str())
    }

    /// Whether the git server hands pushes to `repo_name` to Multi-Repo Land:
    /// `multi_repo_land_manifest_repos` routes it to a manifest repo, or its
    /// name contains the legacy `rl_land_service_repo_prefix`.
    ///
    /// Multi-Repo Land can only land a repo it serves, so everything that
    /// decides which repos it serves must ask this rather than match names
    /// itself.
    pub fn diverts_to_multi_repo_land(&self, repo_name: &str) -> bool {
        self.multi_repo_land_manifest_repo(repo_name).is_some()
            || self
                .rl_land_service_repo_prefix
                .as_deref()
                .is_some_and(|marker| !marker.is_empty() && repo_name.contains(marker))
    }
}

/// The manifest format a Multi-Repo Land manifest repo holds.
#[derive(Eq, Clone, Copy, Debug, Default, PartialEq, Hash)]
pub enum ManifestFormatKind {
    /// git-repo XML: `default.xml`, pinned into `static/static.xml`.
    #[default]
    Aosp,
    /// Zephyr west: `west.yml`.
    West,
}

impl ManifestFormatKind {
    /// The format of `manifest_repo`, from a common config's format map.
    pub fn for_manifest_repo(
        formats: &BTreeMap<String, ManifestFormatKind>,
        manifest_repo: &str,
    ) -> Self {
        formats.get(manifest_repo).copied().unwrap_or_default()
    }

    /// The symbolic manifest every branch of a repo of this format is read from.
    pub const fn root_manifest_path(self) -> &'static str {
        match self {
            ManifestFormatKind::Aosp => "default.xml",
            ManifestFormatKind::West => "west.yml",
        }
    }

    /// Where the pinned manifest goes unless the repo's config says otherwise.
    pub const fn default_pinned_manifest_path(self) -> &'static str {
        match self {
            ManifestFormatKind::Aosp => "static/static.xml",
            ManifestFormatKind::West => "west-release.yml",
        }
    }
}

impl CommonConfig {
    /// The manifest format of `manifest_repo`.
    pub fn manifest_format(&self, manifest_repo: &str) -> ManifestFormatKind {
        ManifestFormatKind::for_manifest_repo(&self.multi_repo_land_manifest_formats, manifest_repo)
    }

    /// Where `manifest_repo`'s pinned manifest lives: its configured path, else
    /// its format's default.
    pub fn pinned_manifest_path(&self, manifest_repo: &str) -> String {
        self.multi_repo_land_pinned_manifest_paths
            .get(manifest_repo)
            .cloned()
            .unwrap_or_else(|| {
                self.manifest_format(manifest_repo)
                    .default_pinned_manifest_path()
                    .to_string()
            })
    }
}

impl CommonConfig {
    /// The settings a repo keeps from when it was built, so changing one needs
    /// a rebuild. A repo factory facet that reads another field must add it.
    /// The redaction config isn't one: the factory shares one set of redacted
    /// blobs between repos, which watches its sets itself.
    pub fn repo_settings(&self) -> (&[Identity], &CensoredScubaParams) {
        (&self.global_allowlist, &self.censored_scuba_params)
    }

    /// The tier's redaction config, or an error if the tier has none.
    pub fn require_redaction_config(&self) -> Result<&RedactionConfig> {
        self.redaction_config
            .as_ref()
            .context("the tier has no redaction config")
    }
}

/// Configuration for logging of censored blobstore accesses
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct CensoredScubaParams {
    /// Scuba table for logging redacted file accesses
    pub table: Option<String>,
    /// Scuba table for logging redacted file accesses
    pub local_path: Option<String>,
}

/// Configuration of a single repository
#[facet::facet]
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct RepoConfig {
    /// If false, this repo config is completely ignored.
    pub enabled: bool,
    /// Persistent storage for this repo
    pub storage_config: StorageConfig,
    /// Numerical repo id of the repo.
    pub repoid: RepositoryId,
    /// Scuba table for logging hook executions
    pub scuba_table_hooks: Option<String>,
    /// Local file to log hooks Scuba output to (useful in tests).
    pub scuba_local_path_hooks: Option<String>,
    /// Parameters of how to warm up the cache
    pub cache_warmup: Option<CacheWarmupParams>,
    /// Configuration for bookmarks
    pub bookmarks: Vec<BookmarkParams>,
    /// Infinitepush configuration
    pub infinitepush: InfinitepushParams,
    /// Configuration for hooks
    pub hooks: Vec<HookParams>,
    /// Push configuration options
    pub push: PushParams,
    /// Pushrebase configuration options
    pub pushrebase: PushrebaseParams,
    /// LFS configuration options
    pub lfs: LfsParams,
    /// Should this repo reject write attempts
    pub readonly: RepoReadOnly,
    /// Should files be checked for redaction
    pub redaction: Redaction,
    /// When true, an upload to this repo may bypass redaction (log-only, not
    /// blocked) if the caller holds the mirror_upload permission. Set only on
    /// AWS Operational Shadow replica repos, which modern_sync keeps identical
    /// to a source repo. Defaults to false: redaction is enforced.
    pub mirror_upload_redaction_bypass_enabled: bool,
    /// Params for the hook manager
    pub hook_manager_params: Option<HookManagerParams>,
    /// Max number of results in listkeyspatterns.
    pub list_keys_patterns_max: u64,
    /// Params for File storage
    pub filestore: Option<FilestoreParams>,
    /// Maximum size to consider files in hooks
    pub hook_max_file_size: u64,
    /// Hipster ACL that controls access to this repo
    pub hipster_acl: Option<String>,
    /// Configuration for the Source Control Service
    pub source_control_service: SourceControlServiceParams,
    /// Configuration for Source Control Service monitoring
    pub source_control_service_monitoring: Option<SourceControlServiceMonitoring>,
    /// Derived data config for this repo
    pub derived_data_config: DerivedDataConfig,
    /// Whether to enforce strict LFS ACL checks for this repo.
    pub enforce_lfs_acl_check: bool,
    /// Whether to use warm bookmark cache while serving data hg wireprotocol
    pub repo_client_use_warm_bookmarks_cache: bool,
    /// Callsign to check phabricator commits
    pub phabricator_callsign: Option<String>,
    /// ACL region configuration
    pub acl_region_config: Option<AclRegionConfig>,
    /// Walker configuration
    pub walker_config: Option<WalkerConfig>,
    /// Cross-repo commit validation config
    pub cross_repo_commit_validation_config: Option<CrossRepoCommitValidation>,
    /// Monitored spares profiles configuration.
    pub sparse_profiles_config: Option<SparseProfilesConfig>,
    /// Configuration for update logging.
    pub update_logging_config: UpdateLoggingConfig,
    /// Configuration for the commit graph.
    pub commit_graph_config: CommitGraphConfig,
    /// Default commit identity scheme. Some repos can be hg-mirrored git repos.
    pub default_commit_identity_scheme: CommitIdentityScheme,
    /// Config determining if the repo is deep sharded in the context of a service.
    /// shallow-sharded: Requests are sharded but repo is on every server
    /// deep-sharded: In addition to requests, repo is also sharded, i.e. present
    /// on select servers.
    pub deep_sharding_config: Option<ShardingModeConfig>,
    /// Whether the repo is built on its first request rather than on assignment.
    pub lazy_loading_config: Option<LazyLoadingConfig>,
    /// Local directory to write files to instead of uploading to everstore
    pub everstore_local_path: Option<String>,
    /// Configuration for the repo metadata logger
    pub metadata_logger_config: MetadataLoggerConfig,
    /// Configuration for connecting to Zelos
    pub zelos_config: Option<ZelosConfig>,
    /// Configuration for connecting to Zelos for the derivation pipeline
    pub pipeline_zelos_config: Option<ZelosConfig>,
    /// The name of the bookmark used to compute repo size
    pub bookmark_name_for_objects_count: Option<String>,
    /// Default value for the objects count metric if it cannot be determined via TreeInfo.
    pub default_objects_count: Option<i64>,
    /// Overrides the value for the objects count metric for this repo, whether
    /// the actual value can be computed with TreeInfo or not (in fact, the computation is
    /// skipped entirely).
    pub override_objects_count: Option<i64>,
    /// Sets a multiplier for the value for the objects count metric for this repo
    pub objects_count_multiplier: Option<ObjectsCountMultiplier>,
    /// Map of XRepoSyncSourceConfig for the current repo keyed by the name of the target repo, e.g.
    /// XRepoSyncSourceConfig for the sync from whatsapp/server to fbsource will be stored as
    /// whatsapp_server_config.x_repo_sync_source_mapping["fbsource"] = config
    pub x_repo_sync_source_mapping: Option<XRepoSyncSourceConfigMapping>,
    /// Commit cloud configuration
    pub commit_cloud_config: CommitCloudConfig,
    /// Mononoke Cas Sync Configuration
    pub mononoke_cas_sync_config: Option<MononokeCasSyncConfig>,
    /// All Git related configs (e.g. Git Server and Git-only repos)
    pub git_configs: GitConfigs,
    /// Configuration for the modern sync job
    pub modern_sync_config: Option<ModernSyncConfig>,
    /// Configuration controlling the caching mechanism used for different types of Mononoke metadata
    /// (e.g. bookmarks, bonsai hash mappings, git symref mappings, etc.)
    pub metadata_cache_config: Option<MetadataCacheConfig>,
    /// Configuration whether we should advertise bundle-uri capability and serve bundle-uri
    /// endpoint.
    pub enable_git_bundle_uri: bool,
    /// Configuration for directory branch clusters.
    pub directory_branch_cluster_config: Option<DirectoryBranchClusterConfig>,
    /// Configuration of restricted paths and their ACLs.
    pub restricted_paths_config: RestrictedPathsConfig,
    /// Configuration for remote diff service
    pub remote_diff_config: Option<RemoteDiffConfig>,
    /// Configuration for commit rate limiting.
    pub commit_rate_limit_config: Option<CommitRateLimitConfig>,
    /// The Perforce depot this repo mirrors; set only on repos under
    /// `repos/p4/`.
    pub p4_source: Option<P4SourceConfig>,
}

/// The configerator snapshot of the spec a repo's config was parsed from: the
/// last content-changing parse. Empty for a config not loaded through a
/// per-repo config handle.
#[facet::facet]
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct RepoConfigSource {
    /// Version of the snapshot.
    pub version: Option<String>,
    /// Mutation ID of the snapshot; always `None` until the configerator
    /// client exposes mutationId.
    pub mutation_id: Option<i64>,
}

/// Config determining if the repo is deep sharded in the context of a service.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct ShardingModeConfig {
    /// Deep sharded status of repo for individual services.
    pub status: HashMap<ShardedService, bool>,
}

/// Lazy is opt-in: anything short of an explicit `true` is eager, so neither
/// field is optional here although both are in the thrift.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct LazyLoadingConfig {
    /// Per sharded service.
    pub sharded: HashMap<ShardedService, bool>,
    /// For a task running without ShardManager, which has no per-service
    /// identity in config.
    pub unsharded: bool,
}

/// Mononoke services for which sharding can be enabled.
#[derive(Eq, Clone, Debug, PartialEq, Hash, EnumIter)]
pub enum ShardedService {
    /// Eden / Mononoke Service
    SaplingRemoteApi,
    /// Source Control Service
    SourceControlService,
    /// Derived Data Service
    DerivedDataService,
    /// Source Control Land Service
    LandService,
    /// Derivation Worker (Worker for Derived Data Service)
    DerivationWorker,
    /// Large Files Service (LFS)
    LargeFilesService,
    /// Async Requests Worker
    AsyncRequestsWorker,
    /// Walker Scrub All
    WalkerScrubAll,
    /// Walker Validate All
    WalkerValidateAll,
    /// Derived Data Tailer
    DerivedDataTailer,
    /// Diff Service,
    DiffService,
    /// Mononoke Git Server
    MononokeGitServer,
    /// Repo Metadata Logger,
    RepoMetadataLogger,
    /// Modern Sync Job
    ModernSync,
    /// Bookmark Service
    BookmarkService,
    /// GitBundleGenerator
    GitBundleGenerator,
    /// Derivation Pipeline Tailer
    DerivationPipelineTailer,
    /// Derivation Pipeline Worker
    DerivationPipelineWorker,
    /// Perforce mirror tailer (p4import)
    P4Sync,
}

impl ShardedService {
    /// Every sharded service.
    pub fn all() -> impl Iterator<Item = Self> {
        Self::iter()
    }
}

/// Indicates types of commit hashes used in a repo context.
#[derive(Eq, Clone, Debug, Default, PartialEq)]
pub enum CommitIdentityScheme {
    /// Hashes are Mercurial hashes.
    #[default]
    HG,
    /// Hashes are Git hashes.
    GIT,
    /// Hashes are Bonsai hashes.
    BONSAI,
    /// Commits are identified by the Perforce changelist they were imported
    /// from (Perforce mirror repos).
    P4,
    /// Hashes are of unknown scheme.
    UNKNOWN,
}

/// The config the derived-data `types` form generates for new commits. Config
/// names starting with `_` are Mononoke's own.
pub const DERIVED_DATA_DEFAULT_CONFIG: &str = "_default";

/// The config the derived-data `types` form generates for derivation on request.
pub const DERIVED_DATA_AVAILABLE_CONFIG: &str = "_available";

/// Config for derived data
#[derive(Eq, Clone, Default, Debug, PartialEq)]
pub struct DerivedDataConfig {
    /// Name of scuba table where all derivation will be logged to
    pub scuba_table: Option<String>,

    /// Name of configuration for enabled derived data types.
    pub enabled_config_name: String,

    /// All available configs for derived data types
    pub available_configs: HashMap<String, DerivedDataTypesConfig>,

    /// Name of scuba table to log every bonsai<->hg mapping write to
    pub bonsai_hg_mapping_scuba_table: Option<String>,

    /// Config to use for remote derivation
    pub remote_derivation_config: Option<RemoteDerivationConfig>,

    /// Commits with blocked derivation
    pub blocked_derivation: HashMap<ChangesetId, Option<HashSet<DerivableType>>>,

    /// Extra derived data types that are available for read but not necessarily enabled for derivation.
    pub extra_types_available_for_read: HashSet<DerivableType>,

    /// Derived data types the warm bookmarks cache must not wait on.
    pub wbc_excluded_types: HashSet<DerivableType>,

    /// For a spec that sets both forms, the read sets its `types` give, which
    /// `types_form` uses.
    pub types_form_reads: Option<TypesFormReads>,

    /// Repo-level pipeline configuration.
    pub pipeline_config: Option<DerivationPipelineConfig>,

    /// Pipeline layout for independent shadow derivation and verification.
    pub shadow_pipeline_config: Option<DerivationPipelineConfig>,

    /// The regenerations of config written as states; config written as named
    /// configs has none. See `regenerations`.
    pub regeneration_config: Option<RegenerationConfig>,
}

/// The regenerations that config written as states sets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegenerationConfig {
    /// Each regeneration's state.
    pub states: BTreeMap<DerivedDataRegeneration, DerivedDataState>,

    /// The regenerations of their dependencies that regenerations are derived
    /// from, where their config names them.
    pub inputs: RegenerationInputs,

    /// Each regeneration's settings.
    pub settings: BTreeMap<DerivedDataRegeneration, RegenerationSettings>,
}

/// The regeneration of each dependency that a regeneration's config names in
/// its `derived_from`, by regeneration. Fixed once the regeneration has data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RegenerationInputs(BTreeMap<DerivedDataRegeneration, BTreeMap<DerivableType, u32>>);

impl RegenerationInputs {
    /// Records the regeneration of each dependency `regeneration` is derived
    /// from, where its config names one.
    pub fn insert(
        &mut self,
        regeneration: DerivedDataRegeneration,
        inputs: BTreeMap<DerivableType, u32>,
    ) {
        if !inputs.is_empty() {
            self.0.insert(regeneration, inputs);
        }
    }

    /// The regenerations `regeneration` is derived from: each dependency of its
    /// type, at the regeneration its config names, or else regeneration 1.
    pub fn dependencies(
        &self,
        regeneration: DerivedDataRegeneration,
    ) -> Result<Vec<DerivedDataRegeneration>> {
        let inputs = self.0.get(&regeneration);
        regeneration
            .derivable_type()
            .dependencies()
            .iter()
            .map(|dependency| {
                let number = inputs
                    .and_then(|inputs| inputs.get(dependency))
                    .copied()
                    .unwrap_or(1);
                DerivedDataRegeneration::try_new(*dependency, number)
            })
            .collect()
    }
}

/// The config name of derivation requests and queue scopes that carry each
/// type's regeneration instead of naming a config. No named config may use it.
pub const CONFIGLESS_DERIVED_DATA: &str = "_";

/// Who derives a derived data regeneration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DerivedDataDerivation {
    /// Nobody.
    None,
    /// The derived data service, on request.
    OnRequest,
    /// Also the tailer, for new commits.
    NewCommits,
}

/// Who reads a derived data regeneration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DerivedDataReads {
    /// Nobody.
    None,
    /// Readers that use it only where it exists.
    WherePresent,
    /// Every reader: its family reads its newest ENABLED regeneration, else its
    /// newest FROZEN one.
    Served,
}

/// A derived data regeneration's state other than OFF: a name for each valid pair
/// of derivation and reads. Code asks only about the pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DerivedDataState {
    /// Derived on request, such as a backfill, but never read.
    Backfill,
    /// Also derived for new commits, but still never read.
    Shadow,
    /// Read where it exists, but never derived.
    Readable,
    /// Read where it exists, and derived on request.
    Available,
    /// Derived for new commits and on request; read where it exists, but its
    /// family's readers don't choose it.
    Derived,
    /// Read by every reader but never derived here.
    Frozen,
    /// Fully on: served.
    Enabled,
}

impl DerivedDataState {
    /// Every state, in config order.
    pub const ALL: [Self; 7] = [
        Self::Backfill,
        Self::Shadow,
        Self::Readable,
        Self::Available,
        Self::Derived,
        Self::Frozen,
        Self::Enabled,
    ];

    /// Who derives a regeneration in this state.
    pub fn derivation(self) -> DerivedDataDerivation {
        match self {
            Self::Readable | Self::Frozen => DerivedDataDerivation::None,
            Self::Backfill | Self::Available => DerivedDataDerivation::OnRequest,
            Self::Shadow | Self::Derived | Self::Enabled => DerivedDataDerivation::NewCommits,
        }
    }

    /// Who reads a regeneration in this state.
    pub fn reads(self) -> DerivedDataReads {
        match self {
            Self::Backfill | Self::Shadow => DerivedDataReads::None,
            Self::Readable | Self::Available | Self::Derived => DerivedDataReads::WherePresent,
            Self::Frozen | Self::Enabled => DerivedDataReads::Served,
        }
    }

    /// Whether the derived data service derives the regeneration.
    pub fn derived_on_request(self) -> bool {
        self.derivation() >= DerivedDataDerivation::OnRequest
    }

    /// Whether the config new commits are derived with has the regeneration's type:
    /// every reader reads it (FROZEN and ENABLED). Readers use a DERIVED
    /// regeneration only where it exists.
    pub fn in_enabled_config(self) -> bool {
        self.reads() == DerivedDataReads::Served
    }

    /// Whether a regeneration in this state may derive from one in `dependency`
    /// (`None` for OFF): one derived at least as much, and in the enabled
    /// config if this is. One never derived may have any dependencies.
    pub fn may_derive_from(self, dependency: Option<Self>) -> bool {
        let (derivation, in_enabled_config) = dependency
            .map_or((DerivedDataDerivation::None, false), |dependency| {
                (dependency.derivation(), dependency.in_enabled_config())
            });
        self.derivation() == DerivedDataDerivation::None
            || (derivation >= self.derivation() && (!self.in_enabled_config() || in_enabled_config))
    }
}

impl fmt::Display for DerivedDataState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Backfill => "BACKFILL",
            Self::Shadow => "SHADOW",
            Self::Readable => "READABLE",
            Self::Available => "AVAILABLE",
            Self::Derived => "DERIVED",
            Self::Frozen => "FROZEN",
            Self::Enabled => "ENABLED",
        })
    }
}

/// The read sets a spec's `types` give beside the configs they generate.
#[derive(Eq, Clone, Default, Debug, PartialEq)]
pub struct TypesFormReads {
    /// Types read where they exist, without being derived for reads.
    pub extra_types_available_for_read: HashSet<DerivableType>,
    /// Types the warm bookmarks cache must not wait on.
    pub wbc_excluded_types: HashSet<DerivableType>,
}

impl DerivedDataConfig {
    /// For a spec that sets both forms, the config it would have if it set
    /// only `types`, which the repo uses once
    /// `scm/mononoke:derived_data_migration_configs` is on for it: `_default`
    /// is enabled and the read sets are those of `types`. The named configs stay,
    /// so requests that name one still find it. `None` for a spec with one form.
    pub fn types_form(&self) -> Option<DerivedDataConfig> {
        let reads = self.types_form_reads.clone()?;
        Some(DerivedDataConfig {
            enabled_config_name: DERIVED_DATA_DEFAULT_CONFIG.to_owned(),
            extra_types_available_for_read: reads.extra_types_available_for_read,
            wbc_excluded_types: reads.wbc_excluded_types,
            types_form_reads: None,
            ..self.clone()
        })
    }

    /// Every regeneration that isn't off, with its state. Config written as named
    /// configs has none: it names a regeneration only by a mapping key prefix.
    pub fn regenerations(&self) -> BTreeMap<DerivedDataRegeneration, DerivedDataState> {
        self.regeneration_config
            .as_ref()
            .map(|config| config.states.clone())
            .unwrap_or_default()
    }

    /// Returns whether the named derived data type is enabled.
    pub fn is_enabled(&self, derivable_type: DerivableType) -> bool {
        if let Some(config) = self.available_configs.get(&self.enabled_config_name) {
            config.types.contains(&derivable_type)
        } else {
            false
        }
    }

    /// Return whether the named derived data type is enabled in named config
    pub fn is_enabled_for_config_name(
        &self,
        derivable_type: DerivableType,
        config_name: &str,
    ) -> bool {
        if let Some(config) = self.available_configs.get(config_name) {
            config.types.contains(&derivable_type)
        } else {
            false
        }
    }

    /// Returns active DerivedDataTypesConfig
    pub fn get_active_config(&self) -> Option<&DerivedDataTypesConfig> {
        self.available_configs.get(&self.enabled_config_name)
    }

    /// Returns mutable ref to active DerivedDataTypesConfig
    pub fn get_active_config_mut(&mut self) -> Option<&mut DerivedDataTypesConfig> {
        self.available_configs.get_mut(&self.enabled_config_name)
    }

    /// Returns DerivedDataTypesConfig for the given name from the list of available configs.
    pub fn get_config(&self, name: &str) -> Option<&DerivedDataTypesConfig> {
        self.available_configs.get(name)
    }

    /// Returns true if derivation is blocked for a commit and type.
    pub fn is_derivation_blocked(&self, derivable_type: DerivableType, csid: ChangesetId) -> bool {
        self.blocked_derivation
            .get(&csid)
            .is_some_and(|blocked_types| {
                blocked_types
                    .as_ref()
                    .is_none_or(|types| types.contains(&derivable_type))
            })
    }

    /// Returns whether the named derived data type is readable.
    /// A type is readable if it's either in the active config's types or in extra_types_available_for_read.
    pub fn is_readable(&self, derivable_type: DerivableType) -> bool {
        self.extra_types_available_for_read
            .contains(&derivable_type)
            || self.is_enabled(derivable_type)
    }

    /// Whether the warm bookmarks cache should skip waiting for this type.
    pub fn is_excluded_from_wbc(&self, derivable_type: DerivableType) -> bool {
        self.wbc_excluded_types.contains(&derivable_type)
    }
}

/// A single stage in a derivation pipeline, keyed by its absolute path.
#[derive(Eq, Clone, Debug, PartialEq)]
pub struct DerivationPipelineStageConfig {
    /// First-byte partition cut points, in strictly increasing order.
    pub partition_cut_points: Vec<u8>,
    /// Absolute paths of stages this one directly depends on.
    pub dependencies: Vec<MPath>,
}

impl DerivationPipelineStageConfig {
    /// Create an unpartitioned stage with the given child-stage dependencies.
    pub fn new(dependencies: Vec<MPath>) -> Self {
        Self {
            dependencies,
            partition_cut_points: Vec::new(),
        }
    }
}

/// Pipeline configuration. The terminal stage is the one at `MPath::ROOT`.
#[derive(Eq, Clone, Debug, PartialEq)]
pub struct DerivationPipelineConfig {
    /// Derived data types managed by this pipeline.
    pub types: BTreeSet<DerivableType>,
    /// Bookmarks to tail.
    pub bookmarks: Vec<BookmarkKey>,
    /// Stage DAG keyed by absolute path.
    pub stages: HashMap<MPath, DerivationPipelineStageConfig>,
    /// Complete layouts in each type's manifest namespace.
    pub stages_by_type: HashMap<DerivableType, HashMap<MPath, DerivationPipelineStageConfig>>,
    /// Maximum commits per batch.
    pub batch_size: NonZeroU64,
}

impl DerivationPipelineConfig {
    /// Return the complete layout for a type, falling back to the shared layout.
    pub fn stages_for(&self, ty: DerivableType) -> &HashMap<MPath, DerivationPipelineStageConfig> {
        self.stages_by_type.get(&ty).unwrap_or(&self.stages)
    }

    /// Validate the pipeline configuration.
    pub fn validate(&self) -> Result<()> {
        if self.types.is_empty() {
            bail!("Derivation pipeline config must have at least one derivable type");
        }

        for ty in self.stages_by_type.keys() {
            if !self.types.contains(ty) {
                bail!("Stage override for disabled pipeline type {ty:?}");
            }
        }
        for stages in std::iter::once(&self.stages).chain(self.stages_by_type.values()) {
            Self::validate_stages(stages)?;
        }
        Ok(())
    }

    fn validate_stages(stages: &HashMap<MPath, DerivationPipelineStageConfig>) -> Result<()> {
        for (stage_path, config) in stages {
            if !config.partition_cut_points.is_empty() {
                if !config.dependencies.is_empty() {
                    bail!("Partitioned stage {stage_path} must not have child stages");
                }
                if config.partition_cut_points[0] == 0
                    || !config
                        .partition_cut_points
                        .windows(2)
                        .all(|pair| pair[0] < pair[1])
                {
                    bail!(
                        "Stage {stage_path} partition cut points must be strictly increasing and exclude zero"
                    );
                }
            }
            for dep in &config.dependencies {
                if !stages.contains_key(dep) {
                    bail!("Stage {stage_path:?} depends on {dep:?}, which does not exist",);
                }
            }
        }

        if !stages.contains_key(&MPath::ROOT) {
            bail!("Derivation pipeline config must have a stage at root");
        }

        for (stage_path, stage) in stages {
            for dep_path in &stage.dependencies {
                if !stage_path.is_prefix_of(dep_path)
                    || dep_path.num_components() != stage_path.num_components() + 1
                {
                    bail!(
                        "Stage {stage_path:?} depends on {dep_path:?}, but the dep path must be exactly one MPathElement deeper than the stage path",
                    );
                }
            }
        }

        let mut in_degree: HashMap<&MPath, usize> = stages.keys().map(|p| (p, 0)).collect();
        for config in stages.values() {
            for dep in &config.dependencies {
                if let Some(count) = in_degree.get_mut(dep) {
                    *count += 1;
                }
            }
        }
        for (stage_path, &count) in &in_degree {
            if count == 0 && !stage_path.is_root() {
                bail!("Stage {stage_path:?} is orphan: not depended on by any other stage",);
            }
        }

        Ok(())
    }
}

/// Config for derived data types
#[derive(Eq, Clone, Default, Debug, PartialEq)]
pub struct DerivedDataTypesConfig {
    /// The configured types.
    pub types: HashSet<DerivableType>,

    /// Types that shouldn't be derived in ephemeral bubbles.
    pub ephemeral_bubbles_disabled_types: HashSet<DerivableType>,

    /// Types read from this config but never derived (FROZEN): one missing for a
    /// commit is an error.
    pub frozen_types: HashSet<DerivableType>,

    /// Key prefixes for mappings.  These are used to generate unique
    /// mapping keys when rederiving existing derived data types.
    ///
    /// Key prefixes only apply to derived data types where the mapping
    /// is stored in the blobstore.
    ///
    /// The prefix is applied to the commit hash part of the key, i.e.
    /// `derived_root_fsnode.HASH` becomes `derived_root_fsnode.PREFIXHASH`.
    pub mapping_key_prefixes: HashMap<DerivableType, String>,

    /// The regeneration of each type derived, where it isn't 1. A regeneration
    /// keys its mappings by its mapping key prefix, or by its XDB version.
    pub regenerations: HashMap<DerivableType, u32>,

    /// Blame v2 isn't derived for files larger than this. Default:
    /// `blame::DEFAULT_BLAME_FILESIZE_LIMIT`.
    pub blame_v2_filesize_limit: Option<u64>,

    /// The same for blame v3.
    pub blame_v3_filesize_limit: Option<u64>,

    /// Whether to save committer field in commit extras when generating
    /// hg changesets.
    pub hg_set_committer_extra: bool,

    /// What `GitDeltaManifest` version should be used.
    pub git_delta_manifest_version: GitDeltaManifestVersion,

    /// Config for git delta manifest v2
    pub git_delta_manifest_v2_config: Option<GitDeltaManifestV2Config>,

    /// Config for git delta manifest v3
    pub git_delta_manifest_v3_config: Option<GitDeltaManifestV3Config>,

    /// For each Derived Data Type, what batch size should we use during derivation?
    pub derivation_batch_sizes: HashMap<DerivableType, usize>,

    /// Config for inferred copy from
    pub inferred_copy_from_config: Option<InferredCopyFromConfig>,
}

impl DerivedDataTypesConfig {
    /// The types this config derives: its types that aren't frozen.
    pub fn derived_types(&self) -> impl Iterator<Item = DerivableType> + '_ {
        self.types
            .iter()
            .copied()
            .filter(|derivable_type| !self.frozen_types.contains(derivable_type))
    }
}

/// What `GitDeltaManifest` version should be used.
#[derive(Eq, Clone, Copy, Debug, Default, PartialEq)]
pub enum GitDeltaManifestVersion {
    #[default]
    /// GitDeltaManifest v2
    V2,
    /// GitDeltaManifest v3
    V3,
}

/// Config for git delta manifest v2
#[derive(Eq, Clone, Copy, Debug, Default, PartialEq)]
pub struct GitDeltaManifestV2Config {
    /// Maximum size allowed for an inlined full object.
    pub max_inlined_object_size: usize,
    /// Maximum size allowed for an inlined delta.
    pub max_inlined_delta_size: u64,
    /// Chunk size for delta instructions.
    pub delta_chunk_size: u64,
}

/// Config for git delta manifest v3
#[derive(Eq, Clone, Copy, Debug, Default, PartialEq)]
pub struct GitDeltaManifestV3Config {
    /// Maximum size allowed for an inlined full object.
    pub max_inlined_object_size: usize,
    /// Maximum size allowed for an inlined delta.
    pub max_inlined_delta_size: u64,
    /// Chunk size for delta instructions.
    pub delta_chunk_size: u64,
    /// Chunk size for git delta manifest entry.
    pub entry_chunk_size: usize,
}

/// Config for inferred copy from
#[derive(Eq, Clone, Debug, Default, PartialEq)]
pub struct InferredCopyFromConfig {
    /// When trying to find file copies using basename, how many levels of
    /// directories from the repo root should we perform the search?
    pub dir_level_for_basename_lookup: usize,
    /// When trying to find file copies using basename, only examine up to
    /// this number of basename-matched files
    pub basename_match_max_candidates: usize,
    /// When calculating file content similarity, skip comparison if files
    /// on either side is larger than this threshold
    pub partial_match_max_file_size: u64,
    /// Maximum number of changed files to consider when inferring any forms
    /// of copy/rename
    pub max_num_changed_files: usize,
    /// List of file extensions to skip when doing partial content matching
    /// e.g. {".obj", ".bin"}
    pub partial_match_skip_file_extensions: BTreeSet<String>,
}

/// The settings of git delta manifests v2 that a regeneration leaves unset.
pub const DEFAULT_GIT_DELTA_MANIFEST_V2_CONFIG: GitDeltaManifestV2Config =
    GitDeltaManifestV2Config {
        max_inlined_object_size: 2_000,
        max_inlined_delta_size: 2_000,
        delta_chunk_size: 1_000_000,
    };

/// The settings of git delta manifests v3 that a regeneration leaves unset.
pub const DEFAULT_GIT_DELTA_MANIFEST_V3_CONFIG: GitDeltaManifestV3Config =
    GitDeltaManifestV3Config {
        max_inlined_object_size: 100_000,
        max_inlined_delta_size: 100_000,
        delta_chunk_size: 1_000_000,
        entry_chunk_size: 1_000_000,
    };

/// The settings of inferred copy-from that a regeneration leaves unset.
pub fn default_inferred_copy_from_config() -> InferredCopyFromConfig {
    InferredCopyFromConfig {
        dir_level_for_basename_lookup: 1,
        basename_match_max_candidates: 10_000,
        partial_match_max_file_size: 4 * 1024 * 1024,
        max_num_changed_files: 6_000,
        partial_match_skip_file_extensions: BTreeSet::new(),
    }
}

/// What one regeneration's config decides about its data: its type's
/// settings, with Mononoke's defaults for what it leaves unset.
#[derive(Eq, Clone, Debug, Default, PartialEq)]
pub struct RegenerationSettings {
    /// The settings of its type.
    pub type_settings: TypeSettings,
}

/// The settings of one derived data type.
#[derive(Eq, Clone, Debug, Default, PartialEq)]
pub enum TypeSettings {
    /// The type has no settings.
    #[default]
    None,
    /// Blame v2.
    BlameV2 {
        /// Files larger than this get no blame. Default:
        /// `blame::DEFAULT_BLAME_FILESIZE_LIMIT`.
        filesize_limit: Option<u64>,
    },
    /// Blame v3.
    BlameV3 {
        /// As for blame v2.
        filesize_limit: Option<u64>,
    },
    /// Hg changesets.
    HgChangesets {
        /// Whether the committer is saved in the commit extras.
        set_committer_extra: bool,
    },
    /// Git delta manifests v2.
    GitDeltaManifestV2(GitDeltaManifestV2Config),
    /// Git delta manifests v3.
    GitDeltaManifestV3(GitDeltaManifestV3Config),
    /// Inferred copy-from.
    InferredCopyFrom(InferredCopyFromConfig),
}

impl DerivedDataTypesConfig {
    /// Derives and reads `regeneration`'s type at that regeneration: its key
    /// prefix and number, and its settings from `settings`.
    pub fn use_regeneration(
        &mut self,
        regeneration: DerivedDataRegeneration,
        settings: &BTreeMap<DerivedDataRegeneration, RegenerationSettings>,
    ) {
        let derivable_type = regeneration.derivable_type();
        if regeneration.number() == 1 {
            self.mapping_key_prefixes.remove(&derivable_type);
            self.regenerations.remove(&derivable_type);
        } else {
            self.mapping_key_prefixes
                .insert(derivable_type, regeneration.key_prefix());
            self.regenerations
                .insert(derivable_type, regeneration.number());
        }
        if let Some(settings) = settings.get(&regeneration) {
            settings.apply(self);
        }
    }
}

impl RegenerationSettings {
    /// Sets in `config` what this regeneration decides.
    fn apply(&self, config: &mut DerivedDataTypesConfig) {
        match &self.type_settings {
            TypeSettings::None => {}
            TypeSettings::BlameV2 { filesize_limit } => {
                config.blame_v2_filesize_limit = *filesize_limit
            }
            TypeSettings::BlameV3 { filesize_limit } => {
                config.blame_v3_filesize_limit = *filesize_limit
            }
            TypeSettings::HgChangesets {
                set_committer_extra,
            } => config.hg_set_committer_extra = *set_committer_extra,
            TypeSettings::GitDeltaManifestV2(format) => {
                config.git_delta_manifest_v2_config = Some(*format)
            }
            TypeSettings::GitDeltaManifestV3(format) => {
                config.git_delta_manifest_v3_config = Some(*format)
            }
            TypeSettings::InferredCopyFrom(format) => {
                config.inferred_copy_from_config = Some(format.clone())
            }
        }
    }
}

/// Config for remote derivation
#[derive(Eq, Clone, Debug, PartialEq)]
pub enum RemoteDerivationConfig {
    /// Shardmanager tier for remote derivation
    ShardManagerTier(String),
    /// SMC tier for remote derivation
    SmcTier(String),
    /// host:port string for remote derivation
    HostPort(String),
}

/// Config for remote diff service
#[derive(Eq, Clone, Debug, PartialEq)]
pub enum RemoteDiffConfig {
    /// Shardmanager tier for remote diff service
    ShardManagerTier(String),
    /// SMC tier for remote diff service
    SmcTier(String),
    /// host:port string for remote diff service
    HostPort(String),
}

/// Configuration for commit rate limiting.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct CommitRateLimitConfig {
    /// Rate limit rules.
    pub rules: Vec<CommitRateLimitRuleConfig>,
    /// Optional cache configuration shared across all rules.
    pub cache_config: Option<CommitRateLimitCacheConfig>,
}

/// A single commit rate limit rule.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitRateLimitRuleConfig {
    /// Rule name.
    pub name: String,
    /// Eligibility checks (OR semantics).
    pub eligibility_checks: Vec<CommitRateLimitEligibilityCheck>,
    /// Rate limit windows (AND semantics).
    pub limits: Vec<CommitRateLimitWindow>,
    /// Directory prefixes to scope the rule.
    pub directories: Vec<String>,
    /// Whether to enforce per-author.
    pub per_user: bool,
}

/// Eligibility check for commit rate limiting.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum CommitRateLimitEligibilityCheck {
    /// Matches commits whose message contains the given tag string (case-sensitive).
    CommitMessageTag(String),
    /// Matches commits with the given key in hg_extra.
    HgExtra(String),
    /// Always passes.
    AlwaysPass,
}

/// A rate limit window.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitRateLimitWindow {
    /// Window duration in seconds.
    pub window_secs: u64,
    /// Maximum commits allowed in the window.
    pub max_commits: u64,
}

/// Cache configuration for commit rate limiting.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitRateLimitCacheConfig {
    /// Maximum entries in the cache.
    pub max_entries: u64,
    /// TTL for cache entries in seconds.
    pub ttl_secs: u64,
}

impl RepoConfig {
    /// Returns the address of the primary metadata database, or None if there is none.
    pub fn production_metadata_db_address(&self) -> Option<&str> {
        self.storage_config.metadata.production_address()
    }
}

#[derive(Eq, Copy, Clone, Debug, Default, PartialEq, Deserialize)]
/// Should the redaction verification be enabled?
pub enum Redaction {
    /// Redacted files cannot be accessed
    #[default]
    Enabled,
    /// All the files can be fetched
    Disabled,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
/// Is the repo read-only?
pub enum RepoReadOnly {
    /// This repo is read-only and should not accept pushes or other writes
    ReadOnly(String),
    /// This repo should accept writes.
    #[default]
    ReadWrite,
}

impl RepoReadOnly {
    /// Returns true if the repo is read-only
    pub fn is_read_only(&self) -> bool {
        match self {
            RepoReadOnly::ReadOnly(_) => true,
            RepoReadOnly::ReadWrite => false,
        }
    }
}

/// Configuration of warming up the Mononoke cache. This warmup happens on startup
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CacheWarmupParams {
    /// Bookmark to warmup cache for at the startup. If not set then the cache will be cold.
    pub bookmark: BookmarkKey,
    /// Max number to fetch during commit warmup. If not set in the config, then set to a default
    /// value.
    pub commit_limit: usize,
}

/// Configuration for the hook manager
#[derive(Debug, Clone, Eq, PartialEq, Deserialize, Default)]
pub struct HookManagerParams {
    /// Whether to disable the acl checker or not (intended for testing purposes)
    pub disable_acl_checker: bool,
    /// Whether to log admin bypasses.
    pub all_hooks_bypassed: bool,
    /// Scuba table for bypassed commits logging.
    pub bypassed_commits_scuba_table: Option<String>,
}

/// Configuration might be done for a single bookmark or for all bookmarks matching a regex
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum BookmarkOrRegex {
    /// Matches a single bookmark
    Bookmark(BookmarkKey),
    /// Matches bookmarks with a regex
    Regex(ComparableRegex),
    /// Matches bookmarks that do NOT match a regex
    InverseRegex(ComparableRegex),
    /// Matches the bookmarks of a bookmark rule
    Rule(BookmarkRuleMatcher),
}

impl BookmarkOrRegex {
    /// Checks whether a given Bookmark matches this bookmark or regex
    pub fn matches(&self, bookmark: &BookmarkKey) -> bool {
        match self {
            BookmarkOrRegex::Bookmark(bm) => bm.eq(bookmark),
            BookmarkOrRegex::Regex(re) => re.is_match(&bookmark.to_string()),
            BookmarkOrRegex::InverseRegex(re) => !re.is_match(&bookmark.to_string()),
            BookmarkOrRegex::Rule(rule) => rule.matches(bookmark),
        }
    }
}

/// A bookmark name, or a regex that matches whole names.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum BookmarkPattern {
    /// Matches a single bookmark
    Name(BookmarkKey),
    /// Matches the bookmarks whose whole name matches the regex
    Regex(ComparableRegex),
}

impl BookmarkPattern {
    /// A pattern for the bookmarks whose whole name matches `regex`.
    pub fn full_match_regex(regex: &str) -> Result<Self> {
        Ok(Self::Regex(ComparableRegex::new(format!("^(?:{regex})$"))?))
    }

    /// Whether `bookmark` matches the pattern.
    pub fn matches(&self, bookmark: &BookmarkKey) -> bool {
        match self {
            Self::Name(name) => name == bookmark,
            Self::Regex(regex) => regex.is_match(bookmark.as_str()),
        }
    }
}

/// The bookmarks a bookmark rule applies to: those that match any of
/// `includes` and none of `excludes`.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct BookmarkRuleMatcher {
    /// A bookmark must match one of these.
    pub includes: Vec<BookmarkPattern>,
    /// A bookmark must match none of these.
    pub excludes: Vec<BookmarkPattern>,
}

impl BookmarkRuleMatcher {
    /// Whether the rule applies to `bookmark`.
    pub fn matches(&self, bookmark: &BookmarkKey) -> bool {
        self.includes
            .iter()
            .any(|pattern| pattern.matches(bookmark))
            && !self
                .excludes
                .iter()
                .any(|pattern| pattern.matches(bookmark))
    }
}

impl From<BookmarkKey> for BookmarkOrRegex {
    fn from(b: BookmarkKey) -> Self {
        BookmarkOrRegex::Bookmark(b)
    }
}

impl From<ComparableRegex> for BookmarkOrRegex {
    fn from(r: ComparableRegex) -> Self {
        BookmarkOrRegex::Regex(r)
    }
}

/// Configuration for a bookmark
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct BookmarkParams {
    /// The bookmark
    pub bookmark: BookmarkOrRegex,
    /// The hooks active for the bookmark
    pub hooks: Vec<String>,
    /// Are non fast forward moves blocked for this bookmark
    pub only_fast_forward: bool,
    /// Whether to rewrite dates for pushrebased commits or not
    pub rewrite_dates: Option<bool>,
    /// Only users matching this pattern or hipster group will be allowed to
    /// move this bookmark
    pub allowed_users: Option<ComparableRegex>,
    /// Only users matching this pattern or hipster group will be allowed to
    /// move this bookmark
    pub allowed_hipster_group: Option<String>,
    /// Ensure that given bookmark(s) are ancestors of `ensure_ancestors_of`
    /// bookmark. That also implies that it's not longer possible to
    /// pushrebase to these bookmarks.
    pub ensure_ancestor_of: Option<BookmarkKey>,
}

/// The type of the hook
#[derive(Debug, Clone, Eq, PartialEq, Deserialize)]
pub enum HookType {
    /// A hook that runs on the whole changeset
    PerChangeset,
    /// A hook that runs on a file in a changeset
    PerAddedOrModifiedFile,
}

impl FromStr for HookType {
    type Err = Error;

    fn from_str(string: &str) -> Result<Self, Self::Err> {
        match string {
            "PerChangeset" => Ok(HookType::PerChangeset),
            "PerAddedOrModifiedFile" => Ok(HookType::PerAddedOrModifiedFile),
            _ => Err(anyhow!("Unable to parse {} as {}", string, "HookType")),
        }
    }
}

/// Who may use a hook bypass condition.
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq)]
pub enum HookBypassActor {
    /// Pushes that are not made by an agent.
    #[default]
    Human,
    /// Pushes made by an agent.
    Agent,
    /// Any push.
    Any,
}

impl HookBypassActor {
    /// Whether a push, made by an agent or not, may use the condition.
    pub fn allows(self, is_agent: bool) -> bool {
        match self {
            Self::Human => !is_agent,
            Self::Agent => is_agent,
            Self::Any => true,
        }
    }
}

/// One way to bypass a hook. The condition matches a push when every
/// requirement it sets is met, and sets at least one of `commit_message`,
/// `pushvar`, `permission_group` and `identities`.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct HookBypassCondition {
    /// String that must appear in the commit message.
    pub commit_message: Option<String>,
    /// Pushvar name and value that the push must set.
    pub pushvar: Option<(String, String)>,
    /// AMP group whose members may use the condition. Membership is checked
    /// for the commit's author, or for the pusher when the author has no
    /// usable identity; with
    /// `scm/mononoke:check_hook_bypass_permission_group_with_client_identities`
    /// the pusher's membership is accepted too.
    pub permission_group: Option<String>,
    /// Identities, one of which the pusher's own identities must include.
    /// Unlike `permission_group`, this never considers the commit's author.
    /// Empty means no requirement.
    pub identities: Vec<MononokeIdentity>,
    /// Whether humans, agents or both may use the condition.
    pub actor: HookBypassActor,
}

impl HookBypassCondition {
    /// A condition that requires `marker` in the commit message.
    pub fn commit_message(marker: impl Into<String>) -> Self {
        Self {
            commit_message: Some(marker.into()),
            ..Default::default()
        }
    }

    /// A condition that requires the pushvar `name` set to `value`.
    pub fn pushvar(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            pushvar: Some((name.into(), value.into())),
            ..Default::default()
        }
    }

    /// A condition that requires membership of `group`.
    pub fn permission_group(group: impl Into<String>) -> Self {
        Self {
            permission_group: Some(group.into()),
            ..Default::default()
        }
    }

    /// A condition that requires one of `identities`.
    pub fn identities(identities: impl IntoIterator<Item = MononokeIdentity>) -> Self {
        Self {
            identities: identities.into_iter().collect(),
            ..Default::default()
        }
    }

    /// Also require membership of `group`.
    pub fn with_permission_group(mut self, group: impl Into<String>) -> Self {
        self.permission_group = Some(group.into());
        self
    }

    /// Restrict the condition to `actor`.
    pub fn with_actor(mut self, actor: HookBypassActor) -> Self {
        self.actor = actor;
        self
    }

    /// Whether the condition sets none of the requirements that identify who
    /// may bypass. Such a condition is invalid.
    pub fn is_empty(&self) -> bool {
        self.commit_message.is_none()
            && self.pushvar.is_none()
            && self.permission_group.is_none()
            && self.identities.is_empty()
    }
}

/// Configs that are being passed to the hook during runtime
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct HookConfig {
    /// Ways to bypass the hook. The hook is bypassed when any of them matches.
    pub bypasses: Vec<HookBypassCondition>,
    /// Configuration options (in JSON format)
    pub options: Option<String>,
    /// Whether this hook is log-only
    pub log_only: bool,
    /// Whether the other hooks only check changesets this hook accepts. It
    /// runs before them, and when it rejects a changeset and is not log-only,
    /// they skip that changeset.
    pub prerequisite: bool,
    /// The hook's name, as configured.
    pub name: String,
    /// Replacement text for the hook's messages, keyed by message name
    pub messages: HashMap<String, String>,

    // Deprecated config options
    /// Map of config to it's value. Values here are strings
    pub strings: HashMap<String, String>,
    /// **Warning:** this being deprecated, please use ints_64 instead. Map of config to it's value. Values here are 32bit integers
    pub ints: HashMap<String, i32>,
    /// Map of config to it's value. Values here are 64bit integers
    pub ints_64: HashMap<String, i64>,
    /// Map of config to it's value. Values here are lists of strings
    pub string_lists: HashMap<String, Vec<String>>,
    /// **Warning:** this being deprecated, please use int_64_lists. Map of config to it's value. Values here are lists of 32bit integers
    pub int_lists: HashMap<String, Vec<i32>>,
    /// Map of config to it's value. Values here are lists of 64bit integers
    pub int_64_lists: HashMap<String, Vec<i64>>,
}

impl HookConfig {
    /// Parse hook config options into a deserializable struct.
    pub fn parse_options<'a, T: serde::Deserialize<'a>>(&'a self) -> Result<T> {
        let options = self
            .options
            .as_ref()
            .ok_or_else(|| anyhow!("Missing hook options"))?;
        serde_json::from_str(options).context("Invalid hook config")
    }
}

/// Configuration for a hook
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct HookParams {
    /// The name of the hook
    pub name: String,
    /// The name of the hook implementation
    pub implementation: String,
    /// Configs that should be passed to hook
    pub config: HookConfig,
}

/// Push configuration options
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PushParams {
    /// Whether normal non-pushrebase pushes are allowed
    pub pure_push_allowed: bool,
    /// Limit of commits in a single unbundle
    pub unbundle_commit_limit: Option<u64>,
}

impl Default for PushParams {
    fn default() -> Self {
        PushParams {
            pure_push_allowed: true,
            unbundle_commit_limit: None,
        }
    }
}

/// Flags for the pushrebase inner loop
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PushrebaseFlags {
    /// Update dates of rebased commits
    pub rewritedates: bool,
    /// How far will we go from bookmark to find rebase root
    pub recursion_limit: Option<usize>,
    /// Forbid rebases when root is not a p1 of the rebase set.
    pub forbid_p2_root_rebases: bool,
    /// Whether to do chasefolding check during pushrebase
    pub casefolding_check: bool,
    /// Whether to do chasefolding check during pushrebase
    pub casefolding_check_excluded_paths: PrefixTrie,
    /// How many commits are allowed to not have filenodes generated.
    pub not_generated_filenodes_limit: u64,
    /// Which bookmark to track in ODS
    pub monitoring_bookmark: Option<String>,
    /// Path prefixes excluded from merge resolution during pushrebase.
    /// Files under these prefixes will not be auto-merged; conflicts on
    /// them will be rejected as before so downstream checks (e.g. Hack
    /// type-checking in CI land) still trigger.
    pub merge_resolution_excluded_path_prefixes: PrefixTrie,
    /// Path prefixes under which a merge-resolution conflict resolves to the
    /// pushed side instead of rejecting the pushrebase (see
    /// `RawPushrebaseParams.merge_resolution_take_incoming_prefixes`).
    /// Checked after `merge_resolution_excluded_path_prefixes`; gated by the
    /// `pushrebase_take_incoming_enabled` JustKnob. Empty everywhere by
    /// default, in which case merge resolution is unchanged.
    ///
    /// Deprecated in favour of the caller asking per request
    /// (`merge_resolution_take_incoming`); kept while the prebuilt ingestion
    /// jobs move to the pushvar.
    pub merge_resolution_take_incoming_prefixes: PrefixTrie,
    /// Per-request: the caller asked for every content conflict in this push
    /// to resolve to the pushed side (`MERGE_TAKE_INCOMING_PUSHVAR_KEY`), the
    /// way `git rebase -X theirs` would on a checkout. Gated by the
    /// `pushrebase_take_incoming_enabled` JustKnob per repo. Request-scoped,
    /// never loaded from configerator (mirrors `merge_resolution_override`).
    pub merge_resolution_take_incoming: bool,
    /// Per-request override for `pushrebase_enable_merge_resolution`.
    /// `UseJk` defers to the JustKnob; `ForceOn`/`ForceOff` wins. Request-scoped,
    /// never loaded from configerator — set on a cloned `PushrebaseFlags`
    /// before the pushrebase call (mirrors `rewritedates`).
    pub merge_resolution_override: MergeResolutionOverride,
    /// Per-request Sandcastle land instance id (`LAND_INSTANCE_ID` pushvar); stamped on Scuba to group a land's attempts. Observability only.
    pub land_instance_id: Option<String>,
    /// Per-request Phabricator diff FBID (`PHAB_DIFF_ID` pushvar); stamped on Scuba for per-diff attribution (join key back to Landcastle/Phabricator datasets). Observability only.
    pub phab_diff_id: Option<String>,
    /// Per-request (`MAINLINE_PARENT_FIRST` pushvar). The mainline parent of
    /// a rebased merge is the parent that leads to the destination bookmark:
    /// the one through which it descends from the rebase root. With this
    /// flag, pushrebase makes it the merge's first parent, so the bookmark's
    /// first-parent history stays linear, and marks a merge whose parents it
    /// reorders with pushrebase's `PARENTS_SWAPPED_EXTRA`. A rebase root that
    /// is not a first parent is then allowed despite `forbid_p2_root_rebases`.
    pub mainline_parent_first: bool,
}

/// Pushvar key for the Sandcastle land instance id (see `PushrebaseFlags::land_instance_id`).
pub const LAND_INSTANCE_ID_PUSHVAR_KEY: &str = "LAND_INSTANCE_ID";

/// Pushvar key for the Phabricator diff FBID (see `PushrebaseFlags::phab_diff_id`).
pub const PHAB_DIFF_ID_PUSHVAR_KEY: &str = "PHAB_DIFF_ID";

/// Pushvar key for the caller's take-incoming request (see
/// `PushrebaseFlags::merge_resolution_take_incoming`). Spelled as a git push
/// header so a direct `git push` sets it with
/// `-c http.extraHeader='x-git-merge-take-incoming: true'`; Landcastle sends
/// the same key for a tagged diff.
pub const MERGE_TAKE_INCOMING_PUSHVAR_KEY: &str = "x-git-merge-take-incoming";

/// Whether a pushvar value asks for take-incoming: `"true"` or `"1"`,
/// case-insensitive. Missing, empty or anything else is a no.
pub fn merge_take_incoming_from_pushvar_value(raw: Option<&[u8]>) -> bool {
    matches!(
        raw.map(<[u8]>::to_ascii_lowercase).as_deref(),
        Some(b"true" | b"1")
    )
}

/// Pushvar key that sets `PushrebaseFlags::mainline_parent_first`
/// when its value is `true` or `1`.
pub const MAINLINE_PARENT_FIRST_PUSHVAR_KEY: &str = "MAINLINE_PARENT_FIRST";

/// Per-request override for the `pushrebase_enable_merge_resolution` JustKnob.
///
/// `UseJk` (the default) consults the JK as before. `ForceOn`/`ForceOff`
/// wins over the JK. This is the permanent per-land control surface for
/// merge resolution:
/// - `rebase_stack_onto` honors whatever the caller sets; the
///   multi-repo-land manifest-land path built on it gates that on
///   `scm/mononoke:sslv2_merge_resolution_enabled`;
/// - the author-facing opt-out (`@no-merge-resolution` pragma ->
///   Landcastle sends the pushvar as `"false"`) is tracked in T285699818,
///   and exposure through checkout-less land APIs in T285699837.
///
/// Batched pushrebase does not honor the per-request override.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum MergeResolutionOverride {
    /// Defer to the `pushrebase_enable_merge_resolution` JustKnob (default).
    #[default]
    UseJk,
    /// Force merge resolution ON for this request, regardless of the JK.
    ForceOn,
    /// Force merge resolution OFF for this request, regardless of the JK.
    ForceOff,
}

impl MergeResolutionOverride {
    /// Pushvar key consulted by `from_pushvar_value`. All push surfaces
    /// (SLAPI Land, SCS RepoLandStack, bundle2 unbundle) read this same
    /// key so callers (Sandcastle, etc.) set it once regardless of path.
    pub const PUSHVAR_KEY: &'static str = "MERGE_RESOLUTION_OVERRIDE";

    /// Parse the pushvar value (already looked up from the pushvar map
    /// by the caller — kept generic over `&[u8]` to avoid pulling
    /// `bytes` into `metaconfig_types`). Accepts `"true"`/`"1"` -> `ForceOn`,
    /// `"false"`/`"0"` -> `ForceOff` (case-insensitive). Anything else
    /// — missing, empty, malformed — returns `UseJk` so callers without
    /// an opinion fall through to the JK as before.
    pub fn from_pushvar_value(raw: Option<&[u8]>) -> Self {
        match raw.map(<[u8]>::to_ascii_lowercase).as_deref() {
            Some(b"true" | b"1") => Self::ForceOn,
            Some(b"false" | b"0") => Self::ForceOff,
            _ => Self::UseJk,
        }
    }
}

#[cfg(test)]
mod multi_repo_land_tests;

#[cfg(test)]
mod merge_resolution_override_tests {
    use mononoke_macros::mononoke;

    use super::MergeResolutionOverride;

    #[mononoke::test]
    fn from_pushvar_value_recognizes_truthy() {
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"true")),
            MergeResolutionOverride::ForceOn,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"TRUE")),
            MergeResolutionOverride::ForceOn,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"True")),
            MergeResolutionOverride::ForceOn,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"1")),
            MergeResolutionOverride::ForceOn,
        );
    }

    #[mononoke::test]
    fn from_pushvar_value_recognizes_falsy() {
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"false")),
            MergeResolutionOverride::ForceOff,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"FALSE")),
            MergeResolutionOverride::ForceOff,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"0")),
            MergeResolutionOverride::ForceOff,
        );
    }

    #[mononoke::test]
    fn from_pushvar_value_defaults_to_use_jk() {
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(None),
            MergeResolutionOverride::UseJk,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"")),
            MergeResolutionOverride::UseJk,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"yes")),
            MergeResolutionOverride::UseJk,
        );
        assert_eq!(
            MergeResolutionOverride::from_pushvar_value(Some(b"\xff\xfe")),
            MergeResolutionOverride::UseJk,
        );
    }
}

impl Default for PushrebaseFlags {
    fn default() -> Self {
        PushrebaseFlags {
            rewritedates: true,
            recursion_limit: Some(16384), // this number is fairly arbitrary
            forbid_p2_root_rebases: true,
            casefolding_check: true,
            casefolding_check_excluded_paths: PrefixTrie::new(),
            not_generated_filenodes_limit: 500,
            monitoring_bookmark: None,
            merge_resolution_excluded_path_prefixes: PrefixTrie::new(),
            merge_resolution_take_incoming_prefixes: PrefixTrie::new(),
            merge_resolution_take_incoming: false,
            merge_resolution_override: MergeResolutionOverride::UseJk,
            land_instance_id: None,
            phab_diff_id: None,
            mainline_parent_first: false,
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// Either an SMC tier or a host/port pair
pub enum Address {
    /// An SMC tier
    Tier(String),
    /// A host:port string
    HostPort(String),
}

#[derive(Debug, Clone, Eq, PartialEq)]
/// How to do pushrebase on Mononoke
pub enum PushrebaseRemoteMode {
    /// Do pushrebase in the same process
    Local,
    /// Call LandService and do pushrebase remotely, forwarding errors
    RemoteLandService(Address),
    /// Call LandService and do pushrebase remotely, retrying errors locally
    RemoteLandServiceWithLocalFallback(Address),
}

/// Globalrev configuration
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct GlobalrevConfig {
    /// On which bookmark to assign globalrevs
    pub publishing_bookmark: BookmarkKey,
    /// Present if this is a large repo and globalrevs go to a particular small repo.
    /// Contains the id of the small repo with globalrevs.
    pub globalrevs_small_repo_id: Option<RepositoryId>,
}

/// Pushrebase configuration options
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PushrebaseParams {
    /// Pushrebase processing flags
    pub flags: PushrebaseFlags,
    /// Block merge commits
    pub block_merges: bool,
    /// Whether to do emit obsmarkers after pushrebase
    pub emit_obsmarkers: bool,
    /// Globalrev configuration
    pub globalrev_config: Option<GlobalrevConfig>,
    /// Whether Git Mapping should be populated from extras
    pub populate_git_mapping: bool,
    /// For the case when one repo is linked to another (a.k.a. megarepo)
    /// there's a special commit extra that allows changing the mapping
    /// used to rewrite a commit from one repo to another.
    /// Normally pushes of a commit like this are not allowed unless
    /// this option is set to false.
    pub allow_change_xrepo_mapping_extra: bool,
    /// How to do pushrebase on Mononoke
    pub remote_mode: PushrebaseRemoteMode,
}

impl Default for PushrebaseParams {
    fn default() -> Self {
        PushrebaseParams {
            flags: PushrebaseFlags::default(),
            block_merges: false,
            emit_obsmarkers: false,
            globalrev_config: None,
            populate_git_mapping: false,
            allow_change_xrepo_mapping_extra: false,
            remote_mode: PushrebaseRemoteMode::Local,
        }
    }
}

/// LFS configuration options
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct LfsParams {
    /// threshold in bytes, If None, Lfs is disabled
    pub threshold: Option<u64>,
    /// What percentage of clients should receive lfs pointers
    pub rollout_percentage: u32,
    /// Whether to use upstream LFS server
    pub use_upstream_lfs_server: bool,
}

/// Id used to discriminate different underlying blobstore instances
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd, Deserialize)]
#[derive(From, Into, mysql::OptTryFromRowField)]
pub struct BlobstoreId(u64);
sql::proxy_conv_ir!(BlobstoreId, u64);

impl BlobstoreId {
    /// Construct blobstore from integer
    pub fn new(id: u64) -> Self {
        BlobstoreId(id)
    }
}

impl fmt::Display for BlobstoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<BlobstoreId> for ScubaValue {
    fn from(blobstore_id: BlobstoreId) -> Self {
        ScubaValue::from(blobstore_id.0 as i64)
    }
}

/// Id used to identify storage configuration for a multiplexed blobstore.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Ord, PartialOrd)]
#[derive(From, Into, mysql::OptTryFromRowField)]
pub struct MultiplexId(i32);
sql::proxy_conv_ir!(MultiplexId, i32);

impl MultiplexId {
    /// Construct a MultiplexId from an i32.
    pub fn new(id: i32) -> Self {
        Self(id)
    }
}

impl fmt::Display for MultiplexId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<MultiplexId> for ScubaValue {
    fn from(multiplex_id: MultiplexId) -> Self {
        ScubaValue::from(multiplex_id.0)
    }
}

/// Define storage needed for repo.
/// Storage consists of a blobstore and some kind of SQL DB for metadata. The configurations
/// can be broadly classified as "local" and "remote". "Local" is primarily for testing, and is
/// only suitable for single hosts. "Remote" is durable storage which can be shared by multiple
/// BlobRepo instances on different hosts.
#[derive(Debug, Default, Clone, Eq, PartialEq, Hash)]
pub struct StorageConfig {
    /// Blobstores. If the blobstore has a BlobstoreId then it can be used as a component of
    /// a Multiplexed blobstore.
    pub blobstore: BlobConfig,
    /// Metadata database
    pub metadata: MetadataDatabaseConfig,
    /// Blobstore for ephemeral changesets and snapshots.  If omitted
    /// then this repo cannot store ephemeral changesets or snapshots.
    pub ephemeral_blobstore: Option<EphemeralBlobstoreConfig>,
    /// Storage for ephemeral commits. If omitted then this repo cannot
    /// store ephemeral commits.
    pub ephemeral_commits: Option<EphemeralCommitsConfig>,
    /// Mutable blobstore, for storing mutable data.
    pub mutable_blobstore: BlobConfig,
}

/// Whether we should read from this blobstore normally in a Multiplex,
/// or only read from it in Scrub or when it's our last chance to find the blob
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Hash)]
pub enum MultiplexedStoreType {
    /// Normal operation, no special treatment
    Normal,
    /// Writes go here as per normal, but it doesn't count towards quota, and is never read from.
    WriteOnly,
}

/// What format should data be in either Raw or a compressed form with compression options like level
#[derive(Debug, Clone, Copy, Default, Eq, PartialEq, Deserialize, Hash)]
pub enum PackFormat {
    /// Uncompressed data is written by put
    #[default]
    Raw,
    /// Data will be compressed and written in compressed form if its smaller than Raw
    ZstdIndividual(i32),
}

/// Configuration for packblob
#[derive(Debug, Clone, Copy, Eq, PartialEq, Deserialize, Hash)]
pub struct PackConfig {
    /// What format should put write in, either Raw or a compressed form.
    pub put_format: PackFormat,
}

/// Configuration for a blobstore
#[derive(Debug, Clone, Default, Eq, PartialEq, Hash)]
pub enum BlobConfig {
    /// Administratively disabled blobstore
    #[default]
    Disabled,
    /// Blob repository with path pointing to on-disk files with data. Blobs are stored in
    /// separate files.
    /// NOTE: this is read-only and for development/testing only. Production uses will break things.
    Files {
        /// Path to directory containing files
        path: PathBuf,
    },
    /// Blob repository with path pointing to on-disk files with data. The files are stored in a
    /// Sqlite database
    Sqlite {
        /// Path to SQLite DB
        path: PathBuf,
    },
    /// Store in a manifold bucket
    Manifold {
        /// Bucket of the backing Manifold blobstore to connect to
        bucket: String,
        /// Prefix to be prepended to all the keys. In prod it should be ""
        prefix: String,
    },
    /// Store in a sharded Mysql
    Mysql {
        /// The remote database config
        remote: ShardableRemoteDatabaseConfig,
    },
    /// Multiplex across multiple blobstores for redundancy based on a WAL approach
    MultiplexedWal {
        /// A unique ID that identifies this multiplex configuration
        multiplex_id: MultiplexId,
        /// Set of blobstores being multiplexed over
        blobstores: Vec<(BlobstoreId, MultiplexedStoreType, BlobConfig)>,
        /// The number of writes that must succeed for the multiplex `put` to succeed
        write_quorum: usize,
        /// DB config to use for the WAL
        queue_db: ShardedDatabaseConfig,
        /// A scuba table to log stats per inner blobstore
        inner_blobstores_scuba_table: Option<String>,
        /// A scuba table to log status for the multiplexed blobstore
        multiplex_scuba_table: Option<String>,
        /// Used for both scuba tables. Write queries and read failures are not sampled.
        scuba_sample_rate: NonZeroU64,
    },
    /// Store in a manifold bucket, but every object will have an expiration
    ManifoldWithTtl {
        /// Bucket of the backing Manifold blobstore to connect to
        bucket: String,
        /// Prefix to be prepended to all the keys. In prod it should be ""
        prefix: String,
        /// TTL for each object we put in Manifold
        ttl: Duration,
    },
    /// A logging blobstore that wraps another blobstore
    Logging {
        /// The config for the blobstore that is wrapped.
        blobconfig: Box<BlobConfig>,
        /// The scuba table to log requests to.
        scuba_table: Option<String>,
        /// 1 in scuba_sample_rate samples will be logged.
        scuba_sample_rate: NonZeroU64,
    },
    /// An optionally-packing blobstore that wraps another blobstore
    Pack {
        /// The config for the blobstore that is wrapped.
        blobconfig: Box<BlobConfig>,
        /// Optional configuration for setting things like default compression levels
        pack_config: Option<PackConfig>,
    },
    /// Store in an AWS S3 bucket
    AwsS3 {
        /// Bucket to connect to
        bucket: String,
        /// AWS Region
        region: Region,
        /// Limit the number of concurrent operations to S3 blobstore.
        num_concurrent_operations: Option<usize>,
    },
}

impl BlobConfig {
    /// Return true if the blobstore is strictly local. Multiplexed blobstores are local iff
    /// all their components are.
    pub fn is_local(&self) -> bool {
        use BlobConfig::*;

        match self {
            Disabled | Files { .. } | Sqlite { .. } => true,
            Manifold { .. } | Mysql { .. } | ManifoldWithTtl { .. } | AwsS3 { .. } => false,
            MultiplexedWal { blobstores, .. } => blobstores
                .iter()
                .map(|(_, _, config)| config)
                .all(BlobConfig::is_local),
            Logging { blobconfig, .. } => blobconfig.is_local(),
            Pack { blobconfig, .. } => blobconfig.is_local(),
        }
    }

    /// If this blobstore performs sampling, update the sampling ratio.
    pub fn apply_sampling_multiplier(&mut self, multiplier: NonZeroU64) {
        match self {
            Self::MultiplexedWal {
                scuba_sample_rate, ..
            }
            | Self::Logging {
                scuba_sample_rate, ..
            } => {
                // NOTE: We unwrap here because we're multiplying two non zero numbers.
                *scuba_sample_rate =
                    NonZeroU64::new(scuba_sample_rate.get() * multiplier.get()).unwrap()
            }
            _ => {}
        }
    }
}

/// Configuration for a local SQLite database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct LocalDatabaseConfig {
    /// Path to the directory containing the SQLite databases
    pub path: PathBuf,
}

/// Configuration for a remote MySQL database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct RemoteDatabaseConfig {
    /// SQL database to connect to
    pub db_address: String,
}

/// Configuration for a remote OSS MySQL database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct OssRemoteDatabaseConfig {
    /// Host to connect to
    pub host: String,
    /// Port to connect to
    pub port: i16,
    /// Name of the database
    pub database: String,
    /// Name of the user secret
    pub user_secret: String,
    /// Name of the password secret
    pub password_secret: String,
}

/// Configuration for a sharded remote MySQL database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct ShardedRemoteDatabaseConfig {
    /// SQL database shard map to connect to
    pub shard_map: String,
    /// Number of shards to distribute data across.
    pub shard_num: NonZeroUsize,
}

/// Configuration for a potentially sharded remote MySQL database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum ShardableRemoteDatabaseConfig {
    /// Database is not sharded.
    Unsharded(RemoteDatabaseConfig),
    /// Database is sharded.
    Sharded(ShardedRemoteDatabaseConfig),
}

/// Configuration for a single database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum DatabaseConfig {
    /// Local SQLite database
    Local(LocalDatabaseConfig),
    /// Remote MySQL database
    Remote(RemoteDatabaseConfig),
}

impl DatabaseConfig {
    /// The address of this database, if this is a remote database.
    pub fn remote_address(&self) -> Option<String> {
        match self {
            Self::Remote(remote) => Some(remote.db_address.clone()),
            Self::Local(_) => None,
        }
    }
}

/// Configuration for a sharded database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum ShardedDatabaseConfig {
    /// Local SQLite database
    Local(LocalDatabaseConfig),
    /// Remote MySQL sharded database
    Sharded(ShardedRemoteDatabaseConfig),
    /// Remote MySQL unsharded database (only for testing purposes)
    Unsharded(RemoteDatabaseConfig),
}

/// Configuration for the Metadata database when it is remote.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct RemoteMetadataDatabaseConfig {
    /// Database for the production metadata.
    pub production: RemoteDatabaseConfig,
    /// Database for the commit_graph metadata.
    pub commit_graph: RemoteDatabaseConfig,
    /// Database for the bookmarks metadata.
    pub bookmarks: RemoteDatabaseConfig,
    /// Database for the bonsai_hg_mapping metadata.
    pub bonsai_hg_mapping: RemoteDatabaseConfig,
    /// Database for possibly sharded filenodes.
    pub filenodes: ShardableRemoteDatabaseConfig,
    /// Database for commit mutation metadata.
    pub mutation: RemoteDatabaseConfig,
    /// Database for sparse profiles sizes.
    pub sparse_profiles: RemoteDatabaseConfig,
    /// Database for bonsai blob mapping
    pub bonsai_blob_mapping: Option<ShardableRemoteDatabaseConfig>,
    /// Database for deletion log
    pub deletion_log: Option<RemoteDatabaseConfig>,
    /// Database for commit cloud info
    pub commit_cloud: Option<RemoteDatabaseConfig>,
    /// Database for commit git bundle uri metadata
    pub git_bundle_metadata: Option<RemoteDatabaseConfig>,
    /// Database for repo metadata logger checkpointing
    pub repo_metadata: Option<RemoteDatabaseConfig>,
    /// Database for restricted paths manifest ids storage
    pub restricted_paths: Option<RemoteDatabaseConfig>,
    /// Database for commit derived data mapping
    pub commit_derived_data_mapping: Option<ShardableRemoteDatabaseConfig>,
    /// Database for repo-manifest membership routing (repo_manifest_mapping)
    pub repo_manifest_mapping: Option<RemoteDatabaseConfig>,
}

/// Configuration for the Metadata database when it is remote.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct OssRemoteMetadataDatabaseConfig {
    /// Database for the production metadata.
    pub production: OssRemoteDatabaseConfig,
    /// Database for the commit_graph metadata.
    pub commit_graph: OssRemoteDatabaseConfig,
    /// Database for the bookmarks metadata.
    pub bookmarks: OssRemoteDatabaseConfig,
    /// Database for the bonsai_hg_mapping metadata.
    pub bonsai_hg_mapping: OssRemoteDatabaseConfig,
    /// Database for possibly sharded filenodes.
    pub filenodes: OssRemoteDatabaseConfig,
    /// Database for commit mutation metadata.
    pub mutation: OssRemoteDatabaseConfig,
    /// Database for sparse profiles sizes.
    pub sparse_profiles: OssRemoteDatabaseConfig,
    /// Database for bonsai blob mapping
    pub bonsai_blob_mapping: Option<OssRemoteDatabaseConfig>,
    /// Database for deletion log
    pub deletion_log: Option<OssRemoteDatabaseConfig>,
    /// Database for commit derived data mapping
    pub commit_derived_data_mapping: Option<OssRemoteDatabaseConfig>,
}

/// Configuration for the Metadata database
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum MetadataDatabaseConfig {
    /// Local SQLite database
    Local(LocalDatabaseConfig),
    /// Remote MySQL databases
    Remote(RemoteMetadataDatabaseConfig),
    /// OSS Remote MySQL Databases
    OssRemote(OssRemoteMetadataDatabaseConfig),
}

impl Default for MetadataDatabaseConfig {
    fn default() -> Self {
        MetadataDatabaseConfig::Local(LocalDatabaseConfig {
            path: PathBuf::default(),
        })
    }
}

impl MetadataDatabaseConfig {
    /// Whether this is a local on-disk database.
    pub fn is_local(&self) -> bool {
        match self {
            MetadataDatabaseConfig::Local(_) => true,
            MetadataDatabaseConfig::Remote(_) => false,
            MetadataDatabaseConfig::OssRemote(_) => false,
        }
    }

    /// The address of the production metadata database, if this is a remote metadata database.
    pub fn production_address(&self) -> Option<&str> {
        match self {
            MetadataDatabaseConfig::Remote(remote) => Some(&remote.production.db_address),
            MetadataDatabaseConfig::OssRemote(_) => None,
            MetadataDatabaseConfig::Local(_) => None,
        }
    }
}

/// Enum configuration representing the possible modes
/// of deletion for expired bubbles.
#[derive(Debug, Copy, Clone, Default, Eq, PartialEq, Hash)]
pub enum BubbleDeletionMode {
    /// No marking or deletion
    #[default]
    Disabled,
    /// Mark bubbles as expired but don't delete them
    MarkOnly,
    /// Mark bubbles as expired and delete them
    MarkAndDelete,
}

/// Configuration for the ephemeral blobstore, which stores
/// blobs for ephemeral changesets and snapshots.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct EphemeralBlobstoreConfig {
    /// The configuration of the blobstore where ephemeral blobs
    /// are stored.
    pub blobstore: BlobConfig,

    /// Configuration of the database where metadata for the
    /// ephemeral blobstore (e.g. bubble expiration) is stored.
    pub metadata: DatabaseConfig,

    /// Initial lifespan for bubbles.
    pub initial_bubble_lifespan: Duration,

    /// Grace period for already-opened bubbles after expiration.
    pub bubble_expiration_grace: Duration,

    /// Mode deciding if the bubbles should be simply marked as
    /// expired or completely deleted from the backing store.
    pub bubble_deletion_mode: BubbleDeletionMode,
}

/// Configuration for ephemeral commits, which are commits stored with an
/// expiry.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub struct EphemeralCommitsConfig {
    /// Database that holds the ephemeral commit tables.
    pub metadata: DatabaseConfig,
}

/// Regex for valid branches that Infinite Pushes can be directed to.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct InfinitepushNamespace(ComparableRegex);

impl InfinitepushNamespace {
    /// Instantiate a new InfinitepushNamespace
    pub fn new(regex: ComparableRegex) -> Self {
        Self(regex)
    }

    /// Returns whether a given Bookmark matches this namespace.
    pub fn matches_bookmark(&self, bookmark: &BookmarkKey) -> bool {
        self.0.is_match(bookmark.as_str())
    }

    /// Returns this namespace's controlling Regex.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// Infinitepush configuration. Note that it is legal to not allow Infinitepush (server = false),
/// while still providing a namespace. Doing so will prevent regular pushes to the namespace, as
/// well as allow the creation of Infinitepush scratchbookmarks through e.g. replicating them from
/// Mercurial.
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct InfinitepushParams {
    /// Whether infinite push bundles are allowed on this server. If false, all infinitepush
    /// bundles will be rejected.
    pub allow_writes: bool,

    /// Valid namespace for infinite push bookmarks. If None, then infinitepush bookmarks are not
    /// allowed.
    pub namespace: Option<InfinitepushNamespace>,
}

/// Filestore configuration.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct FilestoreParams {
    /// Chunk size for the Filestore, in bytes.
    pub chunk_size: u64,
    /// Max number of concurrent chunk uploads to perform in the Filestore.
    pub concurrency: usize,
}

/// Default path action to perform when syncing commits
/// from small to large repos
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum DefaultSmallToLargeCommitSyncPathAction {
    /// Preserve as is
    Preserve,
    /// Prepend a given prefix to the path
    PrependPrefix(NonRootMPath),
}

/// Whether any changes made to git submodules should be stripped from
/// the changesets before being synced.
/// Since this is used in the small repo config, defininig a struct to set the
/// default to true, to avoid accidentally syncing git submodules to large repos.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Default)]
pub enum GitSubmodulesChangesAction {
    /// Sync all changes made to git submodules without alterations.
    Keep,
    /// Strip any changes made to git submodules from the synced bonsai.
    #[default]
    Strip,
    /// Expand any submodule file change into multiple file changes that
    /// achieve the same working copy. i.e. Copy the contents of the submodule
    /// repo into the synced version of the source repo in the target repo.
    /// This requires the `submodule_dependencies` field to be properly set
    /// in the small repo's sync config.
    Expand,
}

/// Default prefix for git submodule metadata files
pub const DEFAULT_GIT_SUBMODULE_METADATA_FILE_PREFIX: &str = "x-repo-submodule";

/// Stores all the information related to git submodules in a small repo,
/// e.g. how to handle them and what other repos the small repo might depend on
/// to expand submodule file changes.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SmallRepoGitSubmoduleConfig {
    /// Whether any changes made to git submodules should be stripped from
    /// the changesets before being synced.
    pub git_submodules_action: GitSubmodulesChangesAction,
    /// Map from submodule path in the small repo to the ID of the submodule's
    /// repository in Mononoke.
    /// These repos have to be loaded with the small repo before syncing starts,
    /// as file changes from the submodule dependencies might need to be copied.
    pub submodule_dependencies: HashMap<NonRootMPath, RepositoryId>,
    /// Each submodule expansion in the large repo will have a metadata file
    /// named `"<PREFIX><SUBMODULE_PATH>"`, e.g. `".x-repo-submodule-voip"`.
    /// This file will store the git commit that the expansion corresponds to.
    pub submodule_metadata_file_prefix: String,

    /// List git commit hashes that are known dangling submodule pointers in the
    /// repo's history, i.e. don't actually exist in the submodule repo it's
    /// supposed to point to.
    /// This can happen after non-fast-forward pushes or accidentally pushing
    /// commits with local submodule pointers.
    ///
    /// The expansion of these commits will contain a single text file informing
    /// that the expansion belongs to a dangling submodule pointer.
    pub dangling_submodule_pointers: Vec<GitSha1>,
}

impl Default for SmallRepoGitSubmoduleConfig {
    fn default() -> Self {
        Self {
            git_submodules_action: GitSubmodulesChangesAction::default(),
            submodule_dependencies: HashMap::new(),
            submodule_metadata_file_prefix: DEFAULT_GIT_SUBMODULE_METADATA_FILE_PREFIX.to_string(),
            dangling_submodule_pointers: Vec::new(),
        }
    }
}

/// Commit sync configuration for a small repo
/// Note: this configuration is always from the point of view
/// of the small repo, meaning a key in the `map` is a path
/// prefix in the small repo, and a value - in the large repo
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SmallRepoCommitSyncConfig {
    /// Default action to take on a path
    pub default_action: DefaultSmallToLargeCommitSyncPathAction,
    /// A map of prefix replacements when syncing
    pub map: HashMap<NonRootMPath, NonRootMPath>,
    /// All information related to git submodules
    pub submodule_config: SmallRepoGitSubmoduleConfig,
}

/// Commit sync direction
#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum CommitSyncDirection {
    /// Syncing commits from large repo to small ones
    Backwards,
    /// Syncing commits from small repos to large one
    Forward,
}

impl CommitSyncDirection {
    /// Return the opposite sync direction
    pub fn reverse(&self) -> Self {
        match self {
            Self::Backwards => Self::Forward,
            Self::Forward => Self::Backwards,
        }
    }
}

/// CommitSyncConfig version name
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[derive(mysql::OptTryFromRowField)]
#[derive(bincode::Encode, bincode::Decode)]
pub struct CommitSyncConfigVersion(pub String);

impl fmt::Display for CommitSyncConfigVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl From<CommitSyncConfigVersion> for Value {
    fn from(version: CommitSyncConfigVersion) -> Self {
        Value::Bytes(version.0.into_bytes())
    }
}

impl TryFrom<Value> for CommitSyncConfigVersion {
    type Error = FromValueError;

    fn try_from(v: Value) -> Result<Self, FromValueError> {
        match v {
            Value::Bytes(bytes) => match String::from_utf8(bytes) {
                Ok(s) => Ok(CommitSyncConfigVersion(s)),
                Err(from_utf8_error) => {
                    Err(FromValueError(Value::Bytes(from_utf8_error.into_bytes())))
                }
            },
            v => Err(FromValueError(v)),
        }
    }
}

impl FromValue for CommitSyncConfigVersion {
    type Intermediate = CommitSyncConfigVersion;
}

/// Commit sync configuration for a large repo
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommitSyncConfig {
    /// Large repository id
    pub large_repo_id: RepositoryId,
    /// Common pushrebase bookmarks
    pub common_pushrebase_bookmarks: Vec<BookmarkKey>,
    /// Corresponding small repo configs
    pub small_repos: HashMap<RepositoryId, SmallRepoCommitSyncConfig>,
    /// Version name of the commit sync config
    pub version_name: CommitSyncConfigVersion,
}

/// Config that applies to all mapping versions
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct CommonCommitSyncConfig {
    /// Large repository id
    pub large_repo_id: RepositoryId,
    /// Common pushrebase bookmarks
    pub common_pushrebase_bookmarks: Vec<BookmarkKey>,
    /// Small repos configs
    pub small_repos: HashMap<RepositoryId, SmallRepoPermanentConfig>,
}

/// Permanent config for a single small repo
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SmallRepoPermanentConfig {
    /// Prefix of the bookmark
    pub bookmark_prefix: AsciiString,
    /// Mapping from each common_pushrebase_bookmark in the large repo to
    /// the equivalent bookmark in the small repo.
    /// This allows using a different bookmark name for the common pushrebase bookmark
    /// between the large repos and some of the small repos (e.g: a small repo imported
    /// from git may want to sync its `heads/master` to `master` in a large repo)
    pub common_pushrebase_bookmarks_map: HashMap<BookmarkKey, BookmarkKey>,
}

/// Source Control Service options
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub struct SourceControlServiceParams {
    /// Whether writes are permitted.
    pub permit_writes: bool,

    /// Whether writes by services are permitted.
    pub permit_service_writes: bool,

    /// ACL name for determining permissions to act as a service.  If service
    /// writes are permitted (`permit_service_writes = true`) and this is
    /// `None`, then any client may act as any service.
    pub service_write_hipster_acl: Option<String>,

    /// Map from service identity to the restrictions that apply for that service
    pub service_write_restrictions: HashMap<String, ServiceWriteRestrictions>,

    /// Whether users can create commits without parents.
    pub permit_commits_without_parents: bool,
}

impl SourceControlServiceParams {
    /// Returns true if the named service is permitted to call the named method.
    pub fn service_write_method_permitted(
        &self,
        service_identity: impl AsRef<str>,
        method: impl AsRef<str>,
    ) -> bool {
        if let Some(restrictions) = self
            .service_write_restrictions
            .get(service_identity.as_ref())
        {
            return restrictions.permitted_methods.contains(method.as_ref());
        }
        false
    }

    /// Returns true if the named service is permitted to modify the named bookmark.
    pub fn service_write_bookmark_permitted(
        &self,
        service_identity: impl AsRef<str>,
        bookmark: &BookmarkKey,
    ) -> bool {
        if let Some(restrictions) = self
            .service_write_restrictions
            .get(service_identity.as_ref())
        {
            if restrictions.permitted_bookmarks.contains(bookmark.as_str()) {
                return true;
            }
            if let Some(regex) = &restrictions.permitted_bookmark_regex {
                if regex.is_match(bookmark.as_str()) {
                    return true;
                }
            }
        }
        false
    }

    /// Returns true if the named service is permitted to bypass create-commit checks.
    pub fn service_create_commit_check_bypass_permitted(
        &self,
        service_identity: impl AsRef<str>,
    ) -> bool {
        self.service_write_restrictions
            .get(service_identity.as_ref())
            .is_some_and(|r| r.permit_create_commit_check_bypass)
    }

    /// Returns true if the named service is permitted to modify all paths.
    pub fn service_write_all_paths_permitted(&self, service_identity: impl AsRef<str>) -> bool {
        if let Some(restrictions) = self
            .service_write_restrictions
            .get(service_identity.as_ref())
        {
            return restrictions.permitted_path_prefixes.contains_everything();
        }
        false
    }

    /// Returns true if the named service is permitted to modify all of the paths
    /// that a bonsai changeset modifies.
    pub fn service_write_paths_permitted<'cs>(
        &self,
        service_identity: impl AsRef<str>,
        bonsai: &'cs BonsaiChangeset,
    ) -> Result<(), &'cs NonRootMPath> {
        if let Some(restrictions) = self
            .service_write_restrictions
            .get(service_identity.as_ref())
        {
            // Currently path prefixes are only used to grant permission.
            // This means we only need to check if all of the bonsai paths
            // are covered by the prefixes in the configuration.
            //
            // In the future, we may want to add exclusions to the paths
            // (e.g. dir1/ is permitted except for dir1/subdir1/).  When
            // this happens we'll need to do a manifest diff, as the bonsai
            // changes won't include dir1/subdir1/ files if dir1 is
            // replaced by a file.
            let trie = &restrictions.permitted_path_prefixes;
            for path in bonsai.file_changes_map().keys() {
                if !trie.contains_prefix(path) {
                    return Err(path);
                }
            }
        }
        Ok(())
    }
}

/// Restrictions on writes for services.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct ServiceWriteRestrictions {
    /// The service is permissed to call these methods
    pub permitted_methods: HashSet<String>,

    /// The service is permitted to modify files with these path prefixes.
    pub permitted_path_prefixes: PrefixTrie,

    /// The service is permitted to modify these bookmarks.
    pub permitted_bookmarks: HashSet<String>,

    /// The service is permitted to modify bookmarks that match this regex in addition
    /// to those specified by `permitted_bookmarks`.
    pub permitted_bookmark_regex: Option<ComparableRegex>,

    /// The service is permitted to bypass create-commit checks.
    pub permit_create_commit_check_bypass: bool,
}

/// Configuration for health monitoring of the Source Control Service
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SourceControlServiceMonitoring {
    /// Bookmarks, for which we want our services to log
    /// age values to monitoring counters. For example,
    /// a freshness value may be the `now - author_date` of
    /// the commit, to which the bookmark points
    pub bookmarks_to_report_age: Vec<BookmarkKey>,
}

/// Define a region of the repository, in terms of commits and path prefixes.
///
/// The commit range is equivalent to the Mercurial revset
///     descendants(roots) - descendants(heads)
///
/// If the roots and heads lists are both empty then this region covers the
/// entire repo.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct AclRegion {
    /// List of roots that begin this region.  Any commit that is a descendant of any
    /// root, including the root itself, will be included in the region.  If this
    /// list is empty then all commits are included (provided they are not the
    /// descendant of a head).
    pub roots: Vec<ChangesetId>,

    /// List of heads that end this region.  Any commit that is a descendant of
    /// any head, including the head itself, will NOT be included in the region.
    /// If this list is empty then all commits that are descendants of the roots
    /// are included.
    pub heads: Vec<ChangesetId>,

    /// List of path prefixes that apply to this region.  Prefixes are in terms of
    /// path elements, so the prefix a/b applies to a/b/c but not a/bb.
    pub path_prefixes: Vec<MPath>,
}

/// ACL region rule consisting of multiple regions and path prefixes
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct AclRegionRule {
    /// The name of this region rule.  This is used in error messages and diagnostics.
    pub name: String,
    /// A list of regions that this rule applies to.
    pub regions: Vec<AclRegion>,
    /// The hipster ACL that defines who is permitted to access the regions of
    /// the repo defined by this rule.
    pub hipster_acl: String,
}

/// Describe ACL Regions for a repository.
///
/// This is a set of rules which define regions of the repository (commits and paths)
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct AclRegionConfig {
    /// List of rules that grant access to regions of the repo.
    pub allow_rules: Vec<AclRegionRule>,
}

/// Walker parameters that are specific to type of job and repo.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct WalkerJobParams {
    /// Controls max concurrency for MySQL and other dependencies
    pub scheduled_max_concurrency: Option<i64>,
    /// Controls the max blobstore read QPS for a given repo
    pub qps_limit: Option<i64>,
    /// The type of nodes to be excluded during walk
    pub exclude_node_type: Option<String>,
    /// Whether to allow remaining deferred edges after chunks complete.
    pub allow_remaining_deferred: bool,
    /// Control whether walker continues in the face of error for specified
    /// node types
    pub error_as_node_data_type: Option<String>,
}

#[derive(Debug, Copy, clap::ValueEnum, Clone, Eq, PartialEq, Hash)]
/// The type of walker jobs deployed in production
pub enum WalkerJobType {
    /// Invalid value
    Unknown,
    /// Validate Job
    ValidateAll,
    /// ScrubAllChunked Job
    ScrubAllChunked,
    /// ScrubHgAllChunked Job
    ScrubHgAllChunked,
    /// ScrubHgFileContent Job
    ScrubHgFileContent,
    /// ScrubHgFileNode Job
    ScrubHgFileNode,
    /// ScrubUnodeAllChunked Job
    ScrubUnodeAllChunked,
    /// ScrubUnodeBlame Job
    ScrubUnodeBlame,
    /// ScrubDerivedNoContentMeta Job
    ScrubDerivedNoContentMeta,
    /// ScrubDerivedNoContentMetaChunked Job
    ScrubDerivedNoContentMetaChunked,
    /// ScrubUnodeFastlog Job
    ScrubUnodeFastlog,
    /// ScrubDerivedChunked Job
    ScrubDerivedChunked,
    /// ShallowHgScrub Job
    ShallowHgScrub,
}

impl fmt::Display for WalkerJobType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let str_val = match &self {
            Self::Unknown => "unknown",
            Self::ScrubAllChunked => "scrub-all-chunked",
            Self::ScrubDerivedChunked => "scrub-derived-chunked",
            Self::ScrubDerivedNoContentMeta => "scrub-derived-no-content-meta",
            Self::ScrubDerivedNoContentMetaChunked => "scrub-derived-no-content-meta-chunked",
            Self::ScrubHgAllChunked => "scrub-hg-all-chunked",
            Self::ScrubHgFileContent => "scrub-hg-file-content",
            Self::ScrubHgFileNode => "scrub-hg-file-node",
            Self::ScrubUnodeAllChunked => "scrub-unode-all-chunked",
            Self::ScrubUnodeBlame => "scrub-unode-blame",
            Self::ScrubUnodeFastlog => "scrub-unode-fastlog",
            Self::ShallowHgScrub => "shallow-hg-scrub",
            Self::ValidateAll => "validate-all",
        };
        write!(f, "{str_val}")
    }
}

/// Configuration relevant to walker job.
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct WalkerConfig {
    /// Determines if the walker should scrub blobs.
    pub scrub_enabled: bool,
    /// Determines if the walker should validate blobs.
    pub validate_enabled: bool,
    /// Parameters for different walker jobs.
    pub params: Option<HashMap<WalkerJobType, WalkerJobParams>>,
}

/// Configuration relevant to cross-repo commit validation
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct CrossRepoCommitValidation {
    /// A set of bookmarks whose changelog entries are deemed to be valid
    /// Commits that are only found via the changelog for this named bookmark
    /// are skipped for validation (e.g. import bookmarks can be skipped)
    pub skip_bookmarks: HashSet<BookmarkKey>,
}

/// Configuration for sparse profile monitoring
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct SparseProfilesConfig {
    /// Location where sparse profiles are stored within the repo
    pub sparse_profiles_location: String,
    /// Excluded paths and files from monitoring
    /// used as glob patterns for pathmatchers
    pub excluded_paths: Vec<String>,
    /// Exact list of monitored profiles
    /// Takes precedence over excludes.
    pub monitored_profiles: Vec<String>,
}

/// Repo-specific configuration parameters for mononoke cas sync job
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct MononokeCasSyncConfig {
    /// The name of the main bookmark to sync to RE CAS
    pub main_bookmark_to_sync: String,
    /// Enabling it would expand the sync to all the bookmarks
    pub sync_all_bookmarks: bool,
    /// CAS use case to use for uploading public commits
    pub use_case_public: String,
    /// CAS use case to use for uploading draft commits
    pub use_case_draft: String,
}

/// Repo-specific configuration parameters for modern sync job for a specific job variant
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ModernSyncConfig {
    /// Edenapi url to use for modern sync
    pub url: String,
    /// Size of each chunk from a big bookmark mve.
    pub chunk_size: i64,
    /// Maximum number of BUL entries to query from a single database transaction.
    pub single_db_query_entries_limit: i64,
    /// Number of concurrent changesets to process.
    pub changeset_concurrency: i64,
    /// Maximum size of blob sent in one query in bytes.
    pub max_blob_bytes: i64,
    /// Configuration for the content channel.
    pub content_channel_config: ModernSyncChannelConfig,
    /// Configuration for the filenodes channel.
    pub filenodes_channel_config: ModernSyncChannelConfig,
    /// Configuration for the trees channel.
    pub trees_channel_config: ModernSyncChannelConfig,
    /// Configuration for the changesets channel.
    pub changesets_channel_config: ModernSyncChannelConfig,
}

/// Configuration for a modern sync channel.
#[derive(Debug, PartialEq, Default, Clone, Eq)]
pub struct ModernSyncChannelConfig {
    /// Number of items to include in each batch.
    pub batch_size: i64,
    /// Total number of items to process in the channel.
    pub channel_size: i64,
    /// Interval between flushes in milliseconds.
    pub flush_interval_ms: i64,
    /// Max EdenAPI flushes in flight per channel. 1 means serial flushes.
    pub max_concurrent_flushes: i64,
    /// Max bytes held by in-flight flushes. Only the content channel tracks
    /// bytes (trees and filenodes carry bare IDs); other channels ignore it.
    pub max_bytes_in_flight: i64,
}

/// Destination for telemetry logging.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum LoggingDestination {
    /// Logs should be sent to the default logger for this type.
    Logger,
    /// Logs show be sent raw to scribe
    Scribe {
        /// Scribe category logs should be sent to
        scribe_category: String,
    },
}

/// Configuration for logging updates to the repo to external telemetry
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct UpdateLoggingConfig {
    /// Destination where bookmark updates are logged to
    pub bookmark_logging_destination: Option<LoggingDestination>,
    /// Destination where new commits are logged to
    pub new_commit_logging_destination: Option<LoggingDestination>,
    /// Destination where updates to git content refs are logged to
    pub git_content_refs_logging_destination: Option<LoggingDestination>,
}

/// Configuration for the commit graph
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct CommitGraphConfig {
    /// Scuba table to log commit graph operations to
    pub scuba_table: Option<String>,
    /// Blobstore key for a preloaded commit graph
    pub preloaded_commit_graph_blobstore_key: Option<String>,
    /// Whether this job builds the commit graph from the preloaded one, if
    /// there is a key.
    pub preload: bool,
    /// Whether to disable commit_graph_v2 queries that specify an empty common set for this repo.
    pub disable_commit_graph_v2_with_empty_common: bool,
}

/// Configuration for the repo metadata logger
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct MetadataLoggerConfig {
    /// Bookmarks to log repo metadata for
    pub bookmarks: Vec<BookmarkKey>,
    /// The interval time in secs for which the repo metadata logger sleeps between
    /// successive iterations of its incremental mode execution. `None` means no sleep.
    pub sleep_interval_secs: Option<u64>,
}

/// Configuration for connecting to Zelos
#[derive(Debug, Clone, Hash, Eq, PartialEq)]
pub enum ZelosConfig {
    /// Connect to a local Zelos server
    Local {
        /// Local Zelos server port
        port: u16,
    },
    /// Connect to a remote Zelos server
    Remote {
        /// Remote Zelos server tier name
        tier: String,
    },
}

/// Configuration for git's bundle-uri feature
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct GitBundleUriConfig {
    /// Specifies what flavor of uri generator should be used.
    pub uri_generator_type: UriGeneratorType,
    /// Whether to support bundle-uri for untrusted clients
    pub trusted_only: bool,
}

/// Configuration for git's bundle-uri url-gen component
#[derive(Debug, Clone, Eq, PartialEq, Default)]
pub enum UriGeneratorType {
    /// Use CDN as the URI generator
    Cdn {
        /// Underlying storage bucket identifies
        bucket: String,
        /// Underlying storage bucket api-key
        api_key: String,
    },
    /// Use Manifold as the URI generator
    Manifold {
        /// Underlying storage bucket identifies
        bucket: String,
        /// Underlying storage bucket api-key
        api_key: String,
    },
    /// Use local FS as the URI generator
    #[default]
    LocalFs,
}

/// The concurrency setting to be used during git protocol
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct GitConcurrencyParams {
    /// The concurrency value for tree and blob fetches
    pub trees_and_blobs: usize,
    /// The concurrency value for commit fetches
    pub commits: usize,
    /// The concurrency value for tag fetches
    pub tags: usize,
    /// The concurrency value for boundary objects in shallow fetches
    pub shallow: usize,
}

/// All Git related configs (e.g. Git Server and Git-only repos)
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct GitConfigs {
    /// The concurrency setting to be used during git protocol for this repo
    pub git_concurrency: Option<GitConcurrencyParams>,
    /// Determines the behaviour on converting from Git commits
    /// to bonsais for this repo.
    ///  - With the flag ON the git lfs pointers will be interpreted and the actual file contents will
    ///    be stored. File contents have to be available in Mononoke.
    ///  - With this flag OFF the git lfs pointers are treated like any other file in the repo.
    pub git_lfs_interpret_pointers: bool,
    /// Optional messages to display to users after they run fetch commands (e.g.
    /// pull, clone).
    ///
    /// NOTE: Adding a message is not enough! The message will only be displayed
    /// if the repo enables this feature through a JK.
    pub fetch_message: Option<String>,
    /// Config for the git's bundle-uri feature
    pub git_bundle_uri: Option<GitBundleUriConfig>,
    /// Blobstore key for the preloaded CGDM blob
    pub preloaded_cgdm_blobstore_key: Option<String>,
}

/// The Perforce depot a `repos/p4/` mirror imports from: one repo mirrors one
/// depot of one server.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct P4SourceConfig {
    /// The server: a key of [`CommonConfig::p4_servers`] (e.g. `test1`), not a P4PORT.
    pub server_alias: String,
    /// The depot root as a depot path, `//name/`.
    pub depot: String,
    /// The charsets depot paths are decoded with, as encoding_rs labels, tried in order.
    /// `None`: UTF-8 only.
    pub path_charsets: Option<Vec<String>>,
}

/// A Perforce server the `repos/p4/` mirrors import from. Secrets are Keychain names, never
/// values.
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct P4ServerConfig {
    /// The host the mirrors read from: the server's primary or its standby.
    pub host: String,
    /// That host's SSL fingerprint as `p4 trust -l` prints it, pinned.
    pub fingerprint: String,
    /// The service account the mirrors import as.
    pub user: String,
    /// Keychain secret holding an all-hosts ticket for `user`.
    pub ticket_secret: String,
}

/// Configuration for x repo syncs
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct XRepoSyncSourceConfig {
    /// Regex matching the bookmarks that need to be synced
    pub bookmark_regex: String,
    /// Flag determining if backsyncing is enabled for this repo
    pub backsync_enabled: bool,
}

/// Configuration for x repo sync keyed by the target repo name
#[derive(Debug, Clone, Default, Eq, PartialEq)]
pub struct XRepoSyncSourceConfigMapping {
    /// Map of XRepoSyncSourceConfig for the current repo keyed by the name of the target repo, e.g.
    /// XRepoSyncSourceConfig for the sync from whatsapp/server to fbsource will be stored as
    /// whatsapp_server_config.mapping["fbsource"] = config
    pub mapping: BTreeMap<String, XRepoSyncSourceConfig>,
}

/// Configs that are being passed to commit cloud
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct CommitCloudConfig {
    /// Mock emails or usernames used for tests
    pub mocked_employees: Vec<String>,
    /// Disables interngraph notification whenever a commit is synced to commit cloud
    pub disable_interngraph_notification: bool,
}

/// Configs the multiplier when computing the repo load from the objects count
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ObjectsCountMultiplier(f32);

impl Eq for ObjectsCountMultiplier {}

impl ObjectsCountMultiplier {
    /// Build a new ObjectsCountMultiplier wrapping a value
    pub fn new(val: f32) -> Self {
        ObjectsCountMultiplier(val)
    }
}

impl Deref for ObjectsCountMultiplier {
    type Target = f32;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// Enum controlling how certain Mononoke metadata cache is updated
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub enum MetadataCacheUpdateMode {
    /// Mode in which metadata cache updater tails the input category for updates
    Tailing {
        /// Scribe category to tail for updates
        category: String,
    },
    /// Mode in which metadata cache updater directly polls the XDB periodically for updates
    #[default]
    Polling,
}

/// Configuration for Mononoke metadata cache
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct MetadataCacheConfig {
    /// Legacy warm bookmark cache notification mode. Parsed but no longer read.
    pub wbc_update_mode: Option<MetadataCacheUpdateMode>,
    /// Mode for updating the tags metadata cache
    pub tags_update_mode: Option<MetadataCacheUpdateMode>,
    /// Mode for updating the content refs metadata cache
    pub content_refs_update_mode: Option<MetadataCacheUpdateMode>,
    /// Whether this job tails the categories of the update modes. A job that
    /// doesn't reads tags and content refs on demand.
    pub tailing: bool,
}

impl MetadataCacheConfig {
    /// Returns the scribe category to tail for tags cache updates if it exists
    pub fn tags_scribe_category(&self) -> Option<String> {
        match &self.tags_update_mode {
            Some(MetadataCacheUpdateMode::Tailing { category }) => Some(category.to_string()),
            _ => None,
        }
    }

    /// Returns the scribe category to tail for content refs cache updates if it exists
    pub fn content_refs_scribe_category(&self) -> Option<String> {
        match &self.content_refs_update_mode {
            Some(MetadataCacheUpdateMode::Tailing { category }) => Some(category.to_string()),
            _ => None,
        }
    }
}

/// Configuration for directory branch clusters
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct DirectoryBranchClusterConfig {
    /// Fixed configuration for directory branch clusters
    pub fixed_config: DirectoryBranchClusterFixedConfig,
}

/// Fixed configuration for directory branch clusters
#[derive(Debug, Default, Clone, Eq, PartialEq)]
pub struct DirectoryBranchClusterFixedConfig {
    /// List of clusters
    pub clusters: Vec<DirectoryBranchClusterFixedCluster>,
}

/// A fixed cluster with primary and secondary paths
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct DirectoryBranchClusterFixedCluster {
    /// Cluster primary path
    pub cluster_primary: NonRootMPath,
    /// Secondary paths
    pub secondaries: Vec<NonRootMPath>,
}

/// Configuration for a soft restricted path, this means we want to restrict dissemination of it but not necessarily restrict access to it
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SoftRestrictedPathConfig {
    /// Path that is soft-restricted
    pub path: NonRootMPath,
    /// ACL for this path
    pub acl: String,
    /// Maximum number of files that can be copied from this path
    pub max_copied_files_limit: u64,
}

/// 4-stage rollout state for AclManifest as the source of truth for
/// restricted-path enforcement.
///
/// Drives the dispatch in `spawn_enforce_restricted_*_access`:
/// - `Disabled`: only the path-acls config source runs.
/// - `Shadow`: both run, only config is authoritative; AclManifest is logged for comparison.
/// - `Both`: both run, deny-if-either combination.
/// - `Authoritative`: only AclManifest runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AclManifestMode {
    /// Only the path-acls config source runs.
    #[default]
    Disabled,
    /// Both run, only config is authoritative; AclManifest is logged for comparison.
    Shadow,
    /// Both run, deny-if-either combination.
    Both,
    /// Only AclManifest runs.
    Authoritative,
}

impl AclManifestMode {
    /// Returns true when the AclManifest source is fully disabled.
    pub fn is_disabled(self) -> bool {
        matches!(self, Self::Disabled)
    }

    /// Returns true when path lookup should still use the manifest-id-store-backed config source.
    pub fn uses_manifest_id_store_for_path_lookup(self) -> bool {
        matches!(self, Self::Disabled | Self::Shadow)
    }
}

/// A single enforcement condition set. All non-empty fields must match (AND).
/// Multiple sets are evaluated with OR semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcementConditionSet {
    /// If true, this set always matches — skips the request matchers and
    /// require_client_request_flag checks.
    pub always_enabled: bool,
    /// Temporary: if true, the client must also flag enforcement support:
    /// server_side_tenting=true in SLAPI request metadata, or either
    /// partial-responses header on SCS thrift requests.
    /// Used during the initial rollout stage so clients can opt in to enforcement
    /// and disable it if it causes issues. Should be removed once rollout is complete.
    // TODO(T248658346): Remove this field once path ACL enforcement is fully rolled out.
    pub require_client_request_flag: bool,
    /// ACL-identity scoping. Empty = match any restricted access (no scoping).
    /// Non-empty = match only when the access result's `restriction_acls`
    /// overlaps this list.
    pub restriction_acls: Vec<MononokeIdentity>,
    /// Request-metadata matchers that trigger enforcement.
    pub matchers: RequestMatchers,
}

/// Request-metadata matchers of an enforcement condition or exemption set.
/// All non-empty fields must match (AND); `is_agent: None` does not filter.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RequestMatchers {
    /// Client entry points to match, in their `ClientEntryPoint` display form
    /// (e.g. "scs", "eden_api").
    /// Empty = don't filter on this dimension.
    pub entry_points: Vec<String>,
    /// Caller machine tiers (MACHINE_TIER identity values) to match.
    /// Empty = don't filter on this dimension.
    pub machine_tiers: Vec<String>,
    /// Server build rules (the running binary's `build_info` build rule) to
    /// match. Empty = don't filter on this dimension. Match = the server's own
    /// build_rule (the value `add_common_server_data` logs to scuba) appears in
    /// this list.
    pub build_rules: Vec<String>,
    /// Regexes evaluated against each caller identity's `"TYPE:value"` form.
    /// Empty = don't filter on this dimension. Substring semantics
    /// (`Regex::is_match`). Invalid regexes are rejected at config parse time.
    pub client_identity_regexes: Vec<ComparableRegex>,
    /// `None` = don't filter on this dimension; `Some(want)` = match only callers
    /// whose `Metadata::likely_an_agent()` equals `want`.
    pub is_agent: Option<bool>,
}

impl RequestMatchers {
    /// Whether any matcher filters on anything at all.
    pub fn has_matcher(&self) -> bool {
        !self.entry_points.is_empty()
            || !self.machine_tiers.is_empty()
            || !self.build_rules.is_empty()
            || !self.client_identity_regexes.is_empty()
            || self.is_agent.is_some()
    }
}

/// A set of request-metadata matchers that switches path ACL enforcement off
/// for accesses it matches, overriding every matching
/// [`EnforcementConditionSet`].
///
/// An exemption only changes whether an access is enforced, never whether the
/// caller is authorized. Unlike a condition set it has no `always_enabled`,
/// `require_client_request_flag` or `restriction_acls`: those would exempt
/// every access, let a client switch its own enforcement off, or exempt a
/// whole multi-tent access when only one of its tents matched.
///
/// An exemption always has at least one matcher: one without would match, and
/// so exempt, every access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnforcementExemptionSet {
    matchers: RequestMatchers,
}

impl EnforcementExemptionSet {
    /// An exemption that applies to requests matching `matchers`, which must
    /// filter on at least one dimension.
    pub fn new(matchers: RequestMatchers) -> Result<Self> {
        if !matchers.has_matcher() {
            bail!(
                "exemptions must set at least one of `entry_points`, `machine_tiers`, `build_rules`, `client_identity_regexes` or `is_agent`"
            );
        }
        Ok(Self { matchers })
    }

    /// The request-metadata matchers the exemption applies to.
    pub fn matchers(&self) -> &RequestMatchers {
        &self.matchers
    }
}

/// Parse a bare AMP group name into a `GROUP:` identity.
///
/// Restricted-path configs and `.slacl` files spell rollout allowlist groups as
/// bare names, the same way `admin_bypass_group` does. Every rejection here is
/// deliberate and fail-closed: silently accepting a malformed or already
/// prefixed value would produce an identity that never matches any caller,
/// leaving a tent owner believing an allowlist is active when it is not.
pub fn parse_bare_group_name(value: &str) -> Result<MononokeIdentity> {
    if value.is_empty() {
        bail!("group name must not be empty");
    }
    if value.trim() != value {
        bail!("group name `{value}` must not have leading or trailing whitespace");
    }
    if value.contains(':') {
        bail!("expected a bare group name, got `{value}`: omit the `GROUP:` prefix");
    }
    MononokeIdentity::from_str(&format!("GROUP:{value}"))
        .with_context(|| format!("Failed to parse group name `{value}`"))
}

/// Restriction metadata for a single restricted path.
///
/// Holds the REPO_REGION ACL, an optional permission-request group, an optional
/// rollout allowlist group, and a `read_only` flag. When `read_only` is true,
/// derivation stops recording new manifest-id-store entries for the path;
/// enforcement on existing entries and config-based authorization are
/// unaffected.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct PathRestrictionMetadata {
    /// REPO_REGION ACL protecting this path.
    pub repo_region_acl: MononokeIdentity,
    /// AMP group clients are redirected to when requesting access, instead of
    /// exposing the REPO_REGION ACL. If `None`, defaults to `repo_region_acl`.
    pub permission_request_group: Option<MononokeIdentity>,
    /// AMP group whose members are temporarily allowlisted to read this path
    /// during rollout, so the tent owner can triage them before granting real
    /// access in the REPO_REGION ACL. `None` means no rollout allowlist, which
    /// is *not* the same as an empty group: a caller must be allowlisted for
    /// every restricted path in a request for the allowlist to grant access.
    pub rollout_allowlist_group: Option<MononokeIdentity>,
    /// When true, no new manifest-id-store entries are derived for this path.
    pub read_only: bool,
}

impl PathRestrictionMetadata {
    /// The permission-request group to surface to clients: the explicit group if
    /// configured, otherwise the REPO_REGION ACL.
    pub fn effective_permission_request_group(&self) -> MononokeIdentity {
        self.permission_request_group
            .clone()
            .unwrap_or_else(|| self.repo_region_acl.clone())
    }
}

/// Configuration for restricted paths and their associated ACLs
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RestrictedPathsConfig {
    /// Map from restricted path prefixes to their restriction metadata
    pub path_restriction_metadata: HashMap<NonRootMPath, PathRestrictionMetadata>,
    /// Manifest-id store cache configuration.
    pub manifest_id_store_config: RestrictedPathsManifestIdStoreConfig,
    /// Soft restricted paths configuration
    pub soft_path_acls: Vec<SoftRestrictedPathConfig>,
    /// Group name for tooling that should be allowlisted for all restricted paths.
    pub tooling_allowlist_group: Option<String>,
    /// Group identity whose members may bypass all Path ACL enforcement — both
    /// read access to restricted paths and maintainer-gated `.slacl`
    /// modifications. Intended for admins fighting SEVs or debugging issues.
    /// `None` disables the bypass.
    pub admin_bypass_group: Option<MononokeIdentity>,
    /// Name of the ACL files (default: ".slacl")
    pub acl_file_name: String,
    /// Condition sets for conditional enforcement. OR across sets, AND within.
    pub enforcement_condition_sets: Vec<EnforcementConditionSet>,
    /// Sets that switch enforcement off for accesses they match, overriding
    /// every matching condition set (including `always_enabled` ones). OR
    /// across sets, AND within.
    pub enforcement_exemption_sets: Vec<EnforcementExemptionSet>,
    /// Master kill switch for path ACL enforcement.
    /// Defaults to `false` so a repo with no explicit value gets no enforcement.
    pub enforcement_enabled: bool,
    /// 4-stage rollout state for AclManifest. Defaults to `Disabled`.
    pub acl_manifest_mode: AclManifestMode,
    /// Free text appended to restricted-path denial errors.
    pub denial_message: Option<String>,
}

const DEFAULT_ACL_FILE_NAME: &str = ".slacl";

impl Default for RestrictedPathsConfig {
    fn default() -> Self {
        Self {
            path_restriction_metadata: HashMap::new(),
            manifest_id_store_config: RestrictedPathsManifestIdStoreConfig::default(),
            soft_path_acls: Vec::new(),
            tooling_allowlist_group: None,
            admin_bypass_group: None,
            acl_file_name: DEFAULT_ACL_FILE_NAME.to_string(),
            enforcement_condition_sets: Vec::new(),
            enforcement_exemption_sets: Vec::new(),
            enforcement_enabled: false,
            acl_manifest_mode: AclManifestMode::Disabled,
            denial_message: None,
        }
    }
}

/// Configuration for the restricted-path manifest-id cache.
#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RestrictedPathsManifestIdStoreConfig {
    /// Whether to use the in-memory cache instead of querying the store directly.
    pub use_manifest_id_cache: bool,
    /// Interval between cache update attempts.
    pub cache_update_interval_ms: u64,
    /// Whether update attempts fetch only recently inserted rows.
    pub use_incremental_cache_updates: bool,
    /// Number of IDs below the watermark included in incremental queries.
    pub incremental_cache_update_lookback_ids: u64,
    /// Interval between full cache reconciliations in incremental mode.
    pub cache_full_refresh_interval_ms: u64,
}

impl Default for RestrictedPathsManifestIdStoreConfig {
    fn default() -> Self {
        Self {
            use_manifest_id_cache: true,
            cache_update_interval_ms: 1_000,
            use_incremental_cache_updates: false,
            incremental_cache_update_lookback_ids: 1_000,
            cache_full_refresh_interval_ms: 30 * 60 * 1_000,
        }
    }
}

impl RestrictedPathsConfig {
    /// Checks if the config has any restricted paths
    pub fn is_empty(&self) -> bool {
        self.path_restriction_metadata.is_empty()
    }

    /// Get the ACL file name, defaulting to ".slacl"
    pub fn acl_file_name(&self) -> &str {
        self.acl_file_name.as_str()
    }
}

/// Parsed contents of a restricted paths ACL file (.slacl)
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RestrictedPathsAclFile {
    /// REPO_REGION ACL protecting this directory
    /// e.x. "repos/hg/fbsource/=project1"
    repo_region_acl: MononokeIdentity,
    /// In most cases, we don't want to expose the name of the REPO_REGION ACL
    /// when we enforce access. Instead, we redirect the client to an AMP group
    /// that transitively provides access to the ACL.
    /// If not specified, will default to `repo_region_acl`.
    permission_request_group: Option<MononokeIdentity>,
    /// AMP group whose members are temporarily allowlisted to read this
    /// directory during rollout, so the tent owner can triage them before
    /// granting real access in the REPO_REGION ACL. `None` means no rollout
    /// allowlist: a caller must be allowlisted for every restricted path in a
    /// request for the allowlist to grant access.
    rollout_allowlist_group: Option<MononokeIdentity>,
    // TODO(T248660053): possibly add dry-run mode
}

impl RestrictedPathsAclFile {
    /// Create a new RestrictedPathsAclFile and ensure it meets all the requirements
    pub fn new(
        repo_region_acl: MononokeIdentity,
        permission_request_group: Option<MononokeIdentity>,
        rollout_allowlist_group: Option<MononokeIdentity>,
    ) -> Result<Self> {
        Self {
            repo_region_acl,
            permission_request_group,
            rollout_allowlist_group,
        }
        .validate()
    }

    /// REPO_REGION ACL protecting this directory
    /// e.x. "repos/hg/fbsource/=project1"
    pub fn repo_region_acl(&self) -> &MononokeIdentity {
        &self.repo_region_acl
    }

    /// In most cases, we don't want to expose the name of the REPO_REGION ACL
    /// when we enforce access. Instead, we redirect the client to an AMP group
    /// that transitively provides access to the ACL.
    /// If not specified, will default to `repo_region_acl`.
    pub fn permission_request_group(&self) -> Option<&MononokeIdentity> {
        self.permission_request_group.as_ref()
    }

    /// AMP group temporarily allowlisted to read this directory during rollout.
    pub fn rollout_allowlist_group(&self) -> Option<&MononokeIdentity> {
        self.rollout_allowlist_group.as_ref()
    }

    /// Run all the necessary validations on the ACL file
    fn validate(self) -> Result<Self> {
        match self.repo_region_acl().id_type() {
            "REPO_REGION" => {}
            acl_type => bail!("ACL must be of type REPO_REGION, got {acl_type}"),
        };

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;

    use super::*;

    fn mp(s: &str) -> MPath {
        MPath::new(s.as_bytes()).unwrap()
    }

    // What it tests: an exemption set must filter on at least one request
    // dimension.
    // Expected: empty matchers are rejected, and a single matcher is accepted.
    #[mononoke::test]
    fn test_enforcement_exemption_set_requires_a_matcher() -> Result<()> {
        assert!(
            EnforcementExemptionSet::new(RequestMatchers::default()).is_err(),
            "an exemption without a matcher would exempt every access"
        );
        let exemption = EnforcementExemptionSet::new(RequestMatchers {
            is_agent: Some(true),
            ..Default::default()
        })?;
        assert_eq!(
            exemption.matchers().is_agent,
            Some(true),
            "an exemption with a matcher should keep it"
        );
        Ok(())
    }

    /// Build a stage with the given dependency paths.
    fn stage(deps: Vec<&str>) -> DerivationPipelineStageConfig {
        DerivationPipelineStageConfig::new(deps.into_iter().map(mp).collect())
    }

    /// Build a `DerivationPipelineConfig` with the given (path, stage) pairs
    /// and sane defaults for everything else.
    fn pipeline_config(
        stages: Vec<(&str, DerivationPipelineStageConfig)>,
    ) -> DerivationPipelineConfig {
        DerivationPipelineConfig {
            stages_by_type: Default::default(),
            types: BTreeSet::from([DerivableType::Fsnodes]),
            bookmarks: vec![],
            stages: stages.into_iter().map(|(p, s)| (mp(p), s)).collect(),
            batch_size: NonZeroU64::new(100).unwrap(),
        }
    }

    /// Assert that `config.validate()` fails with an error message containing
    /// `substr`.
    #[track_caller]
    fn assert_rejects(config: DerivationPipelineConfig, substr: &str) {
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains(substr), "expected {substr:?}, got: {err}");
    }

    #[mononoke::test]
    fn test_pipeline_config_valid_dag_validates_successfully() {
        let config = pipeline_config(vec![
            ("", stage(vec!["a", "b"])),
            ("a", stage(vec![])),
            ("b", stage(vec![])),
        ]);
        config
            .validate()
            .expect("valid config should pass validation");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_empty_types() {
        let config = DerivationPipelineConfig {
            stages_by_type: Default::default(),
            types: BTreeSet::new(),
            ..pipeline_config(vec![("", stage(vec![]))])
        };
        assert_rejects(config, "at least one derivable type");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_non_prefix_dep_path() {
        // `fbcode/foo` depends on `scripts/bar` — not a prefix.
        let config = pipeline_config(vec![
            ("scripts/bar", stage(vec![])),
            ("fbcode/foo", stage(vec!["scripts/bar"])),
            ("", stage(vec!["fbcode/foo"])),
        ]);
        assert_rejects(config, "exactly one MPathElement deeper");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_dep_two_elements_deeper() {
        // `fbcode` depends on `fbcode/foo/bar` — two elements deeper.
        let config = pipeline_config(vec![
            ("fbcode/foo/bar", stage(vec![])),
            ("fbcode", stage(vec!["fbcode/foo/bar"])),
            ("", stage(vec!["fbcode"])),
        ]);
        assert_rejects(config, "exactly one MPathElement deeper");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_missing_dependency() {
        let config = pipeline_config(vec![("", stage(vec!["nonexistent"]))]);
        assert_rejects(config, "does not exist");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_no_root_stage() {
        let config = pipeline_config(vec![("a", stage(vec![]))]);
        assert_rejects(config, "stage at root");
    }

    #[mononoke::test]
    fn test_pipeline_config_rejects_orphan_stage() {
        let config = pipeline_config(vec![("", stage(vec![])), ("orphan", stage(vec![]))]);
        assert_rejects(config, "orphan");
    }

    #[mononoke::test]
    fn test_acl_manifest_mode_default_is_disabled() {
        assert_eq!(AclManifestMode::default(), AclManifestMode::Disabled);
    }
    #[mononoke::test]
    fn partition_cut_points_must_be_ordered_and_on_leaf_stages() {
        for cuts in [vec![0], vec![100, 100], vec![200, 100]] {
            let mut root = stage(vec![]);
            root.partition_cut_points = cuts;
            assert!(pipeline_config(vec![("", root)]).validate().is_err());
        }
        let mut root = stage(vec![]);
        root.partition_cut_points = vec![1, 100, 255];
        assert!(pipeline_config(vec![("", root.clone())]).validate().is_ok());
        root.dependencies = vec![mp("child")];
        assert!(
            pipeline_config(vec![("", root), ("child", stage(vec![]))])
                .validate()
                .is_err()
        );
    }

    // What it tests: a spec that sets both forms, seen as if it set only
    // `types`.
    // Expected: `_default` is enabled, so the enabled checks agree with its
    // manager; the named configs stay for requests that name them, but the
    // read sets are those of `types`; a spec with one form has no such view.
    #[mononoke::test]
    fn test_types_form() {
        let types = |types: &[DerivableType]| DerivedDataTypesConfig {
            types: types.iter().copied().collect(),
            ..Default::default()
        };
        let config = DerivedDataConfig {
            enabled_config_name: "default".to_owned(),
            available_configs: HashMap::from([
                ("default".to_owned(), types(&[DerivableType::Unodes])),
                (
                    DERIVED_DATA_DEFAULT_CONFIG.to_owned(),
                    types(&[DerivableType::Unodes, DerivableType::SkeletonManifests]),
                ),
                ("_available".to_owned(), types(&[DerivableType::Unodes])),
            ]),
            extra_types_available_for_read: HashSet::from([DerivableType::Fsnodes]),
            types_form_reads: Some(TypesFormReads {
                extra_types_available_for_read: HashSet::from([DerivableType::InferredCopyFrom]),
                wbc_excluded_types: HashSet::from([DerivableType::GitDeltaManifestsV3]),
            }),
            ..Default::default()
        };
        assert!(!config.is_enabled(DerivableType::SkeletonManifests));

        let types_form = config
            .types_form()
            .expect("a spec that sets both forms has a types form");
        assert_eq!(types_form.enabled_config_name, DERIVED_DATA_DEFAULT_CONFIG);
        assert!(
            types_form.is_enabled(DerivableType::SkeletonManifests),
            "the enabled checks follow `_default`"
        );
        assert!(
            types_form.available_configs.contains_key("default"),
            "requests that name a named config still find it"
        );
        assert_eq!(
            types_form.extra_types_available_for_read,
            HashSet::from([DerivableType::InferredCopyFrom]),
            "the read sets are those of `types`"
        );
        assert_eq!(
            types_form.wbc_excluded_types,
            HashSet::from([DerivableType::GitDeltaManifestsV3])
        );
        assert_eq!(
            types_form.types_form(),
            None,
            "a types-only spec has one form"
        );

        let named_only = DerivedDataConfig {
            enabled_config_name: "default".to_owned(),
            available_configs: HashMap::from([(
                "default".to_owned(),
                types(&[DerivableType::Unodes]),
            )]),
            ..Default::default()
        };
        assert_eq!(named_only.types_form(), None);
    }
}
