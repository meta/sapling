/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This software may be used and distributed according to the terms of the
 * GNU General Public License version 2.
 */

//! Hook bypasses: deciding whether a push may bypass a hook, who was checked,
//! and how the decision is logged and explained to the pusher.

use std::collections::HashMap;
#[cfg(all(test, fbcode_build))]
use std::sync::Arc;
use std::sync::LazyLock;

use anyhow::Result;
use bytes::Bytes;
use cloned::cloned;
use context::CoreContext;
#[cfg(all(test, fbcode_build))]
use employee_service::MononokeEmployeeService;
use metaconfig_types::HookBypassCondition;
use mononoke_types::BonsaiChangeset;
use permission_checker::ArcMembershipChecker;
use permission_checker::MononokeIdentity;
use permission_checker::MononokeIdentitySet;
use regex::Regex;
use scuba_ext::MononokeScubaSampleBuilder;
use strum::IntoStaticStr;

use super::Hook;
use super::HookManager;
use crate::HookExecution;
use crate::HookOutcome;
#[cfg(test)]
use crate::errors::HookManagerError;

/// Where the identity set tested against a hook's bypass permission group came
/// from. A denied bypass is otherwise ambiguous: the group name alone does not
/// say whose membership was actually checked, and the commit-author path can
/// silently fall back to the pusher.
///
/// Up to two checks can run for one decision (client identities, then the commit
/// author). This records the one that *decided*, so a client-identity miss that
/// falls through reports the author check.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BypassIdentitySource {
    /// The pusher's own request identities.
    ClientIdentities,
    /// An identity derived from the commit author.
    CommitAuthor,
    /// The commit author was absent or unparsable, so the pusher's request
    /// identities were tested instead. These are usually *not* the author's.
    CommitAuthorFallbackToClient,
    /// The author's canonical unixname, resolved via the EmployeeService after
    /// the author's own identity missed.
    CommitAuthorResolvedUnixname,
    /// The hook has no membership checker for the group, so nobody's
    /// membership was checked and the bypass was refused.
    NoChecker,
}

impl BypassIdentitySource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ClientIdentities => "client_identities",
            Self::CommitAuthor => "commit_author",
            Self::CommitAuthorFallbackToClient => "commit_author_fallback_to_client",
            Self::CommitAuthorResolvedUnixname => "commit_author_resolved_unixname",
            Self::NoChecker => "no_checker",
        }
    }
}

/// The identity set a bypass permission-group check ran against, and where it
/// came from. Logged to Scuba for debugging; deliberately not surfaced in the
/// pusher-facing rejection message.
///
/// `identities` holds `TYPE:data` strings only, never typed/CAT-bearing
/// renderings.
#[derive(Clone, Debug)]
pub struct CheckedBypassIdentities {
    pub source: BypassIdentitySource,
    pub identities: Vec<String>,
}

impl CheckedBypassIdentities {
    pub fn new(source: BypassIdentitySource, identities: &MononokeIdentitySet) -> Self {
        Self {
            source,
            identities: identities.iter().map(|id| id.to_string()).collect(),
        }
    }
}

/// A bypass decision computed eagerly (before the hook runs) for a single
/// `(hook, changeset)` pair, and carried into the hook-run path.
///
/// Every variant other than `NoBypass` names a bypass condition by its index
/// in the hook's config, the reason it fired and its permission group, because
/// the trait side (`run_hook`) cannot see the `Hook` enum that holds the
/// config. The variants other than `Authorized` describe the first condition
/// whose markers were present, and the requirement it failed.
#[derive(Clone, Debug, Default, IntoStaticStr)]
#[strum(serialize_all = "snake_case")]
pub enum BypassDecision {
    /// No bypass was attempted (or none applies) — the hook's own result stands.
    #[default]
    #[strum(serialize = "none")]
    NoBypass,
    /// A bypass condition matched — the rejection is folded into a single
    /// `accepted_via_bypass` row.
    Authorized {
        condition: usize,
        reason: String,
        permission_group: Option<String>,
        check: Option<CheckedBypassIdentities>,
    },
    /// The pusher is not in the condition's permission group — the rejection
    /// stands, annotated with a "not a member" note.
    UnauthorizedUser {
        condition: usize,
        reason: String,
        group: String,
        check: CheckedBypassIdentities,
    },
    /// None of the pusher's identities is one the condition allows — the
    /// rejection stands, annotated with a note saying so.
    UnauthorizedIdentity {
        condition: usize,
        reason: String,
        permission_group: Option<String>,
        check: Option<CheckedBypassIdentities>,
    },
    /// The condition is restricted to humans and the pusher is an agent — the
    /// rejection stands, annotated with a note handing the decision back to a
    /// human.
    UnauthorizedAgent {
        condition: usize,
        reason: String,
        permission_group: Option<String>,
        check: Option<CheckedBypassIdentities>,
    },
    /// The condition is restricted to agents and the pusher is not an agent —
    /// the rejection stands, annotated with a note saying so.
    UnauthorizedHuman {
        condition: usize,
        reason: String,
        permission_group: Option<String>,
        check: Option<CheckedBypassIdentities>,
    },
}

impl BypassDecision {
    /// The decision's name as logged in the `log_only_bypass_decision` column.
    /// Backed by the `IntoStaticStr` derive.
    pub fn as_str(&self) -> &'static str {
        self.into()
    }
}

/// Whether the pusher is a member of a bypass condition's permission group,
/// with the identities the check ran against, so the decision can be logged and
/// explained in terms of *whose* membership was tested.
#[derive(Clone)]
enum GroupMembership {
    /// The pusher is a member.
    Member(CheckedBypassIdentities),
    /// The pusher is not a member.
    NotMember(CheckedBypassIdentities),
}

impl HookManager {
    /// Test-only: inject a mock EmployeeService for the bypass canonical-unixname
    /// resolution path.
    #[cfg(all(test, fbcode_build))]
    pub(crate) fn set_employee_service_for_test(
        &mut self,
        service: Arc<dyn MononokeEmployeeService + Send + Sync>,
    ) {
        self.employee_service = Some(service);
    }

    /// Test-only: resolve the eager bypass decision for a registered hook.
    /// `hooks` is private to this module, and the decision is otherwise only
    /// observable through the Scuba columns it produces.
    #[cfg(test)]
    pub(crate) async fn compute_bypass_decision_for_test(
        &self,
        hook_name: &str,
        ctx: &CoreContext,
        maybe_pushvars: Option<&HashMap<String, Bytes>>,
        cs_msg: Option<&str>,
        changeset_author: Option<&str>,
    ) -> Result<BypassDecision> {
        let hook = self
            .hooks
            .get(hook_name)
            .ok_or_else(|| HookManagerError::NoSuchHook(hook_name.to_string()))?;
        self.compute_bypass_decision(hook, ctx, maybe_pushvars, cs_msg, changeset_author)
            .await
    }

    /// Compute the bypass decision for a single surviving `(hook, changeset)`
    /// pair, eagerly (before the hook runs).
    ///
    /// The first condition that matches authorizes the bypass. When none does,
    /// the decision describes the first condition whose markers are present (a
    /// condition with no markers always counts), so the rejection can say why
    /// the bypass was ignored. A condition's requirements are checked in order:
    /// permission group, identities, then actor. The agent signal comes from the
    /// pusher's own metadata: the identity a membership check runs against is
    /// often the commit author's synthetic `USER:<unixname>`, which never carries
    /// the credential attributes `likely_an_agent` looks for.
    pub(super) async fn compute_bypass_decision(
        &self,
        hook: &Hook,
        ctx: &CoreContext,
        maybe_pushvars: Option<&HashMap<String, Bytes>>,
        cs_msg: Option<&str>,
        changeset_author: Option<&str>,
    ) -> Result<BypassDecision> {
        let is_agent = ctx.metadata().likely_an_agent();
        let mut memberships: HashMap<&str, GroupMembership> = HashMap::new();
        let mut near_miss = None;
        for (condition_index, condition) in hook.get_config().bypasses.iter().enumerate() {
            // Cheap synchronous trigger check first: no trigger means no ACL call.
            let Some(reason) = condition_trigger_reason(condition, maybe_pushvars, cs_msg) else {
                continue;
            };
            let permission_group = condition.permission_group.clone();
            let check = match condition.permission_group.as_deref() {
                None => None,
                Some(group) => {
                    let membership = match memberships.get(group) {
                        Some(membership) => membership.clone(),
                        None => {
                            let membership = self
                                .check_bypass_group_membership(hook, group, ctx, changeset_author)
                                .await?;
                            memberships.insert(group, membership.clone());
                            membership
                        }
                    };
                    match membership {
                        GroupMembership::Member(check) => Some(check),
                        GroupMembership::NotMember(check) => {
                            near_miss.get_or_insert(BypassDecision::UnauthorizedUser {
                                condition: condition_index,
                                reason,
                                group: group.to_string(),
                                check,
                            });
                            continue;
                        }
                    }
                }
            };
            if !has_bypass_identity(condition, ctx) {
                near_miss.get_or_insert(BypassDecision::UnauthorizedIdentity {
                    condition: condition_index,
                    reason,
                    permission_group,
                    check,
                });
                continue;
            }
            if !condition.actor.allows(is_agent) {
                near_miss.get_or_insert(if is_agent {
                    BypassDecision::UnauthorizedAgent {
                        condition: condition_index,
                        reason,
                        permission_group,
                        check,
                    }
                } else {
                    BypassDecision::UnauthorizedHuman {
                        condition: condition_index,
                        reason,
                        permission_group,
                        check,
                    }
                });
                continue;
            }
            return Ok(BypassDecision::Authorized {
                condition: condition_index,
                reason,
                permission_group,
                check,
            });
        }
        Ok(near_miss.unwrap_or_default())
    }

    /// Check whether the pusher is a member of `group`, one of the hook's
    /// bypass permission groups.
    ///
    /// Membership is checked against the commit author's identity when
    /// `changeset_author` is provided (e.g., "Alice <alice@fb.com>"), rather
    /// than the pusher's TLS cert identities. On the client-identities path the
    /// pusher's request identities are checked first, and a member wins
    /// outright; otherwise the commit author is checked, including the
    /// canonical unixname EmployeeService re-check. An empty identity set fails
    /// closed, and so does a group the hook has no membership checker for.
    async fn check_bypass_group_membership(
        &self,
        hook: &Hook,
        group: &str,
        ctx: &CoreContext,
        changeset_author: Option<&str>,
    ) -> Result<GroupMembership> {
        let Some(checker) = hook.get_bypass_permission_checker(group) else {
            tracing::error!(
                group,
                "No membership checker for hook bypass permission group; refusing the bypass"
            );
            return Ok(GroupMembership::NotMember(CheckedBypassIdentities {
                source: BypassIdentitySource::NoChecker,
                identities: Vec::new(),
            }));
        };

        let use_client_identities = justknobs::eval(
            "scm/mononoke:check_hook_bypass_permission_group_with_client_identities",
            None,
            Some(self.repo_name.as_str()),
        );
        if use_client_identities {
            let membership = check_membership(
                checker,
                ctx.metadata().identities(),
                BypassIdentitySource::ClientIdentities,
            )
            .await;
            if matches!(membership, GroupMembership::Member(_)) {
                return Ok(membership);
            }
        }

        Ok(self
            .check_changeset_author_membership(checker, ctx, changeset_author)
            .await)
    }

    /// Check the commit author's identity against `checker`, falling back to
    /// the pusher's client identities when the author is missing or
    /// unparsable. When the author's `USER:<local-part>` identity is not a
    /// member, resolve their canonical unixname via the EmployeeService
    /// (JK-gated) and check that instead -- this handles authors whose email
    /// local-part differs from their unixname. The re-check can only ever
    /// upgrade `NotMember` -> `Member`; on any miss or error the original
    /// decision stands.
    async fn check_changeset_author_membership(
        &self,
        checker: &ArcMembershipChecker,
        ctx: &CoreContext,
        changeset_author: Option<&str>,
    ) -> GroupMembership {
        let Some(author_identity) = changeset_author.and_then(extract_identity_from_author) else {
            // The identities checked here belong to the pusher, not the
            // author -- for a bot-authored commit pushed by a service they are
            // unrelated. `CommitAuthorFallbackToClient` is what makes that
            // visible instead of looking like a plain author check.
            return check_membership(
                checker,
                ctx.metadata().identities(),
                BypassIdentitySource::CommitAuthorFallbackToClient,
            )
            .await;
        };

        let is_user = author_identity.id_type() == "USER";
        let membership = check_membership(
            checker,
            &std::iter::once(author_identity).collect(),
            BypassIdentitySource::CommitAuthor,
        )
        .await;

        if matches!(membership, GroupMembership::NotMember(_))
            && is_user
            && justknobs::eval(
                "scm/mononoke:resolve_unixname_from_employee_service_for_hook_bypass",
                None,
                Some(self.repo_name.as_str()),
            )
        {
            if let Some(unixname) = self.resolve_author_unixname(changeset_author).await {
                let identity = MononokeIdentity::from_legacy_type_data("USER", &unixname);
                return check_membership(
                    checker,
                    &std::iter::once(identity).collect(),
                    BypassIdentitySource::CommitAuthorResolvedUnixname,
                )
                .await;
            }
        }
        membership
    }

    /// Resolve the commit author's canonical unixname from their email via the
    /// EmployeeService. `None` on any miss/error (logged) so callers fail closed.
    #[cfg(fbcode_build)]
    async fn resolve_author_unixname(&self, author: Option<&str>) -> Option<String> {
        let email = author_email(author?)?;
        let service = self.employee_service.as_ref()?;
        match service.email_to_unixname(&email).await {
            Ok(unixname) => unixname,
            Err(e) => {
                tracing::warn!(
                    "hook bypass: unixname resolution failed for author '{email}': {e:?}; \
                     keeping unauthorized decision"
                );
                None
            }
        }
    }

    /// OSS builds have no EmployeeService, so the re-check is a no-op.
    #[cfg(not(fbcode_build))]
    async fn resolve_author_unixname(&self, _author: Option<&str>) -> Option<String> {
        None
    }
}

/// Add the `bypass_*` columns describing `bypass` to `scuba`; `NoBypass` adds
/// none. Shared by the enforcing and log-only paths of
/// `record_outcome_and_apply_bypass` so the columns mean the same thing in both.
///
/// Denials record the columns too, so a denied bypass is distinguishable from a
/// rejection where none was attempted: `bypass_reason IS NOT NULL` selects
/// exactly the attempts. `bypass_condition` is the index of the condition in the
/// hook's config. `bypass_blocked_for_agent`, `bypass_blocked_for_human` and
/// `bypass_identity_not_allowed` separate those denials from a plain "not a
/// member" one.
pub(crate) fn add_bypass_decision_columns(
    scuba: &mut MononokeScubaSampleBuilder,
    bypass: &BypassDecision,
) {
    let (condition, reason, permission_group, check) = match bypass {
        BypassDecision::NoBypass => return,
        BypassDecision::Authorized {
            condition,
            reason,
            permission_group,
            check,
        } => (
            condition,
            reason,
            permission_group.as_deref(),
            check.as_ref(),
        ),
        BypassDecision::UnauthorizedUser {
            condition,
            reason,
            group,
            check,
        } => (condition, reason, Some(group.as_str()), Some(check)),
        BypassDecision::UnauthorizedIdentity {
            condition,
            reason,
            permission_group,
            check,
        } => {
            scuba.add("bypass_identity_not_allowed", true);
            (
                condition,
                reason,
                permission_group.as_deref(),
                check.as_ref(),
            )
        }
        BypassDecision::UnauthorizedAgent {
            condition,
            reason,
            permission_group,
            check,
        } => {
            scuba.add("bypass_blocked_for_agent", true);
            (
                condition,
                reason,
                permission_group.as_deref(),
                check.as_ref(),
            )
        }
        BypassDecision::UnauthorizedHuman {
            condition,
            reason,
            permission_group,
            check,
        } => {
            scuba.add("bypass_blocked_for_human", true);
            (
                condition,
                reason,
                permission_group.as_deref(),
                check.as_ref(),
            )
        }
    };
    scuba
        .add("bypass_condition", *condition as i64)
        .add("bypass_reason", reason.clone());
    if let Some(group) = permission_group {
        scuba.add("bypass_permission_group", group);
    }
    if let Some(check) = check {
        scuba
            .add("bypass_identity_source", check.source.as_str())
            .add("bypass_identities_checked", check.identities.clone());
    }
}

/// Record, without applying it, the bypass decision that would have applied to
/// a log-only rejection: `log_only_bypass_decision` names the decision and the
/// usual `bypass_*` columns carry its details, so a log-only rollout shows
/// whether a pusher's bypass would be honored once the hook enforces.
pub(crate) fn add_log_only_bypass_columns(
    scuba: &mut MononokeScubaSampleBuilder,
    bypass: &BypassDecision,
) {
    scuba.add("log_only_bypass_decision", bypass.as_str());
    add_bypass_decision_columns(scuba, bypass);
}

/// Append a note to a rejection telling the pusher their bypass was ignored
/// because they are not in the permission group. The hook's own reason is kept.
///
/// The identities actually tested are deliberately not named here -- they go to
/// the `scm_hooks` Scuba table (`bypass_identities_checked`,
/// `bypass_identity_source`) for debugging instead of into the pusher's output.
pub(crate) fn annotate_unauthorized_rejection(
    outcome: HookOutcome,
    group_name: &str,
) -> HookOutcome {
    annotate_rejection(
        outcome,
        &format!(
            "Note: your hook bypass was ignored because you are not a member of \
             group '{group_name}'. Request access to the group, or fix the issue above."
        ),
        "Unauthorized bypass rejected",
    )
}

/// Append a note to a rejection telling the pusher their bypass was ignored
/// because it is restricted to humans and the pusher is an agent. The hook's
/// own reason is kept.
pub(crate) fn annotate_agent_bypass_rejection(
    outcome: HookOutcome,
    group_name: Option<&str>,
) -> HookOutcome {
    let restriction = match group_name {
        Some(group_name) => format!(
            "bypassing this hook is restricted to members of group '{group_name}', and \
             that call cannot be made by an agent"
        ),
        None => "this bypass cannot be used by an agent".to_string(),
    };
    annotate_rejection(
        outcome,
        &format!(
            "Note: your hook bypass was ignored because {restriction}. A human needs to \
             review these changes and, if the bypass is warranted, push them themselves."
        ),
        "Agent bypass rejected",
    )
}

/// Append a note to a rejection telling the pusher their bypass was ignored
/// because it is restricted to agents. The hook's own reason is kept.
pub(crate) fn annotate_human_bypass_rejection(outcome: HookOutcome) -> HookOutcome {
    annotate_rejection(
        outcome,
        "Note: your hook bypass was ignored because it can only be used by an agent.",
        "Human bypass rejected",
    )
}

/// Append a note to a rejection telling the pusher their bypass was ignored
/// because none of their identities may use it. The hook's own reason is kept,
/// and the allowed identities are not named.
pub(crate) fn annotate_identity_bypass_rejection(outcome: HookOutcome) -> HookOutcome {
    annotate_rejection(
        outcome,
        "Note: your hook bypass was ignored because you are not one of the identities \
         allowed to use it.",
        "Bypass identity not allowed",
    )
}

/// Append `note` to a rejection's user-facing description and prepend
/// `extra_log` to its diagnostic logs. A no-op on an accepted outcome.
fn annotate_rejection(mut outcome: HookOutcome, note: &str, extra_log: &str) -> HookOutcome {
    if let Some(info) = outcome.get_execution().rejection_info() {
        let mut info = info.clone();
        info.long_description = format!("{}\n\n{note}", info.long_description);
        let extra_logs = [extra_log.to_string()]
            .into_iter()
            .chain(outcome.get_execution().extra_logs.clone())
            .collect();
        outcome.set_execution(HookExecution::rejected_with_logs(info, extra_logs));
    }
    outcome
}

/// Matches a changeset author of the form `Name <local-part@host>`, capturing
/// the local-part and host.
static AUTHOR_RE: LazyLock<Regex> = LazyLock::new(|| {
    regex::RegexBuilder::new(".*<(.+)@(.+)>")
        .case_insensitive(true)
        .build()
        .expect("valid regex")
});

/// Extract the `local-part@host` email from a changeset author "Name <user@host>".
/// Used to resolve the author's canonical unixname via the EmployeeService.
#[cfg(fbcode_build)]
fn author_email(author: &str) -> Option<String> {
    let caps = AUTHOR_RE.captures(author)?;
    Some(format!(
        "{}@{}",
        caps.get(1)?.as_str(),
        caps.get(2)?.as_str()
    ))
}

/// Build a MononokeIdentity from a changeset author like "Name <user@host>".
/// "noreply+<FBID>@fb.com" bot authors yield an FBID identity; everything else
/// yields USER:<local-part>.
fn extract_identity_from_author(author: &str) -> Option<MononokeIdentity> {
    let caps = AUTHOR_RE.captures(author)?;
    let local_part = caps.get(1)?.as_str();
    let host = caps.get(2)?.as_str();

    let is_internal = matches!(host.to_ascii_lowercase().as_str(), "fb.com" | "meta.com");
    // Codemod bots are Meiosis service users with no unixname; their FBID only
    // reaches us via the "noreply+<FBID>" author local-part, so recover it here.
    let fbid = local_part
        .strip_prefix("noreply+")
        .filter(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));

    Some(match fbid {
        Some(fbid) if is_internal => MononokeIdentity::from_legacy_type_data("FBID", fbid),
        _ => MononokeIdentity::from_legacy_type_data("USER", local_part),
    })
}

/// Log a hook that was skipped before it ran because of an unconditional
/// (permission-group-less) pushvar/commit-message bypass. The caller adds the
/// `hook` and `type` columns; this records the changeset, author, the bypass
/// reason, and `outcome=skipped` so the skip is a self-describing per-hook row.
pub(super) fn log_skipped_hook(
    scuba: &MononokeScubaSampleBuilder,
    cs: &BonsaiChangeset,
    condition: usize,
    bypass_reason: &str,
) {
    cloned!(mut scuba);
    scuba.add("changeset_id", cs.get_changeset_id().to_string());
    scuba.add("hash", cs.get_changeset_id().to_string());
    scuba.add("author", cs.author().to_string());
    scuba.add("bypass_condition", condition as i64);
    scuba.add("bypass_reason", bypass_reason.to_string());
    scuba.add("outcome", "skipped");
    scuba.log();
}

/// The first bypass condition that needs no membership check (it has no
/// permission group) and matches, with its index and the reason, so the hook
/// can be skipped before it runs. Conditions with a group are decided eagerly
/// by `compute_bypass_decision` and carried into the hook-run path. Skipping
/// pre-run is also what keeps a group-less bypass able to rescue a hook that
/// would otherwise error (its `Err` would abort the push before its outcome is
/// logged).
pub(super) fn unconditional_bypass(
    hook: &Hook,
    ctx: &CoreContext,
    maybe_pushvars: Option<&HashMap<String, Bytes>>,
    cs_msg: Option<&str>,
) -> Option<(usize, String)> {
    let is_agent = ctx.metadata().likely_an_agent();
    hook.get_config()
        .bypasses
        .iter()
        .enumerate()
        .filter(|(_, condition)| {
            condition.permission_group.is_none()
                && condition.actor.allows(is_agent)
                && has_bypass_identity(condition, ctx)
        })
        .find_map(|(index, condition)| {
            condition_trigger_reason(condition, maybe_pushvars, cs_msg)
                .map(|reason| (index, reason))
        })
}

/// Why a bypass condition's markers are present in the push: its pushvar and
/// its commit message marker, or, for a condition with neither, its permission
/// group or identities alone. `None` when a marker it requires is missing.
fn condition_trigger_reason(
    condition: &HookBypassCondition,
    maybe_pushvars: Option<&HashMap<String, Bytes>>,
    cs_msg: Option<&str>,
) -> Option<String> {
    let mut reasons = Vec::new();
    if let Some((name, value)) = &condition.pushvar {
        let pushvar_value = maybe_pushvars?.get(name)?;
        if pushvar_value.as_ref() != value.as_bytes() {
            return None;
        }
        reasons.push(format!("bypass pushvar: {name}={value}"));
    }
    if let Some(marker) = &condition.commit_message {
        if !cs_msg?.contains(marker.as_str()) {
            return None;
        }
        reasons.push(format!("bypass string: {marker}"));
    }
    if reasons.is_empty() {
        reasons.push(match &condition.permission_group {
            Some(group) => format!("implicit: member of {group}"),
            None => "implicit: allowed identity".to_string(),
        });
    }
    Some(reasons.join(", "))
}

/// Whether the pusher's own identities include one the condition allows, or the
/// condition does not restrict identities.
fn has_bypass_identity(condition: &HookBypassCondition, ctx: &CoreContext) -> bool {
    condition.identities.is_empty()
        || condition
            .identities
            .iter()
            .any(|identity| ctx.metadata().identities().contains(identity))
}

/// Check `identities` against a bypass permission group's `checker`.
async fn check_membership(
    checker: &ArcMembershipChecker,
    identities: &MononokeIdentitySet,
    source: BypassIdentitySource,
) -> GroupMembership {
    let check = CheckedBypassIdentities::new(source, identities);
    if checker.is_member(identities).await {
        GroupMembership::Member(check)
    } else {
        GroupMembership::NotMember(check)
    }
}

#[cfg(test)]
mod test {
    use mononoke_macros::mononoke;

    use super::*;

    #[mononoke::test]
    fn test_commit_message_bypass() {
        let condition = HookBypassCondition::commit_message("@mybypass");

        let r = condition_trigger_reason(&condition, None, Some("@notbypass"));
        assert!(r.is_none());

        let r = condition_trigger_reason(&condition, None, Some("foo @mybypass bar"));
        assert_eq!(r.as_deref(), Some("bypass string: @mybypass"));

        // Bookmark hooks have no commit message.
        let r = condition_trigger_reason(&condition, None, None);
        assert!(r.is_none());
    }

    /// A condition with several markers needs all of them.
    #[mononoke::test]
    fn test_all_markers_required() {
        let condition = HookBypassCondition {
            commit_message: Some("@mybypass".into()),
            ..HookBypassCondition::pushvar("myvar", "myvalue")
        };
        let mut pushvars = HashMap::new();

        let r = condition_trigger_reason(&condition, Some(&pushvars), Some("@mybypass"));
        assert!(r.is_none());

        pushvars.insert("myvar".into(), "myvalue".as_bytes().into());
        let r = condition_trigger_reason(&condition, Some(&pushvars), Some("no marker"));
        assert!(r.is_none());

        let r = condition_trigger_reason(&condition, Some(&pushvars), Some("@mybypass"));
        assert_eq!(
            r.as_deref(),
            Some("bypass pushvar: myvar=myvalue, bypass string: @mybypass")
        );
    }

    /// A condition with no markers is always triggered; its other requirements
    /// decide whether it matches.
    #[mononoke::test]
    fn test_condition_without_markers() {
        let condition = HookBypassCondition::permission_group("group");
        let r = condition_trigger_reason(&condition, None, None);
        assert_eq!(r.as_deref(), Some("implicit: member of group"));

        let condition =
            HookBypassCondition::identities([MononokeIdentity::from_legacy_type_data("USER", "a")]);
        let r = condition_trigger_reason(&condition, None, None);
        assert_eq!(r.as_deref(), Some("implicit: allowed identity"));
    }

    #[mononoke::test]
    fn test_extract_identity_from_author() {
        // Service-bot authors carry their FBID in the "noreply+<FBID>" local-part
        // and resolve to an FBID identity (the account added to bypass groups).
        assert_eq!(
            extract_identity_from_author(
                "CleanupArcCallConduit Bot <noreply+2796533067383049@fb.com>",
            ),
            Some(MononokeIdentity::from_legacy_type_data(
                "FBID",
                "2796533067383049"
            )),
        );
        assert_eq!(
            extract_identity_from_author("Bot <noreply+123@meta.com>"),
            Some(MononokeIdentity::from_legacy_type_data("FBID", "123")),
        );

        // Human authors keep resolving to a USER identity from the unixname.
        assert_eq!(
            extract_identity_from_author("Jane Doe <jdoe@fb.com>"),
            Some(MononokeIdentity::from_legacy_type_data("USER", "jdoe")),
        );

        // A non-numeric "noreply+" suffix is not an FBID; fall back to USER.
        assert_eq!(
            extract_identity_from_author("Bot <noreply+abc@fb.com>"),
            Some(MononokeIdentity::from_legacy_type_data(
                "USER",
                "noreply+abc"
            )),
        );

        // The FBID shape is only trusted on internal domains.
        assert_eq!(
            extract_identity_from_author("Bot <noreply+123@external.com>"),
            Some(MononokeIdentity::from_legacy_type_data(
                "USER",
                "noreply+123"
            )),
        );

        // An unparsable author yields no identity (caller falls back to pusher).
        assert_eq!(extract_identity_from_author("no-email-author"), None);
    }

    #[mononoke::test]
    fn test_pushvar_bypass() {
        let condition = HookBypassCondition::pushvar("myvar", "myvalue");

        let mut m = HashMap::new();
        let r = condition_trigger_reason(&condition, Some(&m), None);
        assert!(r.is_none()); // No var

        m.insert("somevar".into(), "somevalue".as_bytes().into());
        let r = condition_trigger_reason(&condition, Some(&m), None);
        assert!(r.is_none()); // wrong var

        m.insert("myvar".into(), "somevalue".as_bytes().into());
        let r = condition_trigger_reason(&condition, Some(&m), None);
        assert!(r.is_none()); // wrong value

        m.insert("myvar".into(), "myvalue foo".as_bytes().into());
        let r = condition_trigger_reason(&condition, Some(&m), None);
        assert!(r.is_none()); // wrong value

        m.insert("myvar".into(), "myvalue".as_bytes().into());
        let r = condition_trigger_reason(&condition, Some(&m), None);
        assert_eq!(r.as_deref(), Some("bypass pushvar: myvar=myvalue"));
    }
}
