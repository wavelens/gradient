/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::audit::Action;
use super::{Event, EventKind, EventRx};
use crate::constants::{
    OPEN_CONNECTION_ACCESS_RECHECK_INTERVAL, OPEN_CONNECTION_ACCESS_RECHECK_MAX_DELAY,
    OPEN_CONNECTION_FAILED_ACCESS_CHECK_RETRY_DURATION,
};
use crate::ids::UserId;
use serde::{Deserialize, Serialize};
use std::time::Duration;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};
use tokio::time::{Instant, MissedTickBehavior, interval_at, sleep};

const AUDIT_ACTIONS_ON_OWN_ACCOUNT_THAT_CHANGE_ACCESS: &[Action] = &[
    Action::Logout,
    Action::UserDelete,
    Action::UserUpdateAccountSettings,
    Action::ApiKeyUpdate,
    Action::ApiKeyRevoke,
    Action::ApiKeyRegenerateSecret,
    Action::ApiKeyDelete,
    Action::SessionRevoke,
    Action::SshKeyDelete,
];

const AUDIT_ACTIONS_THAT_CHANGE_SHARED_RESOURCE_ACCESS: &[Action] = &[
    Action::UserAccessRemoveAll,
    Action::AccountActivationChanged,
    Action::ScimUserDelete,
    Action::ScimGroupMembersChange,
    Action::ProjectUpdate,
    Action::ProjectDelete,
    Action::ProjectSshAccessKeyDelete,
    Action::ProjectMemberRemove,
    Action::ProjectMemberRoleChange,
    Action::ProjectRoleUpdate,
    Action::ProjectRoleDelete,
    Action::TaskDelete,
    Action::TaskMoveToProject,
    Action::CacheUpdate,
    Action::CacheDelete,
    Action::CacheRoleUpdate,
    Action::CacheRoleDelete,
    Action::CacheMemberUpdate,
    Action::CacheMemberDelete,
    Action::CacheSubscriptionCancel,
    Action::TeamDelete,
    Action::TeamMemberRemove,
    Action::TeamMemberRoleChange,
    Action::TeamGrantUpdate,
    Action::TeamGrantRemove,
];

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MissedEventsNotice {}

impl EventKind for MissedEventsNotice {
    const NAME: &'static str = "access.missed_events";
    const DURABLE: bool = false;
    const SENT_TO_OTHER_INSTANCES: bool = false;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessRecheckResult {
    Allowed,
    Refused,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessCloseReason {
    Refused,
    CheckUnavailable,
}

/// Checks repeat every 60 seconds and after audit events that can change caller access. Events about
/// shared resources, API keys of a project or cache and `MissedEventsNotice` start a check for all
/// callers after a random delay of up to 2 seconds. Other events about user accounts start a check
/// only for callers signed in as that user. That check has no delay. Checks that fail with a
/// database error repeat with a growing delay. If these errors continue for 2 minutes, the
/// connection must close with `CheckUnavailable`. The client can reconnect after that.
pub async fn wait_until_access_check_fails<AccessCheck>(
    mut audit_events: EventRx,
    caller: Option<UserId>,
    mut access_still_holds: impl FnMut() -> AccessCheck,
) -> AccessCloseReason
where
    AccessCheck: Future<Output = AccessRecheckResult>,
{
    let period = OPEN_CONNECTION_ACCESS_RECHECK_INTERVAL;
    let mut recheck = interval_at(Instant::now() + period, period);
    recheck.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut audit_events_open = true;
    loop {
        let received = tokio::select! {
            _ = recheck.tick() => None,
            event = audit_events.recv(), if audit_events_open => Some(event),
        };
        match received {
            None => {}
            Some(Err(RecvError::Lagged(_))) => sleep(random_recheck_delay()).await,
            Some(Ok(envelope)) if audit_event_can_change_stream_access(&envelope.event, caller) => {
                if !is_about_account_of(&envelope.event, caller) {
                    sleep(random_recheck_delay()).await;
                }
            }
            Some(Ok(_)) => continue,
            Some(Err(RecvError::Closed)) => {
                audit_events_open = false;
                continue;
            }
        }
        audit_events_open &= drain_pending_audit_events(&mut audit_events);
        let mut retry_delay = Duration::from_secs(1);
        let mut unavailable_since = None;
        loop {
            match access_still_holds().await {
                AccessRecheckResult::Allowed => break,
                AccessRecheckResult::Refused => return AccessCloseReason::Refused,
                AccessRecheckResult::Unavailable => {}
            }
            let since = *unavailable_since.get_or_insert_with(Instant::now);
            if since.elapsed() >= OPEN_CONNECTION_FAILED_ACCESS_CHECK_RETRY_DURATION {
                return AccessCloseReason::CheckUnavailable;
            }
            sleep(retry_delay + random_recheck_delay()).await;
            retry_delay = (retry_delay * 2).min(Duration::from_secs(16));
        }
    }
}

fn random_recheck_delay() -> Duration {
    OPEN_CONNECTION_ACCESS_RECHECK_MAX_DELAY.mul_f64(rand::random::<f64>())
}

fn is_about_account_of(event: &Event, caller: Option<UserId>) -> bool {
    matches!(event, Event::Audit(audited)
        if caller.is_some()
            && audited.user == caller
            && AUDIT_ACTIONS_ON_OWN_ACCOUNT_THAT_CHANGE_ACCESS.contains(&audited.action))
}

fn audit_event_can_change_stream_access(event: &Event, caller: Option<UserId>) -> bool {
    let audited = match event {
        Event::Audit(audited) => audited,
        Event::MissedEventsNotice(_) => return true,
        _ => return false,
    };
    if AUDIT_ACTIONS_THAT_CHANGE_SHARED_RESOURCE_ACCESS.contains(&audited.action) {
        return true;
    }
    let owner_is_project_or_cache =
        audited.owner.project.is_some() || audited.owner.cache.is_some();
    AUDIT_ACTIONS_ON_OWN_ACCOUNT_THAT_CHANGE_ACCESS.contains(&audited.action)
        && (owner_is_project_or_cache
            || caller.is_some_and(|caller| audited.user.is_none_or(|account| account == caller)))
}

fn drain_pending_audit_events(audit_events: &mut EventRx) -> bool {
    loop {
        match audit_events.try_recv() {
            Ok(_) | Err(TryRecvError::Lagged(_)) => {}
            Err(TryRecvError::Empty) => return true,
            Err(TryRecvError::Closed) => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventBus;
    use crate::events::audit::Audited;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::time::timeout;

    async fn refused() -> AccessRecheckResult {
        AccessRecheckResult::Refused
    }

    fn api_key_revoked_by(user: UserId) -> Audited {
        Audited {
            action: Action::ApiKeyRevoke,
            user: Some(user),
            owner: Default::default(),
            metadata: None,
        }
    }

    #[tokio::test]
    async fn revoking_own_api_key_audit_event_triggers_access_check_failure_but_revoking_other_user_api_key_does_not()
     {
        let bus = EventBus::default();
        let caller = UserId::now_v7();
        let wait = wait_until_access_check_fails(bus.subscribe(), Some(caller), refused);
        tokio::pin!(wait);

        bus.publish(api_key_revoked_by(UserId::now_v7()));
        assert!(timeout(Duration::from_millis(50), &mut wait).await.is_err());

        bus.publish(api_key_revoked_by(caller));
        assert!(timeout(Duration::from_secs(5), &mut wait).await.is_ok());
    }

    #[tokio::test]
    async fn deleting_the_own_ssh_key_triggers_the_access_check() {
        let bus = EventBus::default();
        let caller = UserId::now_v7();
        let wait = wait_until_access_check_fails(bus.subscribe(), Some(caller), refused);
        tokio::pin!(wait);

        bus.publish(Audited {
            action: Action::SshKeyDelete,
            ..api_key_revoked_by(caller)
        });
        assert!(timeout(Duration::from_secs(5), &mut wait).await.is_ok());
    }

    #[tokio::test]
    async fn revoking_a_project_api_key_rechecks_a_caller_without_user_account() {
        let bus = EventBus::default();
        let wait = wait_until_access_check_fails(bus.subscribe(), None, refused);
        tokio::pin!(wait);

        bus.publish(Audited {
            owner: crate::events::EventOwner::project(crate::ids::ProjectId::now_v7()),
            ..api_key_revoked_by(UserId::now_v7())
        });
        assert!(timeout(Duration::from_secs(5), &mut wait).await.is_ok());
    }

    #[tokio::test]
    async fn test_caller_without_user_account_ignores_other_user_api_key_revoke_but_rechecks_on_project_update()
     {
        let bus = EventBus::default();
        let wait = wait_until_access_check_fails(bus.subscribe(), None, refused);
        tokio::pin!(wait);

        bus.publish(api_key_revoked_by(UserId::now_v7()));
        assert!(timeout(Duration::from_millis(50), &mut wait).await.is_err());

        bus.publish(Audited {
            action: Action::ProjectUpdate,
            ..api_key_revoked_by(UserId::now_v7())
        });
        assert!(timeout(Duration::from_secs(5), &mut wait).await.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn unavailable_checks_repeat_until_the_next_answer() {
        let bus = EventBus::default();
        let checks = AtomicUsize::new(0);
        let wait = wait_until_access_check_fails(bus.subscribe(), None, || {
            let check = checks.fetch_add(1, Ordering::SeqCst);
            async move {
                match check {
                    0 | 1 => AccessRecheckResult::Unavailable,
                    2 => AccessRecheckResult::Allowed,
                    _ => AccessRecheckResult::Refused,
                }
            }
        });
        tokio::pin!(wait);

        assert!(timeout(Duration::from_secs(100), &mut wait).await.is_err());
        assert_eq!(checks.load(Ordering::SeqCst), 3);
        assert_eq!(wait.await, AccessCloseReason::Refused);
    }

    #[tokio::test(start_paused = true)]
    async fn checks_unavailable_for_two_minutes_close_the_connection() {
        let bus = EventBus::default();
        let started = Instant::now();
        let reason = wait_until_access_check_fails(bus.subscribe(), None, || async {
            AccessRecheckResult::Unavailable
        })
        .await;

        assert_eq!(reason, AccessCloseReason::CheckUnavailable);
        assert!(started.elapsed() >= Duration::from_secs(180));
        assert!(started.elapsed() < Duration::from_secs(210));
    }

    #[tokio::test]
    async fn a_recheck_request_rechecks_a_caller_without_user_account() {
        let bus = EventBus::default();
        let wait = wait_until_access_check_fails(bus.subscribe(), None, refused);
        tokio::pin!(wait);

        bus.publish(MissedEventsNotice {});
        assert!(timeout(Duration::from_secs(5), &mut wait).await.is_ok());
    }
}
