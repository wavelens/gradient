/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::sync::OnceLock;

use crate::run::SYSTEM_PATH;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ExecAgentLocation {
    #[default]
    WorkerVmGuest,
    OnHost {
        path: String,
    },
}

impl ExecAgentLocation {
    #[expect(
        clippy::disallowed_methods,
        reason = "LISTEN_FDS and PATH come from systemd"
    )]
    pub fn current() -> &'static Self {
        static CURRENT: OnceLock<ExecAgentLocation> = OnceLock::new();
        CURRENT.get_or_init(|| {
            if std::env::var_os("LISTEN_FDS").is_none() {
                return Self::WorkerVmGuest;
            }
            Self::OnHost {
                path: std::env::var("PATH").unwrap_or_else(|_| SYSTEM_PATH.to_owned()),
            }
        })
    }

    pub fn program_path(&self) -> &str {
        match self {
            Self::WorkerVmGuest => SYSTEM_PATH,
            Self::OnHost { path } => path,
        }
    }

    pub fn is_on_host(&self) -> bool {
        matches!(self, Self::OnHost { .. })
    }
}
