/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

//! Audit insert failures are only warned about. An audit write must never fail the operation it is
//! recording.

use crate::authorization::{MaybeApiKey, MaybeUser};
use axum::extract::FromRequestParts;
use axum::http::HeaderMap;
use axum::http::request::Parts;
use gradient_core::ServerState;
use gradient_db::DbContext;
use gradient_types::events::EventOwner;
use gradient_types::events::audit::{Action, Audited};
use gradient_types::*;
use std::convert::Infallible;
use std::net::IpAddr;
use std::sync::Arc;

const MAX_USER_AGENT_CHARS: usize = 512;

#[derive(Debug, Clone, Default)]
pub struct RequestInfo {
    pub ip: Option<String>,
    pub user_agent: Option<String>,
}

impl RequestInfo {
    pub fn from_request(
        headers: &HeaderMap,
        peer: IpAddr,
        trusted_proxies: &[ipnet::IpNet],
    ) -> Self {
        let ip =
            Some(crate::client_ip::resolve_client_ip(headers, peer, trusted_proxies).to_string());
        let user_agent = headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|v| v.to_str().ok())
            .map(|text| text.chars().take(MAX_USER_AGENT_CHARS).collect());
        Self { ip, user_agent }
    }
}

pub struct Audit {
    db: DbContext,
    info: RequestInfo,
    actor: Option<UserId>,
    project_or_cache_key_id: Option<ApiId>,
}

impl FromRequestParts<Arc<ServerState>> for Audit {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &Arc<ServerState>,
    ) -> Result<Self, Self::Rejection> {
        let peer = crate::client_ip::read_tcp_peer_ip_from_extensions(&parts.extensions);
        let info =
            RequestInfo::from_request(&parts.headers, peer, &state.config.network.trusted_proxies);
        let actor = parts
            .extensions
            .get::<MUser>()
            .or_else(|| {
                parts
                    .extensions
                    .get::<MaybeUser>()
                    .and_then(|maybe| maybe.0.as_ref())
            })
            .map(|user| user.id);
        let project_or_cache_key_id = parts
            .extensions
            .get::<MaybeApiKey>()
            .and_then(|key| key.as_ref()?.project_or_cache_key_id);
        Ok(Self {
            db: state.db(),
            info,
            actor,
            project_or_cache_key_id,
        })
    }
}

impl Audit {
    pub fn new(db: DbContext, info: RequestInfo) -> Self {
        Self {
            db,
            info,
            actor: None,
            project_or_cache_key_id: None,
        }
    }

    pub fn with_project_or_cache_key_id(self, project_or_cache_key_id: Option<ApiId>) -> Self {
        Self {
            project_or_cache_key_id,
            ..self
        }
    }

    pub fn has_known_caller(&self, actor: Option<UserId>) -> bool {
        actor.is_some() || self.project_or_cache_key_id.is_some()
    }

    pub fn info(&self) -> &RequestInfo {
        &self.info
    }

    pub async fn write(
        &self,
        action: Action,
        owner: EventOwner,
        details: impl Into<Option<serde_json::Value>>,
    ) {
        self.write_as(self.actor, action, owner, details).await;
    }

    pub async fn write_for_each_owner(
        &self,
        action: Action,
        owners: &[EventOwner],
        details: impl Into<Option<serde_json::Value>>,
    ) {
        self.write_as_for_each_owner(self.actor, action, owners, details)
            .await;
    }

    pub async fn write_as(
        &self,
        actor: Option<UserId>,
        action: Action,
        owner: EventOwner,
        details: impl Into<Option<serde_json::Value>>,
    ) {
        self.write_as_for_each_owner(actor, action, &[owner], details)
            .await;
    }

    async fn write_as_for_each_owner(
        &self,
        actor: Option<UserId>,
        action: Action,
        owners: &[EventOwner],
        details: impl Into<Option<serde_json::Value>>,
    ) {
        let mut metadata = details.into();
        if let (None, Some(api_key_id)) = (actor, self.project_or_cache_key_id)
            && let Some(fields) = metadata
                .get_or_insert_with(|| serde_json::json!({}))
                .as_object_mut()
        {
            fields.insert("api_key_id".to_owned(), serde_json::json!(api_key_id));
        }
        let event = action.name();
        tracing::info!(
            target: "audit",
            event,
            user_id = actor.map(|id| id.to_string()),
            ip = self.info.ip.as_deref(),
            user_agent = self.info.user_agent.as_deref(),
            metadata = metadata.as_ref().map(|m| m.to_string()),
            "security event",
        );

        let row = MAuditLog {
            id: AuditLogId::now_v7(),
            user_id: actor,
            event: event.to_owned(),
            ip: self.info.ip.clone(),
            user_agent: self.info.user_agent.clone(),
            metadata: metadata.clone(),
            created_at: gradient_types::now(),
        };

        if let Err(e) = gradient_db::audit_log::insert(&self.db.web_db, row).await {
            tracing::warn!(event, error = %e, "failed to write audit_log entry");
        }

        for &owner in owners {
            self.db
                .record(Audited {
                    action,
                    user: actor,
                    owner,
                    metadata: metadata.clone(),
                })
                .await;
        }
    }
}

pub fn changed_fields<const N: usize>(fields: [(&str, bool); N]) -> serde_json::Value {
    let set: Vec<&str> = fields
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
    serde_json::json!({ "fields": set })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;
    use gradient_types::Event;
    use sea_orm::MockExecResult;

    #[tokio::test]
    async fn audit_write_publishes_the_typed_event_with_its_owner() {
        let worker_db = mock_db()
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();
        let state = gradient_test_support::state::test_state(worker_db);
        let mut rx = state.events.subscribe();
        let user = UserId::now_v7();
        let owner = EventOwner::project(ProjectId::now_v7());
        let audit = Audit::new(state.db(), RequestInfo::default());

        audit
            .write_as(Some(user), Action::ProjectDelete, owner, None)
            .await;

        let envelope = rx.try_recv().expect("audit event published");
        let Event::Audit(audited) = &envelope.event else {
            panic!("expected an audit event, got {}", envelope.event.name());
        };
        assert_eq!(audited.action, Action::ProjectDelete);
        assert_eq!(audited.user, Some(user));
        assert_eq!(audited.owner, owner);
    }
}
