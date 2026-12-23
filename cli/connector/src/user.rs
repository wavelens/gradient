// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    ApiKeyInfo, ApiKeyPermissionsResponse, ApiKeyRequest, AuditLogEntry, CreateApiKeyRequest,
    CreateSshKeyRequest, DeleteUserRequest, GetUserSettingsResponse, InviteTokenRequest, Paginated,
    PatchApiKeyRequest, PatchUserSettingsRequest, PendingUserDecisionsResponse, SessionInfo,
    SshKeyInfo, UserAccessSummary, UserInfoResponse,
};
use crate::{Client, ConnectorError, http};
use reqwest::Method;

pub struct UserApi<'a>(pub(crate) &'a Client);

impl UserApi<'_> {
    pub async fn get(&self) -> Result<UserInfoResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["user"])?;
        http::decode::<Option<UserInfoResponse>>(req.send().await?)
            .await?
            .ok_or(ConnectorError::Unauthorized(None))
    }

    pub async fn get_own_access_summary(&self) -> Result<UserAccessSummary, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "access"])?;
        http::decode(req.send().await?).await
    }

    pub async fn get_user_access_summary(
        &self,
        username: &str,
    ) -> Result<UserAccessSummary, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["users", username, "access"])?;
        http::decode(req.send().await?).await
    }

    pub async fn delete_own_account(
        &self,
        body: DeleteUserRequest,
    ) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::DELETE, &["user"])?.json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get_user_settings(&self) -> Result<GetUserSettingsResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "settings"])?;
        http::decode(req.send().await?).await
    }

    pub async fn update_settings(
        &self,
        body: PatchUserSettingsRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["user", "settings"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn keys(&self) -> Result<Vec<ApiKeyInfo>, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "keys"])?;
        http::decode(req.send().await?).await
    }

    pub async fn create_key(&self, body: CreateApiKeyRequest) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::POST, &["user", "keys"])?.json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn edit_api_key(
        &self,
        api_id: &str,
        body: PatchApiKeyRequest,
    ) -> Result<ApiKeyInfo, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["user", "keys", api_id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_api_key_by_name(&self, name: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["user", "keys"])?
            .json(&ApiKeyRequest {
                name: name.to_owned(),
            });
        http::decode(req.send().await?).await
    }

    pub async fn key_permissions(&self) -> Result<ApiKeyPermissionsResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["user", "keys", "permissions"])?;
        http::decode(req.send().await?).await
    }

    pub async fn revoke_key(&self, api_id: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["user", "keys", api_id, "revoke"])?;
        http::decode(req.send().await?).await
    }

    pub async fn get_ssh_keys(&self) -> Result<Vec<SshKeyInfo>, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "ssh-keys"])?;
        http::decode(req.send().await?).await
    }

    pub async fn add_user_ssh_key(
        &self,
        body: CreateSshKeyRequest,
    ) -> Result<SshKeyInfo, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["user", "ssh-keys"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_user_ssh_key(&self, ssh_key_id: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["user", "ssh-keys", ssh_key_id])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_sessions(
        &self,
        page: Option<u64>,
        per_page: Option<u64>,
    ) -> Result<Paginated<SessionInfo>, ConnectorError> {
        let mut req = self.0.request(Method::GET, &["user", "sessions"])?;
        if let Some(page) = page {
            req = req.query(&[("page", page)]);
        }
        if let Some(per_page) = per_page {
            req = req.query(&[("per_page", per_page)]);
        }
        http::decode(req.send().await?).await
    }

    pub async fn delete_session(&self, session_id: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["user", "sessions", session_id])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_requests_awaiting_my_decision(
        &self,
    ) -> Result<PendingUserDecisionsResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "requests"])?;
        http::decode(req.send().await?).await
    }

    pub async fn accept_user_invite(&self, token: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["user", "invites", "accept"])?
            .json(&InviteTokenRequest {
                token: token.to_owned(),
            });
        http::decode(req.send().await?).await
    }

    pub async fn decline_user_invite(&self, token: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["user", "invites", "decline"])?
            .json(&InviteTokenRequest {
                token: token.to_owned(),
            });
        http::decode(req.send().await?).await
    }

    pub async fn disconnect_user_linked_login_provider(
        &self,
        provider: &str,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["user", "identities", provider])?;
        http::decode(req.send().await?).await
    }

    pub async fn audit_log(&self) -> Result<Vec<AuditLogEntry>, ConnectorError> {
        let req = self.0.request(Method::GET, &["user", "audit-log"])?;
        http::decode(req.send().await?).await
    }
}
