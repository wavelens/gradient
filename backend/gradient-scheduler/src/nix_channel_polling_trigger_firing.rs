/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_db::channel_trigger_versions::{
    get_channel_versions_for_trigger, upsert_channel_versions,
};
use gradient_db::lookup::by_id;
use gradient_entity::task_trigger as ept;
use gradient_sources::BranchHead;
use gradient_types::nix_channel::nix_channel_tarball_url;
use gradient_types::triggers::TriggerConfig;
use gradient_types::*;
use gradient_util::http::HttpClientForUserSuppliedUrls;
use reqwest::header::{ETAG, HeaderName, LAST_MODIFIED};
use tracing::{debug, warn};

use super::Scheduler;
use super::trigger_firing::{HEAD_RESOLVE_BUDGET, apply_to_task};
use gradient_ci::ApplyOutcome;

pub(crate) async fn poll_channels_and_start_evaluation(
    scheduler: &Scheduler,
    trig: &ept::Model,
    task: &MTask,
    cfg: &TriggerConfig,
    head: BranchHead,
) {
    let db = &scheduler.db.worker_db;
    let loaded = async {
        let project = by_id::<EProject, _>(db, task.project).await?;
        let channels = gradient_db::project_nix_channels::list(db, task.project).await?;
        let stored = get_channel_versions_for_trigger(db, trig.id).await?;
        Ok::<_, sea_orm::DbErr>((project, channels, stored))
    };
    let (project, channels, stored) = match loaded.await {
        Ok(loaded) => loaded,
        Err(error) => {
            warn!(%error, trigger_id = %trig.id, "failed to load the Nix channels of the trigger");
            return;
        }
    };
    if !project.is_some_and(|project| project.enable_nix_channels) {
        return;
    }

    let http = &scheduler.db.user_supplied_url_http_client;
    let observed: Vec<MChannelTriggerVersion> =
        futures::future::join_all(channels.iter().map(|channel| async move {
            match tokio::time::timeout(
                HEAD_RESOLVE_BUDGET,
                fetch_channel_version(http, trig.id, channel),
            )
            .await
            {
                Ok(Ok(version)) => Some(version),
                Ok(Err(error)) => {
                    warn!(error = %format!("{error:#}"), trigger_id = %trig.id, channel = %channel.name, "Nix channel request failed");
                    None
                }
                Err(_) => {
                    warn!(trigger_id = %trig.id, channel = %channel.name, "Nix channel request timed out");
                    None
                }
            }
        }))
        .await
        .into_iter()
        .flatten()
        .collect();

    if any_channel_advanced(&stored, &observed)
        && !matches!(
            apply_to_task(scheduler, trig, task, cfg, head).await,
            Some(ApplyOutcome::Created { .. })
        )
    {
        debug!(task = %task.name, trigger_id = %trig.id, "Nix channel versions stay unstored until an evaluation starts");
        return;
    }
    if let Err(error) = upsert_channel_versions(db, observed).await {
        warn!(%error, trigger_id = %trig.id, "failed to store the observed Nix channel versions");
    }
}

fn any_channel_advanced(
    stored: &[MChannelTriggerVersion],
    observed: &[MChannelTriggerVersion],
) -> bool {
    observed.iter().any(|now| {
        stored
            .iter()
            .any(|before| before.channel == now.channel && before != now)
    })
}

async fn fetch_channel_version(
    http: &HttpClientForUserSuppliedUrls,
    trigger: TaskTriggerId,
    channel: &MProjectNixChannel,
) -> anyhow::Result<MChannelTriggerVersion> {
    let response = http
        .head_request_builder_with_allowlisted_redirects(&nix_channel_tarball_url(&channel.url))?
        .send()
        .await?
        .error_for_status()?;
    let header = |name: HeaderName| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned)
    };
    Ok(MChannelTriggerVersion {
        trigger,
        channel: channel.id,
        final_url: response.url().to_string(),
        tarball_etag: header(ETAG),
        last_modified_header: header(LAST_MODIFIED),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn version(
        channel: ProjectNixChannelId,
        final_url: &str,
        etag: &str,
    ) -> MChannelTriggerVersion {
        MChannelTriggerVersion {
            trigger: TaskTriggerId::nil(),
            channel,
            final_url: final_url.to_owned(),
            tarball_etag: Some(etag.to_owned()),
            last_modified_header: None,
        }
    }

    #[test]
    fn only_a_changed_version_of_a_stored_channel_counts_as_advanced() {
        let (a, b) = (ProjectNixChannelId::now_v7(), ProjectNixChannelId::now_v7());
        let stored = [version(a, "https://c/1", "x")];

        assert!(!any_channel_advanced(
            &stored,
            &[version(a, "https://c/1", "x")]
        ));
        assert!(!any_channel_advanced(
            &stored,
            &[version(b, "https://c/9", "y")]
        ));
        assert!(!any_channel_advanced(
            &[],
            &[version(a, "https://c/1", "x")]
        ));
        assert!(any_channel_advanced(
            &stored,
            &[version(a, "https://c/2", "x")]
        ));
        assert!(any_channel_advanced(
            &stored,
            &[version(a, "https://c/1", "y")]
        ));
    }
}
