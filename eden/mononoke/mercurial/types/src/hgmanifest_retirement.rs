/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! How far a repo has gone in retiring Hg manifests, set per repo by
//! `scm/mononoke:hgmanifest_retirement_stage`.

use std::collections::HashMap;
use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::LazyLock;
use std::sync::RwLock;

use governor::DefaultDirectRateLimiter;
use governor::Quota;
use governor::RateLimiter;
use stats::prelude::*;
use thiserror::Error;

pub const HGMANIFEST_RETIREMENT_STAGE: &str = "scm/mononoke:hgmanifest_retirement_stage";

define_stats! {
    prefix = "mononoke.hgmanifest_retirement";
    switch_forced_on: dynamic_timeseries(
        "{}.switch_forced_on.{}",
        (repo: String, switch: &'static str);
        Rate, Sum
    ),
    switch_kept_at_invalid_stage: dynamic_timeseries(
        "{}.switch_kept_at_invalid_stage.{}",
        (repo: String, switch: &'static str);
        Rate, Sum
    ),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HgManifestRetirementStage {
    /// 0: Hg changesets are derived by building Hg manifests from the
    /// parents' Hg manifests.
    DeriveFromHg,
    /// 1: Hg changesets take their root tree id and changed files from
    /// augmented manifests, and Hg trees converted from them are stored.
    DeriveFromAugmented,
    /// 2: as 1, but no Hg manifests are written, by derivation or by tree
    /// upload.
    StopHgWrites,
}

#[derive(Debug, Error)]
#[error("{HGMANIFEST_RETIREMENT_STAGE} is {value} for repo {repo}, but must be 0, 1 or 2")]
pub struct InvalidRetirementStage {
    value: i64,
    repo: String,
}

impl HgManifestRetirementStage {
    pub fn for_repo(repo: &str) -> Result<Self, InvalidRetirementStage> {
        match justknobs::get(HGMANIFEST_RETIREMENT_STAGE, Some(repo)) {
            0 => Ok(Self::DeriveFromHg),
            1 => Ok(Self::DeriveFromAugmented),
            2 => Ok(Self::StopHgWrites),
            value => Err(InvalidRetirementStage {
                value,
                repo: repo.to_string(),
            }),
        }
    }

    /// Whether Hg manifests are still written in a repo at this stage.
    pub fn writes_hg_manifests(self) -> bool {
        match self {
            Self::DeriveFromHg | Self::DeriveFromAugmented => true,
            Self::StopHgWrites => false,
        }
    }

    /// As `on_once_hg_writes_stop`, at this stage rather than the one the
    /// JustKnob holds now, so that a request that read the stage once decides
    /// every switch at that stage.
    pub fn switch_on(self, repo: &str, switch: &'static str, hash_val: Option<&str>) -> bool {
        if justknobs::eval(switch, hash_val, Some(repo)) {
            return true;
        }
        export_zeros(repo, switch);
        self.forces_on(repo, switch)
    }

    /// Whether a switch that is off counts as on at this stage, counting and
    /// logging each time it does.
    fn forces_on(self, repo: &str, switch: &'static str) -> bool {
        if self.writes_hg_manifests() {
            return false;
        }
        STATS::switch_forced_on.add_value(1, (repo.to_string(), switch));
        if FORCED_ON_LOGS.check().is_ok() {
            tracing::error!(
                repo,
                switch,
                "{switch} is off for repo {repo}, but {HGMANIFEST_RETIREMENT_STAGE} is 2, so Hg \
                 manifests are no longer written there; treating {switch} as on",
            );
        }
        true
    }
}

/// Evaluates an on/off JustKnob `switch` for `repo` that the repo needs on
/// once it stops writing Hg manifests, such as the one making readers read
/// augmented manifests.
///
/// In a repo at stage 2, new commits have no Hg manifests, so turning such a
/// switch off would break the repo: the switch counts as on, and that it is
/// off is logged as an error. The stage is read only when the switch is off.
/// An invalid stage overrides nothing, because forcing a switch on would break
/// repos at stages 0 and 1; it is counted and logged, and derivation and tree
/// upload fail on it.
pub fn on_once_hg_writes_stop(repo: &str, switch: &'static str, hash_val: Option<&str>) -> bool {
    if justknobs::eval(switch, hash_val, Some(repo)) {
        return true;
    }
    export_zeros(repo, switch);
    match HgManifestRetirementStage::for_repo(repo) {
        Ok(stage) => stage.forces_on(repo, switch),
        Err(err) => {
            STATS::switch_kept_at_invalid_stage.add_value(1, (repo.to_string(), switch));
            if INVALID_STAGE_LOGS.check().is_ok() {
                tracing::error!(repo, switch, "{err}; keeping {switch} off");
            }
            false
        }
    }
}

/// Counts zero on both counters of `switch` in `repo` the first time this
/// process finds the switch off, so that monitors read zero rather than no
/// data without a counter update on every call. While a switch is on, neither
/// counter can move.
fn export_zeros(repo: &str, switch: &'static str) {
    static EXPORTED: LazyLock<RwLock<HashMap<String, HashSet<&'static str>>>> =
        LazyLock::new(Default::default);
    let exported = EXPORTED
        .read()
        .expect("should not be poisoned: nothing panics while holding it")
        .get(repo)
        .is_some_and(|switches| switches.contains(switch));
    if exported
        || !EXPORTED
            .write()
            .expect("should not be poisoned: nothing panics while holding it")
            .entry(repo.to_string())
            .or_default()
            .insert(switch)
    {
        return;
    }
    STATS::switch_forced_on.add_value(0, (repo.to_string(), switch));
    STATS::switch_kept_at_invalid_stage.add_value(0, (repo.to_string(), switch));
}

// Each kind of log line is written at most once a minute, whatever the repo;
// the counters name every repo.
static FORCED_ON_LOGS: LazyLock<DefaultDirectRateLimiter> =
    LazyLock::new(|| RateLimiter::direct(Quota::per_minute(NonZeroU32::MIN)));
static INVALID_STAGE_LOGS: LazyLock<DefaultDirectRateLimiter> =
    LazyLock::new(|| RateLimiter::direct(Quota::per_minute(NonZeroU32::MIN)));

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use justknobs::test_helpers::JustKnobsInMemory;
    use justknobs::test_helpers::KnobVal;
    use justknobs::test_helpers::with_just_knobs;
    use mononoke_macros::mononoke;

    use super::*;

    const SWITCH: &str = "some_switch";

    fn with_knobs<T>(stage: i64, switch_on: bool, f: impl FnOnce() -> T) -> T {
        with_just_knobs(
            JustKnobsInMemory::new(HashMap::from([
                (HGMANIFEST_RETIREMENT_STAGE.to_string(), KnobVal::Int(stage)),
                (SWITCH.to_string(), KnobVal::Bool(switch_on)),
                (
                    "scm/mononoke:hgmanifest_read_from_augmented".to_string(),
                    KnobVal::Bool(switch_on),
                ),
            ])),
            f,
        )
    }

    fn at_stage<T>(stage: i64, f: impl FnOnce() -> T) -> T {
        with_knobs(stage, false, f)
    }

    #[mononoke::test]
    fn test_stages() {
        for (value, stage, writes) in [
            (0, HgManifestRetirementStage::DeriveFromHg, true),
            (1, HgManifestRetirementStage::DeriveFromAugmented, true),
            (2, HgManifestRetirementStage::StopHgWrites, false),
        ] {
            let parsed = at_stage(value, || HgManifestRetirementStage::for_repo("repo"))
                .expect("0, 1 and 2 are stages");
            assert_eq!(parsed, stage);
            assert_eq!(parsed.writes_hg_manifests(), writes, "stage {value}");
        }
    }

    #[mononoke::test]
    fn test_invalid_stage_is_an_error() {
        for value in [3, 4, -1] {
            let err = at_stage(value, || HgManifestRetirementStage::for_repo("repo"))
                .expect_err("only 0, 1 and 2 are stages");
            assert!(
                err.to_string().contains(HGMANIFEST_RETIREMENT_STAGE),
                "the error should name the JustKnob: {err}"
            );
        }
    }

    #[mononoke::test]
    fn test_switch_off_counts_as_on_only_at_stage_2() {
        for (stage, expected) in [(0, false), (1, false), (2, true), (3, false)] {
            assert_eq!(
                at_stage(stage, || on_once_hg_writes_stop("repo", SWITCH, None)),
                expected,
                "a switch that is off at stage {stage}"
            );
        }
    }

    #[mononoke::test]
    fn test_switch_on_stays_on() {
        for stage in [0, 1, 2, 3] {
            assert!(
                with_knobs(stage, true, || on_once_hg_writes_stop("repo", SWITCH, None)),
                "a switch that is on at stage {stage}"
            );
        }
    }

    #[mononoke::test]
    fn test_switch_follows_the_stage_given_not_the_knob() {
        // The knob says 0, so `on_once_hg_writes_stop` keeps the switch off;
        // a request that read 2 earlier still counts it as on.
        for (stage, expected) in [
            (HgManifestRetirementStage::DeriveFromHg, false),
            (HgManifestRetirementStage::DeriveFromAugmented, false),
            (HgManifestRetirementStage::StopHgWrites, true),
        ] {
            assert_eq!(
                at_stage(0, || stage.switch_on("repo", SWITCH, None)),
                expected,
                "a switch that is off, at {stage:?} with the knob at 0"
            );
            assert!(
                with_knobs(2, true, || stage.switch_on("repo", SWITCH, None)),
                "a switch that is on, at {stage:?}"
            );
        }
    }

    #[mononoke::test]
    fn test_readers_read_augmented_manifests_at_stage_2() {
        for (stage, expected) in [(1, false), (2, true)] {
            assert_eq!(
                at_stage(stage, || crate::blobs::hg_manifests_read_from_augmented(
                    "repo"
                )),
                expected,
                "readers with the reader switch off at stage {stage}"
            );
        }
    }
}
