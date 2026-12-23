// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::ServerConfig;
use crate::{Client, ConnectorError, http};

pub struct ServerApi<'a>(pub(crate) &'a Client);

impl ServerApi<'_> {
    pub async fn get_config(&self) -> Result<ServerConfig, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(reqwest::Method::GET, &["config"])?;
        http::decode(req.send().await?).await
    }
}
