/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::path::{Path, PathBuf};
use std::{fs, io};

use sha2::{Digest, Sha256};

fn main() -> io::Result<()> {
    let own_folder = Path::new(env!("CARGO_MANIFEST_DIR"));
    let workspace = own_folder.parent().unwrap_or(own_folder);
    let mut files = Vec::new();
    for folder in ["gradient-sbom/src", "gradient-db/src/sbom"] {
        println!(
            "cargo:rerun-if-changed={}",
            workspace.join(folder).display()
        );
        collect_file_paths(&workspace.join(folder), &mut files)?;
    }
    files.sort();
    let mut rules = Sha256::new();
    for file in files {
        let path = file.strip_prefix(workspace).unwrap_or(&file);
        let content = fs::read(&file)?;
        rules.update(path.to_string_lossy().as_bytes());
        rules.update([0]);
        rules.update((content.len() as u64).to_le_bytes());
        rules.update(content);
    }
    println!(
        "cargo:rustc-env=BUILTIN_SBOM_RULES_HASH={}",
        hex::encode(rules.finalize())
    );
    Ok(())
}

fn collect_file_paths(folder: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_file_paths(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}
