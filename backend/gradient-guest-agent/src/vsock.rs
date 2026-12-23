/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use tokio_vsock::{VMADDR_CID_HOST, VsockListener, VsockStream};

pub(crate) async fn accept_host_connection(
    listener: &VsockListener,
) -> std::io::Result<VsockStream> {
    loop {
        let (stream, peer) = listener.accept().await?;
        if peer.cid() == VMADDR_CID_HOST {
            return Ok(stream);
        }
        tracing::warn!(%peer, "closed a vsock connection that does not come from the host");
    }
}
