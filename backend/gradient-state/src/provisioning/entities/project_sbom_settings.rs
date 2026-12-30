/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use super::super::{DynError, StateApplicator, WarningWriters, lookup_id};
use crate::config::{
    CustomLicenseConfig, FilePatternConfig, LockFileReaderConfig, ManufacturerConfig, StateProject,
};
use crate::validation::ValidationError;
use gradient_ci::product_releases::reread_project_release_store_paths_without_sbom;
use gradient_db::deliveries::release_sbom::enqueue_sign_release_sboms;
use gradient_db::lookup::by_id;
use gradient_db::products::{LockError, lock_project_rows};
use gradient_db::rows::{delete, upsert_row};
use gradient_db::sbom::answer_reads::packages_using_custom_license;
use gradient_db::sbom::pgp_key_check::check_public_key;
use gradient_db::sbom::settings_checks::{
    MAX_LOCK_FILE_READER_WASM_BYTES, check_contact, check_file_pattern, check_license_ref,
    check_license_text, check_name, check_pname, check_wasm_program_size_and_header,
    validate_reader_settings_json,
};
use gradient_db::sbom::settings_reads::{
    find_writable_cache, load_lock_reader_wasm_checksums_by_id, load_project_custom_licenses,
    load_project_file_patterns,
};
use gradient_db::sbom::wait_and_compile_wasm_file_reads;
use gradient_types::*;
use nix::fcntl::{OFlag, open};
use nix::sys::stat::Mode;
use sea_orm::{ColumnTrait, DatabaseConnection, EntityTrait, QueryFilter};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Read;

const MAX_LICENSE_TEXT_BYTES: usize = 7 * 1024 * 1024;

impl StateApplicator<'_> {
    pub(crate) async fn apply_project_sbom_settings(
        &self,
        projects: &HashMap<String, StateProject>,
        wasm_bytes_by_path: &HashMap<String, Vec<u8>>,
        delete_missing_rows: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let project_map = self.project_lookup().await?;
        for project in projects.values() {
            let id = lookup_id(&project_map, &project.name, "Project")?;
            let option = format!("projects.{}.sbom", project.name);
            match lock_project_rows(self.db, &[id]).await {
                Err(LockError::DeleteInProgress) => {
                    warn_deleting_project_skips_state(&option);
                    continue;
                }
                locked => locked?,
            }
            let sbom = &project.sbom;
            self.apply_project_manufacturer(
                id,
                &option,
                sbom.manufacturer.as_ref(),
                delete_missing_rows,
                warning_writers,
            )
            .await?;
            self.apply_project_licenses(
                id,
                &option,
                &sbom.custom_licenses,
                delete_missing_rows,
                warning_writers,
            )
            .await?;
            let changed_readers = self
                .apply_lock_file_readers(
                    id,
                    &option,
                    &sbom.lock_file_parsers,
                    wasm_bytes_by_path,
                    delete_missing_rows,
                    warning_writers,
                )
                .await?;
            let changed_patterns = self
                .apply_project_file_patterns(
                    id,
                    &option,
                    &sbom.file_patterns,
                    delete_missing_rows,
                    warning_writers,
                )
                .await?;
            if changed_readers || changed_patterns {
                reread_project_release_store_paths_without_sbom(self.db, id, None, &[]).await?;
            }
        }
        Ok(())
    }

    async fn apply_project_manufacturer(
        &self,
        project: ProjectId,
        option: &str,
        declared: Option<&ManufacturerConfig>,
        delete_missing_rows: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let option = format!("{option}.manufacturer");
        let before = by_id::<EManufacturer, _>(self.db, project).await?;
        let Some(declared) = declared else {
            if let Some(mut row) = before.filter(|row| row.managed && delete_missing_rows) {
                row.managed = false;
                upsert_row::<EManufacturer, _>(self.db, row).await?;
                tracing::info!(
                    option,
                    "The state file stopped declaring this entry. Users can now change the entry."
                );
            }
            return Ok(());
        };
        let signing_cache = match &declared.signing_cache {
            Some(name) => {
                let cache = find_writable_cache(self.db, project, name).await?;
                let cache = cache.ok_or_else(|| ValidationError {
                    field: format!("{option}.signing_cache"),
                    message: format!(
                        "The project can't write to the cache '{name}'. Select a cache with write access to sign SBOMs."
                    ),
                })?;
                Some(cache.id)
            }
            None => None,
        };
        let security_contact = declared.security_contact.as_deref();
        let report_encryption_key = declared.report_encryption_key.as_deref();
        let row = MManufacturer {
            project,
            name: Some(check_name("The name", &declared.name)?),
            contact: Some(check_contact("The contact", &declared.contact)?),
            security_contact: security_contact
                .map(|contact| check_contact("The security contact", contact))
                .transpose()?,
            report_encryption_key: report_encryption_key.map(check_public_key).transpose()?,
            signing_cache,
            managed: true,
        };
        if before.as_ref() == Some(&row) {
            return Ok(());
        }
        if let Some(saved) = before.as_ref().filter(|saved| !saved.managed) {
            warn_state_overrides_user_entry(
                warning_writers,
                &option,
                &[
                    (
                        "security_contact",
                        saved.security_contact.is_some() && row.security_contact.is_none(),
                    ),
                    (
                        "report_encryption_key",
                        saved.report_encryption_key.is_some()
                            && row.report_encryption_key.is_none(),
                    ),
                    (
                        "signing_cache",
                        saved.signing_cache.is_some() && row.signing_cache.is_none(),
                    ),
                ],
            );
        }
        let former_cache = before.and_then(|row| row.signing_cache);
        upsert_row::<EManufacturer, _>(self.db, row).await?;
        if signing_cache.is_some() && signing_cache != former_cache {
            enqueue_sign_release_sboms(self.db, project).await?;
        }
        Ok(())
    }

    async fn apply_project_licenses(
        &self,
        project: ProjectId,
        option: &str,
        declared: &[CustomLicenseConfig],
        delete_missing_rows: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<(), DynError> {
        let mut unmatched_project_rows = load_project_custom_licenses(self.db, project).await?;
        for license in declared {
            let license_ref = check_license_ref(&license.license_ref)?;
            let option = format!("{option}.custom_licenses.{}", license.license_ref);
            let before = unmatched_project_rows
                .extract_if(.., |row| row.license_ref.eq_ignore_ascii_case(&license_ref))
                .next();
            let text = read_file_at_state_path(&license.text_file, MAX_LICENSE_TEXT_BYTES)
                .and_then(|text| {
                    String::from_utf8(text)
                        .map_err(|_| format!("The file {} is not UTF-8 text", license.text_file))
                })
                .and_then(|text| check_license_text(text).map_err(|error| error.to_string()))
                .map_err(|message| ValidationError {
                    field: format!("{option}.text_file"),
                    message,
                })?;
            let row = MCustomLicense {
                id: before
                    .as_ref()
                    .map_or_else(CustomLicenseId::now_v7, |row| row.id),
                project,
                license_ref: before
                    .as_ref()
                    .map_or(license_ref, |row| row.license_ref.clone()),
                name: check_name("The name", &license.name)?,
                text,
                managed: true,
            };
            if before.as_ref() != Some(&row) {
                if before.is_some_and(|saved| !saved.managed) {
                    warn_state_overrides_user_entry(warning_writers, &option, &[]);
                }
                upsert_row::<ECustomLicense, _>(self.db, row).await?;
            }
        }
        unmatched_project_rows.retain(|row| row.managed && delete_missing_rows);
        for mut row in unmatched_project_rows {
            let license = row.license_ref.clone();
            if packages_using_custom_license(self.db, project, &license)
                .await?
                .is_empty()
            {
                delete::<ECustomLicense, _>(self.db, row).await?;
                tracing::info!(
                    option,
                    license,
                    "Removed entries that the state file no longer declared."
                );
            } else {
                row.managed = false;
                upsert_row::<ECustomLicense, _>(self.db, row).await?;
                tracing::warn!(
                    option,
                    license,
                    "The state file does not declare this license anymore. Package answers still use this license. The server does not delete that license and users can now change the license."
                );
            }
        }
        Ok(())
    }

    async fn apply_lock_file_readers(
        &self,
        project: ProjectId,
        option: &str,
        declared: &[LockFileReaderConfig],
        wasm_bytes_by_path: &HashMap<String, Vec<u8>>,
        delete_missing_rows: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<bool, DynError> {
        let mut unmatched_project_rows = ELockFileParser::find()
            .filter(CLockFileParser::Project.eq(project))
            .all(self.db)
            .await?;
        let mut release_files_need_reread = false;
        for reader in declared {
            let file_pattern = check_file_pattern(&reader.file_pattern)?;
            let pname = check_pname(reader.pname.as_deref())?;
            let option = format!("{option}.lock_file_parsers.{}", reader.name);
            let before = unmatched_project_rows
                .extract_if(.., |row| {
                    row.pname == pname
                        && row.file_pattern.to_lowercase() == file_pattern.to_lowercase()
                })
                .next();
            let wasm = reader.wasm_path.as_ref();
            let wasm = wasm.map(|path| wasm_bytes_by_path[path].clone());
            let mut row = MLockFileParser {
                id: before
                    .as_ref()
                    .map_or_else(LockFileParserId::now_v7, |row| row.id),
                project,
                name: check_name("The name", &reader.name)?,
                file_pattern,
                pname,
                text_settings: validate_reader_settings_json(reader.settings.as_ref())?,
                wasm,
                revision: before.as_ref().map_or(0, |row| row.revision),
                managed: true,
            };
            if before.as_ref() == Some(&row) {
                continue;
            }
            if let Some(saved) = before.as_ref().filter(|saved| !saved.managed) {
                warn_state_overrides_user_entry(
                    warning_writers,
                    &option,
                    &[
                        (
                            "settings",
                            saved.text_settings.is_some() && row.text_settings.is_none(),
                        ),
                        ("wasm_path", saved.wasm.is_some() && row.wasm.is_none()),
                    ],
                );
            }
            let before = before.map(|row| MLockFileParser {
                managed: true,
                ..row
            });
            if before.as_ref() != Some(&row) {
                row.revision += i32::from(before.is_some());
                release_files_need_reread = true;
            }
            upsert_row::<ELockFileParser, _>(self.db, row).await?;
        }
        unmatched_project_rows.retain(|row| row.managed && delete_missing_rows);
        for row in unmatched_project_rows {
            tracing::info!(
                option,
                reader = row.name,
                "Removed entries that the state file no longer declared."
            );
            delete::<ELockFileParser, _>(self.db, row).await?;
            release_files_need_reread = true;
        }
        Ok(release_files_need_reread)
    }

    async fn apply_project_file_patterns(
        &self,
        project: ProjectId,
        option: &str,
        declared: &[FilePatternConfig],
        delete_missing_rows: bool,
        warning_writers: &mut WarningWriters,
    ) -> Result<bool, DynError> {
        let mut unmatched_project_rows = load_project_file_patterns(self.db, project).await?;
        let mut release_files_need_reread = false;
        for pattern in declared {
            let file_pattern = check_file_pattern(&pattern.file_pattern)?;
            let option = format!("{option}.file_patterns.{file_pattern}");
            let before = unmatched_project_rows
                .extract_if(.., |row| {
                    row.file_pattern.to_lowercase() == file_pattern.to_lowercase()
                })
                .next();
            let row = MProjectFilePattern {
                project,
                file_pattern: before
                    .as_ref()
                    .map_or(file_pattern, |row| row.file_pattern.clone()),
                executable: pattern.executable,
                archive: pattern.archive,
                managed: true,
            };
            if before.as_ref() == Some(&row) {
                continue;
            }
            if let Some(saved) = before.as_ref().filter(|saved| !saved.managed) {
                warn_state_overrides_user_entry(
                    warning_writers,
                    &option,
                    &[
                        ("executable", saved.executable && !row.executable),
                        ("archive", saved.archive && !row.archive),
                    ],
                );
            }
            release_files_need_reread |= before.is_none_or(|before| {
                (before.executable, before.archive) != (row.executable, row.archive)
            });
            upsert_row::<EProjectFilePattern, _>(self.db, row).await?;
        }
        unmatched_project_rows.retain(|row| row.managed && delete_missing_rows);
        for row in unmatched_project_rows {
            tracing::info!(
                option,
                file_pattern = row.file_pattern,
                "Removed entries that the state file no longer declared."
            );
            delete::<EProjectFilePattern, _>(self.db, row).await?;
            release_files_need_reread = true;
        }
        Ok(release_files_need_reread)
    }
}

/// Uploaded programs compile before a transaction can start. Compilation can take a minute. Transactions lock the project.
pub(crate) async fn load_wasm_programs(
    db: &DatabaseConnection,
    projects: &HashMap<String, StateProject>,
    warning_writers: &mut WarningWriters,
) -> Result<HashMap<String, Vec<u8>>, DynError> {
    let mut wasm_bytes_by_path = HashMap::new();
    let mut checked_checksums = HashSet::new();
    for project in projects.values() {
        let by_name = EProject::find().filter(CProject::Name.eq(&project.name));
        let (id, stored) = match by_name.one(db).await? {
            Some(row) => (
                row.id,
                load_lock_reader_wasm_checksums_by_id(db, row.id).await?,
            ),
            None => (ProjectId::now_v7(), HashMap::new()),
        };
        for reader in &project.sbom.lock_file_parsers {
            let Some(path) = &reader.wasm_path else {
                continue;
            };
            let option = format!(
                "projects.{}.sbom.lock_file_parsers.{}.wasm_path",
                project.name, reader.name
            );
            let refused = |message: String| ValidationError {
                field: option.clone(),
                message,
            };
            let program =
                read_file_at_state_path(path, MAX_LOCK_FILE_READER_WASM_BYTES).map_err(refused)?;
            let sha256 = hex::encode(Sha256::digest(&program));
            let is_stored = stored.values().any(|stored| *stored == sha256);
            if !is_stored && checked_checksums.insert(sha256) {
                check_wasm_program_size_and_header(&program)
                    .map_err(|error| refused(error.to_string()))?;
                match wait_and_compile_wasm_file_reads(id, &program).await {
                    Err(error) if error.is_server_cause() => {
                        warning_writers.push(Box::new(move || {
                            tracing::warn!(
                                option,
                                %error,
                                "The server saved this program without a check. The first release that needs the program starts the check."
                            );
                        }));
                    }
                    checked => {
                        checked.map_err(|error| refused(error.to_string()))?;
                    }
                }
            }
            wasm_bytes_by_path.insert(path.clone(), program);
        }
    }
    Ok(wasm_bytes_by_path)
}

pub(super) fn warn_state_overrides_user_entry(
    warning_writers: &mut WarningWriters,
    option: &str,
    option_deletion_flags: &[(&str, bool)],
) {
    let option = option.to_owned();
    let deleted_values: Vec<&str> = option_deletion_flags
        .iter()
        .filter(|(_, is_deleted)| *is_deleted)
        .map(|(name, _)| *name)
        .collect();
    let deleted_values = deleted_values.join(", ");
    warning_writers.push(Box::new(move || {
        tracing::warn!(
            option,
            "The user created this entry earlier. A state file took over and replaced the value."
        );
        if !deleted_values.is_empty() {
            tracing::warn!(
                option,
                deleted_values,
                "The server deleted the values that a user saved for these options, because the declaration in the state file has no value for them."
            );
        }
    }));
}

pub(super) fn warn_deleting_project_skips_state(option: &str) {
    tracing::warn!(
        option,
        "Deletion of this project or task is in progress. The server skipped its products and SBOM settings from the state file."
    );
}

fn read_file_at_state_path(path: &str, max_bytes: usize) -> Result<Vec<u8>, String> {
    let format_read_error = |error: std::io::Error| {
        format!(
            "Failed to read the file {path}: {error}. The NixOS service of Gradient has no access to files in /home and /tmp. Store the file at another path, for example in the Nix store."
        )
    };
    let flags = OFlag::O_RDONLY | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC;
    let file: File = open(path, flags, Mode::empty())
        .map_err(|error| format_read_error(error.into()))?
        .into();
    if !file.metadata().map_err(format_read_error)?.is_file() {
        return Err(format!("The file {path} is not a regular file"));
    }
    let mut content = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut content)
        .map_err(format_read_error)?;
    if content.len() > max_bytes {
        return Err(format!("The file {path} is larger than {max_bytes} bytes"));
    }
    Ok(content)
}
