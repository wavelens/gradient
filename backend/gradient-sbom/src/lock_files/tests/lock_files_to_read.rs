/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::*;

#[test]
fn a_lock_file_inside_a_vendored_package_is_ignored() {
    let paths = [
        "src/Cargo.lock",
        "src/backend/Cargo.lock",
        "src/node_modules/left-pad/package-lock.json",
        "src/vendor/github.com/acme/lib/package-lock.json",
        "src/third-party.tar.gz!/pkg-1.0/yarn.lock",
        "cargoDeps/Cargo.lock",
        "cargoDeps/source-registry-0/aho-corasick-1.1.5/Cargo.lock",
        "cargoVendorDir/0a1b2c3d/ring-0.17.8/Cargo.lock",
        "npmDeps/package-lock.json",
        "npmDeps/_cacache/content-v2/sha512/ab/cd/ef!/package/yarn.lock",
        "goModules/modules.txt",
        "goModules/github.com/acme/lib/go.sum",
    ];
    assert_eq!(
        lock_files_to_read(&paths),
        [
            "src/Cargo.lock",
            "src/backend/Cargo.lock",
            "src/third-party.tar.gz!/pkg-1.0/yarn.lock",
            "cargoDeps/Cargo.lock",
            "npmDeps/package-lock.json",
            "goModules/modules.txt",
        ]
    );
}

#[test]
fn modules_txt_is_read_instead_of_go_sum() {
    assert_eq!(
        lock_files_to_read(&["src/go.sum", "src/vendor/modules.txt", "src/tool/go.sum"]),
        ["src/vendor/modules.txt", "src/tool/go.sum"]
    );
    assert_eq!(
        lock_files_to_read(&["src/go.sum", "goModules/modules.txt"]),
        ["goModules/modules.txt"]
    );
    assert_eq!(
        lock_files_to_read(&["src/docs/modules.txt", "src/go.sum"]),
        ["src/go.sum"]
    );
}
