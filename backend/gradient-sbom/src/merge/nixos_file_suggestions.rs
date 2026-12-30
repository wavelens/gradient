/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

pub(super) const NIXOS_PARTS: &str = "known parts of NixOS";
const NIXPKGS_CONTRIBUTORS: &str = "Nixpkgs contributors <https://github.com/NixOS/nixpkgs>";
const FILES_FROM_PRODUCT_CONFIG: [&str; 1] = ["sudoers"];

const NIXOS_PART_ENTRIES: [PackageRule; 7] = [
    PackageRule {
        names: &[
            "make-initrd-ng",
            "nix-info",
            "nixos-build-vms",
            "nixos-firewall-tool",
            "nixos-generate-config",
            "nixos-init",
            "nixos-option",
            "nixos-version",
            "switch-to-configuration",
            "update-users-groups.pl",
        ],
        name_prefixes: &["stub-ld-"],
        source_address_start: None,
        license: "MIT",
        creator: NIXPKGS_CONTRIBUTORS,
    },
    PackageRule {
        names: &[],
        name_prefixes: &["security-wrapper-"],
        source_address_start: None,
        license: "LGPL-2.1-or-later AND MIT",
        creator: NIXPKGS_CONTRIBUTORS,
    },
    PackageRule {
        names: &["nixos-manual-html"],
        name_prefixes: &[],
        source_address_start: None,
        license: "BSD-3-Clause AND MIT AND OFL-1.1",
        creator: NIXPKGS_CONTRIBUTORS,
    },
    PackageRule {
        names: &["50-coredump.conf"],
        name_prefixes: &[],
        source_address_start: None,
        license: "LGPL-2.1-or-later",
        creator: "systemd <https://systemd.io>",
    },
    PackageRule {
        names: &["hostname-debian"],
        name_prefixes: &[],
        source_address_start: Some("https://salsa.debian.org/api/v4/projects/meskes%2Fhostname/"),
        license: "GPL-2.0-or-later",
        creator: "Michael Meskes <meskes@debian.org>",
    },
    PackageRule {
        names: &["kmod-blacklist"],
        name_prefixes: &[],
        source_address_start: Some("https://launchpad.net/ubuntu/+archive/primary/+files/kmod_"),
        license: "LGPL-2.1-or-later",
        creator: "Ubuntu Developers <ubuntu-devel-discuss@lists.ubuntu.com>",
    },
    PackageRule {
        names: &["kmod-debian-aliases.conf"],
        name_prefixes: &[],
        source_address_start: Some("https://snapshot.debian.org/archive/debian/"),
        license: "LGPL-2.1-or-later",
        creator: "Marco d'Itri <md@linux.it>",
    },
];

pub(super) struct PackageRule {
    names: &'static [&'static str],
    name_prefixes: &'static [&'static str],
    source_address_start: Option<&'static str>,
    pub(super) license: &'static str,
    pub(super) creator: &'static str,
}

pub(super) enum PackageLicenseAndCreatorSource {
    TableEntry(&'static PackageRule),
    UserProductConfig,
}

pub(super) fn lookup_package(
    name: &str,
    source_address: Option<&str>,
) -> Option<PackageLicenseAndCreatorSource> {
    if source_address.is_none() && FILES_FROM_PRODUCT_CONFIG.contains(&name) {
        return Some(PackageLicenseAndCreatorSource::UserProductConfig);
    }
    let has_name = |rule: &&PackageRule| {
        let mut prefixes = rule.name_prefixes.iter();
        rule.names.contains(&name) || prefixes.any(|prefix| name.starts_with(prefix))
    };
    let rule = NIXOS_PART_ENTRIES.iter().find(has_name)?;
    let has_source = match (rule.source_address_start, source_address) {
        (None, None) => true,
        (Some(start), Some(address)) => address.starts_with(start),
        _ => false,
    };
    has_source.then_some(PackageLicenseAndCreatorSource::TableEntry(rule))
}
