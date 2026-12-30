/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::input::LockFilePackage;

pub fn standard_library_package(compiler: &str) -> Option<LockFilePackage> {
    let (language, version) = compiler.split_once(' ')?;
    let (ecosystem, name, license, repository) = match language {
        "go" => (
            Some("golang"),
            "stdlib",
            "BSD-3-Clause",
            "https://github.com/golang/go",
        ),
        "rustc" => (
            None,
            "rust-std",
            "MIT OR Apache-2.0",
            "https://github.com/rust-lang/rust",
        ),
        _ => return None,
    };
    Some(LockFilePackage {
        ecosystem: ecosystem.map(str::to_owned),
        name: name.to_owned(),
        version: version.trim().to_owned(),
        license: Some(license.to_owned()),
        repository: Some(repository.to_owned()),
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_library_package_of_go_and_rust() {
        let go = standard_library_package("go 1.25.3").unwrap();
        assert_eq!(
            (
                go.ecosystem.as_deref(),
                go.name.as_str(),
                go.version.as_str()
            ),
            (Some("golang"), "stdlib", "1.25.3")
        );
        let rust = standard_library_package("rustc 1.99.1").unwrap();
        assert_eq!(
            (rust.ecosystem, rust.name.as_str(), rust.version.as_str()),
            (None, "rust-std", "1.99.1")
        );
        assert_eq!(standard_library_package("GCC 16.2.0"), None);
    }
}
