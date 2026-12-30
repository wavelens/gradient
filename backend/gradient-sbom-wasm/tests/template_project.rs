/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

#![expect(
    clippy::unwrap_used,
    reason = "test scaffolding: a fixture helper that cannot build its value should fail the test loudly"
)]

use std::fs;

use gradient_sbom::LockFileParser as _;
use gradient_sbom_wasm::{LimitedWasmLockParser, ProjectRunPermit, compile_program};

include!("../build_wasm_crate.rs");

fn build_template_project() -> PathBuf {
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let template = backend.join("../docs/examples/lock-file-reader");
    let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("lock-file-reader");
    fs::create_dir_all(folder.join("src")).unwrap();
    fs::copy(template.join("src/lib.rs"), folder.join("src/lib.rs")).unwrap();
    fs::copy(backend.join("Cargo.lock"), folder.join("Cargo.lock")).unwrap();

    let git = r#"git = "https://github.com/wavelens/gradient""#;
    let local = format!("path = {:?}", backend.join("gradient-lockfile-reader"));
    let manifest = fs::read_to_string(template.join("Cargo.toml")).unwrap();
    assert!(manifest.contains(git));
    fs::write(folder.join("Cargo.toml"), manifest.replace(git, &local)).unwrap();
    build_wasm_crate(&folder, &folder.join("target"), "release", &["--offline"])
}

#[tokio::test]
#[expect(
    clippy::disallowed_methods,
    reason = "build script inputs arrive as environment variables from Cargo"
)]
async fn the_template_project_builds_and_reads_custom_lock() {
    let program =
        env::var_os("TEMPLATE_WASM_PATH").map_or_else(build_template_project, PathBuf::from);
    let program = fs::read(program).unwrap();
    let permit = ProjectRunPermit::acquire(uuid::Uuid::nil()).await.unwrap();
    let compiled = compile_program(&program, &permit).await.unwrap();
    let read = permit.run_uploaded_program_with_cancel(move |cancel| {
        let reader = LimitedWasmLockParser::from_child_process_wasm_bytes(&compiled, cancel)?;
        assert_eq!(reader.file_names(), ["custom.lock"]);
        reader.parse("custom.lock", b"ring 0.17.8 ISC\n\ncc\nzlib 1.3")
    });
    let read = read.await.unwrap().unwrap();
    let packages: Vec<_> = read
        .packages
        .iter()
        .map(|package| {
            (
                package.name.as_str(),
                package.version.as_str(),
                package.license.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        packages,
        [("ring", "0.17.8", Some("ISC")), ("zlib", "1.3", None)]
    );
    assert_eq!(read.unread_lines, [3]);
}
