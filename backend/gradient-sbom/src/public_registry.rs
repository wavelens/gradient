/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use url::Url;

use crate::LockFilePackage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PublicRegistry {
    CratesIo,
    Npm,
    Pypi,
}

impl PublicRegistry {
    pub fn of_package(package: &LockFilePackage) -> Option<Self> {
        let source = package.source.as_deref()?;
        let (registry, hosts): (Self, &[&str]) = match package.ecosystem.as_deref()? {
            "cargo" if source.ends_with("https://github.com/rust-lang/crates.io-index") => {
                return Some(Self::CratesIo);
            }
            "cargo" => (Self::CratesIo, &["index.crates.io"]),
            "npm" => (Self::Npm, &["registry.npmjs.org", "registry.yarnpkg.com"]),
            "pypi" => (Self::Pypi, &["pypi.org", "files.pythonhosted.org"]),
            _ => return None,
        };
        let address = source.split_once('+').map_or(source, |(_, rest)| rest);
        let address = Url::parse(address).ok()?;
        let host = address.host_str()?.trim_start_matches("www.");
        hosts.contains(&host).then_some(registry)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::CratesIo => "crates.io",
            Self::Npm => "npm",
            Self::Pypi => "PyPI",
        }
    }

    pub fn page_address(self, name: &str, version: &str) -> Option<Url> {
        let (pages, before_version): (_, &[&str]) = match self {
            Self::CratesIo => ("https://crates.io/crates", &[]),
            Self::Npm => ("https://www.npmjs.com/package", &["v"]),
            Self::Pypi => ("https://pypi.org/project", &[]),
        };
        let mut parts = name.split('/').chain([version]);
        if parts.any(|part| matches!(part, "" | "." | "..")) {
            return None;
        }
        let mut page = Url::parse(pages).ok()?;
        page.path_segments_mut()
            .ok()?
            .extend(name.split('/'))
            .extend(before_version)
            .push(version);
        Some(page)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_registry_is_only_known_from_the_address_in_the_lock_file() {
        let (crates_io, npm, pypi) = (
            Some(PublicRegistry::CratesIo),
            Some(PublicRegistry::Npm),
            Some(PublicRegistry::Pypi),
        );
        for (ecosystem, source, registry) in [
            (
                "cargo",
                "registry+https://github.com/rust-lang/crates.io-index",
                crates_io,
            ),
            ("cargo", "sparse+https://index.crates.io/", crates_io),
            ("cargo", "git+https://github.com/acme/serde#abc", None),
            (
                "npm",
                "https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz",
                npm,
            ),
            (
                "npm",
                "https://npm.acme.example/left-pad/-/left-pad-1.3.0.tgz",
                None,
            ),
            ("pypi", "https://pypi.org/simple", pypi),
            (
                "pypi",
                "https://files.pythonhosted.org/packages/ab/requests-2.32.0.tar.gz",
                pypi,
            ),
            ("pypi", "https://pypi.acme.example/simple", None),
            (
                "pypi",
                "https://pypi.org.acme.example/simple/requests-2.32.0.tar.gz",
                None,
            ),
            ("golang", "https://proxy.golang.org", None),
        ] {
            let package = LockFilePackage {
                ecosystem: Some(ecosystem.to_owned()),
                source: Some(source.to_owned()),
                ..Default::default()
            };
            assert_eq!(PublicRegistry::of_package(&package), registry, "{source}");
            let without_source = LockFilePackage {
                source: None,
                ..package
            };
            assert_eq!(PublicRegistry::of_package(&without_source), None);
        }
    }

    #[test]
    fn page_addresses_contain_the_name_and_the_version() {
        let page = |registry: PublicRegistry, name, version| {
            registry.page_address(name, version).map(String::from)
        };
        for (registry, name, version, address) in [
            (
                PublicRegistry::CratesIo,
                "serde",
                "1.0.228",
                "https://crates.io/crates/serde/1.0.228",
            ),
            (
                PublicRegistry::Npm,
                "@angular/core",
                "20.0.0",
                "https://www.npmjs.com/package/@angular/core/v/20.0.0",
            ),
            (
                PublicRegistry::Pypi,
                "requests",
                "2.32.0+local?x",
                "https://pypi.org/project/requests/2.32.0+local%3Fx",
            ),
        ] {
            assert_eq!(page(registry, name, version).as_deref(), Some(address));
        }
        for (name, version) in [("..", "1.0"), ("a//b", "1.0"), ("a", ""), ("a/../b", "1")] {
            assert_eq!(page(PublicRegistry::Npm, name, version), None);
        }
    }
}
