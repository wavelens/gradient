/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};

use gradient_api_types::RegistryPage;
use gradient_db::DbContext;
use gradient_sbom::{BillOfMaterials, LockFilePackage, MergeSbomInput, PublicRegistry};
use gradient_sources::package_license::PackageLookupKey;

/// Packages of uploaded SBOMs and added packages stay out, because their names can be private.
fn read_lock_file_packages(input: &MergeSbomInput) -> impl Iterator<Item = &LockFilePackage> {
    let read = input.lock_packages.iter();
    read.filter_map(|(_, read)| read.as_ref().ok())
        .flat_map(|read| &read.packages)
}

fn answer_key_and_version(package: &LockFilePackage) -> Option<(String, String)> {
    let system = package.ecosystem.as_deref()?;
    Some((
        format!("{system}:{}", package.name),
        package.version.clone(),
    ))
}

pub(super) struct PackageRegistries(HashMap<(String, String), Option<PublicRegistry>>);

impl PackageRegistries {
    pub(super) fn from_lock_files(input: &MergeSbomInput) -> Self {
        Self::from_packages(read_lock_file_packages(input))
    }

    fn from_packages<'a>(packages: impl Iterator<Item = &'a LockFilePackage>) -> Self {
        let mut registries = HashMap::new();
        for package in packages {
            let registry = PublicRegistry::of_package(package);
            let has_unknown_source =
                package.source.is_none() && archive_checksum(package).is_some();
            if has_unknown_source {
                continue;
            }
            let Some(place) = answer_key_and_version(package) else {
                continue;
            };
            registries
                .entry(place)
                .and_modify(|known: &mut Option<PublicRegistry>| *known = known.and(registry))
                .or_insert(registry);
        }
        Self(registries)
    }

    pub(super) fn page(&self, answer_key: &str, version: &str) -> Option<RegistryPage> {
        let place = (answer_key.to_owned(), version.to_owned());
        let registry = (*self.0.get(&place)?)?;
        let (_, name) = answer_key.split_once(':')?;
        Some(RegistryPage {
            registry: registry.name().to_owned(),
            address: registry.page_address(name, version)?.into(),
        })
    }
}

fn archive_checksum(package: &LockFilePackage) -> Option<&str> {
    let checksum = package.checksum.as_deref()?;
    let is_npm = package.ecosystem.as_deref() == Some("npm");
    (is_npm && checksum.starts_with("sha512:")).then_some(checksum)
}

/// Requests with a checksum leave out the name. Every other package needs a name that is public.
fn deps_dev_package_request(package: &LockFilePackage) -> Option<PackageLookupKey> {
    let archive_checksum = archive_checksum(package);
    let has_public_name = match PublicRegistry::of_package(package) {
        Some(PublicRegistry::CratesIo) => true,
        Some(PublicRegistry::Npm) => !package.name.starts_with('@'),
        Some(PublicRegistry::Pypi) | None => false,
    };
    (archive_checksum.is_some() || has_public_name).then(|| PackageLookupKey {
        system: package.ecosystem.clone().unwrap_or_default(),
        name: package.name.clone(),
        version: package.version.clone(),
        archive_checksum: archive_checksum.map(str::to_owned),
    })
}

fn select_public_packages<'a>(
    packages: impl Iterator<Item = &'a LockFilePackage>,
) -> HashMap<(String, String), PackageLookupKey> {
    let mut public = HashMap::new();
    let mut private = HashSet::new();
    for package in packages {
        let Some(place) = answer_key_and_version(package) else {
            continue;
        };
        match deps_dev_package_request(package) {
            None => {
                private.insert(place);
            }
            Some(request) if request.archive_checksum.is_some() => {
                public.insert(place, request);
            }
            Some(request) => {
                public.entry(place).or_insert(request);
            }
        }
    }
    public.retain(|place, _| !private.contains(place));
    public
}

pub(super) fn select_license_lookup_packages(
    db: &DbContext,
    input: &MergeSbomInput,
) -> HashMap<(String, String), PackageLookupKey> {
    if db.config.sbom.license_lookup_url().is_none() {
        return HashMap::new();
    }
    select_public_packages(read_lock_file_packages(input))
}

pub(super) fn lookup_package_ids<'a>(
    bom: &'a BillOfMaterials,
    public: &'a HashMap<(String, String), PackageLookupKey>,
) -> HashMap<&'a str, &'a PackageLookupKey> {
    let packages = bom.packages.iter().filter_map(|package| {
        let version = package.version.as_ref()?.value.clone();
        let found = public.get(&(package.answer_key.clone(), version))?;
        Some((package.id.as_str(), found))
    });
    packages.collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const PUBLIC_NPM: Option<&str> =
        Some("https://registry.npmjs.org/left-pad/-/left-pad-1.3.0.tgz");
    const OWN_NPM: Option<&str> = Some("https://npm.acme.example/left-pad/-/left-pad-1.3.0.tgz");

    fn package(
        ecosystem: &str,
        name: &str,
        source: Option<&str>,
        checksum: Option<&str>,
    ) -> LockFilePackage {
        LockFilePackage {
            name: name.to_owned(),
            version: "1.3.0".to_owned(),
            ecosystem: Some(ecosystem.to_owned()),
            source: source.map(str::to_owned),
            checksum: checksum.map(str::to_owned),
            ..Default::default()
        }
    }

    fn request_for(
        ecosystem: &str,
        name: &str,
        source: Option<&str>,
        checksum: Option<&str>,
    ) -> Option<PackageLookupKey> {
        deps_dev_package_request(&package(ecosystem, name, source, checksum))
    }

    #[test]
    fn npm_packages_with_a_sha512_checksum_are_looked_up_by_checksum() {
        for source in [PUBLIC_NPM, OWN_NPM, None] {
            for name in ["left-pad", "@acme/pad"] {
                let request = request_for("npm", name, source, Some("sha512:ab")).unwrap();
                assert_eq!(request.archive_checksum.as_deref(), Some("sha512:ab"));
            }
        }
        let request = request_for("npm", "left-pad", PUBLIC_NPM, Some("sha1:ab")).unwrap();
        assert_eq!(request.archive_checksum, None);
        assert_eq!(
            request_for("npm", "@acme/pad", PUBLIC_NPM, Some("sha1:ab")),
            None
        );
        let crates_io = Some("registry+https://index.crates.io/");
        let request = request_for("cargo", "serde", crates_io, Some("sha256:ab")).unwrap();
        assert_eq!(request.archive_checksum, None);
    }

    #[test]
    fn only_packages_of_public_registries_are_looked_up_by_name() {
        let is_looked_up = |ecosystem: &str, name: &str, source: Option<&str>| {
            request_for(ecosystem, name, source, None).is_some()
        };
        let crates_io = "registry+https://github.com/rust-lang/crates.io-index";
        let git = "git+https://github.com/acme/serde#abc";
        assert!(is_looked_up("cargo", "serde", Some(crates_io)));
        assert!(!is_looked_up("cargo", "serde", Some(git)));
        assert!(!is_looked_up("cargo", "own", None));
        assert!(is_looked_up("npm", "left-pad", PUBLIC_NPM));
        assert!(!is_looked_up("npm", "@acme/pad", PUBLIC_NPM));
        assert!(!is_looked_up("npm", "left-pad", OWN_NPM));
        assert!(!is_looked_up("npm", "left-pad", None));
        assert!(!is_looked_up("npm", "@acme/pad", None));
        assert!(!is_looked_up("pypi", "requests", None));
        let pypi = Some("https://pypi.org/simple");
        assert!(!is_looked_up("pypi", "requests", pypi));
        let module = "github.com/spf13/cobra";
        let address = "https://proxy.golang.org/github.com/spf13/cobra";
        assert!(!is_looked_up("golang", module, None));
        assert!(!is_looked_up("golang", module, Some(address)));
    }

    #[test]
    fn a_private_source_stops_the_lookup_and_the_link_of_a_package() {
        let public = package("npm", "left-pad", PUBLIC_NPM, None);
        let private = package("npm", "left-pad", OWN_NPM, None);
        let by_checksum = package("npm", "left-pad", None, Some("sha512:ab"));
        for (packages, looked_up_by, has_page) in [
            (vec![&public], Some(None), true),
            (vec![&public, &private], None, false),
            (vec![&private, &public], None, false),
            (vec![&by_checksum, &private], None, false),
            (vec![&public, &by_checksum], Some(Some("sha512:ab")), true),
            (vec![&by_checksum, &public], Some(Some("sha512:ab")), true),
            (vec![&by_checksum], Some(Some("sha512:ab")), false),
        ] {
            let requests = select_public_packages(packages.iter().copied());
            let checksum = requests
                .values()
                .next()
                .map(|request| request.archive_checksum.as_deref());
            assert_eq!(checksum, looked_up_by, "{packages:?}");
            let registries = PackageRegistries::from_packages(packages.iter().copied());
            let page = registries.page("npm:left-pad", "1.3.0");
            assert_eq!(page.is_some(), has_page, "{packages:?}");
        }
    }
}
