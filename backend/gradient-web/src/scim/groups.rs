/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm::{ConnectionTrait, TransactionTrait};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

use gradient_core::ServerState;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::Action;
use gradient_types::*;
use serde_json::Value;

use super::build_scim_account_access;
use super::dto::*;
use super::error::{SCIM_CONTENT_TYPE, ScimError, ScimResult};
use super::filter::parse_eq_filter;
use crate::audit::Audit;
use gradient_db::users::ScimAccountAccess;

fn scim_json(status: StatusCode, body: impl serde::Serialize) -> Response {
    match serde_json::to_value(body) {
        Ok(value) => (
            status,
            [(header::CONTENT_TYPE, SCIM_CONTENT_TYPE)],
            Json(value),
        )
            .into_response(),
        Err(e) => {
            ScimError::internal(format!("failed to serialise SCIM response: {e}")).into_response()
        }
    }
}

async fn team_for_group<C: ConnectionTrait>(db: &C, group: &str) -> ScimResult<MTeam> {
    gradient_db::teams::by_scim_group(db, group)
        .await?
        .ok_or_else(|| ScimError::not_found("group not found"))
}

async fn group_resource<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    team: &MTeam,
) -> ScimResult<GroupResource> {
    let memberships =
        gradient_db::teams::members::scim_memberships_of_team(db, access, team.id).await?;

    Ok(GroupResource::new(team, memberships))
}

#[derive(serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GroupListQuery {
    pub filter: Option<String>,
}

#[utoipa::path(
    get,
    path = "/Groups",
    operation_id = "scimListGroups",
    tag = "scim",
    summary = "List SCIM groups",
    description = "List SCIM groups. A SCIM group is a team with `scim_group` set. SCIM can't create groups. Group members are team members from an identity provider group whose accounts SCIM can manage. The response leaves out members from another method. The endpoint can take `displayName eq \"...\"` filters.",
    params(GroupListQuery),
    responses((status = OK, description = "Group list", body = super::dto::ListResponse<GroupResource>, content_type = "application/scim+json"), ScimError)
)]
pub async fn list(
    State(state): State<Arc<ServerState>>,
    Query(q): Query<GroupListQuery>,
) -> ScimResult<impl IntoResponse> {
    let group = match q.filter.as_deref().and_then(parse_eq_filter) {
        Some((attr, val)) if attr == "displayname" => Some(val),
        Some(_) => {
            return Err(ScimError::bad_request(
                "invalidFilter",
                "unsupported filter",
            ));
        }
        None => None,
    };
    let teams =
        gradient_db::teams::linked_to_scim_group(state.web_db.inner(), group.as_deref()).await?;

    let access = build_scim_account_access(&state);
    let mut resources = Vec::with_capacity(teams.len());
    for team in &teams {
        resources.push(group_resource(&state.web_db, &access, team).await?);
    }
    let total = resources.len();
    Ok(scim_json(
        StatusCode::OK,
        super::dto::ListResponse::new(resources, total, 1),
    ))
}

#[utoipa::path(
    get,
    path = "/Groups/{id}",
    operation_id = "scimGetGroup",
    tag = "scim",
    summary = "Get a SCIM group",
    description = "Unknown group names return 404.",
    params(("id" = String, Path)),
    responses((status = OK, description = "Group", body = GroupResource, content_type = "application/scim+json"), ScimError)
)]
pub async fn get(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> ScimResult<impl IntoResponse> {
    let team = team_for_group(&state.web_db, &id).await?;
    Ok(scim_json(
        StatusCode::OK,
        group_resource(&state.web_db, &build_scim_account_access(&state), &team).await?,
    ))
}

#[utoipa::path(
    patch,
    path = "/Groups/{id}",
    operation_id = "scimPatchGroup",
    tag = "scim",
    summary = "Patch SCIM group membership",
    description = "Use this endpoint to add, remove, or replace members of the team named in `scim_group`. Users from the add operation join as members. Use `replace` with `members` to remove members from the group that the new list doesn't contain. Use `remove` with the path `members` and no value to remove all of them. The last admin of a team remains. Members added manually or by the state remain. Set member values in `add` and `replace` to ids of users that SCIM can manage. Other ids return 400. Let `remove` skip ids that don't belong to such users. Rejected operations leave the whole request unapplied. Return 404 for an unknown group name.",
    params(("id" = String, Path)),
    request_body(content = PatchRequest, content_type = "application/scim+json"),
    responses((status = OK, description = "Group patched", body = GroupResource, content_type = "application/scim+json"), ScimError)
)]
pub async fn patch(
    State(state): State<Arc<ServerState>>,
    audit: Audit,
    Path(id): Path<String>,
    Json(body): Json<PatchRequest>,
) -> ScimResult<impl IntoResponse> {
    let access = build_scim_account_access(&state);
    let tx = state.web_db.inner().begin().await?;
    let team = team_for_group(&tx, &id).await?;
    let mut resolved_operations = Vec::with_capacity(body.operations.len());
    for op in &body.operations {
        resolved_operations.push(match op.op.to_ascii_lowercase().as_str() {
            "add" => ScimGroupPatchOperationWithResolvedUserIds::Add(
                parse_scim_group_member_ids_to_user_ids(&tx, &access, &member_ids_from_patch(op)?)
                    .await?,
            ),
            "replace" => ScimGroupPatchOperationWithResolvedUserIds::Replace(
                parse_scim_group_member_ids_to_user_ids(&tx, &access, &member_ids_from_patch(op)?)
                    .await?,
            ),
            "remove" => match removed_member_ids(op)? {
                Some(members) => ScimGroupPatchOperationWithResolvedUserIds::Remove(
                    managed_remove_user_ids(&tx, &access, &members).await?,
                ),
                None => ScimGroupPatchOperationWithResolvedUserIds::Replace(Vec::new()),
            },
            _ => return Err(ScimError::unsupported_operation()),
        });
    }

    let before = group_resource(&tx, &access, &team).await?;
    for operation in resolved_operations {
        match operation {
            ScimGroupPatchOperationWithResolvedUserIds::Add(users) => {
                for user in users {
                    gradient_db::teams::members::upsert_scim_member(&tx, team.id, user).await?;
                }
            }
            ScimGroupPatchOperationWithResolvedUserIds::Replace(wanted) => {
                replace_members(&tx, &access, team.id, &wanted).await?;
            }
            ScimGroupPatchOperationWithResolvedUserIds::Remove(users) => {
                for user in users {
                    gradient_db::teams::members::remove_group_member(&tx, team.id, user).await?;
                }
            }
        }
    }

    let group = group_resource(&tx, &access, &team).await?;
    tx.commit().await?;
    let added = members_missing_in(&group, &before);
    let removed = members_missing_in(&before, &group);
    if !added.is_empty() || !removed.is_empty() {
        audit
            .write(
                Action::ScimGroupMembersChange,
                EventOwner {
                    team: Some(team.id),
                    ..EventOwner::default()
                },
                serde_json::json!({ "added_user_ids": added, "removed_user_ids": removed }),
            )
            .await;
    }
    Ok(scim_json(StatusCode::OK, group))
}

fn members_missing_in<'a>(group: &'a GroupResource, other: &GroupResource) -> Vec<&'a str> {
    group
        .members
        .iter()
        .map(|member| member.value.as_str())
        .filter(|id| !other.members.iter().any(|member| member.value == *id))
        .collect()
}

enum ScimGroupPatchOperationWithResolvedUserIds {
    Add(Vec<UserId>),
    Replace(Vec<UserId>),
    Remove(Vec<UserId>),
}

fn parse_patch_member_ids(value: &Value) -> ScimResult<Vec<String>> {
    let refused = || {
        ScimError::bad_request(
            "invalidValue",
            "`members` must be a list of objects with a string `value`",
        )
    };
    match value {
        Value::String(id) => Ok(vec![id.clone()]),
        Value::Array(members) => members
            .iter()
            .map(|member| {
                member
                    .get("value")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(refused)
            })
            .collect(),
        _ => Err(refused()),
    }
}

fn read_members(value: &Value) -> ScimResult<Vec<String>> {
    parse_patch_member_ids(
        value
            .get("members")
            .ok_or_else(ScimError::unsupported_path)?,
    )
}

fn member_ids_from_patch(op: &PatchOperation) -> ScimResult<Vec<String>> {
    let value = op.value.as_ref().unwrap_or(&Value::Null);
    match op.path.as_deref().unwrap_or_default() {
        "" => read_members(value),
        path if path.eq_ignore_ascii_case("members") => parse_patch_member_ids(value),
        _ => Err(ScimError::unsupported_path()),
    }
}

/// `None` stands for all members.
fn removed_member_ids(op: &PatchOperation) -> ScimResult<Option<Vec<String>>> {
    let value = op.value.as_ref().filter(|value| !value.is_null());
    let path = op.path.as_deref().unwrap_or_default();
    match value {
        Some(Value::Object(_)) if path.is_empty() => {
            return read_members(op.value.as_ref().unwrap_or(&Value::Null)).map(Some);
        }
        Some(value) if path.is_empty() || path.eq_ignore_ascii_case("members") => {
            return parse_patch_member_ids(value).map(Some);
        }
        None if path.eq_ignore_ascii_case("members") => return Ok(None),
        _ => {}
    }

    let filter = path
        .split_once('[')
        .filter(|(attribute, _)| attribute.eq_ignore_ascii_case("members"))
        .and_then(|(_, filter)| filter.strip_suffix(']'))
        .and_then(parse_eq_filter);
    match filter {
        Some((attribute, id)) if attribute == "value" => Ok(Some(vec![id])),
        _ => Err(ScimError::unsupported_path()),
    }
}

async fn replace_members<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    team: TeamId,
    wanted: &[UserId],
) -> ScimResult<()> {
    use gradient_db::teams::members;
    for user in wanted {
        members::upsert_scim_member(db, team, *user).await?;
    }
    for membership in members::scim_memberships_of_team(db, access, team).await? {
        if members::is_group_source(membership.source) && !wanted.contains(&membership.user) {
            members::delete_idp_group_member_unless_last_admin(db, membership).await?;
        }
    }
    Ok(())
}

async fn parse_scim_group_member_ids_to_user_ids<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    uids: &[String],
) -> ScimResult<Vec<UserId>> {
    let mut users = Vec::with_capacity(uids.len());
    for uid in uids {
        users.push(parse_scim_group_member_id_to_user_id(db, access, uid).await?);
    }
    Ok(users)
}

async fn managed_remove_user_ids<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    uids: &[String],
) -> ScimResult<Vec<UserId>> {
    let mut users = Vec::with_capacity(uids.len());
    for user in uids.iter().filter_map(|uid| uid.parse::<UserId>().ok()) {
        if let Some(provisioned) =
            gradient_db::users::fetch_scim_user_by_id(db, access, user).await?
        {
            users.push(provisioned.id);
        }
    }
    Ok(users)
}

async fn parse_scim_group_member_id_to_user_id<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    uid: &str,
) -> ScimResult<UserId> {
    let user = uid
        .parse::<UserId>()
        .map_err(|_| ScimError::bad_request("invalidValue", "member value must be a user id"))?;
    gradient_db::users::fetch_scim_user_by_id(db, access, user)
        .await?
        .map(|provisioned| provisioned.id)
        .ok_or_else(|| {
            ScimError::bad_request(
                "invalidValue",
                "use the ID of a user that SCIM can manage as the member value",
            )
        })
}
