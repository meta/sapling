/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Settings that are the same for every service or set per service, resolved
//! for the service a job runs.

use std::collections::HashMap;

use anyhow::Result;
use anyhow::bail;
use metaconfig_types::ShardedService;
use repos::MononokeService;
use repos::RawPerServiceBool;

/// The value of `setting` for `service`: the value for every service, the
/// service's entry, or the value for the others. A job that doesn't know its
/// service gets the value for the others, and an unset setting has no value.
pub(crate) fn for_service(
    setting: Option<&RawPerServiceBool>,
    service: Option<MononokeService>,
) -> Result<Option<bool>> {
    match setting {
        None => Ok(None),
        Some(RawPerServiceBool::all(value)) => Ok(Some(*value)),
        Some(RawPerServiceBool::per_service(values)) => {
            let own = service.and_then(|service| {
                values
                    .services
                    .as_ref()
                    .and_then(|services| services.get(&service).copied())
            });
            Ok(own.or(values.others))
        }
        Some(RawPerServiceBool::UnknownField(field)) => {
            bail!("Unknown per-service variant {field}")
        }
    }
}

/// The service whose per-service settings apply to a job registered with
/// ShardManager as `sharded`, when the job runs as `job`: the async requests
/// worker and the backfill worker register under the same name, as do the LFS
/// server and the git LFS server.
fn sharded_service_owner(
    sharded: &ShardedService,
    job: Option<MononokeService>,
) -> MononokeService {
    use MononokeService as S;
    match sharded {
        ShardedService::SaplingRemoteApi => S::SLAPI_SERVER,
        ShardedService::SourceControlService => S::SCS_SERVER,
        ShardedService::DerivedDataService => S::DERIVED_DATA_SERVICE,
        ShardedService::LandService => S::LAND_SERVICE,
        ShardedService::DerivationWorker => S::DERIVATION_WORKER,
        ShardedService::LargeFilesService => match job {
            Some(S::GIT_LFS_SERVER) => S::GIT_LFS_SERVER,
            _ => S::LFS_SERVER,
        },
        ShardedService::AsyncRequestsWorker => match job {
            Some(S::BACKFILL_WORKER) => S::BACKFILL_WORKER,
            _ => S::ASYNC_REQUESTS_WORKER,
        },
        ShardedService::WalkerScrubAll => S::WALKER_SCRUB,
        ShardedService::WalkerValidateAll => S::WALKER_VALIDATE,
        ShardedService::DerivedDataTailer => S::DERIVED_DATA_TAILER,
        ShardedService::DiffService => S::DIFF_SERVICE,
        ShardedService::MononokeGitServer => S::GIT_SERVER,
        ShardedService::RepoMetadataLogger => S::REPO_METADATA_LOGGER,
        ShardedService::ModernSync => S::MODERN_SYNC,
        ShardedService::BookmarkService => S::BOOKMARK_SERVICE,
        ShardedService::GitBundleGenerator => S::GIT_BUNDLE_GENERATOR,
        ShardedService::DerivationPipelineTailer => S::DERIVATION_PIPELINE_TAILER,
        ShardedService::DerivationPipelineWorker => S::DERIVATION_PIPELINE_WORKER,
        ShardedService::P4Sync => S::P4_SYNC,
    }
}

/// The name `service` registers with ShardManager under, if it has one.
pub fn sharded_service(service: MononokeService) -> Option<ShardedService> {
    ShardedService::all().find(|sharded| sharded_service_owner(sharded, Some(service)) == service)
}

/// The sharded services `setting` is on for, by their services' values, for a
/// job running as `job`.
pub(crate) fn sharded_services_on(
    setting: &RawPerServiceBool,
    job: Option<MononokeService>,
) -> Result<HashMap<ShardedService, bool>> {
    let mut on = HashMap::new();
    for sharded in ShardedService::all() {
        let owner = sharded_service_owner(&sharded, job);
        if for_service(Some(setting), Some(owner))? == Some(true) {
            on.insert(sharded, true);
        }
    }
    Ok(on)
}

#[cfg(test)]
mod tests {
    use maplit::btreemap;
    use maplit::hashmap;
    use mononoke_macros::mononoke;
    use repos::RawServiceBools;

    use super::*;

    #[mononoke::test]
    fn test_for_service() -> Result<()> {
        let writes = || {
            RawPerServiceBool::per_service(RawServiceBools {
                others: Some(false),
                services: Some(btreemap! {MononokeService::MULTI_REPO_LAND_SERVICE => true}),
                ..Default::default()
            })
        };
        assert_eq!(
            for_service(
                Some(&writes()),
                Some(MononokeService::MULTI_REPO_LAND_SERVICE)
            )?,
            Some(true)
        );
        assert_eq!(
            for_service(Some(&writes()), Some(MononokeService::SCS_SERVER))?,
            Some(false)
        );
        assert_eq!(
            for_service(Some(&writes()), None)?,
            Some(false),
            "no service gets the others' value"
        );
        assert_eq!(
            for_service(
                Some(&RawPerServiceBool::per_service(RawServiceBools::default())),
                Some(MononokeService::SCS_SERVER)
            )?,
            None,
            "nothing for the service leaves the field's default"
        );
        assert_eq!(
            for_service(
                Some(&RawPerServiceBool::all(true)),
                Some(MononokeService::SCS_SERVER)
            )?,
            Some(true)
        );
        Ok(())
    }

    #[mononoke::test]
    fn test_sharded_services_on() -> Result<()> {
        let deep = RawPerServiceBool::per_service(RawServiceBools {
            services: Some(btreemap! {
                MononokeService::GIT_SERVER => true,
                MononokeService::SCS_SERVER => false,
                MononokeService::BACKFILL_WORKER => true,
            }),
            ..Default::default()
        });
        assert_eq!(
            sharded_services_on(&deep, Some(MononokeService::SCS_SERVER))?,
            hashmap! {ShardedService::MononokeGitServer => true},
            "each sharded service reads its own service's value, whichever job asks"
        );
        assert_eq!(
            sharded_services_on(&deep, Some(MononokeService::BACKFILL_WORKER))?,
            hashmap! {
                ShardedService::MononokeGitServer => true,
                ShardedService::AsyncRequestsWorker => true,
            },
            "the backfill worker reads its own value under the async worker's name"
        );
        let lfs = RawPerServiceBool::per_service(RawServiceBools {
            services: Some(btreemap! {MononokeService::LFS_SERVER => true}),
            ..Default::default()
        });
        assert_eq!(
            sharded_services_on(&lfs, Some(MononokeService::LFS_SERVER))?,
            hashmap! {ShardedService::LargeFilesService => true},
        );
        assert_eq!(
            sharded_services_on(&lfs, Some(MononokeService::GIT_LFS_SERVER))?,
            hashmap! {},
            "the git LFS server reads its own value, not the LFS server's, under their shared name"
        );
        let all = sharded_services_on(&RawPerServiceBool::all(true), None)?;
        assert_eq!(all.len(), ShardedService::all().count());
        Ok(())
    }

    #[mononoke::test]
    fn test_sharded_service() {
        assert_eq!(
            sharded_service(MononokeService::GIT_SERVER),
            Some(ShardedService::MononokeGitServer)
        );
        assert_eq!(
            sharded_service(MononokeService::BACKFILL_WORKER),
            Some(ShardedService::AsyncRequestsWorker)
        );
        assert_eq!(
            sharded_service(MononokeService::GIT_LFS_SERVER),
            Some(ShardedService::LargeFilesService)
        );
        assert_eq!(sharded_service(MononokeService::COMMAND), None);
    }
}
