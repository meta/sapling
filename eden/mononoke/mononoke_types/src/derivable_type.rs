/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use anyhow::Result;
use anyhow::bail;
use serde::Deserialize;
use serde::Serialize;
use strum::AsRefStr;
use strum::Display;
use strum::EnumCount;
use strum::EnumIter;
use strum::EnumString;

use crate::thrift;

/// Enum which consolidates all available derived data types
/// It provides access to `const &'static str` representation to
/// use as Name of the derived data type, which is used to
/// identify or name data (for example lease keys) associated with this
/// particular derived data type.
/// It also provides `as_ref()` method for serialization.
/// and implements FromStr trait for deserialization.
#[derive(
    AsRefStr,
    EnumString,
    Display,
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    EnumCount,
    EnumIter,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize
)]
pub enum DerivableType {
    BlameV2,
    BlameV3,
    BssmV3,
    Ccsm,
    ChangesetInfo,
    DeletedManifests,
    Fastlog,
    FastlogV2,
    FileNodes,
    Fsnodes,
    HgChangesets,
    HgAugmentedManifests,
    GitCommits,
    GitDeltaManifestsV2,
    GitDeltaManifestsV3,
    InferredCopyFrom,
    SkeletonManifests,
    SkeletonManifestsV2,
    TestManifests,
    TestShardedManifests,
    Unodes,
    ContentManifests,
    DirectoryBranchClusterManifest,
    AclManifests,
    HistoryManifests,
}

// A set of types is a `u128` with one bit per type, at its discriminant. The
// discriminants are implicit, so they run from 0 to COUNT - 1.
const _: () = assert!(
    DerivableType::COUNT <= 128,
    "too many types for a u128 set of types"
);

/// Enum which consolidates all derived data types that can
/// be derived without having data derived for their parents.
#[derive(Clone, Copy, Debug, EnumIter, Eq, PartialEq)]
pub enum DerivableUntopologicallyVariant {
    AclManifests,
    BlameV3,
    BssmV3,
    Ccsm,
    HgAugmentedManifests,
    GitDeltaManifestsV3,
    InferredCopyFrom,
    SkeletonManifestsV2,
    TestShardedManifests,
}

/// Enum which consolidates all derived data types that support
/// multi-stage derivation via the PipelineDerivable trait.
#[derive(Clone, Copy, Debug, EnumIter, Eq, PartialEq)]
pub enum PipelineDerivableVariant {
    FileNodes,
    BssmV3,
    Ccsm,
    Fsnodes,
    Unodes,
    SkeletonManifests,
    SkeletonManifestsV2,
    BlameV2,
    Fastlog,
    AclManifests,
    HgChangesets,
    HgAugmentedManifests,
    ContentManifests,
    DeletedManifests,
}

impl DerivableType {
    pub fn from_name(s: &str) -> Result<Self> {
        // We need the duplication here to make it a `const fn` so it can be used in
        // BonsaiDerivable::NAME
        Ok(match s {
            "blame" => DerivableType::BlameV2,
            "blame_v3" => DerivableType::BlameV3,
            "bssm_v3" => DerivableType::BssmV3,
            "ccsm" => DerivableType::Ccsm,
            "changeset_info" => DerivableType::ChangesetInfo,
            "deleted_manifest" => DerivableType::DeletedManifests,
            "fastlog" => DerivableType::Fastlog,
            "fastlog_v2" => DerivableType::FastlogV2,
            "filenodes" => DerivableType::FileNodes,
            "fsnodes" => DerivableType::Fsnodes,
            "hgchangesets" => DerivableType::HgChangesets,
            "hg_augmented_manifests" => DerivableType::HgAugmentedManifests,
            "git_commits" => DerivableType::GitCommits,
            "git_delta_manifests_v2" => DerivableType::GitDeltaManifestsV2,
            "git_delta_manifests_v3" => DerivableType::GitDeltaManifestsV3,
            "inferred_copy_from" => DerivableType::InferredCopyFrom,
            "skeleton_manifests" => DerivableType::SkeletonManifests,
            "skeleton_manifests_v2" => DerivableType::SkeletonManifestsV2,
            "test_manifests" => DerivableType::TestManifests,
            "test_sharded_manifests" => DerivableType::TestShardedManifests,
            "unodes" => DerivableType::Unodes,
            "content_manifests" => DerivableType::ContentManifests,
            "directory_branch_cluster_manifest" => DerivableType::DirectoryBranchClusterManifest,
            "acl_manifests" => DerivableType::AclManifests,
            "history_manifests" => DerivableType::HistoryManifests,
            _ => bail!("invalid name for DerivedDataType: {s}"),
        })
    }
    pub const fn name(&self) -> &'static str {
        // We need the duplication here to make it a `const fn` so it can be used in
        // BonsaiDerivable::NAME
        match self {
            DerivableType::BlameV2 => "blame",
            DerivableType::BlameV3 => "blame_v3",
            DerivableType::BssmV3 => "bssm_v3",
            DerivableType::Ccsm => "ccsm",
            DerivableType::ChangesetInfo => "changeset_info",
            DerivableType::DeletedManifests => "deleted_manifest",
            DerivableType::Fastlog => "fastlog",
            DerivableType::FastlogV2 => "fastlog_v2",
            DerivableType::FileNodes => "filenodes",
            DerivableType::Fsnodes => "fsnodes",
            DerivableType::HgChangesets => "hgchangesets",
            DerivableType::HgAugmentedManifests => "hg_augmented_manifests",
            DerivableType::GitCommits => "git_commits",
            DerivableType::GitDeltaManifestsV2 => "git_delta_manifests_v2",
            DerivableType::GitDeltaManifestsV3 => "git_delta_manifests_v3",
            DerivableType::InferredCopyFrom => "inferred_copy_from",
            DerivableType::SkeletonManifests => "skeleton_manifests",
            DerivableType::SkeletonManifestsV2 => "skeleton_manifests_v2",
            DerivableType::TestManifests => "test_manifests",
            DerivableType::TestShardedManifests => "test_sharded_manifests",
            DerivableType::Unodes => "unodes",
            DerivableType::ContentManifests => "content_manifests",
            DerivableType::DirectoryBranchClusterManifest => "directory_branch_cluster_manifest",
            DerivableType::AclManifests => "acl_manifests",
            DerivableType::HistoryManifests => "history_manifests",
        }
    }
    /// The types this type's derivation reads. Each derived data type's
    /// `BonsaiDerivable::Dependencies` must name the same types, which
    /// `bulk_derivation` checks when it is compiled. Untopological derivation
    /// also reads `PredecessorDependencies`, which this leaves out.
    pub const fn dependencies(self) -> &'static [DerivableType] {
        match self {
            DerivableType::BssmV3 => &[DerivableType::SkeletonManifests],
            DerivableType::BlameV2 | DerivableType::DeletedManifests | DerivableType::Fastlog => {
                &[DerivableType::Unodes]
            }
            DerivableType::BlameV3 | DerivableType::FastlogV2 => &[DerivableType::HistoryManifests],
            DerivableType::DirectoryBranchClusterManifest => &[DerivableType::SkeletonManifestsV2],
            DerivableType::FileNodes => &[DerivableType::HgChangesets],
            DerivableType::GitDeltaManifestsV2 | DerivableType::GitDeltaManifestsV3 => {
                &[DerivableType::GitCommits]
            }
            DerivableType::HgAugmentedManifests => &[DerivableType::AclManifests],
            DerivableType::HgChangesets => &[DerivableType::HgAugmentedManifests],
            DerivableType::InferredCopyFrom => {
                &[DerivableType::ContentManifests, DerivableType::BssmV3]
            }
            DerivableType::AclManifests
            | DerivableType::Ccsm
            | DerivableType::ChangesetInfo
            | DerivableType::ContentManifests
            | DerivableType::Fsnodes
            | DerivableType::GitCommits
            | DerivableType::HistoryManifests
            | DerivableType::SkeletonManifests
            | DerivableType::SkeletonManifestsV2
            | DerivableType::TestManifests
            | DerivableType::TestShardedManifests
            | DerivableType::Unodes => &[],
        }
    }
    /// This type's bit in a set of types.
    pub const fn bit(self) -> u128 {
        match 1u128.checked_shl(self as u32) {
            Some(bit) => bit,
            None => panic!("a derived data type's discriminant must be below 128"),
        }
    }

    /// [`Self::dependencies`] as a set of [`Self::bit`]s, for compile-time
    /// checks.
    pub const fn dependency_mask(self) -> u128 {
        let dependencies = self.dependencies();
        let mut mask = 0;
        let mut i = 0;
        while i < dependencies.len() {
            mask |= dependencies[i].bit();
            i += 1;
        }
        mask
    }

    /// Whether a commit's data of this type is the commit's identity, so it
    /// can't be regenerated.
    pub fn is_commit_identity(self) -> bool {
        matches!(
            self,
            DerivableType::HgChangesets | DerivableType::GitCommits | DerivableType::FileNodes
        )
    }

    pub fn from_thrift(other: thrift::DerivedDataType) -> Result<Self> {
        Ok(match other {
            thrift::DerivedDataType::BLAME => Self::BlameV2,
            thrift::DerivedDataType::BLAME_V3 => Self::BlameV3,
            thrift::DerivedDataType::BSSM_V3 => Self::BssmV3,
            thrift::DerivedDataType::CCSM => Self::Ccsm,
            thrift::DerivedDataType::CHANGESET_INFO => Self::ChangesetInfo,
            thrift::DerivedDataType::DELETED_MANIFEST_V2 => Self::DeletedManifests,
            thrift::DerivedDataType::FASTLOG => Self::Fastlog,
            thrift::DerivedDataType::FASTLOG_V2 => Self::FastlogV2,
            thrift::DerivedDataType::FILENODE => Self::FileNodes,
            thrift::DerivedDataType::FSNODE => Self::Fsnodes,
            thrift::DerivedDataType::HG_CHANGESET => Self::HgChangesets,
            thrift::DerivedDataType::HG_AUGMENTED_MANIFEST => Self::HgAugmentedManifests,
            thrift::DerivedDataType::COMMIT_HANDLE => Self::GitCommits,
            thrift::DerivedDataType::GIT_DELTA_MANIFEST_V2 => Self::GitDeltaManifestsV2,
            thrift::DerivedDataType::GIT_DELTA_MANIFEST_V3 => Self::GitDeltaManifestsV3,
            thrift::DerivedDataType::INFERRED_COPY_FROM => Self::InferredCopyFrom,
            thrift::DerivedDataType::SKELETON_MANIFEST => Self::SkeletonManifests,
            thrift::DerivedDataType::SKELETON_MANIFEST_V2 => Self::SkeletonManifestsV2,
            thrift::DerivedDataType::TEST_MANIFEST => Self::TestManifests,
            thrift::DerivedDataType::TEST_SHARDED_MANIFEST => Self::TestShardedManifests,
            thrift::DerivedDataType::UNODE => Self::Unodes,
            thrift::DerivedDataType::CONTENT_MANIFEST => Self::ContentManifests,
            thrift::DerivedDataType::DIRECTORY_BRANCH_CLUSTER_MANIFEST => {
                Self::DirectoryBranchClusterManifest
            }
            thrift::DerivedDataType::ACL_MANIFEST => Self::AclManifests,
            thrift::DerivedDataType::HISTORY_MANIFEST => Self::HistoryManifests,
            _ => bail!("invalid thrift value for DerivedDataType: {other:?}"),
        })
    }
    pub fn into_thrift(&self) -> thrift::DerivedDataType {
        match self {
            Self::BlameV2 => thrift::DerivedDataType::BLAME,
            Self::BlameV3 => thrift::DerivedDataType::BLAME_V3,
            Self::BssmV3 => thrift::DerivedDataType::BSSM_V3,
            Self::Ccsm => thrift::DerivedDataType::CCSM,
            Self::ChangesetInfo => thrift::DerivedDataType::CHANGESET_INFO,
            Self::DeletedManifests => thrift::DerivedDataType::DELETED_MANIFEST_V2,
            Self::Fastlog => thrift::DerivedDataType::FASTLOG,
            Self::FastlogV2 => thrift::DerivedDataType::FASTLOG_V2,
            Self::FileNodes => thrift::DerivedDataType::FILENODE,
            Self::Fsnodes => thrift::DerivedDataType::FSNODE,
            Self::HgChangesets => thrift::DerivedDataType::HG_CHANGESET,
            Self::HgAugmentedManifests => thrift::DerivedDataType::HG_AUGMENTED_MANIFEST,
            Self::GitCommits => thrift::DerivedDataType::COMMIT_HANDLE,
            Self::GitDeltaManifestsV2 => thrift::DerivedDataType::GIT_DELTA_MANIFEST_V2,
            Self::GitDeltaManifestsV3 => thrift::DerivedDataType::GIT_DELTA_MANIFEST_V3,
            Self::InferredCopyFrom => thrift::DerivedDataType::INFERRED_COPY_FROM,
            Self::SkeletonManifests => thrift::DerivedDataType::SKELETON_MANIFEST,
            Self::SkeletonManifestsV2 => thrift::DerivedDataType::SKELETON_MANIFEST_V2,
            Self::TestManifests => thrift::DerivedDataType::TEST_MANIFEST,
            Self::TestShardedManifests => thrift::DerivedDataType::TEST_SHARDED_MANIFEST,
            Self::Unodes => thrift::DerivedDataType::UNODE,
            Self::ContentManifests => thrift::DerivedDataType::CONTENT_MANIFEST,
            Self::DirectoryBranchClusterManifest => {
                thrift::DerivedDataType::DIRECTORY_BRANCH_CLUSTER_MANIFEST
            }
            Self::AclManifests => thrift::DerivedDataType::ACL_MANIFEST,
            Self::HistoryManifests => thrift::DerivedDataType::HISTORY_MANIFEST,
            // If the compiler reminds you to add something here, please don't forget to also
            // update the `from_thrift` implementation above.
            // The unit test: `thrift_derived_data_type_conversion_must_be_bidirectional` in this
            // file should prevent you from forgetting at diff time.
        }
    }
    pub fn into_derivable_untopologically_variant(self) -> Result<DerivableUntopologicallyVariant> {
        match self {
            DerivableType::AclManifests => Ok(DerivableUntopologicallyVariant::AclManifests),
            DerivableType::BlameV3 => Ok(DerivableUntopologicallyVariant::BlameV3),
            DerivableType::BssmV3 => Ok(DerivableUntopologicallyVariant::BssmV3),
            DerivableType::Ccsm => Ok(DerivableUntopologicallyVariant::Ccsm),
            DerivableType::HgAugmentedManifests => {
                Ok(DerivableUntopologicallyVariant::HgAugmentedManifests)
            }
            DerivableType::GitDeltaManifestsV3 => {
                Ok(DerivableUntopologicallyVariant::GitDeltaManifestsV3)
            }
            DerivableType::InferredCopyFrom => {
                Ok(DerivableUntopologicallyVariant::InferredCopyFrom)
            }
            DerivableType::SkeletonManifestsV2 => {
                Ok(DerivableUntopologicallyVariant::SkeletonManifestsV2)
            }
            DerivableType::TestShardedManifests => {
                Ok(DerivableUntopologicallyVariant::TestShardedManifests)
            }
            _ => bail!(
                "{} is not an untopologically derived data type",
                self.name()
            ),
        }
    }
    pub fn into_pipeline_derivable_variant(self) -> Result<PipelineDerivableVariant> {
        match self {
            DerivableType::FileNodes => Ok(PipelineDerivableVariant::FileNodes),
            DerivableType::BssmV3 => Ok(PipelineDerivableVariant::BssmV3),
            DerivableType::Ccsm => Ok(PipelineDerivableVariant::Ccsm),
            DerivableType::Fsnodes => Ok(PipelineDerivableVariant::Fsnodes),
            DerivableType::Unodes => Ok(PipelineDerivableVariant::Unodes),
            DerivableType::SkeletonManifests => Ok(PipelineDerivableVariant::SkeletonManifests),
            DerivableType::SkeletonManifestsV2 => Ok(PipelineDerivableVariant::SkeletonManifestsV2),
            DerivableType::BlameV2 => Ok(PipelineDerivableVariant::BlameV2),
            DerivableType::Fastlog => Ok(PipelineDerivableVariant::Fastlog),
            DerivableType::AclManifests => Ok(PipelineDerivableVariant::AclManifests),
            DerivableType::HgChangesets => Ok(PipelineDerivableVariant::HgChangesets),
            DerivableType::HgAugmentedManifests => {
                Ok(PipelineDerivableVariant::HgAugmentedManifests)
            }
            DerivableType::ContentManifests => Ok(PipelineDerivableVariant::ContentManifests),
            DerivableType::DeletedManifests => Ok(PipelineDerivableVariant::DeletedManifests),
            _ => bail!("{} does not support derivation pipeline", self.name()),
        }
    }
}

impl PipelineDerivableVariant {
    pub fn into_derivable_type(self) -> DerivableType {
        match self {
            PipelineDerivableVariant::FileNodes => DerivableType::FileNodes,
            PipelineDerivableVariant::BssmV3 => DerivableType::BssmV3,
            PipelineDerivableVariant::Ccsm => DerivableType::Ccsm,
            PipelineDerivableVariant::Fsnodes => DerivableType::Fsnodes,
            PipelineDerivableVariant::Unodes => DerivableType::Unodes,
            PipelineDerivableVariant::SkeletonManifests => DerivableType::SkeletonManifests,
            PipelineDerivableVariant::SkeletonManifestsV2 => DerivableType::SkeletonManifestsV2,
            PipelineDerivableVariant::BlameV2 => DerivableType::BlameV2,
            PipelineDerivableVariant::Fastlog => DerivableType::Fastlog,
            PipelineDerivableVariant::AclManifests => DerivableType::AclManifests,
            PipelineDerivableVariant::HgChangesets => DerivableType::HgChangesets,
            PipelineDerivableVariant::HgAugmentedManifests => DerivableType::HgAugmentedManifests,
            PipelineDerivableVariant::ContentManifests => DerivableType::ContentManifests,
            PipelineDerivableVariant::DeletedManifests => DerivableType::DeletedManifests,
        }
    }
}

impl DerivableUntopologicallyVariant {
    pub fn into_derivable_type(self) -> DerivableType {
        match self {
            DerivableUntopologicallyVariant::AclManifests => DerivableType::AclManifests,
            DerivableUntopologicallyVariant::BlameV3 => DerivableType::BlameV3,
            DerivableUntopologicallyVariant::BssmV3 => DerivableType::BssmV3,
            DerivableUntopologicallyVariant::Ccsm => DerivableType::Ccsm,
            DerivableUntopologicallyVariant::HgAugmentedManifests => {
                DerivableType::HgAugmentedManifests
            }
            DerivableUntopologicallyVariant::GitDeltaManifestsV3 => {
                DerivableType::GitDeltaManifestsV3
            }
            DerivableUntopologicallyVariant::InferredCopyFrom => DerivableType::InferredCopyFrom,
            DerivableUntopologicallyVariant::SkeletonManifestsV2 => {
                DerivableType::SkeletonManifestsV2
            }
            DerivableUntopologicallyVariant::TestShardedManifests => {
                DerivableType::TestShardedManifests
            }
        }
    }
}

/// The prefix of a regeneration's keys: none for regeneration 1, then
/// `r<N>.`. Every key of the type that isn't content-addressed carries it
/// after the type's part, as blobstore mapping keys do.
pub fn regeneration_key_prefix(regeneration: u32) -> String {
    match regeneration {
        1 => String::new(),
        regeneration => format!("r{regeneration}."),
    }
}

/// The highest regeneration `derivable_type` may have, for a type with blobs
/// keyed by another object's id and no regeneration in the key: a later
/// regeneration's puts would keep the earlier one's blobs. Lift a limit once
/// all of the type's keys carry the regeneration.
fn highest_regeneration(derivable_type: DerivableType) -> Option<u32> {
    match derivable_type {
        // Per-file blame blobs are keyed by file unode id.
        DerivableType::BlameV2 => Some(1),
        // Fastlog batches are keyed by unode id. Regeneration 2 came with
        // unode v2, whose ids differ, so only a later one would collide.
        DerivableType::Fastlog => Some(2),
        // Root blobs are keyed by the Hg manifest id.
        DerivableType::HgAugmentedManifests => Some(1),
        _ => None,
    }
}

/// One regeneration of a derived data type: the type's data, derived again
/// with the same meaning under keys no other regeneration uses. Regeneration
/// 1 is the original derivation. A change in what the data means is a new
/// type, not a regeneration.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize
)]
#[serde(try_from = "RawRegeneration")]
pub struct DerivedDataRegeneration {
    derivable_type: DerivableType,
    number: u32,
}

/// A regeneration as serialized, read back through `try_new`.
#[derive(Deserialize)]
struct RawRegeneration {
    derivable_type: DerivableType,
    number: u32,
}

impl TryFrom<RawRegeneration> for DerivedDataRegeneration {
    type Error = anyhow::Error;

    fn try_from(raw: RawRegeneration) -> Result<Self> {
        Self::try_new(raw.derivable_type, raw.number)
    }
}

impl DerivedDataRegeneration {
    /// Regeneration `number` of `derivable_type`, if it can exist: numbers
    /// start at 1, commit-identity types and blame v2 have only regeneration 1,
    /// and an XDB mapping stores the number as an `i32`.
    pub fn try_new(derivable_type: DerivableType, number: u32) -> Result<Self> {
        let regeneration = Self {
            derivable_type,
            number,
        };
        if number == 0 {
            bail!("{regeneration} does not exist: regenerations start at 1");
        }
        if number > 1 && derivable_type.is_commit_identity() {
            bail!(
                "{regeneration} does not exist: {} is commit identity, so it can't be regenerated",
                derivable_type.name()
            );
        }
        if let Some(highest) = highest_regeneration(derivable_type)
            && number > highest
        {
            bail!(
                "{regeneration} does not exist: {} has no regeneration above {highest} until all its keys carry the regeneration",
                derivable_type.name()
            );
        }
        if i32::try_from(number).is_err() {
            bail!("{regeneration} does not exist: regenerations must fit an XDB version");
        }
        Ok(regeneration)
    }

    /// The original derivation of `derivable_type`, which every type has.
    pub fn original(derivable_type: DerivableType) -> Self {
        Self {
            derivable_type,
            number: 1,
        }
    }

    pub fn derivable_type(self) -> DerivableType {
        self.derivable_type
    }

    pub fn number(self) -> u32 {
        self.number
    }

    /// The prefix of this regeneration's keys (`regeneration_key_prefix`).
    pub fn key_prefix(self) -> String {
        regeneration_key_prefix(self.number)
    }

    /// The number as the version of XDB mappings.
    pub fn xdb_version(self) -> i32 {
        i32::try_from(self.number).expect("try_new checks it fits")
    }
}

impl std::fmt::Display for DerivedDataRegeneration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.number == 1 {
            write!(f, "{}", self.derivable_type.name())
        } else {
            write!(f, "{} r{}", self.derivable_type.name(), self.number)
        }
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use strum::IntoEnumIterator;

    use super::DerivableType;
    use super::DerivableUntopologicallyVariant;
    use super::DerivedDataRegeneration;
    use super::PipelineDerivableVariant;

    #[mononoke::test]
    fn test_regenerations() {
        let regeneration = |derivable_type, number| {
            DerivedDataRegeneration::try_new(derivable_type, number).unwrap()
        };
        assert_eq!(regeneration(DerivableType::Unodes, 1).key_prefix(), "");
        assert_eq!(regeneration(DerivableType::Unodes, 3).key_prefix(), "r3.");
        assert_eq!(regeneration(DerivableType::Fastlog, 2).key_prefix(), "r2.");
        assert_eq!(
            regeneration(DerivableType::GitDeltaManifestsV3, 5).key_prefix(),
            "r5."
        );
        assert!(DerivedDataRegeneration::try_new(DerivableType::HgChangesets, 2).is_err());
        assert!(DerivedDataRegeneration::try_new(DerivableType::BlameV2, 2).is_err());
        assert!(DerivedDataRegeneration::try_new(DerivableType::Fastlog, 2).is_ok());
        assert!(DerivedDataRegeneration::try_new(DerivableType::Fastlog, 3).is_err());
        assert!(DerivedDataRegeneration::try_new(DerivableType::HgAugmentedManifests, 2).is_err());
        assert!(DerivedDataRegeneration::try_new(DerivableType::BlameV3, 2).is_ok());
        assert!(DerivedDataRegeneration::try_new(DerivableType::Unodes, 0).is_err());

        // Deserializing checks the same, so a stored regeneration is valid too.
        let r3 = regeneration(DerivableType::Unodes, 3);
        let json = serde_json::to_string(&r3).unwrap();
        assert_eq!(
            serde_json::from_str::<DerivedDataRegeneration>(&json).unwrap(),
            r3
        );
        for invalid in [
            r#"{"derivable_type":"HgChangesets","number":2}"#,
            r#"{"derivable_type":"Unodes","number":0}"#,
            r#"{"derivable_type":"Unodes","number":3000000000}"#,
        ] {
            assert!(
                serde_json::from_str::<DerivedDataRegeneration>(invalid).is_err(),
                "{invalid} must not deserialize"
            );
        }
        assert!(DerivedDataRegeneration::try_new(DerivableType::Unodes, u32::MAX).is_err());
        assert_eq!(
            DerivedDataRegeneration::original(DerivableType::Unodes),
            regeneration(DerivableType::Unodes, 1)
        );

        assert_eq!(regeneration(DerivableType::BlameV3, 3).xdb_version(), 3);
        assert_eq!(regeneration(DerivableType::Unodes, 1).to_string(), "unodes");
        assert_eq!(
            regeneration(DerivableType::Unodes, 2).to_string(),
            "unodes r2"
        );
    }

    #[mononoke::test]
    fn thrift_derived_data_type_conversion_must_be_bidirectional() {
        for variant in DerivableType::iter() {
            assert_eq!(
                variant,
                DerivableType::from_thrift(variant.into_thrift())
                    .expect("Failed to convert back to DerivableType from thrift")
            );
        }
    }
    #[mononoke::test]
    fn name_derived_data_type_conversion_must_be_bidirectional() {
        for variant in DerivableType::iter() {
            assert_eq!(
                variant,
                DerivableType::from_name(variant.name()).expect(
                    "Failed to convert back to DerivableType from its string representation with DerivableType::name"
                )
            );
        }
    }

    #[mononoke::test]
    fn pipeline_derivable_variant_into_derivable_type_is_bidirectional() {
        for variant in PipelineDerivableVariant::iter() {
            assert_eq!(
                variant,
                variant
                    .into_derivable_type()
                    .into_pipeline_derivable_variant()
                    .expect(
                        "Failed to convert back to PipelineDerivableVariant from DerivableType"
                    )
            );
        }
    }

    #[mononoke::test]
    fn derivable_untopologically_variant_into_derivable_type_is_bidirectional() {
        for variant in DerivableUntopologicallyVariant::iter() {
            assert_eq!(
                variant,
                variant
                    .into_derivable_type()
                    .into_derivable_untopologically_variant()
                    .expect("Failed to convert back to DerivableUntopologicallyVariant from DerivableType")
            );
        }
    }
}
