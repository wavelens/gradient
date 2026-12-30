/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

const CREATE_TABLES_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
CREATE TABLE IF NOT EXISTS public.project_derivation_meta (
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    derivation uuid NOT NULL REFERENCES public.derivation (id) ON DELETE CASCADE,
    license jsonb,
    homepage text,
    source_urls text[] NOT NULL,
    cpe text,
    purls text[] NOT NULL,
    copied_from_pname text,
    nixpkgs_source_store_path text,
    PRIMARY KEY (project, derivation)
);
CREATE INDEX IF NOT EXISTS idx_project_derivation_meta_derivation
    ON public.project_derivation_meta (derivation);
CREATE TABLE IF NOT EXISTS public.project_derivation_package_name_version (
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    derivation uuid NOT NULL REFERENCES public.derivation (id) ON DELETE CASCADE,
    pname text,
    version text,
    build_folders text,
    derivation_source_urls text,
    build_command_hash text,
    PRIMARY KEY (project, derivation)
);
CREATE INDEX IF NOT EXISTS idx_project_derivation_package_name_version_derivation
    ON public.project_derivation_package_name_version (derivation);
CREATE TABLE IF NOT EXISTS public.derivation_read_state (
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    derivation uuid NOT NULL REFERENCES public.derivation (id) ON DELETE CASCADE,
    readable boolean NOT NULL,
    last_read_result_at timestamp without time zone,
    first_read_error_at timestamp without time zone,
    last_read_error_at timestamp without time zone,
    PRIMARY KEY (project, derivation)
);
CREATE INDEX IF NOT EXISTS idx_derivation_read_state_derivation
    ON public.derivation_read_state (derivation);
CREATE TABLE IF NOT EXISTS public.package_read_paths (
    project uuid NOT NULL,
    derivation uuid NOT NULL,
    hash text NOT NULL,
    package text NOT NULL,
    role smallint NOT NULL,
    source_attribute text,
    PRIMARY KEY (project, derivation, hash),
    FOREIGN KEY (project, derivation)
        REFERENCES public.derivation_read_state (project, derivation) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS public.sbom_file_text (
    sha256 bytea PRIMARY KEY,
    text bytea COMPRESSION lz4 NOT NULL,
    license_check_revision integer,
    spdx_license_expression text,
    license_confidence real
);
CREATE TABLE IF NOT EXISTS public.sbom_file (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    file_path text NOT NULL,
    sha256 bytea REFERENCES public.sbom_file_text (sha256),
    size bigint,
    PRIMARY KEY (cached_path, file_path)
);
CREATE INDEX IF NOT EXISTS idx_sbom_file_sha256 ON public.sbom_file (sha256);
CREATE TABLE IF NOT EXISTS public.nar_file_kind (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    file_path text NOT NULL,
    size bigint NOT NULL,
    executable boolean NOT NULL,
    archive boolean NOT NULL,
    structured boolean NOT NULL,
    static_library boolean NOT NULL,
    static_binary boolean NOT NULL,
    compiled_program boolean NOT NULL,
    windows_program boolean NOT NULL,
    python_packaged boolean NOT NULL,
    compiler text,
    interpreter text,
    PRIMARY KEY (cached_path, file_path)
);
CREATE TABLE IF NOT EXISTS public.short_file_hashes (
    cached_path uuid PRIMARY KEY REFERENCES public.cached_path (id) ON DELETE CASCADE,
    hashes bytea NOT NULL
);
CREATE TABLE IF NOT EXISTS public.store_path_read_results (
    cached_path uuid PRIMARY KEY REFERENCES public.cached_path (id) ON DELETE CASCADE,
    has_regular_files boolean NOT NULL,
    may_contain_windows_program boolean NOT NULL,
    has_unopened_package_files boolean NOT NULL,
    ecosystems text[],
    extra_source_ecosystems text[]
);
CREATE TABLE IF NOT EXISTS public.sbom_symlink_target_paths (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    hash text NOT NULL,
    PRIMARY KEY (cached_path, hash)
);
CREATE INDEX IF NOT EXISTS idx_sbom_symlink_target_paths_hash
    ON public.sbom_symlink_target_paths (hash);
CREATE TABLE IF NOT EXISTS public.sbom_file_pattern_read (
    cached_path uuid NOT NULL REFERENCES public.cached_path (id) ON DELETE CASCADE,
    pattern text NOT NULL,
    read_stopped_at_size_limit boolean NOT NULL,
    PRIMARY KEY (cached_path, pattern)
);
CREATE TABLE IF NOT EXISTS public.sbom_uncached_paths (
    evaluation uuid NOT NULL REFERENCES public.evaluation (id) ON DELETE CASCADE,
    hash text NOT NULL,
    PRIMARY KEY (evaluation, hash)
);
CREATE TABLE IF NOT EXISTS public.sbom_evaluation_entry_point (
    evaluation uuid NOT NULL REFERENCES public.evaluation (id) ON DELETE CASCADE,
    entry_point uuid NOT NULL REFERENCES public.entry_point (id) ON DELETE CASCADE,
    PRIMARY KEY (evaluation, entry_point)
);
CREATE INDEX IF NOT EXISTS idx_sbom_evaluation_entry_point_entry_point
    ON public.sbom_evaluation_entry_point (entry_point);
"#;

const DROP_TABLES_SQL: &str = r#"
SET LOCAL lock_timeout = '5s';
DROP TABLE IF EXISTS public.sbom_evaluation_entry_point;
DROP TABLE IF EXISTS public.sbom_uncached_paths;
DROP TABLE IF EXISTS public.sbom_file_pattern_read;
DROP TABLE IF EXISTS public.sbom_symlink_target_paths;
DROP TABLE IF EXISTS public.store_path_read_results;
DROP TABLE IF EXISTS public.short_file_hashes;
DROP TABLE IF EXISTS public.nar_file_kind;
DROP TABLE IF EXISTS public.sbom_file;
DROP TABLE IF EXISTS public.sbom_file_text;
DROP TABLE IF EXISTS public.package_read_paths;
DROP TABLE IF EXISTS public.derivation_read_state;
DROP TABLE IF EXISTS public.project_derivation_package_name_version;
DROP TABLE IF EXISTS public.project_derivation_meta;
"#;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(CREATE_TABLES_SQL)
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(DROP_TABLES_SQL)
            .await?;
        Ok(())
    }
}
