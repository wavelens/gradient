/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

mod cargo;
mod cargo_auditable;
mod composer;
mod gem;
mod go;
mod go_build_info;
mod npm;
mod nuget;
mod pnpm;
mod python;
mod yarn;

use gradient_lockfile_reader::{
    LockFileReadResult, export_lock_file_reader, parse_lock_file_bytes,
};

pub fn parse_lock_file(file_name: &str, bytes: &[u8]) -> Result<LockFileReadResult, String> {
    let parse_text = match file_name.rsplit('/').next().unwrap_or(file_name) {
        "Cargo.lock" => cargo::parse_cargo_lock,
        ".dep-v0" => cargo_auditable::parse_auditable_list,
        ".go.buildinfo" => go_build_info::parse_build_info,
        "modules.txt" => go::parse_modules_txt,
        "go.sum" => go::parse_go_sum,
        "package-lock.json" | "npm-shrinkwrap.json" => npm::parse_package_lock,
        "yarn.lock" => yarn::parse_yarn_lock,
        "pnpm-lock.yaml" => pnpm::parse_pnpm_lock,
        "poetry.lock" => python::poetry::parse_poetry_lock,
        "uv.lock" => python::uv::parse_uv_lock,
        "composer.lock" => composer::parse_composer_lock,
        "Gemfile.lock" => gem::parse_gemfile_lock,
        "packages.lock.json" => nuget::parse_packages_lock,
        name if name.starts_with("requirements") && name.ends_with(".txt") => {
            python::requirements::parse_requirements
        }
        _ => return Err(format!("{file_name} is no known lock file")),
    };
    parse_lock_file_bytes(bytes, parse_text)
}

export_lock_file_reader!(
    gradient_lockfile_reader::KNOWN_LOCK_FILES.map(|(file_name, _)| file_name),
    parse_lock_file
);
