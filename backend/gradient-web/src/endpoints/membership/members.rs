/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::invitations::find_invitation;
use super::{
    ActingScope, InvitationTable, MemberFields, MemberTable, NewInvitation, Owner, OwnerScope,
    RoleFields, RoleTable, delete_row, find_user_by_username, insert_unique_row,
    load_permission_mask_by_role_id, role_names, update_row,
};
use crate::audit::Audit;
use crate::error::{WebError, WebResult};
use crate::helpers::{OptionExt, ok_json};
use crate::invite_policy::invitation_expiry;
use crate::refusal::{Change, SharedRefusal};
use crate::resource::Resource;
use axum::extract::State;
use axum::{Extension, Json};
pub use gradient_api_types::{
    AddMemberRequest, ChangeMemberRoleRequest, MemberItem, RemoveMemberRequest,
};
use gradient_core::ServerState;
use gradient_db::WebDb;
use gradient_notify::{InvitationMail, generate_token};
use gradient_types::*;
use sea_orm::{ConnectionTrait, TransactionTrait};
use std::collections::HashMap;
use std::sync::Arc;

fn member_item_from_member_fields_user_row_and_role_names(
    member: MemberFields,
    user: Option<&MUser>,
    roles: &HashMap<RoleId, String>,
) -> MemberItem {
    MemberItem {
        id: user
            .map(|u| u.username.clone())
            .unwrap_or_else(|| member.user.to_string()),
        user_display_name: user.map(|u| u.name.clone()),
        name: roles
            .get(&member.role)
            .cloned()
            .unwrap_or_else(|| member.role.to_string()),
    }
}

async fn find_membership<T: MemberTable>(
    db: &impl ConnectionTrait,
    owner: T::Id,
    user_id: UserId,
) -> WebResult<Option<T::Row>> {
    Ok(gradient_db::memberships::by_owner_and_user::<T, _>(
        db,
        T::owner_column(),
        owner,
        T::user_column(),
        user_id,
    )
    .await?)
}

async fn find_role<T: RoleTable>(
    db: &impl ConnectionTrait,
    owner: T::Id,
    name: &str,
) -> WebResult<RoleFields<T::Id>> {
    let role =
        gradient_db::roles::by_name::<T, _>(db, T::name_column(), name, T::owner_column(), owner)
            .await?
            .or_not_found(Resource::Role)?;

    Ok(T::fields(&role))
}

async fn with_users<T: MemberTable>(
    db: &WebDb,
    owner: T::Id,
) -> WebResult<Vec<(T::Row, Option<MUser>)>> {
    Ok(gradient_db::memberships::with_users::<T, _>(
        db,
        T::user_relation(),
        T::owner_column(),
        owner,
    )
    .await?)
}

pub async fn list<O: Owner>(
    scope: O::ListMembersScope,
) -> WebResult<Json<BaseResponse<Vec<MemberItem>>>> {
    let db = &scope.db().web_db;
    let members = with_users::<O::Members>(db, scope.id()).await?;

    let role_ids: Vec<RoleId> = members
        .iter()
        .map(|(member, _)| <O::Members as MemberTable>::fields(member).role)
        .collect();
    let role_map = role_names::<O::Roles>(db, role_ids).await?;

    let items: Vec<MemberItem> = members
        .iter()
        .map(|(member, user)| {
            member_item_from_member_fields_user_row_and_role_names(
                <O::Members as MemberTable>::fields(member),
                user.as_ref(),
                &role_map,
            )
        })
        .collect();

    Ok(ok_json(items))
}

async fn can_add_user_as_member_without_invitation<O: Owner>(
    db: &WebDb,
    scope: &O::ManageMembersScope,
    target: &MUser,
) -> WebResult<bool> {
    if scope.user().superuser {
        return Ok(true);
    }

    if let Some(team) = scope.owner_team()
        && gradient_db::teams::team_role_of(db, team, target.id)
            .await?
            .is_some()
    {
        return Ok(true);
    }

    Ok(O::list_team_grants_with_members(db, scope.id())
        .await?
        .iter()
        .any(|grant| grant.user == target.id))
}

pub async fn add<O: Owner>(
    scope: O::ManageMembersScope,
    state: State<Arc<ServerState>>,
    audit: Audit,
    body: AddMemberRequest,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = scope.id();
    let user = scope.user();
    let target_user = find_user_by_username(&state.web_db, &body.user).await?;

    if find_membership::<O::Members>(&state.web_db, owner, target_user.id)
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(O::MEMBERSHIP));
    }

    if find_invitation::<O::Invitations>(&state.web_db, owner, target_user.id)
        .await?
        .is_some()
    {
        return Err(WebError::already_exists(Resource::Invitation));
    }

    let role = find_role::<O::Roles>(&state.web_db, owner, &body.role).await?;
    scope
        .ensure_user_holds_all_permissions(role.permission)
        .await?;

    if body.add_as_member_immediately {
        if !can_add_user_as_member_without_invitation::<O>(&state.web_db, &scope, &target_user)
            .await?
        {
            return Err(SharedRefusal::AddingMemberWithoutInvitationNotAllowed.into());
        }

        insert_unique_row::<O::Members>(
            &state.web_db,
            <O::Members as MemberTable>::new(owner, target_user.id, role.id),
            O::MEMBERSHIP,
        )
        .await?;

        audit.write(O::ACTIONS.member_add, O::event_owner(owner), serde_json::json!({ (O::ID_KEY): owner.to_string(), "target_user_id": target_user.id.to_string(), "role": role.name, }))
        .await;

        return Ok(ok_json("User added".to_string()));
    }

    let now = gradient_types::now();
    let token = generate_token();

    insert_unique_row::<O::Invitations>(
        &state.web_db,
        <O::Invitations as InvitationTable>::new(NewInvitation {
            owner,
            user: target_user.id,
            role: role.id,
            invited_by: user.id,
            token: token.clone(),
            created_at: now,
            expires_at: invitation_expiry(now),
        }),
        Resource::Invitation,
    )
    .await?;

    if state.email.is_enabled()
        && let Err(e) = state
            .email
            .send_invitation_email(
                &target_user.email,
                &target_user.name,
                &InvitationMail {
                    scope: O::INVITE_SCOPE,
                    scope_display_name: scope.display_name(),
                    role: &role.name,
                    inviter: &user.username,
                    accept_url: format!(
                        "{}/settings/invites?token={}",
                        state.config.server.serve_url, token
                    ),
                },
            )
            .await
    {
        tracing::warn!(error = %e, "Failed to send {} invitation email", O::KIND);
    }

    audit.write(O::ACTIONS.invitation_create, O::event_owner(owner), serde_json::json!({ (O::ID_KEY): owner.to_string(), "target_user_id": target_user.id.to_string(), "role": role.name, }))
    .await;

    Ok(ok_json("Invitation sent".to_string()))
}

pub async fn change_role<O: Owner>(
    scope: O::ManageMembersScope,
    audit: Audit,
    body: ChangeMemberRoleRequest,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = scope.id();
    let db = &scope.db().web_db;
    let target_user = find_user_by_username(db, &body.user).await?;

    let tx = db.inner().begin().await?;
    O::lock_for_admin_change(&tx, owner).await?;
    let membership = find_membership::<O::Members>(&tx, owner, target_user.id)
        .await?
        .ok_or(SharedRefusal::NotAMember(O::RESOURCE))?;

    let previous_role_id = <O::Members as MemberTable>::fields(&membership).role;
    let role = find_role::<O::Roles>(&tx, owner, &body.role).await?;
    scope
        .ensure_user_holds_all_permissions(
            load_permission_mask_by_role_id::<O::Roles>(&tx, previous_role_id).await?
                | role.permission,
        )
        .await?;

    if role.id != previous_role_id {
        O::ensure_member_removable(&tx, owner, &membership).await?;
    }

    update_row::<O::Members>(
        &tx,
        <O::Members as MemberTable>::assign_role(membership, role.id),
    )
    .await?;
    tx.commit().await?;

    audit.write(O::ACTIONS.member_role_change, O::event_owner(owner), serde_json::json!({ (O::ID_KEY): owner.to_string(), "target_user_id": target_user.id.to_string(), "previous_role_id": previous_role_id.to_string(), "new_role": role.name, }))
    .await;

    Ok(ok_json("User role updated".to_string()))
}

pub async fn remove<O: Owner>(
    scope: O::ManageMembersScope,
    audit: Audit,
    body: RemoveMemberRequest,
) -> WebResult<Json<BaseResponse<String>>> {
    let owner = scope.id();
    let db = &scope.db().web_db;
    let target_user = find_user_by_username(db, &body.user).await?;

    let tx = db.inner().begin().await?;
    O::lock_for_admin_change(&tx, owner).await?;
    let membership = find_membership::<O::Members>(&tx, owner, target_user.id)
        .await?
        .ok_or(SharedRefusal::NotAMember(O::RESOURCE))?;

    let member_role = <O::Members as MemberTable>::fields(&membership).role;
    scope
        .ensure_user_holds_all_permissions(
            load_permission_mask_by_role_id::<O::Roles>(&tx, member_role).await?,
        )
        .await?;
    O::ensure_member_removable(&tx, owner, &membership).await?;

    delete_row::<O::Members>(&tx, membership).await?;
    tx.commit().await?;

    audit.write(O::ACTIONS.member_remove, O::event_owner(owner), serde_json::json!({ (O::ID_KEY): owner.to_string(), "target_user_id": target_user.id.to_string(), }))
    .await;

    Ok(ok_json(O::MEMBER_REMOVED.to_string()))
}

pub async fn remove_own_membership<O: Owner>(
    scope: O::ReadRolesScope,
    Extension(user): Extension<MUser>,
    audit: Audit,
) -> WebResult<Json<BaseResponse<String>>> {
    if scope.managed() {
        return Err(SharedRefusal::StateManaged(Change::Modify, O::RESOURCE).into());
    }
    let owner = scope.id();
    let tx = scope.db().web_db.inner().begin().await?;
    O::lock_for_admin_change(&tx, owner).await?;
    let membership = find_membership::<O::Members>(&tx, owner, user.id)
        .await?
        .ok_or(SharedRefusal::NotAMember(O::RESOURCE))?;
    O::ensure_member_removable(&tx, owner, &membership).await?;
    delete_row::<O::Members>(&tx, membership).await?;
    tx.commit().await?;

    audit
        .write(
            O::ACTIONS.member_remove,
            O::event_owner(owner),
            serde_json::json!({ (O::ID_KEY): owner.to_string(), "target_user_id": user.id.to_string() }),
        )
        .await;

    Ok(ok_json("Membership removed".to_string()))
}
