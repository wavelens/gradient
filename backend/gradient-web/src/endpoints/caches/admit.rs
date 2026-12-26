/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_storage::admission::UploadAdmission;
use gradient_storage::admission::{HeldPermit, ObjectKey};
use gradient_types::RuntimeConfig;
use std::sync::Arc;
use std::time::Duration;

use crate::error::{WebError, WebResult};
use crate::scope::WorkCaller;

pub(crate) async fn admit(
    config: &RuntimeConfig,
    upload_admission: &Arc<UploadAdmission>,
    sender: &WorkCaller,
    size: u64,
) -> WebResult<HeldPermit> {
    admit_within(
        upload_admission,
        &sender.sender_id(),
        size,
        rest_wait(config),
    )
    .await
}

pub(super) async fn admit_nar(
    config: &RuntimeConfig,
    upload_admission: &Arc<UploadAdmission>,
    sender: &WorkCaller,
    hash: &str,
    size: u64,
) -> WebResult<HeldPermit> {
    admit_nar_within(
        upload_admission,
        &sender.sender_id(),
        hash,
        size,
        rest_wait(config),
    )
    .await
}

fn rest_wait(config: &RuntimeConfig) -> Duration {
    Duration::from_secs(config.upload.rest_wait_secs.get())
}

async fn admit_within(
    upload_admission: &Arc<UploadAdmission>,
    uploader: &str,
    size: u64,
    wait: Duration,
) -> WebResult<HeldPermit> {
    let object = ObjectKey::Rest(uuid::Uuid::now_v7().to_string());
    admit_object(upload_admission, uploader, object, size, wait).await
}

async fn admit_nar_within(
    upload_admission: &Arc<UploadAdmission>,
    uploader: &str,
    hash: &str,
    size: u64,
    wait: Duration,
) -> WebResult<HeldPermit> {
    admit_object(
        upload_admission,
        uploader,
        ObjectKey::Nar(hash.to_owned()),
        size,
        wait,
    )
    .await
}

async fn admit_object(
    upload_admission: &Arc<UploadAdmission>,
    uploader: &str,
    object: ObjectKey,
    size: u64,
    wait: Duration,
) -> WebResult<HeldPermit> {
    upload_admission
        .admit("rest", uploader, object, size, wait)
        .await
        .ok_or(WebError::UploadBusy { retry_after: wait })
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::empty_db;
    use gradient_storage::admission::Admitted;
    use gradient_test_support::state::test_state;
    use std::time::Duration;

    #[tokio::test]
    async fn a_rest_upload_waits_for_a_permit_and_gives_up_busy() {
        let state = test_state(empty_db());
        let large = gradient_wire::messages::SMALL_UPLOAD_BYTES + 1;
        let mut held = Vec::new();
        while let Ok(permit) = admit_within(
            &state.memory.upload_admission,
            "user",
            large,
            Duration::from_millis(50),
        )
        .await
        {
            held.push(permit);
        }
        assert_eq!(held.len(), 16, "the test state admits 16 uploads");
        held.pop();
        assert!(
            admit_within(
                &state.memory.upload_admission,
                "user",
                large,
                Duration::from_secs(1)
            )
            .await
            .is_ok()
        );
    }

    #[tokio::test]
    async fn a_nar_upload_waits_for_the_upload_holding_its_path() {
        let state = test_state(empty_db());
        let hash = "a".repeat(32);
        let (holder, mut admitted) = state.memory.upload_admission.open_session("holder");
        holder.request(1, ObjectKey::Nar(hash.clone()), 1, false);
        let Some(Admitted { permit, .. }) = admitted.recv().await else {
            panic!("the holder leads the path");
        };

        let waiting = admit_nar_within(
            &state.memory.upload_admission,
            "user",
            &hash,
            1,
            Duration::from_secs(5),
        );
        tokio::pin!(waiting);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), &mut waiting)
                .await
                .is_err(),
            "the upload waits while another upload holds the path"
        );
        drop(permit);
        assert!(
            waiting.await.is_ok(),
            "This upload can gain admission at the end of the other upload."
        );
    }
}
