// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::Commit;
use crate::{Client, ConnectorError, http};
use reqwest::Method;

pub struct CommitsApi<'a>(pub(crate) &'a Client);

impl CommitsApi<'_> {
    pub async fn get(&self, commit: &str) -> Result<Commit, ConnectorError> {
        let req = self.0.request(Method::GET, &["commits", commit])?;
        http::decode(req.send().await?).await
    }
}
