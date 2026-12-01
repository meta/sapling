/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

use super::*;
use crate::manager::bypass::add_log_only_bypass_columns;

// =========================================================================
// Bypass permission group tests
// =========================================================================

fn bypass_permission_groups_jk(
    use_client_identities: bool,
) -> justknobs::test_helpers::JustKnobsInMemory {
    justknobs::test_helpers::JustKnobsInMemory::new(
        [
            (
                "scm/mononoke:check_hook_bypass_permission_group_with_client_identities"
                    .to_string(),
                justknobs::test_helpers::KnobVal::Bool(use_client_identities),
            ),
            (
                "scm/mononoke:resolve_unixname_from_employee_service_for_hook_bypass".to_string(),
                justknobs::test_helpers::KnobVal::Bool(true),
            ),
        ]
        .into(),
    )
}

/// Build a `CoreContext` carrying the given client identities.
fn ctx_with_identities(fb: FacebookInit, identities: MononokeIdentitySet) -> CoreContext {
    let metadata = metadata::Metadata::default().set_identities(identities);
    let session = context::SessionContainer::builder(fb)
        .metadata(Arc::new(metadata))
        .build();
    CoreContext::test_mock_session(session)
}

/// Plain `USER:<unixname>` client identities, as a human pushing with a regular
/// certificate presents. These carry no credential attributes, so
/// `likely_an_agent()` is false.
fn user_identities(unixnames: &[&str]) -> MononokeIdentitySet {
    unixnames
        .iter()
        .map(|name| MononokeIdentity::from_legacy_type_data("USER", *name))
        .collect()
}

/// Client identities carrying the `agent` attribute that an agent's certificate
/// presents, so `likely_an_agent()` is true.
///
/// fbcode-only: the OSS `MononokeIdentitySetExt::likely_an_agent` is a constant
/// `false` stub and `try_from_json_encoded` is unimplemented there, so there is
/// no way to build an agent identity in an OSS build.
#[cfg(fbcode_build)]
fn agent_identities(unixname: &str) -> MononokeIdentitySet {
    MononokeIdentity::try_from_json_encoded(&format!(
        r#"{{"authn": ["mid://TEST/USER/{unixname}?agent.id=AGENT%3aclaude_code"]}}"#
    ))
    .expect("valid authn identity envelope")
}

fn changeset_with_bypass_msg() -> BonsaiChangeset {
    BonsaiChangesetMut {
        author: "Test User <test@fb.com>".to_string(),
        author_date: DateTime::from_timestamp(1584887580, 0).expect("Getting timestamp"),
        message: "This commit has @bypass_hook in the message".to_string(),
        file_changes: sorted_vector_map! {
            to_mpath("dir1/file.txt") => FileChange::tracked(ONES_CTID, FileType::Regular, 10, None, GitLfs::FullContent),
        },
        ..Default::default()
    }
    .freeze()
    .expect("Created changeset")
}

const BYPASS_GROUP: &str = "test_bypass_group";

/// Membership checkers for a hook whose bypass conditions use `BYPASS_GROUP`.
fn bypass_checkers(checker: ArcMembershipChecker) -> BypassCheckers {
    BypassCheckers::from([(BYPASS_GROUP.to_string(), checker)])
}

fn bypass_config_no_group() -> HookConfig {
    HookConfig {
        bypasses: vec![
            HookBypassCondition::commit_message("@bypass_hook").with_actor(HookBypassActor::Any),
        ],
        ..Default::default()
    }
}

fn bypass_config_with_group() -> HookConfig {
    HookConfig {
        bypasses: vec![
            HookBypassCondition::commit_message("@bypass_hook").with_permission_group(BYPASS_GROUP),
        ],
        ..Default::default()
    }
}

/// A group-gated commit-message bypass that agents in the group may also use.
#[cfg(fbcode_build)]
fn bypass_config_with_group_allowing_agents() -> HookConfig {
    HookConfig {
        bypasses: vec![
            HookBypassCondition::commit_message("@bypass_hook")
                .with_permission_group(BYPASS_GROUP)
                .with_actor(HookBypassActor::Any),
        ],
        ..Default::default()
    }
}

/// A group-gated bypass with no marker: membership alone bypasses the hook.
fn implicit_bypass_config_with_group() -> HookConfig {
    HookConfig {
        bypasses: vec![HookBypassCondition::permission_group(BYPASS_GROUP)],
        ..Default::default()
    }
}

fn pushvar_bypass_config_with_group() -> HookConfig {
    HookConfig {
        bypasses: vec![
            HookBypassCondition::pushvar("BYPASS", "true").with_permission_group(BYPASS_GROUP),
        ],
        ..Default::default()
    }
}

/// With no permission group configured, a bypass string still bypasses the hook.
#[mononoke::fbinit_test]
async fn test_bypass_no_group_preserves_behavior(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: bypass_config_no_group(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_skipped_pre_run(&res);
}

/// With no permission group and no bypass string, the hook runs normally.
#[mononoke::fbinit_test]
async fn test_bypass_no_group_no_string_runs_hook(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: bypass_config_no_group(),
        changeset: default_changeset(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

/// Group configured, bypass string present, user in group: bypassed.
#[mononoke::fbinit_test]
async fn test_bypass_with_group_authorized_user(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(AlwaysMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// Group configured, bypass string present, user not in group: the bypass is
/// ignored and the hook runs.
#[mononoke::fbinit_test]
async fn test_bypass_with_group_unauthorized_user(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(NeverMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

/// Group configured but no bypass string: the hook runs.
#[mononoke::fbinit_test]
async fn test_bypass_with_group_no_bypass_string(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(NeverMember::new().into()),
        changeset: default_changeset(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

/// Group configured, pushvar bypass, user in group: bypassed.
#[mononoke::fbinit_test]
async fn test_pushvar_bypass_with_group_authorized(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: pushvar_bypass_config_with_group(),
        checker: Some(AlwaysMember::new().into()),
        changeset: default_changeset(),
        pushvars: Some(bypass_pushvars()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// Group configured, pushvar bypass, user not in group: the bypass is ignored
/// and the hook runs.
#[mononoke::fbinit_test]
async fn test_pushvar_bypass_with_group_unauthorized(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: pushvar_bypass_config_with_group(),
        checker: Some(NeverMember::new().into()),
        changeset: default_changeset(),
        pushvars: Some(bypass_pushvars()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

/// An unauthorized bypass on a commit the hook would accept is moot: the hook
/// runs and the push succeeds.
#[mononoke::fbinit_test]
async fn test_unauthorized_bypass_with_accepting_hook(fb: FacebookInit) {
    let res = BypassScenario {
        hook: always_accepting_changeset_hook(),
        checker: Some(NeverMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_accepted(&res);
}

/// A present bypass token makes the permission group consulted even for an
/// accepting hook (the decision is eager), but the accept still wins. The
/// membership checker is consulted twice for the one (hook, changeset): once for
/// the client identity, once for the author fallback.
#[mononoke::fbinit_test]
async fn test_accepting_hook_with_bypass_checks_group_once(fb: FacebookInit) {
    let (checker, calls) = CountingMember::new(false);
    let res = BypassScenario {
        hook: always_accepting_changeset_hook(),
        checker: Some(checker),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_accepted(&res);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "the eager bypass decision consults the permission group once per (hook, \
         changeset) for the client identity plus once for the author fallback (2 total)",
    );
}

/// A file hook rejecting several paths of one changeset under an unauthorized
/// bypass checks the permission group once per (hook, changeset), not per path,
/// while emitting one annotated rejection per rejected path.
#[mononoke::fbinit_test]
async fn test_unauthorized_bypass_file_hook_annotates_each_path(fb: FacebookInit) {
    let ctx = ctx_with_identities(fb, MononokeIdentitySet::new());
    let (checker, calls) = CountingMember::new(false);
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.register_file_hook(
        "hook1",
        always_rejecting_file_hook(),
        pushvar_bypass_config_with_group(),
        bypass_checkers(checker),
    );
    let bm = BookmarkKey::new("bm1").unwrap();
    hook_manager.set_hooks_for_bookmark(bm.clone().into(), vec!["hook1".to_string()]);
    // default_changeset touches 3 files; the file hook rejects each one.
    let changesets = [default_changeset()];
    let res = justknobs::test_helpers::with_just_knobs_async(
        bypass_permission_groups_jk(true),
        Box::pin(hook_manager.run_changesets_hooks_for_bookmark(
            &ctx,
            &changesets,
            &bm,
            Some(&bypass_pushvars()),
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )),
    )
    .await
    .unwrap();
    assert_eq!(
        res.len(),
        3,
        "expected one annotated rejection per rejected path, got {res:?}",
    );
    assert!(res.iter().all(|o| o.get_execution().is_rejected()));
    assert!(res.iter().all(|o| {
        o.get_execution()
            .rejection_info()
            .is_some_and(|info| info.long_description.contains("not a member of group"))
    }));
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "membership must be checked once per (hook, changeset) for the client identity \
         plus once for the author fallback (2 total), not once per rejected path (which \
         would be 6)",
    );
}

/// An unauthorized bypass on a commit the hook rejects: the hook's rejection
/// stands, annotated with a note that the bypass was ignored for lack of group
/// membership.
#[mononoke::fbinit_test]
async fn test_unauthorized_bypass_with_rejecting_hook_is_annotated(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(NeverMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_eq!(res.len(), 1, "expected one outcome, got {res:?}");
    let info = res[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    // The hook's own reason is preserved...
    assert!(
        info.long_description.contains("long_desc"),
        "expected the hook's own reason, got {:?}",
        info.long_description,
    );
    // ...and the unauthorized-bypass note is appended.
    assert!(
        info.long_description.contains("not a member of group"),
        "expected the bypass note, got {:?}",
        info.long_description,
    );
}

/// When no bypass is attempted, a plain hook rejection is not annotated with the
/// bypass note.
#[mononoke::fbinit_test]
async fn test_no_bypass_rejection_is_not_annotated(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(NeverMember::new().into()),
        changeset: default_changeset(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_eq!(res.len(), 1, "expected one outcome, got {res:?}");
    let info = res[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    assert!(
        !info.long_description.contains("bypass was ignored"),
        "did not expect a bypass note, got {:?}",
        info.long_description,
    );
}

// =========================================================================
// Author-based bypass permission group tests (use_client_identities off)
//
// These verify that group membership is checked against the changeset author's
// identity (USER:<unixname>), not the pusher's TLS cert identity.
// =========================================================================

/// On the changeset-author path, an author in the allowlist is bypassed.
#[mononoke::fbinit_test]
async fn test_bypass_checks_commit_author_not_pusher(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(allowlist(&["test"])),
        jk_use_client_identities: false,
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// On the changeset-author path, an author not in the allowlist is denied and
/// the hook runs.
#[mononoke::fbinit_test]
async fn test_bypass_rejects_when_author_not_in_allowlist(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(allowlist(&["someoneelse"])),
        jk_use_client_identities: false,
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

// =========================================================================
// Client-identity-based bypass permission group tests (use_client_identities on)
//
// These verify that, on the client-identities path, group membership is checked
// against the pusher's client identities first, falling back to the changeset
// author when the client identities are not in the group.
// =========================================================================

/// The client identity is in the allowlist while the author is not, so the
/// bypass is granted via the client identity.
#[mononoke::fbinit_test]
async fn test_bypass_with_client_identities_authorized(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(allowlist(&["client_user"])),
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// The client identity is not in the allowlist but the author's unixname is, so
/// the client-identities path falls back to the author and honors the bypass.
#[mononoke::fbinit_test]
async fn test_bypass_with_client_identities_falls_back_to_author(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(allowlist(&["test"])),
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// Neither the client identity nor the author is in the allowlist, so the
/// fallback to the author also fails and the hook runs.
#[mononoke::fbinit_test]
async fn test_bypass_with_client_identities_and_author_both_unauthorized_fails_closed(
    fb: FacebookInit,
) {
    let res = BypassScenario {
        checker: Some(allowlist(&["someoneelse"])),
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

/// On the client-identities path, a request with no client identities falls back
/// to the author, who is also not in the empty allowlist, so the bypass fails
/// closed.
#[mononoke::fbinit_test]
async fn test_bypass_with_empty_client_identities_fails_closed(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(allowlist(&[])),
        client_identities: MononokeIdentitySet::new(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
}

// =========================================================================
// Agent bypass tests
//
// A bypass restricted by a permission group is a human judgement call, so an
// agent must not be able to use one even when it pushes with an identity that
// is in the group. These are fbcode-only: the OSS `likely_an_agent` is a
// constant `false` stub, so there is no agent to test with there.
// =========================================================================

/// The agent/human identity builders really do differ in what
/// `likely_an_agent()` reports, so the scenarios below are not vacuous.
#[cfg(fbcode_build)]
#[mononoke::test]
fn test_agent_identities_are_recognised_as_an_agent() {
    use permission_checker::MononokeIdentitySetExt;

    assert!(agent_identities("client_user").likely_an_agent());
    assert!(!user_identities(&["client_user"]).likely_an_agent());
}

/// An agent whose client identity is in the bypass permission group is still
/// refused: only a human should be able to decide to override a restricted hook.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_agent_in_bypass_group_cannot_bypass(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(AlwaysMember::new().into()),
        client_identities: agent_identities("client_user"),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_agent_bypass_rejected(&res);
}

/// The same on the changeset-author path, which is the path a real push takes by
/// default. Worth its own test: that path membership-checks the author's
/// synthetic `USER:<unixname>` identity, which never carries the credential
/// attributes `likely_an_agent()` looks for, so the agent signal has to come
/// from the pusher's own metadata rather than the identity set being checked.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_agent_cannot_bypass_on_author_path(fb: FacebookInit) {
    let res = BypassScenario {
        // `changeset_with_bypass_msg` is authored by "Test User <test@fb.com>".
        checker: Some(allowlist(&["test"])),
        client_identities: agent_identities("client_user"),
        jk_use_client_identities: false,
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_agent_bypass_rejected(&res);
}

/// An agent that is not in the permission group is rejected for the more
/// specific reason: it is not a member. The group check comes first, so the
/// agent never sees a message about being an agent when the group membership is
/// what it actually lacks.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_agent_not_in_bypass_group_gets_group_note(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(NeverMember::new().into()),
        client_identities: agent_identities("client_user"),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
    let info = res[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    assert!(
        info.long_description.contains("not a member of group"),
        "expected the not-a-member note, got {:?}",
        info.long_description,
    );
    assert!(
        !info.long_description.contains("cannot be made by an agent"),
        "being an agent is not why this was refused, got {:?}",
        info.long_description,
    );
}

/// A human in the bypass permission group keeps bypassing: the block targets
/// agents only.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_human_in_bypass_group_still_bypasses(fb: FacebookInit) {
    let res = BypassScenario {
        checker: Some(AlwaysMember::new().into()),
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// A hook that sets `allow_agent_bypass` accepts the bypass from an agent that
/// is in the group; the refusal above is the default, not a rule.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_agent_in_bypass_group_bypasses_when_hook_allows_agents(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: bypass_config_with_group_allowing_agents(),
        checker: Some(AlwaysMember::new().into()),
        client_identities: agent_identities("client_user"),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

// =========================================================================
// Implicit group bypass
//
// With `bypass_implicit_for_group`, membership in the permission group is the
// whole authorization: no marker in the commit message or pushvars is needed.
// =========================================================================

/// A member pushing a changeset with no bypass marker is bypassed.
#[mononoke::fbinit_test]
async fn test_implicit_bypass_member_without_marker(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: implicit_bypass_config_with_group(),
        checker: Some(AlwaysMember::new().into()),
        changeset: default_changeset(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_bypassed(&res);
}

/// A non-member pushing without a marker: the hook runs, and the rejection says
/// the group is what they lack.
#[mononoke::fbinit_test]
async fn test_implicit_bypass_non_member_gets_group_note(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: implicit_bypass_config_with_group(),
        checker: Some(NeverMember::new().into()),
        changeset: default_changeset(),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_rejected(&res);
    let info = res[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    assert!(
        info.long_description.contains("not a member of group"),
        "expected the not-a-member note, got {:?}",
        info.long_description,
    );
}

// =========================================================================
// Bypass permission group test helpers
// =========================================================================

/// Pushvars that trigger the `BYPASS=true` pushvar bypass.
fn bypass_pushvars() -> HashMap<String, bytes::Bytes> {
    hashmap! { "BYPASS".to_string() => bytes::Bytes::from("true") }
}

/// A permission checker that records how many times it is consulted, so tests can
/// assert the membership check ran the expected number of times.
struct CountingMember {
    is_member: bool,
    calls: Arc<AtomicUsize>,
}

impl CountingMember {
    /// Returns the checker plus a handle to read its call count.
    fn new(is_member: bool) -> (ArcMembershipChecker, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let checker: ArcMembershipChecker = Arc::new(Self {
            is_member,
            calls: calls.clone(),
        });
        (checker, calls)
    }
}

#[async_trait]
impl MembershipChecker for CountingMember {
    async fn is_member(&self, _identities: &MononokeIdentitySet) -> bool {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.is_member
    }
}

/// A `MemberAllowlist` permission checker admitting exactly the given unixnames
/// (as `USER:<unixname>` identities). Pass an empty slice for a checker that
/// admits no one (used to exercise the fail-closed path).
fn allowlist(unixnames: &[&str]) -> ArcMembershipChecker {
    let identities: MononokeIdentitySet = unixnames
        .iter()
        .map(|name| MononokeIdentity::from_legacy_type_data("USER", *name))
        .collect();
    MemberAllowlist::new(identities).into()
}

/// Assert an authorized (group-gated) bypass was honored: the hook ran and
/// rejected, but the rejection was folded into a single accepted outcome (so the
/// push proceeds).
fn assert_bypassed(outcomes: &[HookOutcome]) {
    assert_eq!(
        outcomes.len(),
        1,
        "expected one folded outcome for the authorized bypass, got {outcomes:?}",
    );
    assert!(
        outcomes[0].get_execution().is_accepted(),
        "expected the authorized bypass to fold into an accepted outcome, got {:?}",
        outcomes[0].get_execution(),
    );
}

/// Assert a group-less bypass was honored by skipping the hook before it ran:
/// the hook never produced an outcome, so the outcome list is empty.
fn assert_skipped_pre_run(outcomes: &[HookOutcome]) {
    assert!(
        outcomes.is_empty(),
        "expected the group-less bypass to skip the hook pre-run, got: {outcomes:?}",
    );
}

/// Assert the hook ran and accepted (e.g. an unauthorized bypass was ignored but
/// the hook had nothing to object to).
fn assert_hook_accepted(outcomes: &[HookOutcome]) {
    assert_eq!(
        outcomes.len(),
        1,
        "expected the hook to run, got {} outcome(s)",
        outcomes.len(),
    );
    assert!(
        outcomes[0].get_execution().is_accepted(),
        "expected the hook to accept, got {:?}",
        outcomes[0].get_execution(),
    );
}

/// Assert the bypass was NOT honored: the always-rejecting hook ran and rejected.
fn assert_hook_rejected(outcomes: &[HookOutcome]) {
    assert_eq!(
        outcomes.len(),
        1,
        "expected the hook to run, got {} outcome(s)",
        outcomes.len(),
    );
    assert!(
        outcomes[0].get_execution().is_rejected(),
        "expected the hook to reject, got {:?}",
        outcomes[0].get_execution(),
    );
}

/// Assert the bypass was refused because the pusher is an agent: the hook ran
/// and rejected, annotated with the note handing the decision to a human.
#[cfg(fbcode_build)]
fn assert_agent_bypass_rejected(outcomes: &[HookOutcome]) {
    assert_hook_rejected(outcomes);
    let info = outcomes[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    assert!(
        info.long_description.contains("cannot be made by an agent"),
        "expected the agent bypass note, got {:?}",
        info.long_description,
    );
}

/// A single bypass-permission-group scenario. Registers one changeset hook
/// ("hook1", default: always-rejecting) on bookmark "bm1" with `bypass_config` +
/// `checker`, then runs it over `changeset` under the given JustKnobs and client
/// identities, and returns the hook outcomes.
///
/// Construct it with struct-update syntax so each test overrides only the
/// fields relevant to its scenario, e.g.
/// `BypassScenario { checker: Some(AlwaysMember::new().into()), ..Default::default() }`.
///
/// Defaults: a permission-group bypass config, an always-rejecting hook, no
/// checker, a changeset carrying the bypass message, no pushvars, no client
/// identities, and the client-identities path selected.
struct BypassScenario {
    bypass_config: HookConfig,
    hook: Box<dyn ChangesetHook>,
    checker: Option<ArcMembershipChecker>,
    changeset: BonsaiChangeset,
    pushvars: Option<HashMap<String, bytes::Bytes>>,
    client_identities: MononokeIdentitySet,
    jk_use_client_identities: bool,
}

impl Default for BypassScenario {
    fn default() -> Self {
        Self {
            bypass_config: bypass_config_with_group(),
            hook: always_rejecting_changeset_hook(),
            checker: None,
            changeset: changeset_with_bypass_msg(),
            pushvars: None,
            client_identities: MononokeIdentitySet::new(),
            jk_use_client_identities: true,
        }
    }
}

impl BypassScenario {
    async fn run(self, fb: FacebookInit) -> Vec<HookOutcome> {
        let ctx = ctx_with_identities(fb, self.client_identities);

        let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
        hook_manager.register_changeset_hook(
            "hook1",
            self.hook,
            self.bypass_config,
            self.checker.map(bypass_checkers).unwrap_or_default(),
        );
        let bm = BookmarkKey::new("bm1").unwrap();
        hook_manager.set_hooks_for_bookmark(bm.clone().into(), vec!["hook1".to_string()]);

        let changesets = [self.changeset];
        justknobs::test_helpers::with_just_knobs_async(
            bypass_permission_groups_jk(self.jk_use_client_identities),
            Box::pin(hook_manager.run_changesets_hooks_for_bookmark(
                &ctx,
                &changesets,
                &bm,
                self.pushvars.as_ref(),
                CrossRepoPushSource::NativeToThisRepo,
                PushAuthoredBy::User,
                HookExecutionPurpose::LandAttempt,
                None,
                LogOnlyRejections::Suppress,
            )),
        )
        .await
        .unwrap()
    }
}

// =========================================================================
// Bypass decision table
//
// Every single bypass condition against every push, on every way group
// membership can be decided: with or without the client-identities JustKnob,
// with or without a membership checker, and with or without a commit author
// that names an identity.
// =========================================================================

// The agent pushes need `agent_identities`, which only fbcode builds have.
#[cfg(fbcode_build)]
mod bypass_decision_table {
    use super::*;

    /// What the table varies about a push.
    #[derive(Clone, Copy, Debug)]
    struct BypassPush {
        marker_in_message: bool,
        pushvar_set: bool,
        by_agent: bool,
        has_allowed_identity: bool,
        pusher_in_group: bool,
        author_in_group: bool,
        author_has_identity: bool,
        has_checker: bool,
        client_identities_knob: bool,
    }

    fn bypass_allowed_identity() -> MononokeIdentity {
        MononokeIdentity::from_legacy_type_data("SERVICE_IDENTITY", "allowed_service")
    }

    /// Every condition that sets at least one of its four requirements, under each
    /// actor.
    fn all_bypass_conditions() -> Vec<HookBypassCondition> {
        let flags = [false, true];
        flags
            .into_iter()
            .flat_map(|message| flags.map(|pushvar| (message, pushvar)))
            .flat_map(|(message, pushvar)| flags.map(|group| (message, pushvar, group)))
            .flat_map(|(message, pushvar, group)| {
                flags.map(|identities| (message, pushvar, group, identities))
            })
            .filter(|&(message, pushvar, group, identities)| {
                message || pushvar || group || identities
            })
            .flat_map(|(message, pushvar, group, identities)| {
                [
                    HookBypassActor::Human,
                    HookBypassActor::Agent,
                    HookBypassActor::Any,
                ]
                .map(|actor| HookBypassCondition {
                    commit_message: message.then(|| "@bypass_hook".to_string()),
                    pushvar: pushvar.then(|| ("BYPASS".to_string(), "true".to_string())),
                    permission_group: group.then(|| BYPASS_GROUP.to_string()),
                    identities: if identities {
                        vec![bypass_allowed_identity()]
                    } else {
                        Vec::new()
                    },
                    actor,
                })
            })
            .collect()
    }

    fn all_bypass_pushes() -> Vec<BypassPush> {
        (0..512u16)
            .map(|bits| BypassPush {
                marker_in_message: bits & 1 != 0,
                pushvar_set: bits & 2 != 0,
                by_agent: bits & 4 != 0,
                has_allowed_identity: bits & 8 != 0,
                pusher_in_group: bits & 16 != 0,
                author_in_group: bits & 32 != 0,
                author_has_identity: bits & 64 != 0,
                has_checker: bits & 128 != 0,
                client_identities_knob: bits & 256 != 0,
            })
            .collect()
    }

    /// Whether `push` counts as a member of the condition's permission group.
    ///
    /// Without a checker no one is. With the client-identities JustKnob a pusher
    /// in the group is a member. Otherwise the commit author is checked, or the
    /// pusher when the author names no identity.
    fn expected_in_group(push: BypassPush) -> bool {
        let author_or_pusher = if push.author_has_identity {
            push.author_in_group
        } else {
            push.pusher_in_group
        };
        push.has_checker
            && ((push.client_identities_knob && push.pusher_in_group) || author_or_pusher)
    }

    /// The decision a single condition should give `push`, by its logged name.
    ///
    /// The condition applies only when every marker it sets is present. It then
    /// checks its permission group, its identities and its actor, in that order,
    /// and the first one that fails names the decision.
    fn expected_bypass_decision(condition: &HookBypassCondition, push: BypassPush) -> &'static str {
        let applies = (condition.commit_message.is_none() || push.marker_in_message)
            && (condition.pushvar.is_none() || push.pushvar_set);
        let actor_allowed = match condition.actor {
            HookBypassActor::Human => !push.by_agent,
            HookBypassActor::Agent => push.by_agent,
            HookBypassActor::Any => true,
        };
        if !applies {
            "none"
        } else if condition.permission_group.is_some() && !expected_in_group(push) {
            "unauthorized_user"
        } else if !condition.identities.is_empty() && !push.has_allowed_identity {
            "unauthorized_identity"
        } else if actor_allowed {
            "authorized"
        } else if push.by_agent {
            "unauthorized_agent"
        } else {
            "unauthorized_human"
        }
    }

    async fn actual_bypass_decision(
        hook_manager: &HookManager,
        fb: FacebookInit,
        push: BypassPush,
    ) -> BypassDecision {
        let mut identities = if push.by_agent {
            agent_identities("pusher")
        } else {
            user_identities(&["pusher"])
        };
        if push.has_allowed_identity {
            identities.insert(bypass_allowed_identity());
        }
        if push.pusher_in_group {
            identities.insert(MononokeIdentity::from_legacy_type_data(
                "USER",
                "member_pusher",
            ));
        }
        let ctx = ctx_with_identities(fb, identities);
        let pushvars = push.pushvar_set.then(bypass_pushvars);
        let message = if push.marker_in_message {
            "Change with @bypass_hook"
        } else {
            "Change"
        };
        let author = match (push.author_has_identity, push.author_in_group) {
            (false, _) => "Release Bot",
            (true, true) => "Member <member@fb.com>",
            (true, false) => "Outsider <outsider@fb.com>",
        };

        justknobs::test_helpers::with_just_knobs_async(
            bypass_permission_groups_jk(push.client_identities_knob),
            Box::pin(hook_manager.compute_bypass_decision_for_test(
                "hook1",
                &ctx,
                pushvars.as_ref(),
                Some(message),
                Some(author),
            )),
        )
        .await
        .unwrap()
    }

    async fn hook_manager_with(
        fb: FacebookInit,
        condition: &HookBypassCondition,
        checkers: BypassCheckers,
    ) -> HookManager {
        let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
        hook_manager.register_changeset_hook(
            "hook1",
            always_rejecting_changeset_hook(),
            HookConfig {
                bypasses: vec![condition.clone()],
                ..Default::default()
            },
            checkers,
        );
        hook_manager
    }

    #[mononoke::fbinit_test]
    async fn test_bypass_decision_table(fb: FacebookInit) {
        let mut mismatches = Vec::new();
        for condition in all_bypass_conditions() {
            let with_checker = hook_manager_with(
                fb,
                &condition,
                bypass_checkers(allowlist(&["member", "member_pusher"])),
            )
            .await;
            let without_checker =
                hook_manager_with(fb, &condition, BypassCheckers::default()).await;
            for push in all_bypass_pushes() {
                let hook_manager = if push.has_checker {
                    &with_checker
                } else {
                    &without_checker
                };
                let expected = expected_bypass_decision(&condition, push);
                let actual = actual_bypass_decision(hook_manager, fb, push).await;
                if actual.as_str() != expected {
                    mismatches.push(format!(
                        "{condition:?} {push:?}: expected {expected}, got {}",
                        actual.as_str()
                    ));
                }
            }
        }
        assert!(
            mismatches.is_empty(),
            "{} mismatches:\n{}",
            mismatches.len(),
            mismatches.join("\n")
        );
    }
}

// =========================================================================
// Bypass identity-check provenance
//
// A denied bypass names the required group but not whose membership was
// actually tested, so these pin the `CheckedBypassIdentities` that backs the
// `bypass_identity_source` / `bypass_identities_checked` Scuba columns.
// =========================================================================

/// Resolve the eager bypass decision for one always-rejecting hook registered
/// with a group-gated commit-message bypass, under the given JustKnobs path.
async fn bypass_decision(
    fb: FacebookInit,
    client_identities: MononokeIdentitySet,
    checker: Option<ArcMembershipChecker>,
    author: &str,
    use_client_identities: bool,
) -> BypassDecision {
    let ctx = ctx_with_identities(fb, client_identities);
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.register_changeset_hook(
        "hook1",
        always_rejecting_changeset_hook(),
        bypass_config_with_group(),
        checker.map(bypass_checkers).unwrap_or_default(),
    );

    justknobs::test_helpers::with_just_knobs_async(
        bypass_permission_groups_jk(use_client_identities),
        Box::pin(hook_manager.compute_bypass_decision_for_test(
            "hook1",
            &ctx,
            None,
            Some("This commit has @bypass_hook in the message"),
            Some(author),
        )),
    )
    .await
    .unwrap()
}

/// The recorded provenance is that of the check that actually decided. On the
/// client-identities path a *miss* is not the decision -- it falls through to
/// the commit author -- so a denial there records `CommitAuthor`, the check that
/// produced it, and the author's identity rather than the pusher's.
#[mononoke::fbinit_test]
async fn test_bypass_check_records_the_deciding_check(fb: FacebookInit) {
    let decision = bypass_decision(
        fb,
        user_identities(&["alice"]),
        Some(allowlist(&[])),
        "Test User <test@fb.com>",
        true,
    )
    .await;

    match decision {
        BypassDecision::UnauthorizedUser {
            reason,
            group,
            check,
            ..
        } => {
            assert_eq!(group, "test_bypass_group");
            assert!(
                !reason.is_empty(),
                "the bypass reason backs the `bypass_reason` column on denials",
            );
            assert_eq!(check.source, BypassIdentitySource::CommitAuthor);
            assert_eq!(check.identities, vec!["USER:test".to_string()]);
        }
        other => panic!("expected UnauthorizedUser, got {other:?}"),
    }
}

/// On the commit-author path, a denied bypass records the identity derived from
/// the author -- not the pusher's.
#[mononoke::fbinit_test]
async fn test_bypass_check_records_commit_author_source(fb: FacebookInit) {
    let decision = bypass_decision(
        fb,
        user_identities(&["alice"]),
        Some(allowlist(&[])),
        "Test User <test@fb.com>",
        false,
    )
    .await;

    match decision {
        BypassDecision::UnauthorizedUser { check, .. } => {
            assert_eq!(check.source, BypassIdentitySource::CommitAuthor);
            assert_eq!(check.identities, vec!["USER:test".to_string()]);
        }
        other => panic!("expected UnauthorizedUser, got {other:?}"),
    }
}

/// An unparsable author (a Sandcastle container's `root@<host>` default) makes
/// the author path silently fall back to the pusher's identities. That is the
/// case this provenance exists to make visible: the group named in the
/// rejection was never checked against the author at all.
#[mononoke::fbinit_test]
async fn test_bypass_check_records_author_fallback_to_client(fb: FacebookInit) {
    let decision = bypass_decision(
        fb,
        user_identities(&["svcscm"]),
        Some(allowlist(&[])),
        "root@0ed7-b93c-0004-0000.twshared29495.01.snb2.tw.fbinfra.net",
        false,
    )
    .await;

    match decision {
        BypassDecision::UnauthorizedUser { check, .. } => {
            assert_eq!(
                check.source,
                BypassIdentitySource::CommitAuthorFallbackToClient,
            );
            assert_eq!(check.identities, vec!["USER:svcscm".to_string()]);
        }
        other => panic!("expected UnauthorizedUser, got {other:?}"),
    }
}

/// An authorized bypass carries the same provenance, so accepted and denied
/// bypasses are comparable in one query.
#[mononoke::fbinit_test]
async fn test_authorized_bypass_records_identity_check(fb: FacebookInit) {
    let decision = bypass_decision(
        fb,
        user_identities(&["alice"]),
        Some(allowlist(&["alice"])),
        "Test User <test@fb.com>",
        true,
    )
    .await;

    match decision {
        BypassDecision::Authorized { check, .. } => {
            let check = check.expect("a membership check ran");
            assert_eq!(check.source, BypassIdentitySource::ClientIdentities);
            assert_eq!(check.identities, vec!["USER:alice".to_string()]);
        }
        other => panic!("expected Authorized, got {other:?}"),
    }
}

/// With no membership checker registered for the group, nobody's membership
/// can be checked, so the bypass is refused and the identity source records
/// why.
#[mononoke::fbinit_test]
async fn test_bypass_without_checker_is_refused(fb: FacebookInit) {
    let decision = bypass_decision(
        fb,
        user_identities(&["alice"]),
        None,
        "Test User <test@fb.com>",
        true,
    )
    .await;

    match decision {
        BypassDecision::UnauthorizedUser { check, .. } => {
            assert_eq!(check.source, BypassIdentitySource::NoChecker);
            assert!(check.identities.is_empty());
        }
        other => panic!("expected UnauthorizedUser, got {other:?}"),
    }
}

/// End-to-end: an author whose commit email
/// local-part (`jdoe`) differs from their unixname (`johndoe`) can bypass a
/// group-gated hook when they are in the bypass group under their unixname,
/// because the EmployeeService resolves the author email to the canonical
/// unixname. EmployeeService is fbcode-only.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_bypass_resolves_author_email_to_group_unixname(fb: FacebookInit) {
    use employee_service::MononokeEmployee;
    use employee_service::MononokeEmployeeService;
    use employee_service::mock::MockEmployeeService;

    // jdoe@example.com -> uid 7 -> unixname "johndoe".
    let service: Arc<dyn MononokeEmployeeService + Send + Sync> =
        Arc::new(MockEmployeeService::new_with_employees(vec![
            MononokeEmployee {
                unixname: "johndoe".to_string(),
                uid: 7,
                email: "jdoe@example.com".to_string(),
                fbid: 0,
                manager_fbid: 0,
                is_employed: true,
            },
        ]));

    let changeset = BonsaiChangesetMut {
        author: "John Doe <jdoe@example.com>".to_string(),
        author_date: DateTime::from_timestamp(1584887580, 0).expect("Getting timestamp"),
        message: "This commit has @bypass_hook in the message".to_string(),
        file_changes: sorted_vector_map! {
            to_mpath("dir1/file.txt") => FileChange::tracked(ONES_CTID, FileType::Regular, 10, None, GitLfs::FullContent),
        },
        ..Default::default()
    }
    .freeze()
    .expect("Created changeset");

    let ctx = ctx_with_identities(fb, MononokeIdentitySet::new());
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.set_employee_service_for_test(service);
    // Group admits the unixname "johndoe", NOT the email local-part "jdoe".
    hook_manager.register_changeset_hook(
        "hook1",
        always_rejecting_changeset_hook(),
        bypass_config_with_group(),
        bypass_checkers(allowlist(&["johndoe"])),
    );
    let bm = BookmarkKey::new("bm1").unwrap();
    hook_manager.set_hooks_for_bookmark(bm.clone().into(), vec!["hook1".to_string()]);

    // The changeset-author path selected, and the EmployeeService
    // canonical-unixname resolution enabled. No client identities on the request,
    // so the author's identity drives the check.
    let jk = justknobs::test_helpers::JustKnobsInMemory::new(
        [
            (
                "scm/mononoke:check_hook_bypass_permission_group_with_client_identities"
                    .to_string(),
                justknobs::test_helpers::KnobVal::Bool(false),
            ),
            (
                "scm/mononoke:resolve_unixname_from_employee_service_for_hook_bypass".to_string(),
                justknobs::test_helpers::KnobVal::Bool(true),
            ),
        ]
        .into(),
    );

    let changesets = [changeset];
    let outcomes = justknobs::test_helpers::with_just_knobs_async(
        jk,
        Box::pin(hook_manager.run_changesets_hooks_for_bookmark(
            &ctx,
            &changesets,
            &bm,
            None,
            CrossRepoPushSource::NativeToThisRepo,
            PushAuthoredBy::User,
            HookExecutionPurpose::LandAttempt,
            None,
            LogOnlyRejections::Suppress,
        )),
    )
    .await
    .unwrap();

    assert_bypassed(&outcomes);
}

// =========================================================================
// Log-only hooks: the bypass decision is recorded, not applied
// =========================================================================

fn normal(value: &str) -> ScubaValue {
    ScubaValue::Normal(value.to_string())
}

fn checked_identities() -> CheckedBypassIdentities {
    CheckedBypassIdentities {
        source: BypassIdentitySource::ClientIdentities,
        identities: vec!["USER:alice".to_string()],
    }
}

/// Assert the identity-check columns `checked_identities()` produces are set.
fn assert_identity_check_columns(scuba: &MononokeScubaSampleBuilder) {
    assert_eq!(
        scuba.get("bypass_identity_source"),
        Some(&normal("client_identities"))
    );
    assert_eq!(
        scuba.get("bypass_identities_checked"),
        Some(&ScubaValue::NormVector(vec!["USER:alice".to_string()]))
    );
}

/// Run `add_log_only_bypass_columns` for `bypass` on a fresh sample.
fn log_only_bypass_columns(bypass: &BypassDecision) -> MononokeScubaSampleBuilder {
    let mut scuba = MononokeScubaSampleBuilder::with_discard();
    add_log_only_bypass_columns(&mut scuba, bypass);
    scuba
}

#[mononoke::test]
fn test_log_only_bypass_columns_authorized() {
    let scuba = log_only_bypass_columns(&BypassDecision::Authorized {
        condition: 0,
        reason: "bypass string: @bypass_hook".to_string(),
        permission_group: Some("test_bypass_group".to_string()),
        check: Some(checked_identities()),
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("authorized"))
    );
    assert_eq!(
        scuba.get("bypass_reason"),
        Some(&normal("bypass string: @bypass_hook"))
    );
    assert_eq!(
        scuba.get("bypass_permission_group"),
        Some(&normal("test_bypass_group"))
    );
    assert_identity_check_columns(&scuba);
    assert_eq!(scuba.get("bypass_blocked_for_agent"), None);
}

#[mononoke::test]
fn test_log_only_bypass_columns_authorized_without_group() {
    let scuba = log_only_bypass_columns(&BypassDecision::Authorized {
        condition: 0,
        reason: "bypass string: @bypass_hook".to_string(),
        permission_group: None,
        check: None,
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("authorized"))
    );
    assert_eq!(
        scuba.get("bypass_reason"),
        Some(&normal("bypass string: @bypass_hook"))
    );
    assert_eq!(scuba.get("bypass_permission_group"), None);
    assert_eq!(scuba.get("bypass_identity_source"), None);
    assert_eq!(scuba.get("bypass_identities_checked"), None);
    assert_eq!(scuba.get("bypass_blocked_for_agent"), None);
}

#[mononoke::test]
fn test_log_only_bypass_columns_unauthorized_user() {
    let scuba = log_only_bypass_columns(&BypassDecision::UnauthorizedUser {
        condition: 0,
        reason: "bypass string: @bypass_hook".to_string(),
        group: "test_bypass_group".to_string(),
        check: checked_identities(),
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("unauthorized_user"))
    );
    assert_eq!(
        scuba.get("bypass_reason"),
        Some(&normal("bypass string: @bypass_hook"))
    );
    assert_eq!(
        scuba.get("bypass_permission_group"),
        Some(&normal("test_bypass_group"))
    );
    assert_identity_check_columns(&scuba);
    assert_eq!(scuba.get("bypass_blocked_for_agent"), None);
}

#[mononoke::test]
fn test_log_only_bypass_columns_unauthorized_agent() {
    let scuba = log_only_bypass_columns(&BypassDecision::UnauthorizedAgent {
        condition: 0,
        reason: "bypass string: @bypass_hook".to_string(),
        permission_group: Some("test_bypass_group".to_string()),
        check: Some(checked_identities()),
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("unauthorized_agent"))
    );
    assert_eq!(
        scuba.get("bypass_reason"),
        Some(&normal("bypass string: @bypass_hook"))
    );
    assert_eq!(
        scuba.get("bypass_permission_group"),
        Some(&normal("test_bypass_group"))
    );
    assert_eq!(scuba.get("bypass_blocked_for_agent"), Some(&normal("true")));
    assert_identity_check_columns(&scuba);
}

#[mononoke::test]
fn test_log_only_bypass_columns_none() {
    let scuba = log_only_bypass_columns(&BypassDecision::NoBypass);
    assert_eq!(scuba.get("log_only_bypass_decision"), Some(&normal("none")));
    for column in [
        "bypass_reason",
        "bypass_permission_group",
        "bypass_identity_source",
        "bypass_identities_checked",
        "bypass_blocked_for_agent",
    ] {
        assert_eq!(scuba.get(column), None, "{column} must stay unset");
    }
}

fn log_only_bypass_config_with_group() -> HookConfig {
    HookConfig {
        log_only: true,
        ..bypass_config_with_group()
    }
}

/// The eager bypass decision is computed for log-only hooks too: the manager
/// does not look at `log_only`, so a log-only rollout records the same decision
/// the hook would apply once enforcing.
#[mononoke::fbinit_test]
async fn test_log_only_hook_gets_a_bypass_decision(fb: FacebookInit) {
    let ctx = ctx_with_identities(fb, user_identities(&["alice"]));
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.register_changeset_hook(
        "hook1",
        always_rejecting_changeset_hook(),
        log_only_bypass_config_with_group(),
        bypass_checkers(AlwaysMember::new().into()),
    );

    let decision = justknobs::test_helpers::with_just_knobs_async(
        bypass_permission_groups_jk(true),
        Box::pin(hook_manager.compute_bypass_decision_for_test(
            "hook1",
            &ctx,
            None,
            Some("This commit has @bypass_hook in the message"),
            Some("Test User <test@fb.com>"),
        )),
    )
    .await
    .unwrap();

    assert!(
        matches!(decision, BypassDecision::Authorized { .. }),
        "expected Authorized, got {decision:?}",
    );
}

/// A log-only hook with a group-gated bypass and an authorized pusher: log-only
/// mode still turns the rejection into an accepted execution. Whether the
/// bypass would have applied is only recorded, never applied.
#[mononoke::fbinit_test]
async fn test_log_only_hook_with_authorized_bypass_is_accepted(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: log_only_bypass_config_with_group(),
        checker: Some(AlwaysMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_accepted(&res);
}

/// The same with a pusher outside the group: log-only mode never blocks, so
/// the denied bypass changes nothing about the outcome.
#[mononoke::fbinit_test]
async fn test_log_only_hook_with_unauthorized_bypass_is_accepted(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: log_only_bypass_config_with_group(),
        checker: Some(NeverMember::new().into()),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_hook_accepted(&res);
}

// =========================================================================
// Bypass conditions: any condition may match, and each names who may use it
// =========================================================================

/// Resolve the eager bypass decision for one always-rejecting hook with
/// `config`, for a push by `client_identities` of a commit with `cs_msg`
/// authored by "Test User <test@fb.com>".
async fn decision_for(
    fb: FacebookInit,
    config: HookConfig,
    checkers: BypassCheckers,
    client_identities: MononokeIdentitySet,
    pushvars: Option<&HashMap<String, bytes::Bytes>>,
    cs_msg: &str,
) -> BypassDecision {
    let ctx = ctx_with_identities(fb, client_identities);
    let mut hook_manager = setup_hook_manager(fb, hashmap! {}, hashmap! {}).await;
    hook_manager.register_changeset_hook(
        "hook1",
        always_rejecting_changeset_hook(),
        config,
        checkers,
    );
    justknobs::test_helpers::with_just_knobs_async(
        bypass_permission_groups_jk(true),
        Box::pin(hook_manager.compute_bypass_decision_for_test(
            "hook1",
            &ctx,
            pushvars,
            Some(cs_msg),
            Some("Test User <test@fb.com>"),
        )),
    )
    .await
    .unwrap()
}

/// Assert the hook ran and rejected, with `note` added to its rejection.
fn assert_rejected_with_note(outcomes: &[HookOutcome], note: &str) {
    assert_hook_rejected(outcomes);
    let info = outcomes[0]
        .get_execution()
        .rejection_info()
        .expect("hook rejected");
    assert!(
        info.long_description.contains(note),
        "expected the note {note:?}, got {:?}",
        info.long_description,
    );
}

/// A pushvar for humans in the group, or an allowlisted agent: the agent
/// matches the second condition without the pushvar or the group, and the
/// decision names that condition.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_any_bypass_condition_may_match(fb: FacebookInit) {
    let agent = agent_identities("client_user");
    let config = HookConfig {
        bypasses: vec![
            HookBypassCondition::pushvar("BYPASS", "true").with_permission_group(BYPASS_GROUP),
            HookBypassCondition::identities(agent.clone()).with_actor(HookBypassActor::Agent),
        ],
        ..Default::default()
    };

    let decision = decision_for(
        fb,
        config.clone(),
        bypass_checkers(NeverMember::new().into()),
        agent,
        None,
        "no marker",
    )
    .await;
    assert!(
        matches!(decision, BypassDecision::Authorized { condition: 1, .. }),
        "expected the second condition to authorize, got {decision:?}",
    );

    // A human in the group with the pushvar matches the first condition.
    let decision = decision_for(
        fb,
        config,
        bypass_checkers(AlwaysMember::new().into()),
        user_identities(&["client_user"]),
        Some(&bypass_pushvars()),
        "no marker",
    )
    .await;
    assert!(
        matches!(decision, BypassDecision::Authorized { condition: 0, .. }),
        "expected the first condition to authorize, got {decision:?}",
    );
}

/// A condition without a group is restricted to humans by default: a human
/// with the marker skips the hook, an agent with the marker is told the bypass
/// is not for agents.
#[cfg(fbcode_build)]
#[mononoke::fbinit_test]
async fn test_human_only_condition_refuses_agent(fb: FacebookInit) {
    let config = HookConfig {
        bypasses: vec![HookBypassCondition::commit_message("@bypass_hook")],
        ..Default::default()
    };

    let res = BypassScenario {
        bypass_config: config.clone(),
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_skipped_pre_run(&res);

    let res = BypassScenario {
        bypass_config: config,
        client_identities: agent_identities("client_user"),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_rejected_with_note(&res, "this bypass cannot be used by an agent");
}

/// A condition restricted to agents is refused to a human.
#[mononoke::fbinit_test]
async fn test_agent_only_condition_refuses_human(fb: FacebookInit) {
    let res = BypassScenario {
        bypass_config: HookConfig {
            bypasses: vec![
                HookBypassCondition::commit_message("@bypass_hook")
                    .with_actor(HookBypassActor::Agent),
            ],
            ..Default::default()
        },
        client_identities: user_identities(&["client_user"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_rejected_with_note(&res, "it can only be used by an agent");
}

/// An identity allowlist with no marker bypasses the hook for the identities on
/// it and no one else.
#[mononoke::fbinit_test]
async fn test_identity_condition(fb: FacebookInit) {
    let config = HookConfig {
        bypasses: vec![
            HookBypassCondition::identities(user_identities(&["alice"]))
                .with_actor(HookBypassActor::Any),
        ],
        ..Default::default()
    };

    let res = BypassScenario {
        bypass_config: config.clone(),
        changeset: default_changeset(),
        client_identities: user_identities(&["alice"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_skipped_pre_run(&res);

    let res = BypassScenario {
        bypass_config: config,
        changeset: default_changeset(),
        client_identities: user_identities(&["bob"]),
        ..Default::default()
    }
    .run(fb)
    .await;
    assert_rejected_with_note(&res, "not one of the identities allowed to use it");
}

/// When no condition matches, the decision describes the first condition whose
/// markers are present.
#[mononoke::fbinit_test]
async fn test_near_miss_is_first_triggered_condition(fb: FacebookInit) {
    let config = HookConfig {
        bypasses: vec![
            HookBypassCondition::pushvar("BYPASS", "true").with_permission_group(BYPASS_GROUP),
            HookBypassCondition::commit_message("@bypass_hook").with_actor(HookBypassActor::Agent),
            HookBypassCondition::commit_message("@bypass_hook").with_permission_group(BYPASS_GROUP),
        ],
        ..Default::default()
    };
    let decision = decision_for(
        fb,
        config,
        bypass_checkers(NeverMember::new().into()),
        user_identities(&["client_user"]),
        None,
        "This commit has @bypass_hook in the message",
    )
    .await;
    assert!(
        matches!(
            decision,
            BypassDecision::UnauthorizedHuman {
                condition: 1,
                permission_group: None,
                ..
            }
        ),
        "expected the agent-only condition, got {decision:?}",
    );
}

/// Conditions that share a permission group share its membership check.
#[mononoke::fbinit_test]
async fn test_shared_group_is_checked_once(fb: FacebookInit) {
    let (checker, calls) = CountingMember::new(false);
    let decision = decision_for(
        fb,
        HookConfig {
            bypasses: vec![
                HookBypassCondition::pushvar("BYPASS", "true").with_permission_group(BYPASS_GROUP),
                HookBypassCondition::commit_message("@bypass_hook")
                    .with_permission_group(BYPASS_GROUP),
            ],
            ..Default::default()
        },
        bypass_checkers(checker),
        user_identities(&["client_user"]),
        Some(&bypass_pushvars()),
        "This commit has @bypass_hook in the message",
    )
    .await;
    assert!(
        matches!(
            decision,
            BypassDecision::UnauthorizedUser { condition: 0, .. }
        ),
        "expected the first condition's group to deny, got {decision:?}",
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "one membership decision (client identities, then the commit author) \
         serves both conditions",
    );
}

#[mononoke::test]
fn test_bypass_columns_name_the_condition() {
    let scuba = log_only_bypass_columns(&BypassDecision::Authorized {
        condition: 2,
        reason: "implicit: allowed identity".to_string(),
        permission_group: None,
        check: None,
    });
    assert_eq!(scuba.get("bypass_condition"), Some(&ScubaValue::Int(2)));
}

#[mononoke::test]
fn test_log_only_bypass_columns_unauthorized_human() {
    let scuba = log_only_bypass_columns(&BypassDecision::UnauthorizedHuman {
        condition: 1,
        reason: "bypass string: @bypass_hook".to_string(),
        permission_group: None,
        check: None,
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("unauthorized_human"))
    );
    assert_eq!(scuba.get("bypass_condition"), Some(&ScubaValue::Int(1)));
    assert_eq!(scuba.get("bypass_blocked_for_human"), Some(&normal("true")));
    assert_eq!(scuba.get("bypass_blocked_for_agent"), None);
}

#[mononoke::test]
fn test_log_only_bypass_columns_unauthorized_identity() {
    let scuba = log_only_bypass_columns(&BypassDecision::UnauthorizedIdentity {
        condition: 0,
        reason: "implicit: allowed identity".to_string(),
        permission_group: None,
        check: None,
    });
    assert_eq!(
        scuba.get("log_only_bypass_decision"),
        Some(&normal("unauthorized_identity"))
    );
    assert_eq!(
        scuba.get("bypass_identity_not_allowed"),
        Some(&normal("true"))
    );
}

/// A condition's permission group is checked against the commit's author,
/// while its identities are matched against the pusher: here the author is in
/// the group and only the pusher is allowlisted.
#[mononoke::fbinit_test]
async fn test_group_and_identities_check_author_and_pusher(fb: FacebookInit) {
    // `decision_for` commits are authored by "Test User <test@fb.com>".
    let config = HookConfig {
        bypasses: vec![HookBypassCondition {
            permission_group: Some(BYPASS_GROUP.to_string()),
            ..HookBypassCondition::identities(user_identities(&["client_user"]))
        }],
        ..Default::default()
    };

    let decision = decision_for(
        fb,
        config.clone(),
        bypass_checkers(allowlist(&["test"])),
        user_identities(&["client_user"]),
        None,
        "no marker",
    )
    .await;
    match decision {
        BypassDecision::Authorized {
            check: Some(check), ..
        } => assert_eq!(check.source, BypassIdentitySource::CommitAuthor),
        other => panic!("expected Authorized by the author's membership, got {other:?}"),
    }

    // A pusher that is not allowlisted is refused, although the author is in
    // the group.
    let decision = decision_for(
        fb,
        config,
        bypass_checkers(allowlist(&["test"])),
        user_identities(&["someone_else"]),
        None,
        "no marker",
    )
    .await;
    assert!(
        matches!(decision, BypassDecision::UnauthorizedIdentity { .. }),
        "expected UnauthorizedIdentity, got {decision:?}",
    );
}
