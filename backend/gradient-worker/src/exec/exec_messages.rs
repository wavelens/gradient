/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_wire::messages::GuestChannelKind;
use tokio::sync::{mpsc, watch};

pub type GuestChannelReadBytesByChannelId = HashMap<u64, u64>;

pub type GuestChannelInbox = mpsc::Receiver<GuestChannelCommand>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuestChannelCommand {
    Open {
        channel_id: u64,
        kind: GuestChannelKind,
        max_unread_output_bytes: Option<u64>,
    },
    Data {
        channel_id: u64,
        data: Vec<u8>,
    },
    Resize {
        channel_id: u64,
        cols: u16,
        rows: u16,
    },
    Close {
        channel_id: u64,
    },
    CloseAll,
}

#[cfg_attr(
    all(not(feature = "exec"), not(test)),
    expect(dead_code, reason = "only exec jobs and their tests read it")
)]
pub struct ExecInbox {
    pub channels: GuestChannelInbox,
    pub channel_read_totals_watch: watch::Receiver<GuestChannelReadBytesByChannelId>,
    pub keep_vm_running: watch::Receiver<bool>,
    pub stop_at_phase_end: watch::Receiver<bool>,
}
