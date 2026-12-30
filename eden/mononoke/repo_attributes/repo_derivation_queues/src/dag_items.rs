/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use std::str::FromStr;

use anyhow::Context;
use anyhow::Result;
use anyhow::anyhow;
use bytes::Bytes;
use clientinfo::ClientInfo;
use derived_data_manager::DerivableType;
use derived_data_manager::DerivedDataManager;
use ephemeral_blobstore::BubbleId;
use fbthrift::compact_protocol;
use metaconfig_types::CONFIGLESS_DERIVED_DATA;
use mononoke_types::ChangesetId;
use mononoke_types::DerivedDataRegeneration;
use mononoke_types::RepositoryId;
use mononoke_types::Timestamp;
use serde::Deserialize;
use serde::Serialize;

use crate::InternalError;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivationDagItem {
    pub dag_item_id: DagItemId,
    pub dag_item_info: DagItemInfo,
    pub deps: Vec<DagItemDep>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DagItemDep {
    pub dag_item_id: DagItemId,
    pub head_cs_id: ChangesetId,
}

/// What a queue item derives: a type with a named config, or a regeneration, in the
/// repo's configless scope (`CONFIGLESS_DERIVED_DATA`).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DerivationTarget {
    Config {
        config_name: String,
        derived_data_type: DerivableType,
    },
    Regeneration(DerivedDataRegeneration),
}

impl DerivationTarget {
    /// The target `manager` derives `derived_data_type` for: a regeneration if the
    /// manager is configless, else the type with the manager's config.
    pub fn for_manager(
        manager: &DerivedDataManager,
        derived_data_type: DerivableType,
    ) -> Result<Self> {
        let config_name = manager.config_name();
        if config_name == CONFIGLESS_DERIVED_DATA {
            Ok(Self::Regeneration(manager.regeneration(derived_data_type)?))
        } else {
            Ok(Self::Config {
                config_name,
                derived_data_type,
            })
        }
    }

    /// The queue scope: the config name, or `_` for regenerations.
    pub fn scope(&self) -> &str {
        match self {
            Self::Config { config_name, .. } => config_name,
            Self::Regeneration(_) => CONFIGLESS_DERIVED_DATA,
        }
    }

    pub fn derived_data_type(&self) -> DerivableType {
        match self {
            Self::Config {
                derived_data_type, ..
            } => *derived_data_type,
            Self::Regeneration(regeneration) => regeneration.derivable_type(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DagItemId {
    pub repo_id: RepositoryId,
    pub target: DerivationTarget,
    pub root_cs_id: ChangesetId,
}

impl DagItemId {
    pub fn new(repo_id: RepositoryId, target: DerivationTarget, root_cs_id: ChangesetId) -> Self {
        Self {
            repo_id,
            target,
            root_cs_id,
        }
    }

    /// An item of a named config's scope.
    pub fn for_config(
        repo_id: RepositoryId,
        config_name: String,
        derived_data_type: DerivableType,
        root_cs_id: ChangesetId,
    ) -> Self {
        Self::new(
            repo_id,
            DerivationTarget::Config {
                config_name,
                derived_data_type,
            },
            root_cs_id,
        )
    }

    /// The item's name within its scope: `<Type>_<cs>` for a named config, and
    /// `<Type>_r<N>_<cs>` for a regeneration. Type names have no underscores, so the
    /// parts split unambiguously (`test_every_type_round_trips` checks them).
    pub fn suffix(&self) -> String {
        match &self.target {
            DerivationTarget::Config {
                derived_data_type, ..
            } => format!("{}_{}", derived_data_type, self.root_cs_id),
            DerivationTarget::Regeneration(regeneration) => format!(
                "{}_r{}_{}",
                regeneration.derivable_type(),
                regeneration.number(),
                self.root_cs_id
            ),
        }
    }

    pub fn target(&self) -> &DerivationTarget {
        &self.target
    }

    pub fn scope(&self) -> &str {
        self.target.scope()
    }

    pub fn derived_data_type(&self) -> DerivableType {
        self.target.derived_data_type()
    }

    pub fn root_cs_id(&self) -> ChangesetId {
        self.root_cs_id
    }

    /// Parses an item's name within `scope`; see `suffix`.
    pub fn from_suffix(suffix: &str, repo_id: RepositoryId, scope: &str) -> Result<Self> {
        let parse_type = |name: &str| {
            name.parse::<DerivableType>()
                .with_context(|| format!("While parsing DerivableType from suffix {suffix}"))
        };
        let parse_cs = |cs: &str| {
            ChangesetId::from_str(cs)
                .with_context(|| format!("While parsing ChangesetId from suffix {suffix}"))
        };
        let parts: Vec<&str> = suffix.split('_').collect();
        let (target, cs_id_str) = match (scope, &parts[..]) {
            (CONFIGLESS_DERIVED_DATA, [type_name, regeneration, cs]) => {
                let regeneration = regeneration
                    .strip_prefix('r')
                    .and_then(|n| n.parse().ok())
                    .ok_or_else(|| anyhow!("Invalid regeneration in DagItemId suffix {suffix}"))?;
                let regeneration =
                    DerivedDataRegeneration::try_new(parse_type(type_name)?, regeneration)?;
                (DerivationTarget::Regeneration(regeneration), *cs)
            }
            (CONFIGLESS_DERIVED_DATA, _) => {
                return Err(anyhow!(
                    "Invalid configless DagItemId suffix format: {suffix}"
                ));
            }
            (config_name, [type_name, cs]) => (
                DerivationTarget::Config {
                    config_name: config_name.to_owned(),
                    derived_data_type: parse_type(type_name)?,
                },
                *cs,
            ),
            _ => return Err(anyhow!("Invalid DagItemId suffix format: {suffix}")),
        };
        Ok(Self::new(repo_id, target, parse_cs(cs_id_str)?))
    }
}

fn default_derivation_priority() -> derivation_queue_thrift::DerivationPriority {
    derivation_queue_thrift::DerivationPriority::LOW
}

/// Convert a DerivationPriority to a string for logging.
pub fn derivation_priority_to_str(
    priority: derivation_queue_thrift::DerivationPriority,
) -> &'static str {
    match priority {
        derivation_queue_thrift::DerivationPriority::LOW => "low",
        derivation_queue_thrift::DerivationPriority::HIGH => "high",
        _ => "unknown",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagItemInfo {
    head_cs_id: ChangesetId,
    bubble_id: Option<BubbleId>,
    enqueue_timestamp: Option<Timestamp>,
    client_info: Option<ClientInfo>,
    retry_count: u64,
    #[serde(default = "default_derivation_priority")]
    priority: derivation_queue_thrift::DerivationPriority,
}

impl DagItemInfo {
    fn new(
        head_cs_id: ChangesetId,
        bubble_id: Option<BubbleId>,
        client_info: Option<&ClientInfo>,
        priority: derivation_queue_thrift::DerivationPriority,
    ) -> Self {
        let enqueue_timestamp = Some(Timestamp::now());
        Self {
            head_cs_id,
            bubble_id,
            enqueue_timestamp,
            client_info: client_info.cloned(),
            retry_count: 0,
            priority,
        }
    }

    pub fn priority(&self) -> derivation_queue_thrift::DerivationPriority {
        self.priority
    }

    fn to_thrift(&self) -> derivation_queue_thrift::DagItemInfo {
        derivation_queue_thrift::DagItemInfo {
            head_cs_id: self.head_cs_id.into_thrift(),
            bubble_id: self.bubble_id.map(|bubble_id| bubble_id.into()),
            enqueue_timestamp: self.enqueue_timestamp.map(Timestamp::into_thrift),
            client_info: self
                .client_info
                .as_ref()
                .and_then(|info| info.to_json().ok()),
            retry_count: Some(self.retry_count as i64),
            priority: self.priority,
        }
    }

    fn from_thrift(dag_item_info: derivation_queue_thrift::DagItemInfo) -> Result<Self> {
        Ok(Self {
            head_cs_id: ChangesetId::from_thrift(dag_item_info.head_cs_id)?,
            bubble_id: dag_item_info
                .bubble_id
                .map(|bubble_id| {
                    BubbleId::try_from(bubble_id)
                        .map_err(|_| anyhow!("Invalid bubble id {bubble_id}"))
                })
                .transpose()?,
            enqueue_timestamp: dag_item_info.enqueue_timestamp.map(Timestamp::from_thrift),
            client_info: dag_item_info
                .client_info
                .as_deref()
                .and_then(|info| ClientInfo::from_json(info).ok()),
            retry_count: dag_item_info.retry_count.unwrap_or(0) as u64,
            priority: dag_item_info.priority,
        })
    }

    pub fn serialize(&self) -> Bytes {
        compact_protocol::serialize(self.to_thrift())
    }

    pub fn deserialize(data: &[u8]) -> Result<Self> {
        Self::from_thrift(compact_protocol::deserialize(data)?)
    }

    pub fn increment_retry_count(&mut self) {
        self.retry_count += 1;
    }

    pub fn retry_count(&self) -> u64 {
        self.retry_count
    }

    pub fn set_priority(&mut self, priority: derivation_queue_thrift::DerivationPriority) {
        self.priority = priority;
    }

    pub fn head_cs_id(&self) -> ChangesetId {
        self.head_cs_id
    }

    pub fn enqueue_timestamp(&self) -> Option<Timestamp> {
        self.enqueue_timestamp
    }

    pub fn client_info(&self) -> Option<&ClientInfo> {
        self.client_info.as_ref()
    }

    pub fn bubble_id(&self) -> Option<BubbleId> {
        self.bubble_id
    }
}

impl DerivationDagItem {
    pub fn new(
        repo_id: RepositoryId,
        target: DerivationTarget,
        root_cs_id: ChangesetId,
        head_cs_id: ChangesetId,
        bubble_id: Option<BubbleId>,
        deps: Vec<DagItemDep>,
        client_info: Option<&ClientInfo>,
        priority: derivation_queue_thrift::DerivationPriority,
    ) -> Result<DerivationDagItem, InternalError> {
        let dag_item_id = DagItemId::new(repo_id, target, root_cs_id);
        let dag_item_info = DagItemInfo::new(head_cs_id, bubble_id, client_info, priority);
        if deps.iter().any(|d| d.dag_item_id == dag_item_id) {
            return Err(InternalError::CircularDependency(dag_item_id));
        }
        Ok(Self {
            dag_item_id,
            dag_item_info,
            deps,
        })
    }

    pub fn id(&self) -> &DagItemId {
        &self.dag_item_id
    }

    pub fn info(&self) -> &DagItemInfo {
        &self.dag_item_info
    }

    pub fn repo_id(&self) -> RepositoryId {
        self.dag_item_id.repo_id
    }

    pub fn target(&self) -> &DerivationTarget {
        self.dag_item_id.target()
    }

    pub fn scope(&self) -> &str {
        self.dag_item_id.scope()
    }

    pub fn derived_data_type(&self) -> DerivableType {
        self.dag_item_id.derived_data_type()
    }

    pub fn root_cs_id(&self) -> ChangesetId {
        self.dag_item_id.root_cs_id
    }

    pub fn head_cs_id(&self) -> ChangesetId {
        self.dag_item_info.head_cs_id
    }

    pub fn bubble_id(&self) -> Option<BubbleId> {
        self.dag_item_info.bubble_id
    }

    pub fn enqueue_timestamp(&self) -> Option<Timestamp> {
        self.dag_item_info.enqueue_timestamp
    }

    pub fn client_info(&self) -> Option<&ClientInfo> {
        self.dag_item_info.client_info.as_ref()
    }

    pub fn retry_count(&self) -> u64 {
        self.dag_item_info.retry_count
    }

    pub fn priority(&self) -> derivation_queue_thrift::DerivationPriority {
        self.dag_item_info.priority
    }

    pub fn deps(&self) -> &Vec<DagItemDep> {
        &self.deps
    }
}

impl TryFrom<&str> for DagItemId {
    type Error = anyhow::Error;

    fn try_from(path: &str) -> Result<Self> {
        // expecting format `/mononoke_derivation/<node_type>/<repo_id>/<scope>/<suffix>`
        let items: Vec<&str> = path.split('/').collect();
        match items[..] {
            ["", _, _, repo_id_str, scope, suffix] => {
                let repo_id = repo_id_str.parse::<RepositoryId>()?;
                Self::from_suffix(suffix, repo_id, scope)
            }
            _ => Err(anyhow!("Couldn't parse {path} into DagItemId")),
        }
    }
}

#[cfg(test)]
mod tests {
    use mononoke_macros::mononoke;
    use strum::IntoEnumIterator;

    use super::*;

    #[mononoke::test]
    fn test_suffixes() -> Result<()> {
        let repo_id = RepositoryId::new(1);
        let cs_id = ChangesetId::from_bytes([3; 32])?;
        let named =
            DagItemId::for_config(repo_id, "default".to_owned(), DerivableType::Unodes, cs_id);
        let regeneration = DagItemId::new(
            repo_id,
            DerivationTarget::Regeneration(DerivedDataRegeneration::try_new(
                DerivableType::BlameV3,
                2,
            )?),
            cs_id,
        );
        assert_eq!(named.suffix(), format!("Unodes_{cs_id}"));
        assert_eq!(regeneration.suffix(), format!("BlameV3_r2_{cs_id}"));
        assert_eq!(
            DagItemId::from_suffix(&named.suffix(), repo_id, "default")?,
            named
        );
        assert_eq!(
            DagItemId::from_suffix(&regeneration.suffix(), repo_id, CONFIGLESS_DERIVED_DATA)?,
            regeneration
        );
        assert_eq!(
            DagItemId::try_from(
                format!("/mononoke_derivation/needed/1/_/{}", regeneration.suffix()).as_str()
            )?,
            regeneration
        );
        assert!(
            DagItemId::from_suffix(&named.suffix(), repo_id, CONFIGLESS_DERIVED_DATA).is_err(),
            "configless items carry a regeneration"
        );
        assert!(DagItemId::from_suffix(&regeneration.suffix(), repo_id, "default").is_err());
        Ok(())
    }

    #[mononoke::test]
    fn test_every_type_round_trips() -> Result<()> {
        let repo_id = RepositoryId::new(1);
        let cs_id = ChangesetId::from_bytes([3; 32])?;
        for derivable_type in DerivableType::iter() {
            let named = DagItemId::for_config(repo_id, "default".to_owned(), derivable_type, cs_id);
            assert_eq!(
                DagItemId::from_suffix(&named.suffix(), repo_id, "default")?,
                named
            );
            for regeneration in [1, 2] {
                let Ok(regeneration) =
                    DerivedDataRegeneration::try_new(derivable_type, regeneration)
                else {
                    continue;
                };
                let item =
                    DagItemId::new(repo_id, DerivationTarget::Regeneration(regeneration), cs_id);
                assert_eq!(
                    DagItemId::from_suffix(&item.suffix(), repo_id, CONFIGLESS_DERIVED_DATA)?,
                    item
                );
            }
        }
        Ok(())
    }
}
