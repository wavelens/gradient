/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::Cli;
use gradient_types::cli::*;

pub fn test_cli() -> Cli {
    Cli {
        log: LogArgs {
            level_default: "error".into(),
            ..Default::default()
        },
        server: ServerArgs {
            serve_url: "http://127.0.0.1:3000".into(),
            use_tls: false,
            base_dir: tempfile::Builder::new()
                .prefix("gradient-test-")
                .tempdir()
                .expect("create test base_dir tempdir")
                .keep(),
            ..Default::default()
        },
        build: BuildArgs {
            default_timeout_secs: 3600,
            default_max_silent_secs: 1800,
            ..Default::default()
        },
        secrets: SecretsArgs {
            crypt_file: "test-secret".into(),
            old_crypt_file: None,
            jwt_file: "test-jwt".into(),
        },
        registration: RegistrationArgs { enable: false },
        sbom: SbomArgs {
            license_api_address: "https://api.deps.dev/v3".into(),
        },
        proto: ProtoArgs {
            max_connections: std::num::NonZeroUsize::new(16).expect("non-zero"),
            discoverable: false,
            ..Default::default()
        },
        outbound: OutboundConnectionArgs {
            allowed_non_public_network_targets: vec!["127.0.0.0/8".into(), "::1/128".into()],
        },
        email: EmailArgs {
            from_name: "Gradient Test".into(),
            smtp_use_tls: false,
            ..Default::default()
        },
        ..Default::default()
    }
}
