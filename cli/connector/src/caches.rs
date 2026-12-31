// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    AddMemberRequest, AddUpstreamRequest, Cache, CacheResponse, CacheRoleOwner,
    CacheSubscribersResponse, CacheUpstreamId, CachedPathPinStateChangeCount,
    ChangeMemberRoleRequest, ChunkReceived, CreateRoleRequest, CreatedEntityResponse,
    GrantCacheRequest, MAX_HASHES_PER_MISSING_REQUEST, MakeCacheRequest, MemberItem,
    MissingNarsRequest, MissingNarsResponse, NarDetail, NarStats, NarSummary, NarinfoPart,
    Paginated, PatchCacheGrantRequest, PatchCacheRequest, PatchRoleRequest, PatchUpstreamRequest,
    PendingInvitationItem, RemoveMemberRequest, RevokeInvitationRequest, RoleListResponse,
    RoleResponse, SubscriptionRequestItem, TeamGrantEntry, UpstreamCacheItem, UpstreamTestResponse,
};
use crate::http::RetrySafety;
use crate::{Client, ConnectorError, http};
use harmonia_utils_hash::Sha256;
use harmonia_utils_hash::fmt::Any;
use reqwest::multipart::{Form, Part};
use reqwest::{Method, StatusCode};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, Deserialize, Debug, Clone, Default)]
pub struct NarListQuery {
    pub hash: Option<String>,
    pub package: Option<String>,
    pub sort: Option<String>,
    pub order: Option<String>,
    pub pinned: Option<bool>,
    pub page: Option<u32>,
    pub per_page: Option<u32>,
}

pub struct CachesApi<'a>(pub(crate) &'a Client);

impl CachesApi<'_> {
    pub async fn list(&self) -> Result<Paginated<Cache>, ConnectorError> {
        let (items, total) = self.0.fetch_all_pages_and_total_count(&["caches"]).await?;
        Ok(Paginated {
            per_page: u64::try_from(items.len()).unwrap_or(u64::MAX),
            page: 1,
            total,
            items,
        })
    }

    pub async fn create(
        &self,
        body: MakeCacheRequest,
    ) -> Result<CreatedEntityResponse, ConnectorError> {
        let req = self.0.request(Method::PUT, &["caches"])?.json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn get(&self, cache: &str) -> Result<CacheResponse, ConnectorError> {
        let req = self.0.request(Method::GET, &["caches", cache])?;
        http::decode(req.send().await?).await
    }

    pub async fn update(
        &self,
        cache: &str,
        body: PatchCacheRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["caches", cache])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete(&self, cache: &str) -> Result<String, ConnectorError> {
        let req = self.0.request(Method::DELETE, &["caches", cache])?;
        http::decode(req.send().await?).await
    }

    pub async fn public_key(&self, cache: &str) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["caches", cache, "public-key"])?;
        http::decode(req.send().await?).await
    }

    pub async fn rotate_cache_signing_key(&self, cache: &str) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::POST,
                &["caches", cache, "key", "rotate"],
                None::<&()>,
            )
            .await
    }

    pub async fn upstream_caches(
        &self,
        cache: &str,
    ) -> Result<Vec<UpstreamCacheItem>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["caches", cache, "upstream-caches"])?;
        http::decode(req.send().await?).await
    }

    pub async fn add_upstream_cache(
        &self,
        cache: &str,
        body: AddUpstreamRequest,
    ) -> Result<CacheUpstreamId, ConnectorError> {
        let req = self
            .0
            .request(Method::PUT, &["caches", cache, "upstream-caches"])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn update_upstream_cache(
        &self,
        cache: &str,
        id: &str,
        body: PatchUpstreamRequest,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::PATCH, &["caches", cache, "upstream-caches", id])?
            .json(&body);
        http::decode(req.send().await?).await
    }

    pub async fn delete_upstream_cache(
        &self,
        cache: &str,
        id: &str,
    ) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["caches", cache, "upstream-caches", id])?;
        http::decode(req.send().await?).await
    }

    pub async fn test_upstream_cache(
        &self,
        cache: &str,
        id: &str,
    ) -> Result<UpstreamTestResponse, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::POST,
                &["caches", cache, "upstream-caches", id, "test"],
                None::<&()>,
            )
            .await
    }

    pub async fn activate_cache(&self, cache: &str) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::POST, &["caches", cache, "active"], None::<&()>)
            .await
    }

    pub async fn deactivate_cache(&self, cache: &str) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::DELETE, &["caches", cache, "active"], None::<&()>)
            .await
    }

    pub async fn make_cache_public(&self, cache: &str) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::POST, &["caches", cache, "public"], None::<&()>)
            .await
    }

    pub async fn make_cache_private(&self, cache: &str) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::DELETE, &["caches", cache, "public"], None::<&()>)
            .await
    }

    pub async fn list_members(&self, cache: &str) -> Result<Vec<MemberItem>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "members"], None::<&()>)
            .await
    }

    pub async fn invite_cache_member(
        &self,
        cache: &str,
        body: AddMemberRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::POST, &["caches", cache, "members"], Some(&body))
            .await
    }

    pub async fn update_cache_member_role(
        &self,
        cache: &str,
        body: ChangeMemberRoleRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::PATCH, &["caches", cache, "members"], Some(&body))
            .await
    }

    pub async fn delete_cache_member(
        &self,
        cache: &str,
        body: RemoveMemberRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::DELETE, &["caches", cache, "members"], Some(&body))
            .await
    }

    pub async fn list_pending_invitations(
        &self,
        cache: &str,
    ) -> Result<Vec<PendingInvitationItem>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "invitations"], None::<&()>)
            .await
    }

    pub async fn revoke_pending_invitation(
        &self,
        cache: &str,
        body: RevokeInvitationRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::DELETE,
                &["caches", cache, "invitations"],
                Some(&body),
            )
            .await
    }

    pub async fn list_roles_and_available_permissions(
        &self,
        cache: &str,
    ) -> Result<RoleListResponse<CacheRoleOwner>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "roles"], None::<&()>)
            .await
    }

    pub async fn fetch_cache_role(
        &self,
        cache: &str,
        role: &str,
    ) -> Result<RoleResponse<CacheRoleOwner>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "roles", role], None::<&()>)
            .await
    }

    pub async fn create_custom_role(
        &self,
        cache: &str,
        body: CreateRoleRequest,
    ) -> Result<RoleResponse<CacheRoleOwner>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::POST, &["caches", cache, "roles"], Some(&body))
            .await
    }

    pub async fn update_custom_role(
        &self,
        cache: &str,
        role: &str,
        body: PatchRoleRequest,
    ) -> Result<RoleResponse<CacheRoleOwner>, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::PATCH,
                &["caches", cache, "roles", role],
                Some(&body),
            )
            .await
    }

    pub async fn delete_custom_role(
        &self,
        cache: &str,
        role: &str,
    ) -> Result<bool, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::DELETE,
                &["caches", cache, "roles", role],
                None::<&()>,
            )
            .await
    }

    pub async fn list_teams_granted_access_to_cache(
        &self,
        cache: &str,
    ) -> Result<Vec<TeamGrantEntry>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "teams"], None::<&()>)
            .await
    }

    pub async fn grant_team_access_to_cache(
        &self,
        cache: &str,
        body: GrantCacheRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(Method::POST, &["caches", cache, "teams"], Some(&body))
            .await
    }

    pub async fn update_cache_team_grant_role(
        &self,
        cache: &str,
        team: &str,
        body: PatchCacheGrantRequest,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::PATCH,
                &["caches", cache, "teams", team],
                Some(&body),
            )
            .await
    }

    pub async fn remove_team_grant(
        &self,
        cache: &str,
        team: &str,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::DELETE,
                &["caches", cache, "teams", team],
                None::<&()>,
            )
            .await
    }

    pub async fn list_projects_subscribed_to_cache(
        &self,
        cache: &str,
    ) -> Result<CacheSubscribersResponse, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["caches", cache, "subscribers"], None::<&()>)
            .await
    }

    pub async fn list_subscription_requests(
        &self,
        cache: &str,
    ) -> Result<Vec<SubscriptionRequestItem>, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::GET,
                &["caches", cache, "subscription-requests"],
                None::<&()>,
            )
            .await
    }

    pub async fn approve_subscription_request(
        &self,
        cache: &str,
        project: &str,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::POST,
                &["caches", cache, "subscription-requests", project],
                None::<&()>,
            )
            .await
    }

    pub async fn deny_subscription_request(
        &self,
        cache: &str,
        project: &str,
    ) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::DELETE,
                &["caches", cache, "subscription-requests", project],
                None::<&()>,
            )
            .await
    }

    pub async fn nars_list(
        &self,
        cache: &str,
        q: NarListQuery,
    ) -> Result<Paginated<NarSummary>, ConnectorError> {
        let mut qs: Vec<(&str, String)> = Vec::new();
        if let Some(v) = q.hash {
            qs.push(("hash", v));
        }
        if let Some(v) = q.package {
            qs.push(("package", v));
        }
        if let Some(v) = q.sort {
            qs.push(("sort", v));
        }
        if let Some(v) = q.order {
            qs.push(("order", v));
        }
        if let Some(v) = q.pinned {
            qs.push(("pinned", v.to_string()));
        }
        if let Some(v) = q.page {
            qs.push(("page", v.to_string()));
        }
        if let Some(v) = q.per_page {
            qs.push(("per_page", v.to_string()));
        }
        let req = self
            .0
            .request(Method::GET, &["caches", cache, "nars"])?
            .query(&qs);
        http::decode(req.send().await?).await
    }

    pub async fn nar_show(&self, cache: &str, hash: &str) -> Result<NarDetail, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["caches", cache, "nars", hash])?;
        http::decode(req.send().await?).await
    }

    pub async fn nar_pin(
        &self,
        cache: &str,
        hash: &str,
        include_referenced_paths: bool,
    ) -> Result<CachedPathPinStateChangeCount, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["caches", cache, "nars", hash, "pin"])?
            .query(&[("include_referenced_paths", include_referenced_paths)]);
        http::decode(req.send().await?).await
    }

    pub async fn nar_unpin_with_include_referenced_paths(
        &self,
        cache: &str,
        hash: &str,
        include_referenced_paths: bool,
    ) -> Result<CachedPathPinStateChangeCount, ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["caches", cache, "nars", hash, "pin"])?
            .query(&[("include_referenced_paths", include_referenced_paths)]);
        http::decode(req.send().await?).await
    }

    pub async fn nars_stats(&self, cache: &str) -> Result<NarStats, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["caches", cache, "nars", "stats"])?;
        http::decode(req.send().await?).await
    }

    pub async fn find_missing_nars(
        &self,
        cache: &str,
        hashes: &[String],
    ) -> Result<MissingNarsResponse, ConnectorError> {
        let mut merged = MissingNarsResponse {
            missing: Vec::new(),
            accepts_parallel_chunks: true,
        };
        for hashes in hashes.chunks(MAX_HASHES_PER_MISSING_REQUEST) {
            let req = self
                .0
                .request(Method::POST, &["caches", cache, "nars", "missing"])?
                .json(&MissingNarsRequest {
                    hashes: hashes.to_vec(),
                });
            let response = req.send().await?;
            self.0.record_received_response();
            let response: MissingNarsResponse = http::decode(response).await?;
            merged.missing.extend(response.missing);
            merged.accepts_parallel_chunks &= response.accepts_parallel_chunks;
        }
        Ok(merged)
    }

    pub async fn nar_upload_with_narinfo(
        &self,
        cache: &str,
        narinfo: &NarinfoPart,
        nar: bytes::Bytes,
    ) -> Result<(), ConnectorError> {
        let narinfo = serde_json::to_string(narinfo).map_err(http::io_error)?;
        let timer = self.0.upload_no_progress_timer();
        let body = http::send_upload(self.0, &timer, RetrySafety::Idempotent, || {
            let nar_body = timer.request_body_stream_from_bytes_recording_progress(nar.clone());
            let form = Form::new()
                .text("narinfo", narinfo.clone())
                .part("nar", Part::stream_with_length(nar_body, nar.len() as u64));
            Ok(self
                .0
                .authenticated_request_without_time_limit(Method::POST, &["caches", cache, "nars"])?
                .multipart(form))
        })
        .await?;
        let _: serde_json::Value = http::decode_body(StatusCode::OK, &body)?;
        Ok(())
    }

    /// Send chunks with the same `client_upload_id` in any order and concurrently. The returned
    /// byte count is authoritative when the shared value is absent. Callers set the next offset to
    /// that value and resend when the value did not advance.
    pub async fn nar_upload_chunk(
        &self,
        cache: &str,
        store_hash: &str,
        client_upload_id: Option<Uuid>,
        offset: u64,
        chunk: bytes::Bytes,
    ) -> Result<u64, ConnectorError> {
        let timer = self.0.upload_no_progress_timer();
        let body = http::send_upload(self.0, &timer, RetrySafety::Idempotent, || {
            Ok(self
                .0
                .authenticated_request_without_time_limit(
                    Method::PUT,
                    &["caches", cache, "nars", store_hash, "chunk"],
                )?
                .query(&[("offset", offset)])
                .query(&[("client_upload_id", client_upload_id)])
                .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
                .header(reqwest::header::CONTENT_LENGTH, chunk.len())
                .body(timer.request_body_stream_from_bytes_recording_progress(chunk.clone())))
        })
        .await?;
        let received: ChunkReceived = http::decode_body(StatusCode::OK, &body)?;
        Ok(received.received)
    }

    pub async fn nar_upload_verify(
        &self,
        cache: &str,
        store_hash: &str,
        client_upload_id: Uuid,
        narinfo: &NarinfoPart,
    ) -> Result<(), ConnectorError> {
        let timer = self.0.upload_no_progress_timer();
        http::send_upload(self.0, &timer, RetrySafety::Idempotent, || {
            Ok(self
                .0
                .authenticated_request_without_time_limit(
                    Method::POST,
                    &["caches", cache, "nars", store_hash, "verify"],
                )?
                .query(&[("client_upload_id", client_upload_id)])
                .json(narinfo))
        })
        .await?;
        Ok(())
    }

    /// A lost response can lead to a second finalize request. That request can report the result of
    /// the first. A 400 can mean the server already deleted the chunks. The upload can count as
    /// successful in that case only if the hash of the NAR in the cache is the same.
    pub async fn nar_upload_finalize(
        &self,
        cache: &str,
        store_hash: &str,
        client_upload_id: Option<Uuid>,
        narinfo: &NarinfoPart,
    ) -> Result<(), ConnectorError> {
        let timer = self.0.upload_no_progress_timer();
        let mut safety = RetrySafety::RetryWhenUnprocessed;
        let mut attempt = 1;
        loop {
            let request = self
                .0
                .authenticated_request_without_time_limit(
                    Method::POST,
                    &["caches", cache, "nars", store_hash, "finalize"],
                )?
                .query(&[("client_upload_id", client_upload_id)])
                .json(narinfo);
            let Err(mut error) = http::send_upload_once(self.0, &timer, request).await else {
                return Ok(());
            };
            if error.may_still_run_on_server() {
                safety = RetrySafety::Idempotent;
            }
            if safety == RetrySafety::Idempotent && error.has_status(StatusCode::BAD_REQUEST) {
                error = match self
                    .nar_hash_matches(cache, store_hash, &narinfo.nar_hash)
                    .await
                {
                    Ok(true) => return Ok(()),
                    Ok(false) => ConnectorError::UploadOutcomeUnknown {
                        store_path: narinfo.store_path.clone(),
                    },
                    Err(error) => error,
                };
            }
            let Some(pause) = http::upload_retry_delay(self.0, &error, attempt, safety) else {
                return Err(error);
            };
            tokio::time::sleep(pause).await;
            attempt += 1;
        }
    }

    async fn nar_hash_matches(
        &self,
        cache: &str,
        store_hash: &str,
        nar_hash: &str,
    ) -> Result<bool, ConnectorError> {
        let request = self
            .0
            .request(Method::GET, &["caches", cache, "nars", store_hash])?;
        let cached: serde_json::Value = match http::decode(request.send().await?).await {
            Err(error) if error.has_status(StatusCode::NOT_FOUND) => return Ok(false),
            cached => cached?,
        };
        let sha256 = |hash: &str| Some(hash.parse::<Any<Sha256>>().ok()?.into_hash());
        let cached = cached["nar_hash"].as_str().and_then(sha256);
        Ok(cached.is_some() && cached == sha256(nar_hash))
    }

    pub async fn nar_delete(&self, cache: &str, hash: &str) -> Result<(), ConnectorError> {
        let req = self
            .0
            .request(Method::DELETE, &["caches", cache, "nars", hash])?;
        http::check_success(req.send().await?).await?;
        Ok(())
    }
}
