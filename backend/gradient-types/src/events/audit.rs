/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! The action names are the strings stored in `audit_log.event`. Existing names must never
//! change.

use super::{EventKind, EventOwner};
use crate::ids::UserId;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;

macro_rules! actions {
    ($($variant:ident => $name:literal),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        pub enum Action {
            $($variant),*
        }

        impl Action {
            pub const ALL: &'static [Action] = &[$(Action::$variant),*];

            pub const fn name(self) -> &'static str {
                match self {
                    $(Action::$variant => $name),*
                }
            }
        }
    };
}

actions! {
    LoginSuccess => "login.success",
    LoginFailure => "login.failure",
    Logout => "logout",
    Register => "register",
    UserDelete => "user.delete",
    UserUpdateAccountSettings => "user.settings.update",
    UserPasswordChange => "user.password.change",
    UserPasswordReset => "user.password.reset",
    UserAccessRemoveAll => "user.access.remove_all",
    AccountActivationChanged => "user.active.change",
    ApiKeyCreate => "api_key.create",
    ApiKeyUpdate => "api_key.update",
    ApiKeyRevoke => "api_key.revoke",
    ApiKeyRegenerateSecret => "api_key.regenerate",
    ApiKeyDelete => "api_key.delete",
    SshKeyCreate => "ssh_key.create",
    SshKeyDelete => "ssh_key.delete",
    SessionRevoke => "session.revoke",
    IdentityConnect => "identity.connect",
    IdentityDisconnect => "identity.disconnect",
    AuthDeny => "auth.deny",
    CliDeviceStart => "cli.device.start",
    CliDeviceAuthorize => "cli.device.authorize",
    CliDeviceDeny => "cli.device.deny",
    ProjectCreate => "project.create",
    ProjectUpdate => "project.update",
    ProjectDelete => "project.delete",
    ProjectStar => "project.star",
    ProjectUnstar => "project.unstar",
    ProjectMemberAdd => "project.member.add",
    ProjectMemberRemove => "project.member.remove",
    ProjectMemberRoleChange => "project.member.role_change",
    ProjectInvitationCreate => "project.invitation.create",
    ProjectInvitationRevoke => "project.invitation.revoke",
    ProjectInvitationAccept => "project.invitation.accept",
    ProjectInvitationDecline => "project.invitation.decline",
    ProjectRoleCreate => "project.role.create",
    ProjectRoleUpdate => "project.role.update",
    ProjectRoleDelete => "project.role.delete",
    ProjectWebhookCreate => "project.webhook.create",
    ProjectWebhookUpdate => "project.webhook.update",
    ProjectWebhookDelete => "project.webhook.delete",
    ProjectWorkerRegister => "project.worker.create",
    ProjectWorkerUpdate => "project.worker.update",
    ProjectWorkerRegistrationDelete => "project.worker.delete",
    GitHostConnectionCreate => "git_host_connection.create",
    GitHostConnectionUpdate => "git_host_connection.update",
    GitHostConnectionDelete => "git_host_connection.delete",
    GitHostConnectionInstallationApproval => "git_host_connection.installation.approve",
    GitHostConnectionRepositoryGrantCreate => "git_host_connection.repository_grant.create",
    GitHostConnectionRepositoryGrantDelete => "git_host_connection.repository_grant.delete",
    ProjectSecretCreatedOrReplaced => "project.secret.put",
    ProjectSecretDeleted => "project.secret.delete",
    ProjectSshKeyRegenerated => "project.ssh_key.regenerate",
    ProjectSshAccessKeyCreate => "project.ssh_access_key.create",
    ProjectSshAccessKeyDelete => "project.ssh_access_key.delete",
    ProjectGitServerSshHostKeyConfirmedOrReplaced => "project.ssh_host_key.put",
    ProjectGitServerSshHostKeyDeleted => "project.ssh_host_key.delete",
    ProjectGitHttpsCredentialCreatedOrReplaced => "project.git_https_credential.put",
    ProjectGitHttpsCredentialDeleted => "project.git_https_credential.delete",
    ProjectNixChannelCreated => "project.nix_channel.create",
    ProjectNixChannelUpdate => "project.nix_channel.update",
    ProjectNixChannelDelete => "project.nix_channel.delete",
    ProjectTaskRepositoryCreated => "project.task_repository.create",
    ProjectTaskRepositoryGitHostUpdate => "project.task_repository.update",
    ProjectTaskRepositoryPushAccountUpdate => "project.task_repository.push_account_update",
    ProjectTaskRepositoryDelete => "project.task_repository.delete",
    TaskCreate => "task.create",
    TaskUpdate => "task.update",
    TaskDelete => "task.delete",
    TaskMoveToProject => "task.move",
    TaskEvaluationDeleteBeforeDate => "task.evaluations.delete",
    TaskStar => "task.star",
    TaskUnstar => "task.unstar",
    TaskActionCreate => "task.action.create",
    TaskActionUpdate => "task.action.update",
    TaskActionDelete => "task.action.delete",
    PullRequestCreateOrUpdateFromPatch => "task.pull_request.open",
    PullRequestForkCommitApprove => "task.pull_request.approve",
    TaskEvaluationTriggerCreate => "task.trigger.create",
    TaskEvaluationTriggerChanged => "task.trigger.update",
    TaskEvaluationTriggerDelete => "task.trigger.delete",
    TriggerBecameDefaultForTask => "task.trigger.set_default",
    TaskFlakeInputOverrideAdded => "task.flake_input.create",
    TaskFlakeInputOverrideChanged => "task.flake_input.update",
    TaskFlakeInputOverrideDeleted => "task.flake_input.delete",
    TaskRepositorySettingsReplaced => "task.repository.update",
    TaskRepositoryWebhookCreate => "task.repository.webhook.create",
    TaskRepositoryDeployKeyInstall => "task.repository.deploy_key.install",
    TaskActionTokenRegenerated => "task.action.regenerate_token",
    TaskActiveFlagChanged => "task.active.change",
    ProductCreate => "product.create",
    ProductUpdate => "product.update",
    ProductDelete => "product.delete",
    ReleaseCreate => "release.create",
    ReleaseUpdate => "release.update",
    ReleaseDelete => "release.delete",
    ReleaseCollect => "release.collect",
    ReleaseHide => "release.hide",
    ReleaseShow => "release.show",
    ReleaseSbomPublish => "release.sbom.publish",
    ReleaseSbomAttach => "release.sbom.attach",
    SbomAnswerCreate => "sbom.answer.create",
    SbomAnswerUndo => "sbom.answer.undo",
    ProjectManufacturerUpdate => "project.manufacturer.update",
    ProjectCustomLicenseCreate => "project.custom_license.create",
    ProjectCustomLicenseUpdate => "project.custom_license.update",
    ProjectCustomLicenseDelete => "project.custom_license.delete",
    ProjectLockFileParserCreate => "project.lock_file_parser.create",
    ProjectLockFileParserUpdate => "project.lock_file_parser.update",
    ProjectLockFileParserDelete => "project.lock_file_parser.delete",
    ProjectFilePatternCreate => "project.file_pattern.create",
    ProjectFilePatternUpdate => "project.file_pattern.update",
    ProjectFilePatternDelete => "project.file_pattern.delete",
    CacheCreate => "cache.create",
    CacheUpdate => "cache.update",
    CacheDelete => "cache.delete",
    CacheStar => "cache.star",
    CacheUnstar => "cache.unstar",
    CacheNarDelete => "cache.nar.delete",
    CacheNarPin => "cache.nar.pin",
    CacheNarUnpin => "cache.nar.unpin",
    CacheNarUpload => "cache.nar.upload",
    CacheKeyRotate => "cache.key.rotate",
    CacheRoleCreate => "cache.role.create",
    CacheRoleUpdate => "cache.role.update",
    CacheRoleDelete => "cache.role.delete",
    CacheMemberCreate => "cache.member.create",
    CacheMemberUpdate => "cache.member.update",
    CacheMemberDelete => "cache.member.delete",
    CacheInvitationCreate => "cache.invitation.create",
    CacheInvitationRevoke => "cache.invitation.revoke",
    CacheInvitationAccept => "cache.invitation.accept",
    CacheInvitationDecline => "cache.invitation.decline",
    CacheSubscriptionRequest => "cache.subscription.request",
    CacheSubscriptionApprove => "cache.subscription.approve",
    CacheSubscriptionDeny => "cache.subscription.deny",
    CacheSubscriptionCancel => "cache.subscription.cancel",
    CacheSubscriptionUpdate => "cache.subscription.update",
    CacheUpstreamCacheCreate => "cache.upstream_cache.create",
    CacheUpstreamCacheUpdate => "cache.upstream_cache.update",
    CacheUpstreamCacheDelete => "cache.upstream_cache.delete",
    CacheWebhookCreate => "cache.webhook.create",
    CacheWebhookUpdate => "cache.webhook.update",
    CacheWebhookDelete => "cache.webhook.delete",
    InstanceWebhookCreate => "instance.webhook.create",
    InstanceWebhookUpdate => "instance.webhook.update",
    InstanceWebhookDelete => "instance.webhook.delete",
    InstanceDrainingChange => "instance.draining.change",
    ManualGarbageCollectionStart => "instance.gc.start",
    WorkerDrainingChange => "instance.worker.draining.change",
    InstanceJobAbort => "instance.job.abort",
    InstanceGithubAppCreate => "instance.github_app.create",
    InstanceGithubAppCredentialsRead => "instance.github_app.credentials.read",
    ScimUserCreate => "scim.user.create",
    ScimUserUpdate => "scim.user.update",
    ScimUserDelete => "scim.user.delete",
    ScimGroupMembersChange => "scim.group.members.change",
    ProjectNoticeCreate => "project.notice.create",
    ProjectNoticeUpdate => "project.notice.update",
    ProjectNoticeDelete => "project.notice.delete",
    CacheNoticeCreate => "cache.notice.create",
    CacheNoticeUpdate => "cache.notice.update",
    CacheNoticeDelete => "cache.notice.delete",
    InstanceNoticeCreate => "instance.notice.create",
    InstanceNoticeUpdate => "instance.notice.update",
    InstanceNoticeDelete => "instance.notice.delete",
    TeamCreate => "team.create",
    TeamUpdate => "team.update",
    TeamDelete => "team.delete",
    TeamMemberAdd => "team.member.add",
    TeamMemberRemove => "team.member.remove",
    TeamMemberRoleChange => "team.member.role_change",
    TeamInvitationCreate => "team.invitation.create",
    TeamInvitationRevoke => "team.invitation.revoke",
    TeamInvitationAccept => "team.invitation.accept",
    TeamInvitationDecline => "team.invitation.decline",
    TeamGrantCreate => "team.grant.create",
    TeamGrantUpdate => "team.grant.update",
    TeamGrantRemove => "team.grant.remove",
    TeamRequestCreate => "team.request.create",
    TeamRequestApprove => "team.request.approve",
    TeamRequestDeny => "team.request.deny",
    TeamRequestWithdraw => "team.request.withdraw",
    TeamWorkerCreate => "team.worker.create",
    TeamWorkerUpdate => "team.worker.update",
    TeamWorkerDelete => "team.worker.delete",
    TeamWebhookCreate => "team.webhook.create",
    TeamWebhookUpdate => "team.webhook.update",
    TeamWebhookDelete => "team.webhook.delete",
}

impl Action {
    pub const fn personal(self) -> bool {
        use Action::*;
        matches!(
            self,
            LoginSuccess
                | LoginFailure
                | Logout
                | Register
                | UserDelete
                | UserUpdateAccountSettings
                | UserPasswordChange
                | UserPasswordReset
                | UserAccessRemoveAll
                | AccountActivationChanged
                | ApiKeyCreate
                | ApiKeyUpdate
                | ApiKeyRevoke
                | ApiKeyRegenerateSecret
                | ApiKeyDelete
                | SshKeyCreate
                | SshKeyDelete
                | SessionRevoke
                | IdentityConnect
                | IdentityDisconnect
                | AuthDeny
                | CliDeviceStart
                | CliDeviceAuthorize
                | CliDeviceDeny
                | ScimUserCreate
                | ScimUserUpdate
                | ScimUserDelete
        )
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Audited {
    pub action: Action,
    pub user: Option<UserId>,
    #[serde(flatten)]
    pub owner: EventOwner,
    pub metadata: Option<serde_json::Value>,
}

const NAMES: [&str; Action::ALL.len()] = {
    let mut names = [""; Action::ALL.len()];
    let mut i = 0;
    while i < Action::ALL.len() {
        names[i] = Action::ALL[i].name();
        i += 1;
    }
    names
};

impl EventKind for Audited {
    const NAME: &'static str = "audit.<action>";
    const DURABLE: bool = true;
    const NAMES: &'static [&'static str] = &NAMES;

    fn name(&self) -> Cow<'static, str> {
        Cow::Borrowed(self.action.name())
    }

    fn owner(&self) -> EventOwner {
        self.owner
    }

    fn personal(&self) -> bool {
        self.action.personal()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn audit_names_are_unique() {
        let names: HashSet<_> = Action::ALL.iter().map(|a| a.name()).collect();
        assert_eq!(names.len(), Action::ALL.len());
    }
}
