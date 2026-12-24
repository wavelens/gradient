/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::access::{has_cache_permission, has_permission};
use crate::api_spec::{CachePath, ProjectPath};
use crate::audit::Audit;
use crate::endpoints::membership::cache::CacheOwner;
use crate::endpoints::membership::project::ProjectOwner;
use crate::endpoints::membership::{
    MemberTable, Owner, OwnerScope, RoleTable, TeamMembershipRoleGrant, find_user_by_username,
};
use crate::error::{WebError, WebResult, require_superuser};
use crate::extractors::{JsonBody, Path};
use crate::helpers::{listings_restricted_for_user, ok_json};
use crate::permissions::{CachePermission, Permission, PermissionMask};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use crate::scope::{CacheScope, Member, ProjectScope, Requires, can};
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{
    AccessReason, AccessRequest, KeyOrWorkerWithAccessToProjectOrCache, PersonAccessReason,
    PersonWithAccessToProjectOrCache, ResourceKind, TeamNameAndDisplayName, UserAccessSummary,
    UserAccessibleProjectOrCacheRow, UserTeamMembership,
};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::access::{DirectMembershipsOfUser, RevokedUserAccessCounts};
use gradient_db::lookup::by_ids;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use sea_orm::ActiveValue::Set;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum AccountAdminActionRefusal {
    #[error(
        "You cannot deactivate your own account or revoke its access here. Ask another instance administrator."
    )]
    CannotRevokeOwnAccess,
}

impl Refusal for AccountAdminActionRefusal {
    fn status(&self) -> RefusalStatus {
        RefusalStatus::Conflict
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RoleAccess {
    pub name: String,
    pub rank: u8,
    pub permission: PermissionMask,
}

#[derive(Clone, Debug)]
pub(crate) struct TeamGrantReachingPerson {
    pub team: TeamNameAndDisplayName,
    pub role: RoleAccess,
    pub source: TeamGrantSource,
}

pub(crate) fn compute_person_access_reasons(
    direct: Option<&RoleAccess>,
    direct_managed: bool,
    teams: &[TeamGrantReachingPerson],
    superuser: bool,
) -> Vec<PersonAccessReason> {
    let direct_reason = direct.map(|role| PersonAccessReason {
        kind: AccessReason::Direct,
        team: None,
        role: Some(role.name.clone()),
        applies: true,
        managed: direct_managed,
    });
    let team_reasons = teams.iter().map(|grant| PersonAccessReason {
        kind: if grant.source == TeamGrantSource::Owner {
            AccessReason::Owner
        } else {
            AccessReason::Team
        },
        team: Some(grant.team.clone()),
        role: Some(grant.role.name.clone()),
        applies: true,
        managed: grant.source == TeamGrantSource::State,
    });
    let superuser_reason = superuser.then_some(PersonAccessReason {
        kind: AccessReason::Superuser,
        team: None,
        role: None,
        applies: true,
        managed: false,
    });
    direct_reason
        .into_iter()
        .chain(team_reasons)
        .chain(superuser_reason)
        .collect()
}

pub(crate) fn person_role_and_permission_mask_for_project_or_cache(
    direct: Option<&RoleAccess>,
    teams: &[TeamGrantReachingPerson],
) -> (Option<String>, PermissionMask) {
    let roles = || teams.iter().map(|grant| &grant.role).chain(direct);
    (
        roles()
            .max_by_key(|role| role.rank)
            .map(|role| role.name.clone()),
        roles().fold(0, |mask, role| mask | role.permission),
    )
}

pub(crate) async fn team_names<C: ConnectionTrait>(
    db: &C,
    teams: impl IntoIterator<Item = TeamId>,
) -> WebResult<HashMap<TeamId, TeamNameAndDisplayName>> {
    let ids: Vec<TeamId> = teams.into_iter().collect();
    Ok(by_ids::<ETeam, _>(db, &ids)
        .await?
        .iter()
        .map(|(id, team)| (*id, team.into()))
        .collect())
}

async fn role_access<O: Owner>(
    db: &WebDb,
    roles: impl IntoIterator<Item = RoleId>,
) -> WebResult<HashMap<RoleId, RoleAccess>> {
    let ids: Vec<RoleId> = roles.into_iter().collect();
    Ok(by_ids::<O::Roles, _>(db, &ids)
        .await?
        .into_iter()
        .map(|(id, row)| {
            let fields = <O::Roles as RoleTable>::fields(&row);
            (
                id,
                RoleAccess {
                    name: fields.name,
                    rank: O::role_rank(id),
                    permission: fields.permission,
                },
            )
        })
        .collect())
}

fn grants_reaching<I: PartialEq>(
    grants: &[TeamMembershipRoleGrant<I>],
    owner: I,
    user: UserId,
    teams: &HashMap<TeamId, TeamNameAndDisplayName>,
    roles: &HashMap<RoleId, RoleAccess>,
) -> Vec<TeamGrantReachingPerson> {
    grants
        .iter()
        .filter(|grant| grant.owner == owner && grant.user == user)
        .filter_map(|grant| {
            Some(TeamGrantReachingPerson {
                team: teams.get(&grant.team)?.clone(),
                role: roles.get(&grant.role)?.clone(),
                source: grant.source,
            })
        })
        .collect()
}

pub(crate) async fn people_with_access<O: Owner>(
    db: &WebDb,
    owner: O::Id,
    managed: bool,
) -> WebResult<Vec<PersonWithAccessToProjectOrCache>> {
    let direct: HashMap<UserId, RoleId> = gradient_db::memberships::with_users::<O::Members, _>(
        db,
        <O::Members as MemberTable>::user_relation(),
        <O::Members as MemberTable>::owner_column(),
        owner,
    )
    .await?
    .iter()
    .map(|(row, _)| {
        let fields = <O::Members as MemberTable>::fields(row);
        (fields.user, fields.role)
    })
    .collect();
    let grants = O::list_team_grants_with_members(db, owner).await?;
    let superusers = gradient_db::access::superusers(db).await?;

    let user_ids: HashSet<UserId> = direct
        .keys()
        .copied()
        .chain(grants.iter().map(|grant| grant.user))
        .chain(superusers.iter().map(|user| user.id))
        .collect();
    let mut users =
        gradient_db::users::with_ids(db, &user_ids.into_iter().collect::<Vec<_>>()).await?;
    users.sort_by(|a, b| a.username.cmp(&b.username));
    let roles = role_access::<O>(
        db,
        direct
            .values()
            .copied()
            .chain(grants.iter().map(|grant| grant.role)),
    )
    .await?;
    let teams = team_names(db, grants.iter().map(|grant| grant.team)).await?;

    Ok(users
        .into_iter()
        .map(|user| {
            let direct_role = direct.get(&user.id).and_then(|role| roles.get(role));
            let team_grants = grants_reaching(&grants, owner, user.id, &teams, &roles);
            let (role, mask) =
                person_role_and_permission_mask_for_project_or_cache(direct_role, &team_grants);
            PersonWithAccessToProjectOrCache {
                reasons: compute_person_access_reasons(
                    direct_role,
                    managed,
                    &team_grants,
                    user.superuser,
                ),
                user: user.username,
                user_display_name: user.name,
                role,
                permissions: O::permission_names(mask)
                    .into_iter()
                    .map(String::from)
                    .collect(),
            }
        })
        .collect())
}

fn remove_superuser_access(
    people: Vec<PersonWithAccessToProjectOrCache>,
) -> Vec<PersonWithAccessToProjectOrCache> {
    people
        .into_iter()
        .filter_map(|mut person| {
            person
                .reasons
                .retain(|reason| reason.kind != AccessReason::Superuser);
            (!person.reasons.is_empty()).then_some(person)
        })
        .collect()
}

async fn api_keys_and_creators(
    db: &WebDb,
    owner: ApiKeyOwner,
) -> WebResult<Vec<(KeyOrWorkerWithAccessToProjectOrCache, Option<UserId>)>> {
    Ok(gradient_db::api_keys::list_by_owner(db, owner)
        .await?
        .into_iter()
        .map(|key| {
            (
                KeyOrWorkerWithAccessToProjectOrCache {
                    kind: ResourceKind::ApiKey,
                    id: key.id.to_string(),
                    name: key.name,
                    team: None,
                    created_by: None,
                    created_at: key.created_at,
                    last_used_at: (key.last_used_at != *NULL_TIME).then_some(key.last_used_at),
                    managed: key.managed,
                },
                key.created_by,
            )
        })
        .collect())
}

async fn project_keys_and_workers_with_creators(
    db: &WebDb,
    project: ProjectId,
) -> WebResult<Vec<(KeyOrWorkerWithAccessToProjectOrCache, Option<UserId>)>> {
    let mut rows = api_keys_and_creators(db, ApiKeyOwner::Project(project)).await?;
    rows.extend(
        gradient_db::ssh_keys::of_project(db, project)
            .await?
            .into_iter()
            .map(|key| {
                (
                    KeyOrWorkerWithAccessToProjectOrCache {
                        kind: ResourceKind::SshKey,
                        id: key.id.to_string(),
                        name: key.name,
                        team: None,
                        created_by: None,
                        created_at: key.created_at,
                        last_used_at: key.last_used_at,
                        managed: false,
                    },
                    key.created_by,
                )
            }),
    );
    rows.extend(
        gradient_db::projects::workers::registrations_of_project(db, project)
            .await?
            .into_iter()
            .map(|worker| {
                (
                    KeyOrWorkerWithAccessToProjectOrCache {
                        kind: ResourceKind::Worker,
                        id: worker.worker_id,
                        name: worker.display_name,
                        team: None,
                        created_by: None,
                        created_at: worker.created_at,
                        last_used_at: None,
                        managed: worker.managed,
                    },
                    worker.created_by,
                )
            }),
    );
    rows.extend(
        gradient_db::teams::workers::team_workers_for_project(db, project)
            .await?
            .into_iter()
            .map(|(team, worker)| {
                (
                    KeyOrWorkerWithAccessToProjectOrCache {
                        kind: ResourceKind::TeamWorker,
                        id: worker.worker_id,
                        name: worker.display_name,
                        team: Some((&team).into()),
                        created_by: None,
                        created_at: worker.created_at,
                        last_used_at: None,
                        managed: worker.managed,
                    },
                    worker.created_by,
                )
            }),
    );
    Ok(rows)
}

async fn fill_creator_usernames(
    db: &WebDb,
    rows: Vec<(KeyOrWorkerWithAccessToProjectOrCache, Option<UserId>)>,
) -> WebResult<Vec<KeyOrWorkerWithAccessToProjectOrCache>> {
    let usernames =
        gradient_db::users::usernames_by_id(db, rows.iter().map(|(_, creator)| *creator)).await?;
    Ok(rows
        .into_iter()
        .map(|(row, creator)| KeyOrWorkerWithAccessToProjectOrCache {
            created_by: creator.and_then(|id| usernames.get(&id).cloned()),
            ..row
        })
        .collect())
}

async fn reachable_by_user<O: Owner>(
    db: &WebDb,
    user: &MUser,
    memberships: &DirectMembershipsOfUser,
) -> WebResult<Vec<UserAccessibleProjectOrCacheRow>> {
    let direct: HashMap<O::Id, RoleId> = O::select_direct_memberships_from_user(memberships)
        .into_iter()
        .collect();
    let grants = O::list_team_grants_reaching_person_through_team_memberships(db, user.id).await?;
    let owners: Vec<O::Id> = direct
        .keys()
        .copied()
        .chain(grants.iter().map(|grant| grant.owner))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let labels =
        O::load_project_name_display_name_owner_team_and_managed_flag_by_ids(db, &owners).await?;
    let roles = role_access::<O>(
        db,
        direct
            .values()
            .copied()
            .chain(grants.iter().map(|grant| grant.role)),
    )
    .await?;
    let teams = team_names(
        db,
        grants
            .iter()
            .map(|grant| grant.team)
            .chain(labels.values().filter_map(|label| label.owner_team)),
    )
    .await?;

    let mut rows: Vec<UserAccessibleProjectOrCacheRow> = labels
        .into_iter()
        .map(|(owner, label)| {
            let direct_role = direct.get(&owner).and_then(|role| roles.get(role));
            let team_grants = grants_reaching(&grants, owner, user.id, &teams, &roles);
            let (role, _) =
                person_role_and_permission_mask_for_project_or_cache(direct_role, &team_grants);
            UserAccessibleProjectOrCacheRow {
                reasons: compute_person_access_reasons(
                    direct_role,
                    label.managed,
                    &team_grants,
                    user.superuser,
                ),
                owner_team: label.owner_team.and_then(|team| teams.get(&team).cloned()),
                name: label.name,
                display_name: label.display_name,
                role,
            }
        })
        .collect();
    rows.sort_by(|a, b| (&a.display_name, &a.name).cmp(&(&b.display_name, &b.name)));
    Ok(rows)
}

async fn user_access_summary(db: &WebDb, user: &MUser) -> WebResult<UserAccessSummary> {
    let memberships = gradient_db::access::direct_memberships_of_user(db, user.id).await?;
    let mut teams: Vec<UserTeamMembership> =
        gradient_db::teams::members::teams_of_user(db, user.id)
            .await?
            .into_iter()
            .filter_map(|(membership, team)| {
                let team = team?;
                Some(UserTeamMembership {
                    name: team.name,
                    display_name: team.display_name,
                    role: membership.role,
                    source: membership.source,
                })
            })
            .collect();
    teams.sort_by(|a, b| (&a.display_name, &a.name).cmp(&(&b.display_name, &b.name)));
    Ok(UserAccessSummary {
        active: user.active,
        superuser: user.superuser,
        projects: reachable_by_user::<ProjectOwner>(db, user, &memberships).await?,
        caches: reachable_by_user::<CacheOwner>(db, user, &memberships).await?,
        teams,
    })
}

#[utoipa::path(
    get,
    path = "/projects/{project}/access",
    operation_id = "listProjectAccess",
    tag = "projects",
    summary = "List project access",
    description = "List everyone who can access the project. Return the effective role, permissions, and reason (direct membership, team grant, owner team, or instance admin). Direct roles and team grants add up.",
    params(ProjectPath),
    responses((status = OK, description = "One row per person", body = Vec<PersonWithAccessToProjectOrCache>), WebError)
)]
pub async fn get_project_access(
    scope: ProjectScope<Member>,
) -> WebResult<Json<BaseResponse<Vec<PersonWithAccessToProjectOrCache>>>> {
    let db = &scope.db().web_db;
    let mut people = people_with_access::<ProjectOwner>(db, scope.id(), scope.managed()).await?;
    if listings_restricted_for_user(&scope.db().config, &scope.user)
        && !has_permission(
            db,
            scope.user.id,
            scope.id(),
            Permission::ManageMembers,
            scope.api_key.as_ref(),
        )
        .await?
    {
        people = remove_superuser_access(people);
    }
    Ok(ok_json(people))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/access",
    operation_id = "listCacheAccess",
    tag = "caches",
    summary = "List cache access",
    description = "List everyone with access to the cache. Include effective role, permissions, and reason (direct membership, team grant, or instance admin status). Direct roles and team grants add up.",
    params(CachePath),
    responses((status = OK, description = "One row per person", body = Vec<PersonWithAccessToProjectOrCache>), WebError)
)]
pub async fn get_cache_access(
    scope: CacheScope<Requires<can::ViewCache>>,
) -> WebResult<Json<BaseResponse<Vec<PersonWithAccessToProjectOrCache>>>> {
    let db = &scope.db().web_db;
    let mut people = people_with_access::<CacheOwner>(db, scope.id(), scope.managed()).await?;
    if listings_restricted_for_user(&scope.db().config, &scope.user)
        && !has_cache_permission(
            db,
            scope.user.id,
            scope.id(),
            CachePermission::ManageCacheMembers,
            scope.api_key.as_ref(),
        )
        .await?
    {
        people = remove_superuser_access(people);
    }
    Ok(ok_json(people))
}

#[utoipa::path(
    get,
    path = "/projects/{project}/access/keys-and-workers",
    operation_id = "listProjectKeysAndWorkers",
    tag = "projects",
    summary = "List keys and workers with project access",
    description = "List the API keys, SSH keys and workers that can access the project without a person. Teams with worker grants contribute their workers to the response. These keys and workers continue to work after their creator left. `created_by` is `null` after deletion of the creator and for project keys from before release 2.2. The caller needs the `manageMembers` permission.",
    params(ProjectPath),
    responses((status = OK, description = "One row per key or worker", body = Vec<KeyOrWorkerWithAccessToProjectOrCache>), WebError)
)]
pub async fn get_project_keys_and_workers(
    scope: ProjectScope<Requires<can::ManageMembers>>,
) -> WebResult<Json<BaseResponse<Vec<KeyOrWorkerWithAccessToProjectOrCache>>>> {
    let db = &scope.db().web_db;
    let rows = project_keys_and_workers_with_creators(db, scope.id()).await?;
    Ok(ok_json(fill_creator_usernames(db, rows).await?))
}

#[utoipa::path(
    get,
    path = "/caches/{cache}/access/keys",
    operation_id = "listCacheKeysWithAccess",
    tag = "caches",
    summary = "List keys with cache access",
    description = "List the API keys of the cache. These keys have no user and continue to work after their creator left. `created_by` is `null` after deletion of the creator and for keys from before release 2.2. The caller needs the `manageCacheMembers` permission.",
    params(CachePath),
    responses((status = OK, description = "One row per key", body = Vec<KeyOrWorkerWithAccessToProjectOrCache>), WebError)
)]
pub async fn get_cache_keys_with_access(
    scope: CacheScope<Requires<can::ManageCacheMembers>>,
) -> WebResult<Json<BaseResponse<Vec<KeyOrWorkerWithAccessToProjectOrCache>>>> {
    let db = &scope.db().web_db;
    let rows = api_keys_and_creators(db, ApiKeyOwner::Cache(scope.id())).await?;
    Ok(ok_json(fill_creator_usernames(db, rows).await?))
}

#[utoipa::path(
    get,
    path = "/user/access",
    operation_id = "getUserAccess",
    tag = "user",
    summary = "Get own access",
    description = "List all projects, caches, and teams that the signed-in user can access, with the reason for each.",
    responses((status = OK, description = "Access summary", body = UserAccessSummary), WebError)
)]
pub async fn get_own_access(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<UserAccessSummary>>> {
    Ok(ok_json(user_access_summary(&state.web_db, &user).await?))
}

#[utoipa::path(
    get,
    path = "/users/{user}/access",
    operation_id = "getAnyUserAccess",
    tag = "user",
    summary = "Get user access",
    description = "List every project, cache and team that the user can access. Include the reason for each. Instance admins only.",
    params(("user" = String, Path)),
    responses((status = OK, description = "Access summary", body = UserAccessSummary), WebError)
)]
pub async fn get_user_access(
    state: State<Arc<ServerState>>,
    Extension(caller): Extension<MUser>,
    Path(username): Path<String>,
) -> WebResult<Json<BaseResponse<UserAccessSummary>>> {
    require_superuser(&caller, Permission::ReadSuperuser)?;
    let user = find_user_by_username(&state.web_db, &username).await?;
    Ok(ok_json(user_access_summary(&state.web_db, &user).await?))
}

#[utoipa::path(
    post,
    path = "/users/{user}/revoke-access",
    operation_id = "revokeUserAccess",
    tag = "user",
    summary = "Revoke user access",
    description = "Delete everything that the user can reach and use to sign in. Use one transaction. The following items are part of the transaction:\n- Direct memberships in projects and caches\n- Team memberships\n- Pending invitations to and from the user\n- The user's unresolved team requests\n- Sessions\n- API keys\n- SSH keys\n- The flag for admin status on the instance\n\nRows in the server configuration remain. Rows from groups of the identity provider also remain. Projects and caches can remain without an admin. The user can sign in again after that. Disable the account to prevent that. Only instance admins can run this. Admins cannot do this to their own account.",
    params(("user" = String, Path)),
    responses((status = OK, description = "Number of removed rows", body = RevokedUserAccessCounts), WebError)
)]
pub async fn post_revoke_user_access(
    state: State<Arc<ServerState>>,
    Extension(caller): Extension<MUser>,
    audit: Audit,
    Path(username): Path<String>,
) -> WebResult<Json<BaseResponse<RevokedUserAccessCounts>>> {
    let user = find_other_user_as_superuser(&state, &caller, &username).await?;
    let tx = state.web_db.inner().begin().await?;
    let revoked =
        gradient_db::access::delete_user_memberships_and_pending_invitations_skipping_configured_rows(
            &tx, user.id,
        )
        .await?;
    tx.commit().await?;
    audit
        .write(
            Action::UserAccessRemoveAll,
            EventOwner::default(),
            serde_json::json!({ "target_user_id": user.id.to_string() }),
        )
        .await;
    Ok(ok_json(revoked))
}

#[utoipa::path(
    patch,
    path = "/users/{user}",
    operation_id = "patchUser",
    tag = "user",
    summary = "Activate or deactivate user",
    description = "This operation can disable or enable an account. Disabling an account can sign the user out and delete all sessions, API keys and SSH keys for that user. Enabling an account again doesn't restore them. Accounts from server configuration get a 403. SCIM providers can change the value again. Only instance admins can perform this operation. Admins can't perform this operation on their own accounts.",
    params(("user" = String, Path)),
    request_body = AccessRequest,
    responses((status = OK, description = "Access summary", body = UserAccessSummary), WebError)
)]
pub async fn set_user_active(
    state: State<Arc<ServerState>>,
    Extension(caller): Extension<MUser>,
    audit: Audit,
    Path(username): Path<String>,
    JsonBody(body): JsonBody<AccessRequest>,
) -> WebResult<Json<BaseResponse<UserAccessSummary>>> {
    let user = find_other_user_as_superuser(&state, &caller, &username).await?;
    if user.managed && user.account_origin == AccountOrigin::DeclaredInStateFile {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::User).into());
    }
    let user = gradient_db::users::update_user_and_delete_credentials_when_inactive(
        state.web_db.inner(),
        AUser {
            id: Set(user.id),
            active: Set(body.active),
            ..Default::default()
        },
    )
    .await?;
    audit
        .write(
            Action::AccountActivationChanged,
            EventOwner::default(),
            serde_json::json!({ "target_user_id": user.id.to_string(), "active": user.active }),
        )
        .await;
    Ok(ok_json(user_access_summary(&state.web_db, &user).await?))
}

async fn find_other_user_as_superuser(
    state: &ServerState,
    caller: &MUser,
    username: &str,
) -> WebResult<MUser> {
    require_superuser(caller, Permission::WriteSuperuser)?;
    let user = find_user_by_username(&state.web_db, username).await?;
    if user.id == caller.id {
        return Err(AccountAdminActionRefusal::CannotRevokeOwnAccess.into());
    }
    Ok(user)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn role(name: &str, rank: u8, permission: PermissionMask) -> RoleAccess {
        RoleAccess {
            name: name.into(),
            rank,
            permission,
        }
    }

    fn grant(team: &str, role: RoleAccess, source: TeamGrantSource) -> TeamGrantReachingPerson {
        TeamGrantReachingPerson {
            team: TeamNameAndDisplayName {
                name: team.into(),
                display_name: team.into(),
            },
            role,
            source,
        }
    }

    #[test]
    fn a_direct_role_and_a_stronger_team_role_add_up() {
        let view = role("View", 0, 0b001);
        let teams = [grant(
            "alice-team",
            role("Admin", 3, 0b111),
            TeamGrantSource::Owner,
        )];

        assert_eq!(
            person_role_and_permission_mask_for_project_or_cache(Some(&view), &teams),
            (Some("Admin".into()), 0b111)
        );
        let reasons = compute_person_access_reasons(Some(&view), false, &teams, false);
        assert_eq!(
            reasons
                .iter()
                .map(|r| (r.kind, r.applies))
                .collect::<Vec<_>>(),
            [(AccessReason::Direct, true), (AccessReason::Owner, true)]
        );
    }

    #[test]
    fn without_a_direct_row_the_strongest_team_role_and_all_team_permissions_apply() {
        let teams = [
            grant("a", role("Write", 2, 0b011), TeamGrantSource::Manual),
            grant("b", role("Custom", 1, 0b100), TeamGrantSource::State),
        ];

        assert_eq!(
            person_role_and_permission_mask_for_project_or_cache(None, &teams),
            (Some("Write".into()), 0b111)
        );
        let reasons = compute_person_access_reasons(None, false, &teams, true);
        assert_eq!(
            reasons
                .iter()
                .map(|r| (r.kind, r.applies, r.managed))
                .collect::<Vec<_>>(),
            [
                (AccessReason::Team, true, false),
                (AccessReason::Team, true, true),
                (AccessReason::Superuser, true, false),
            ]
        );
    }
}
