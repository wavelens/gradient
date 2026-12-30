/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

const WASM_TARGET: &str = "wasm32-unknown-unknown";

#[expect(
    clippy::disallowed_methods,
    reason = "build script inputs arrive as environment variables from Cargo"
)]
fn build_wasm_crate(folder: &Path, target_folder: &Path, profile: &str, options: &[&str]) -> PathBuf {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command
        .args(["build", "--lib", "--target", WASM_TARGET, "--profile", profile])
        .args(options)
        .arg("--target-dir")
        .arg(target_folder)
        .current_dir(folder);
    for (name, _) in env::vars_os() {
        let is_for_the_server = name.to_str().is_some_and(|name| {
            name.starts_with("CARGO_PROFILE_")
                || name.starts_with("CARGO_CFG_")
                || matches!(
                    name,
                    "CARGO_BUILD_TARGET"
                        | "CARGO_ENCODED_RUSTFLAGS"
                        | "RUSTFLAGS"
                        | "RUSTC_WORKSPACE_WRAPPER"
                )
        });
        if is_for_the_server {
            command.env_remove(name);
        }
    }
    let status = command.status();
    let is_built = status.as_ref().is_ok_and(|status| status.success());
    assert!(is_built, "cargo build in {} failed: {status:?}", folder.display());

    let folder_name = folder.file_name().and_then(|name| name.to_str());
    let program = folder_name.unwrap_or_default().replace('-', "_") + ".wasm";
    target_folder.join(WASM_TARGET).join(profile).join(program)
}
