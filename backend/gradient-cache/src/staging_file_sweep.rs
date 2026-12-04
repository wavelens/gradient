/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Context as _;
use gradient_storage::PartialStore;
use gradient_types::RuntimeConfig;
use gradient_util::supervision::{Pass, PassError};
use std::sync::Arc;
use std::time::Duration;
use tracing::debug;

const SOURCE_UPLOAD_PARTIAL_DIR: &str = "source-upload-partial";

pub(crate) struct StagingFileSweep {
    pub(crate) config: Arc<RuntimeConfig>,
    pub(crate) period: Duration,
}

impl Pass for StagingFileSweep {
    const NAME: &'static str = "staging-file-sweep";
    const BUDGET: Duration = Duration::from_secs(600);

    fn period(&self) -> Duration {
        self.period
    }

    async fn run(&self) -> Result<(), PassError> {
        let ttl = Duration::from_secs(self.config.nar.partial_ttl_secs);
        let server = &self.config.server;
        for root in [server.nar_partial_dir(), server.nar_upload_partial_dir()] {
            let removed = PartialStore::new(&root)?
                .gc(ttl)
                .await
                .with_context(|| format!("sweep staging files under {}", root.display()))?;
            debug!(removed, root = %root.display(), "staging file sweep complete");
        }
        let legacy = server.base_dir.join(SOURCE_UPLOAD_PARTIAL_DIR);
        if let Err(e) = tokio::fs::remove_dir_all(&legacy).await
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(anyhow::Error::from(e)
                .context(format!("delete the unused directory {}", legacy.display()))
                .into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sweep_deletes_expired_staging_files_of_this_instance() {
        let base = tempfile::tempdir().unwrap();
        let base_dir = base.path().to_path_buf();
        let state = crate::test_support::test_server_state(
            gradient_storage::NarStore::local(base.path()).unwrap(),
            gradient_fixtures::mock::empty_db(),
            move |config| {
                config.server.base_dir = base_dir;
                config.nar.partial_ttl_secs = 60;
            },
        );
        let staging = PartialStore::new(state.config.server.nar_upload_partial_dir()).unwrap();
        let fresh = PartialStore::new(state.config.server.nar_partial_dir()).unwrap();
        staging
            .append("cache/oneshot", "t", 0, b"bytes")
            .await
            .unwrap();
        fresh.append("worker/nar", "t", 0, b"bytes").await.unwrap();
        std::fs::File::options()
            .write(true)
            .open(staging.path("cache/oneshot"))
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(120))
            .unwrap();

        let legacy = state.config.server.base_dir.join(SOURCE_UPLOAD_PARTIAL_DIR);
        std::fs::create_dir_all(legacy.join("cache")).unwrap();
        std::fs::write(legacy.join("cache/upload.partial"), b"bytes").unwrap();

        StagingFileSweep {
            config: Arc::clone(&state.config),
            period: Duration::from_secs(60),
        }
        .run()
        .await
        .unwrap();

        assert_eq!(
            (
                staging.staged_len("cache/oneshot").await,
                fresh.staged_len("worker/nar").await,
                legacy.exists(),
            ),
            (0, 5, false)
        );
    }
}
