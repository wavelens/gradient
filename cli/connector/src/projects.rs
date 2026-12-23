// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    AddMemberRequest, AddNixChannelRequest, CacheSubscriptionItem, ChangeMemberRoleRequest,
    CreateProjectResponse, CreateProjectSshKeyRequest, CreateRoleRequest, GrantProjectRequest,
    MakeProjectRequest, MemberItem, Paginated, PatchProjectGrantRequest,
    PatchProjectNixChannelRequest, PatchProjectRequest, PatchRoleRequest, PendingInvitationItem,
    PersonWithAccessToProjectOrCache, ProjectNixChannelSummary, ProjectReadinessResponse,
    ProjectResponse, ProjectRoleOwner, ProjectSecretSummary, ProjectSshKey, ProjectSummary,
    PutProjectSecretRequest, RemoveMemberRequest, RevokeInvitationRequest, RoleResponse,
    SopsRecipientResponse, SubscribeCacheRequest, TeamGrantEntry,
};
use crate::{Client, ConnectorError, http};
use reqwest::Method;

pub struct ProjectsApi<'a>(pub(crate) &'a Client);

impl ProjectsApi<'_> {
    pub async fn list(&self) -> Result<Paginated<ProjectSummary>, ConnectorError> {
        let (items, total) = self
            .0
            .fetch_all_pages_and_total_count(&["projects"])
            .await?;
        Ok(Paginated {
            per_page: u64::try_from(items.len()).unwrap_or(u64::MAX),
            page: 1,
            total,
            items,
        })
    }

    pub async fn available(&self, name: &str) -> Result<bool, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", "available"])?
            .query(&[("name", name)]);
        http::decode(req.send().await?).await
    }

    pub async fn create(
        &self,
        body: MakeProjectRequest,
    ) -> Result<CreateProjectResponse, ConnectorError> {
        let req = self.0.request(Method::PUT, &["projects"])?.json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get(&self, project: &str) -> Result<ProjectResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["projects", project])?;
        http::decode(req.send().await?).await
    }

    pub async fn update(
        &self,
        project: &str,
        body: PatchProjectRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete(&self, project: &str) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::DELETE, &["projects", project])?;
        http::decode(req.send().await?).await
    }

    pub async fn users(&self, project: &str) -> Result<Vec<MemberItem>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "users"])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_project_access(
        &self,
        project: &str,
    ) -> Result<Vec<PersonWithAccessToProjectOrCache>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "access"])?;
        http::decode(req.send().await?).await
    }

    pub async fn add_user(
        &self,
        project: &str,
        body: AddMemberRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "users"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn update_user(
        &self,
        project: &str,
        body: ChangeMemberRoleRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project, "users"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn remove_user(
        &self,
        project: &str,
        body: RemoveMemberRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "users"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn roles(
        &self,
        project: &str,
    ) -> Result<Vec<RoleResponse<ProjectRoleOwner>>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "roles"])?;
        http::decode(req.send().await?).await
    }

    pub async fn create_role(
        &self,
        project: &str,
        body: CreateRoleRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "roles"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get_role(
        &self,
        project: &str,
        role_id: &str,
    ) -> Result<RoleResponse<ProjectRoleOwner>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "roles", role_id])?;
        http::decode(req.send().await?).await
    }

    pub async fn update_role(
        &self,
        project: &str,
        role_id: &str,
        body: PatchRoleRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project, "roles", role_id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_role(
        &self,
        project: &str,
        role_id: &str,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "roles", role_id])?;
        http::decode(req.send().await?).await
    }

    pub async fn ssh_key(&self, project: &str) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::GET, &["projects", project, "ssh"])?;
        http::decode(req.send().await?).await
    }

    pub async fn regenerate_ssh(&self, project: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "ssh"])?;
        http::decode(req.send().await?).await
    }

    pub async fn login_ssh_keys(
        &self,
        project: &str,
    ) -> Result<Vec<ProjectSshKey>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "ssh-keys"])?;
        http::decode(req.send().await?).await
    }

    pub async fn add_login_ssh_key(
        &self,
        project: &str,
        body: CreateProjectSshKeyRequest,
    ) -> Result<ProjectSshKey, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "ssh-keys"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_login_ssh_key(
        &self,
        project: &str,
        ssh_key_id: &str,
    ) -> Result<String, ConnectorError> {
        let req = self.0.request(
            Method::DELETE,
            &["projects", project, "ssh-keys", ssh_key_id],
        )?;
        http::decode(req.send().await?).await
    }

    pub async fn subscriptions(
        &self,
        project: &str,
    ) -> Result<Vec<CacheSubscriptionItem>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "subscribe"])?;
        http::decode(req.send().await?).await
    }

    pub async fn subscribe(
        &self,
        project: &str,
        cache: &str,
        body: SubscribeCacheRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "subscribe", cache])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get_project_readiness(
        &self,
        project: &str,
    ) -> Result<ProjectReadinessResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "readiness"])?;
        http::decode(req.send().await?).await
    }

    pub async fn unsubscribe(&self, project: &str, cache: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "subscribe", cache])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_secret_summaries(
        &self,
        project: &str,
    ) -> Result<Vec<ProjectSecretSummary>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "secrets"])?;
        http::decode(req.send().await?).await
    }

    pub async fn get_project_secret_summary(
        &self,
        project: &str,
        name: &str,
    ) -> Result<ProjectSecretSummary, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "secrets", name])?;
        http::decode(req.send().await?).await
    }

    pub async fn put_project_secret(
        &self,
        project: &str,
        name: &str,
        body: PutProjectSecretRequest,
    ) -> Result<ProjectSecretSummary, ConnectorError> {
        let req = self
            .0
            .request(Method::PUT, &["projects", project, "secrets", name])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_project_secret(
        &self,
        project: &str,
        name: &str,
    ) -> Result<bool, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "secrets", name])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_project_nix_channels(
        &self,
        project: &str,
    ) -> Result<Vec<ProjectNixChannelSummary>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "nix-channels"])?;
        http::decode(req.send().await?).await
    }

    pub async fn add_project_nix_channel(
        &self,
        project: &str,
        body: AddNixChannelRequest,
    ) -> Result<ProjectNixChannelSummary, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "nix-channels"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn update_project_nix_channel_url(
        &self,
        project: &str,
        name: &str,
        body: PatchProjectNixChannelRequest,
    ) -> Result<ProjectNixChannelSummary, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project, "nix-channels", name])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_project_nix_channel(
        &self,
        project: &str,
        name: &str,
    ) -> Result<bool, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "nix-channels", name])?;
        http::decode(req.send().await?).await
    }

    pub async fn get_project_sops_recipient(
        &self,
        project: &str,
    ) -> Result<SopsRecipientResponse, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "sops-recipient"])?;
        http::decode(req.send().await?).await
    }

    pub async fn make_project_public(&self, project: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "public"])?;
        http::decode(req.send().await?).await
    }

    pub async fn make_project_private(&self, project: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "public"])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_project_team_grants(
        &self,
        project: &str,
    ) -> Result<Vec<TeamGrantEntry>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "teams"])?;
        http::decode(req.send().await?).await
    }

    pub async fn grant_team_access_to_project(
        &self,
        project: &str,
        body: GrantProjectRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["projects", project, "teams"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn update_project_team_grant(
        &self,
        project: &str,
        team: &str,
        body: PatchProjectGrantRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["projects", project, "teams", team])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn remove_project_team_grant(
        &self,
        project: &str,
        team: &str,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "teams", team])?;
        http::decode(req.send().await?).await
    }

    pub async fn list_pending_project_invitations(
        &self,
        project: &str,
    ) -> Result<Vec<PendingInvitationItem>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["projects", project, "invitations"])?;
        http::decode(req.send().await?).await
    }

    pub async fn revoke_project_invitation(
        &self,
        project: &str,
        body: RevokeInvitationRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["projects", project, "invitations"])?
            .json(&body);
        http::decode(req.send().await?).await
    }
}
