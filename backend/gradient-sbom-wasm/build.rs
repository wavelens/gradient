/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

include!("build_wasm_crate.rs");

#[expect(
    clippy::disallowed_methods,
    reason = "build script inputs arrive as environment variables from Cargo"
)]
fn main() {
    println!("cargo:rerun-if-changed=build_wasm_crate.rs");
    println!("cargo:rerun-if-env-changed=GRADIENT_WASM_PATH");
    let program =
        env::var_os("GRADIENT_WASM_PATH").map_or_else(build_server_readers, PathBuf::from);
    println!("cargo:rerun-if-changed={}", program.display());
    println!(
        "cargo:rustc-env=BUILTIN_READERS_WASM_PATH={}",
        program.display()
    );
}

#[expect(
    clippy::disallowed_methods,
    reason = "build script inputs arrive as environment variables from Cargo"
)]
fn build_server_readers() -> PathBuf {
    let own_folder = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = own_folder.parent().unwrap_or(own_folder);
    for path in [
        "Cargo.lock",
        "Cargo.toml",
        "gradient-default-lock-file-readers/src",
        "gradient-default-lock-file-readers/Cargo.toml",
        "gradient-lockfile-reader",
    ] {
        println!("cargo:rerun-if-changed={}", workspace.join(path).display());
    }
    build_wasm_crate(
        &workspace.join("gradient-default-lock-file-readers"),
        &PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default()),
        "wasm-small",
        &["--locked"],
    )
}
