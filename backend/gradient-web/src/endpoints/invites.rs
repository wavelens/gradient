/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::audit::Audit;
use crate::endpoints::caches::subscriptions::subscription_request_items;
use crate::endpoints::membership::load_permission_mask_by_role_id;
use crate::endpoints::teams::requests::build_team_request_items_for_team_ids;
use crate::error::{WebError, WebResult};
use crate::extractors::JsonBody;
use crate::helpers::{OptionExt, ok_json, role_names};
use crate::invite_policy::{
    InviteDecision, InviteItem, InviteKind, evaluate_invite, merge_invites,
};
use crate::refusal::{Change, Refusal, RefusalStatus, SharedRefusal};
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{
    InviteTokenRequest, PendingUserDecisionsResponse, TeamGrantRequestInboxEntry,
};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_db::lookup::{by_id, by_ids};
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::permissions::{CachePermission, Permission, PermissionMask};
use gradient_types::*;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
enum InviteRefusal {
    #[error("Invitation has expired")]
    ExpiredInvitation,
    #[error("The sender can no longer grant this access. Ask for a new invitation or request.")]
    SenderCannotGrant,
}

impl Refusal for InviteRefusal {
    fn status(&self) -> RefusalStatus {
        match self {
            Self::ExpiredInvitation => RefusalStatus::Gone,
            Self::SenderCannotGrant => RefusalStatus::Forbidden,
        }
    }
}

#[utoipa::path(
    get,
    path = "/user/requests",
    operation_id = "listUserRequests",
    tag = "user",
    summary = "My Pending Requests",
    description = "All items that await a decision from the authenticated user appear newest first.\n\n- Invitations to the user\n- Subscription requests for caches where the user can use `manageCacheSubscriptions`\n- Grant requests to teams with the user as Admin\n\nSuperusers can view requests for every cache and team.",
    responses((status = OK, description = "OK", body = PendingUserDecisionsResponse), WebError)
)]
pub async fn get_user_requests(
    state: State<Arc<ServerState>>,
    Extension(user): Extension<MUser>,
) -> WebResult<Json<BaseResponse<PendingUserDecisionsResponse>>> {
    let db = &state.web_db;
    let caches = if user.superuser {
        None
    } else {
        Some(
            gradient_db::access::list_cache_ids_where_user_has_permission(
                db,
                user.id,
                CachePermission::ManageCacheSubscriptions.bit(),
            )
            .await?,
        )
    };
    let admin_teams: Vec<MTeam> = if user.superuser {
        gradient_db::teams::all(db).await?
    } else {
        gradient_db::teams::members::teams_of_user(db, user.id)
            .await?
            .into_iter()
            .filter(|(membership, _)| membership.role == TeamRole::Admin)
            .filter_map(|(_, team)| team)
            .collect()
    };
    let team_ids: Vec<TeamId> = admin_teams.iter().map(|t| t.id).collect();
    let teams: HashMap<TeamId, MTeam> = admin_teams.into_iter().map(|t| (t.id, t)).collect();
    let team_requests = build_team_request_items_for_team_ids(db, &team_ids)
        .await?
        .into_iter()
        .filter_map(|(team, request)| {
            let team = teams.get(&team)?;
            Some(TeamGrantRequestInboxEntry {
                team: team.name.clone(),
                team_display_name: team.display_name.clone(),
                request,
            })
        })
        .collect();

    Ok(ok_json(PendingUserDecisionsResponse {
        invites: invite_items(db, &user).await?,
        subscription_requests: subscription_request_items(db, caches).await?,
        team_requests,
    }))
}

async fn invite_items(db: &WebDb, user: &MUser) -> WebResult<Vec<InviteItem>> {
    let project_rows = gradient_db::invitations::of_user::<EProjectInvitation, _>(
        db,
        CProjectInvitation::User,
        user.id,
    )
    .await?;
    let cache_rows = gradient_db::invitations::of_user::<ECacheInvitation, _>(
        db,
        CCacheInvitation::User,
        user.id,
    )
    .await?;
    let team_rows =
        gradient_db::invitations::of_user::<ETeamInvitation, _>(db, CTeamInvitation::User, user.id)
            .await?;

    let inviter_ids: Vec<UserId> = project_rows
        .iter()
        .map(|r| r.invited_by)
        .chain(cache_rows.iter().map(|r| r.invited_by))
        .chain(team_rows.iter().map(|r| r.invited_by))
        .collect();
    let inviters: HashMap<UserId, MUser> = by_ids::<EUser, _>(db, &inviter_ids).await?;

    let projects: HashMap<ProjectId, MProject> = by_ids::<EProject, _>(
        db,
        &project_rows.iter().map(|r| r.project).collect::<Vec<_>>(),
    )
    .await?;
    let caches: HashMap<CacheId, MCache> =
        by_ids::<ECache, _>(db, &cache_rows.iter().map(|r| r.cache).collect::<Vec<_>>()).await?;
    let teams: HashMap<TeamId, MTeam> =
        by_ids::<ETeam, _>(db, &team_rows.iter().map(|r| r.team).collect::<Vec<_>>()).await?;

    let project_roles =
        role_names(db, project_rows.iter().map(|r| r.role).collect::<Vec<_>>()).await?;
    let cache_roles: HashMap<RoleId, String> =
        by_ids::<ECacheRole, _>(db, &cache_rows.iter().map(|r| r.role).collect::<Vec<_>>())
            .await?
            .into_iter()
            .map(|(id, r)| (id, r.name))
            .collect();

    let role_name = |roles: &HashMap<RoleId, String>, role: RoleId| {
        roles
            .get(&role)
            .cloned()
            .unwrap_or_else(|| role.to_string())
    };

    let items = project_rows
        .into_iter()
        .map(Invitation::Project)
        .chain(cache_rows.into_iter().map(Invitation::Cache))
        .chain(team_rows.into_iter().map(Invitation::Team))
        .filter_map(|invitation| {
            let (kind, scope, scope_display_name, role) = match &invitation {
                Invitation::Project(i) => {
                    let project = projects.get(&i.project)?;
                    (
                        InviteKind::Project,
                        &project.name,
                        &project.display_name,
                        role_name(&project_roles, i.role),
                    )
                }
                Invitation::Cache(i) => {
                    let cache = caches.get(&i.cache)?;
                    (
                        InviteKind::Cache,
                        &cache.name,
                        &cache.display_name,
                        role_name(&cache_roles, i.role),
                    )
                }
                Invitation::Team(i) => {
                    let team = teams.get(&i.team)?;
                    (
                        InviteKind::Team,
                        &team.name,
                        &team.display_name,
                        i.role.as_str().to_string(),
                    )
                }
            };
            let invited_by = invitation.invited_by();
            let inviter = inviters.get(&invited_by);
            Some(InviteItem {
                kind,
                token: invitation.token().to_string(),
                scope: scope.clone(),
                scope_display_name: scope_display_name.clone(),
                role,
                invited_by: inviter
                    .map(|u| u.username.clone())
                    .unwrap_or_else(|| invited_by.to_string()),
                invited_by_display_name: inviter.map(|u| u.name.clone()),
                created_at: invitation.created_at(),
                expires_at: invitation.expires_at(),
            })
        })
        .collect();

    Ok(merge_invites(items))
}

enum Invitation {
    Project(MProjectInvitation),
    Cache(MCacheInvitation),
    Team(MTeamInvitation),
}

impl Invitation {
    fn invitee(&self) -> UserId {
        match self {
            Self::Project(i) => i.user,
            Self::Cache(i) => i.user,
            Self::Team(i) => i.user,
        }
    }

    fn invited_by(&self) -> UserId {
        match self {
            Self::Project(i) => i.invited_by,
            Self::Cache(i) => i.invited_by,
            Self::Team(i) => i.invited_by,
        }
    }

    fn token(&self) -> &str {
        match self {
            Self::Project(i) => &i.token,
            Self::Cache(i) => &i.token,
            Self::Team(i) => &i.token,
        }
    }

    fn created_at(&self) -> chrono::NaiveDateTime {
        match self {
            Self::Project(i) => i.created_at,
            Self::Cache(i) => i.created_at,
            Self::Team(i) => i.created_at,
        }
    }

    fn expires_at(&self) -> chrono::NaiveDateTime {
        match self {
            Self::Project(i) => i.expires_at,
            Self::Cache(i) => i.expires_at,
            Self::Team(i) => i.expires_at,
        }
    }
}

async fn find_invitation(db: &WebDb, token: &str) -> WebResult<Invitation> {
    if let Some(row) = gradient_db::invitations::by_token::<EProjectInvitation, _>(
        db,
        CProjectInvitation::Token,
        token,
    )
    .await?
    {
        return Ok(Invitation::Project(row));
    }

    if let Some(row) = gradient_db::invitations::by_token::<ECacheInvitation, _>(
        db,
        CCacheInvitation::Token,
        token,
    )
    .await?
    {
        return Ok(Invitation::Cache(row));
    }

    gradient_db::invitations::by_token::<ETeamInvitation, _>(db, CTeamInvitation::Token, token)
        .await?
        .map(Invitation::Team)
        .ok_or_else(|| WebError::not_found(Resource::Invitation))
}

async fn find_active_sender(db: &impl ConnectionTrait, sender: Option<UserId>) -> WebResult<MUser> {
    let user = match sender {
        Some(sender) => by_id::<EUser, _>(db, sender).await?,
        None => None,
    };
    user.filter(|user| user.active)
        .ok_or_else(|| InviteRefusal::SenderCannotGrant.into())
}

pub(crate) async fn check_sender_permissions(
    db: &impl ConnectionTrait,
    project: ProjectId,
    sender: Option<UserId>,
    required: PermissionMask,
) -> WebResult<()> {
    let project = by_id::<EProject, _>(db, project)
        .await?
        .or_not_found(Resource::Project)?;
    if project.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::Project).into());
    }
    check_active_sender_permissions(db, project.id, sender, required).await
}

pub(crate) async fn check_active_sender_permissions(
    db: &impl ConnectionTrait,
    project: ProjectId,
    sender: Option<UserId>,
    required: PermissionMask,
) -> WebResult<()> {
    let sender = find_active_sender(db, sender).await?;
    let held = gradient_db::access::project_permission_mask(db, project, sender.id)
        .await?
        .unwrap_or(0);
    if required & !held != 0 {
        return Err(InviteRefusal::SenderCannotGrant.into());
    }
    Ok(())
}

pub(crate) async fn check_unmanaged_cache_sender_permissions(
    db: &impl ConnectionTrait,
    cache: CacheId,
    sender: Option<UserId>,
    required: PermissionMask,
) -> WebResult<()> {
    let cache = by_id::<ECache, _>(db, cache)
        .await?
        .or_not_found(Resource::Cache)?;
    if cache.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::Cache).into());
    }
    let sender = find_active_sender(db, sender).await?;
    let held = gradient_db::access::cache_permission_mask(db, cache.id, sender.id)
        .await?
        .unwrap_or(0);
    if required & !held != 0 {
        return Err(InviteRefusal::SenderCannotGrant.into());
    }
    Ok(())
}

async fn sender_can_invite(
    db: &impl ConnectionTrait,
    team: TeamId,
    sender: UserId,
) -> WebResult<()> {
    let team = by_id::<ETeam, _>(db, team)
        .await?
        .or_not_found(Resource::Team)?;
    if team.managed {
        return Err(SharedRefusal::StateManaged(Change::Modify, Resource::Team).into());
    }
    let sender = find_active_sender(db, Some(sender)).await?;
    let is_admin = gradient_db::teams::members::membership(db, team.id, sender.id)
        .await?
        .is_some_and(|membership| membership.role == TeamRole::Admin);
    if !is_admin && !sender.superuser {
        return Err(InviteRefusal::SenderCannotGrant.into());
    }
    Ok(())
}

/// The session must belong to the invitee. A forwarded mail is useless to anybody else.
async fn claim_invitation(db: &WebDb, user: &MUser, token: &str) -> WebResult<Invitation> {
    let invitation = find_invitation(db, token).await?;

    match evaluate_invite(
        invitation.invitee(),
        user.id,
        invitation.expires_at(),
        gradient_types::now(),
    ) {
        InviteDecision::Redeem => Ok(invitation),
        InviteDecision::NotInvitee => Err(WebError::not_found(Resource::Invitation)),
        InviteDecision::Expired => {
            match invitation {
                Invitation::Project(i) => {
                    gradient_db::rows::delete::<EProjectInvitation, _>(db, i).await?;
                }
                Invitation::Cache(i) => {
                    gradient_db::rows::delete::<ECacheInvitation, _>(db, i).await?;
                }
                Invitation::Team(i) => {
                    gradient_db::rows::delete::<ETeamInvitation, _>(db, i).await?;
                }
            }

            Err(InviteRefusal::ExpiredInvitation.into())
        }
    }
}

#[utoipa::path(
    post,
    path = "/user/invites/accept",
    operation_id = "acceptUserInvite",
    tag = "user",
    summary = "Accept an invitation",
    description = "Redeems an invitation token and creates the membership. The token must\naddress the authenticated user: a token forwarded to somebody else\nanswers `404`, so the mailed link is a convenience and never the trust\nboundary. An expired invitation answers `410` and is discarded.\nThe answer is `403` when the sender can no longer grant this access or\nthe state file manages the project, cache or team.",
    request_body = InviteTokenRequest,
    responses((status = OK, description = "Invitation accepted", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_accept_invite(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<InviteTokenRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let invitation = claim_invitation(&state.web_db, &user, &body.token).await?;
    let tx = state.web_db.inner().begin().await?;

    let (action, owner, payload) = match invitation {
        Invitation::Project(inv) => {
            let role_mask = load_permission_mask_by_role_id::<ERole>(&tx, inv.role).await?;
            check_sender_permissions(
                &tx,
                inv.project,
                Some(inv.invited_by),
                role_mask | Permission::ManageMembers.bit(),
            )
            .await?;
            let already = gradient_db::memberships::by_owner_and_user::<EProjectUser, _>(
                &tx,
                CProjectUser::Project,
                inv.project,
                CProjectUser::User,
                inv.user,
            )
            .await?
            .is_some();

            let payload = serde_json::json!({
                "project_id": inv.project.to_string(),
                "role_id": inv.role.to_string(),
            });
            let project = inv.project;
            let role = inv.role;
            let member = inv.user;
            if !gradient_db::rows::delete_was_present::<EProjectInvitation, _>(&tx, inv).await? {
                return Err(WebError::not_found(Resource::Invitation));
            }

            if !already {
                gradient_db::rows::insert::<EProjectUser, _>(
                    &tx,
                    MProjectUser {
                        id: ProjectUserId::now_v7(),
                        project,
                        user: member,
                        role,
                    },
                )
                .await
                .map_err(|e| WebError::from_db_err(e, Resource::ProjectMembership))?;
            }

            (
                Action::ProjectInvitationAccept,
                EventOwner::project(project),
                payload,
            )
        }
        Invitation::Cache(inv) => {
            let role_mask = load_permission_mask_by_role_id::<ECacheRole>(&tx, inv.role).await?;
            check_unmanaged_cache_sender_permissions(
                &tx,
                inv.cache,
                Some(inv.invited_by),
                role_mask | CachePermission::ManageCacheMembers.bit(),
            )
            .await?;
            let already = gradient_db::memberships::by_owner_and_user::<ECacheUser, _>(
                &tx,
                CCacheUser::Cache,
                inv.cache,
                CCacheUser::User,
                inv.user,
            )
            .await?
            .is_some();

            let payload = serde_json::json!({
                "cache_id": inv.cache.to_string(),
                "role_id": inv.role.to_string(),
            });
            let cache = inv.cache;
            let role = inv.role;
            let member = inv.user;
            if !gradient_db::rows::delete_was_present::<ECacheInvitation, _>(&tx, inv).await? {
                return Err(WebError::not_found(Resource::Invitation));
            }

            if !already {
                gradient_db::rows::insert::<ECacheUser, _>(
                    &tx,
                    MCacheUser {
                        id: CacheUserId::now_v7(),
                        cache,
                        user: member,
                        role,
                    },
                )
                .await
                .map_err(|e| WebError::from_db_err(e, Resource::CacheMembership))?;
            }

            (
                Action::CacheInvitationAccept,
                EventOwner::cache(cache),
                payload,
            )
        }
        Invitation::Team(inv) => {
            sender_can_invite(&tx, inv.team, inv.invited_by).await?;
            let already = gradient_db::teams::members::membership(&tx, inv.team, inv.user)
                .await?
                .is_some();

            let payload = serde_json::json!({ "team_id": inv.team.to_string() });
            let (team, role, member) = (inv.team, inv.role, inv.user);
            if !gradient_db::rows::delete_was_present::<ETeamInvitation, _>(&tx, inv).await? {
                return Err(WebError::not_found(Resource::Invitation));
            }

            if !already {
                gradient_db::teams::members::add_member(
                    &tx,
                    MTeamUser {
                        id: TeamUserId::now_v7(),
                        team,
                        user: member,
                        role,
                        source: TeamMemberSource::Api,
                    },
                )
                .await
                .map_err(|e| WebError::from_db_err(e, Resource::TeamMembership))?;
            }

            (Action::TeamInvitationAccept, EventOwner::default(), payload)
        }
    };

    tx.commit().await?;
    audit.write(action, owner, payload).await;

    Ok(ok_json("Invitation accepted".to_string()))
}

#[utoipa::path(
    post,
    path = "/user/invites/decline",
    operation_id = "declineUserInvite",
    tag = "user",
    summary = "Decline an invitation",
    description = "Discards an invitation addressed to the authenticated user. The same\ntoken and expiry rules as accept apply.",
    request_body = InviteTokenRequest,
    responses((status = OK, description = "Invitation declined", body = String, content_type = "application/json"), WebError)
)]
pub async fn post_decline_invite(
    state: State<Arc<ServerState>>,
    audit: Audit,
    Extension(user): Extension<MUser>,
    JsonBody(body): JsonBody<InviteTokenRequest>,
) -> WebResult<Json<BaseResponse<String>>> {
    let invitation = claim_invitation(&state.web_db, &user, &body.token).await?;

    let (action, owner, payload) = match invitation {
        Invitation::Project(inv) => {
            let owner = EventOwner::project(inv.project);
            let payload = serde_json::json!({ "project_id": inv.project.to_string() });
            gradient_db::rows::delete::<EProjectInvitation, _>(&state.web_db, inv).await?;
            (Action::ProjectInvitationDecline, owner, payload)
        }
        Invitation::Cache(inv) => {
            let owner = EventOwner::cache(inv.cache);
            let payload = serde_json::json!({ "cache_id": inv.cache.to_string() });
            gradient_db::rows::delete::<ECacheInvitation, _>(&state.web_db, inv).await?;
            (Action::CacheInvitationDecline, owner, payload)
        }
        Invitation::Team(inv) => {
            let payload = serde_json::json!({ "team_id": inv.team.to_string() });
            gradient_db::rows::delete::<ETeamInvitation, _>(&state.web_db, inv).await?;
            (
                Action::TeamInvitationDecline,
                EventOwner::default(),
                payload,
            )
        }
    };

    audit.write(action, owner, payload).await;

    Ok(ok_json("Invitation declined".to_string()))
}
