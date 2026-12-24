/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::{
    DecodedRequest, decode_jwt, reject_job_token_without_project_credentials_or_privileged_actions,
};
use crate::error::WebResult;
use crate::ip_allowlist::is_allowed as ip_allowed;
use crate::refusal::SharedRefusal;
use axum::http::{HeaderMap, Method};
use base64::Engine;
use gradient_db::WebDb;
use gradient_db::lookup::by_id;
use gradient_types::*;
use gradient_util::debounce::Debounce;
use std::net::IpAddr;
use uuid::Uuid;

pub(crate) async fn try_authenticate_basic(
    db: &WebDb,
    jwt_secret: &SecretString,
    last_used_stamps: &Debounce<Uuid>,
    headers: &HeaderMap,
    client_ip: IpAddr,
) -> WebResult<Option<(Option<MUser>, DecodedRequest)>> {
    let Some(auth) = headers.get(axum::http::header::AUTHORIZATION) else {
        return Ok(None);
    };
    let Ok(val) = auth.to_str() else {
        return Ok(None);
    };
    let Some(encoded) = val.strip_prefix("Basic ") else {
        return Ok(None);
    };
    let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded) else {
        return Ok(None);
    };
    let Ok(creds) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    let Some(password) = creds.split_once(':').map(|(_, p)| p.to_string()) else {
        return Ok(None);
    };
    let Ok(decoded) = decode_jwt(db, jwt_secret, last_used_stamps, password).await else {
        return Ok(None);
    };
    if reject_job_token_without_project_credentials_or_privileged_actions(&decoded).is_err() {
        return Ok(None);
    }
    if let Some(ctx) = decoded.api_key_context()
        && !ip_allowed(client_ip, &ctx.allowed_ips)
    {
        return Err(SharedRefusal::SourceIpNotAllowed.into());
    }
    let Some(user_id) = decoded.user_id() else {
        return Ok(Some((None, decoded)));
    };
    Ok(by_id::<EUser, _>(db, user_id)
        .await?
        .filter(|user| user.active)
        .map(|user| {
            let user = decoded.user_with_superuser_allowed_for_credential(user, &Method::GET);
            (Some(user), decoded)
        }))
}
