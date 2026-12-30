/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

use crate::m20270114_000000_add_metric_rollup_time_indexes_and_blocking_shared_build_index_concurrently::{
    create_index_sql, drop_index_sql, run,
};

const CREATE_TABLES_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS public.manufacturer (
    project uuid PRIMARY KEY REFERENCES public.project (id) ON DELETE CASCADE,
    name text,
    contact text,
    security_contact text,
    report_encryption_key text,
    signing_cache uuid REFERENCES public.cache (id) ON DELETE SET NULL,
    managed boolean NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_manufacturer_signing_cache
    ON public.manufacturer (signing_cache) WHERE signing_cache IS NOT NULL;
CREATE TABLE IF NOT EXISTS public.custom_license (
    id uuid PRIMARY KEY,
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    license_ref text NOT NULL,
    name text NOT NULL,
    text text NOT NULL,
    managed boolean NOT NULL,
    UNIQUE (project, license_ref)
);
CREATE TABLE IF NOT EXISTS public.lock_file_parser (
    id uuid PRIMARY KEY,
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    name text NOT NULL,
    file_pattern text NOT NULL,
    pname text,
    text_settings jsonb,
    wasm bytea,
    revision integer NOT NULL,
    managed boolean NOT NULL,
    UNIQUE NULLS NOT DISTINCT (project, file_pattern, pname),
    CHECK (num_nonnulls(text_settings, wasm) <= 1)
);
CREATE TABLE IF NOT EXISTS public.project_file_pattern (
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    file_pattern text NOT NULL,
    executable boolean NOT NULL,
    archive boolean NOT NULL,
    managed boolean NOT NULL,
    PRIMARY KEY (project, file_pattern)
);
CREATE TABLE IF NOT EXISTS public.product (
    id uuid PRIMARY KEY,
    task uuid NOT NULL REFERENCES public.task (id) ON DELETE CASCADE,
    name text NOT NULL,
    packages text[] NOT NULL,
    tag_patterns text[] NOT NULL,
    next_release_branch text,
    publish_only_when_complete boolean NOT NULL,
    attach_to_git_host_release boolean NOT NULL,
    public_page boolean NOT NULL,
    managed boolean NOT NULL,
    UNIQUE (task, name)
);
CREATE TABLE IF NOT EXISTS public.product_release (
    id uuid PRIMARY KEY,
    product uuid NOT NULL REFERENCES public.product (id) ON DELETE CASCADE,
    version text,
    git_tag_name text,
    packages text[] NOT NULL,
    next_release_build uuid REFERENCES public.evaluation (id) ON DELETE SET NULL,
    evaluation uuid REFERENCES public.evaluation (id) ON DELETE SET NULL,
    sbom_evaluation uuid REFERENCES public.evaluation (id) ON DELETE SET NULL,
    serial uuid NOT NULL,
    error text,
    failure smallint,
    exchange_reason text,
    open_question_keys text[],
    all_packages_known boolean,
    changed_since_published boolean,
    numbers_key text,
    unlisted_reason text,
    created_at timestamp without time zone NOT NULL,
    created_by uuid REFERENCES public."user" (id) ON DELETE SET NULL,
    created_by_api_key_id uuid REFERENCES public.api (id) ON DELETE SET NULL,
    UNIQUE (product, version)
);
CREATE UNIQUE INDEX IF NOT EXISTS uq_one_next_release_per_product
    ON public.product_release (product) WHERE version IS NULL;
CREATE INDEX IF NOT EXISTS idx_product_release_product_created_at
    ON public.product_release (product, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_product_release_next_release_build
    ON public.product_release (next_release_build) WHERE next_release_build IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_product_release_evaluation
    ON public.product_release (evaluation) WHERE evaluation IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_product_release_sbom_evaluation
    ON public.product_release (sbom_evaluation) WHERE sbom_evaluation IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_product_release_created_by
    ON public.product_release (created_by) WHERE created_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_product_release_created_by_api_key_id
    ON public.product_release (created_by_api_key_id) WHERE created_by_api_key_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS public.released_sbom (
    id uuid PRIMARY KEY,
    release uuid NOT NULL REFERENCES public.product_release (id) ON DELETE RESTRICT,
    document_version integer NOT NULL,
    commit_hash bytea NOT NULL,
    build_git_tag_name text,
    cyclonedx bytea STORAGE EXTERNAL NOT NULL,
    spdx bytea STORAGE EXTERNAL NOT NULL,
    cyclonedx_signature text,
    spdx_signature text,
    public_key text,
    complete boolean NOT NULL,
    reason text,
    open_questions integer NOT NULL,
    unknown_dependency_package_count integer NOT NULL,
    changes jsonb,
    previous_release_version text,
    attachment_status smallint,
    attachment_message text,
    attachment_url text,
    published_at timestamp without time zone NOT NULL,
    published_by uuid REFERENCES public."user" (id) ON DELETE SET NULL,
    published_by_api_key_id uuid REFERENCES public.api (id) ON DELETE SET NULL,
    server_version text NOT NULL,
    UNIQUE (release, document_version)
);
CREATE INDEX IF NOT EXISTS idx_released_sbom_published_by
    ON public.released_sbom (published_by) WHERE published_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_released_sbom_published_by_api_key_id
    ON public.released_sbom (published_by_api_key_id) WHERE published_by_api_key_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS public.package_field_override (
    id uuid PRIMARY KEY,
    project uuid NOT NULL REFERENCES public.project (id) ON DELETE CASCADE,
    release uuid REFERENCES public.product_release (id) ON DELETE CASCADE,
    answer_key text NOT NULL,
    field smallint NOT NULL,
    question text,
    expected_text text,
    other_package_questions jsonb NOT NULL DEFAULT '[]',
    value jsonb NOT NULL,
    reason text,
    answer_group_id uuid NOT NULL,
    replaced_by uuid REFERENCES public.package_field_override (id) ON DELETE SET NULL,
    created_at timestamp without time zone NOT NULL,
    created_by uuid REFERENCES public."user" (id) ON DELETE SET NULL,
    undone_at timestamp without time zone,
    undone_by uuid REFERENCES public."user" (id) ON DELETE SET NULL
);
CREATE INDEX IF NOT EXISTS idx_package_field_override_active
    ON public.package_field_override (project, answer_key, field, created_at DESC)
    WHERE undone_at IS NULL;
CREATE INDEX IF NOT EXISTS idx_package_field_override_project_created_at
    ON public.package_field_override (project, created_at DESC);
CREATE INDEX IF NOT EXISTS idx_package_field_override_release
    ON public.package_field_override (release) WHERE release IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_package_field_override_answer_group_id
    ON public.package_field_override (answer_group_id);
CREATE INDEX IF NOT EXISTS idx_package_field_override_replaced_by
    ON public.package_field_override (replaced_by) WHERE replaced_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_package_field_override_created_by
    ON public.package_field_override (created_by) WHERE created_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_package_field_override_undone_by
    ON public.package_field_override (undone_by) WHERE undone_by IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_package_read_paths_hash
    ON public.package_read_paths (hash, project);
"#;

const DROP_TABLES_SQL: &str = r#"
DROP INDEX IF EXISTS public.idx_package_read_paths_hash;
DROP TABLE IF EXISTS public.package_field_override;
DROP TABLE IF EXISTS public.released_sbom;
DROP TABLE IF EXISTS public.product_release;
DROP TABLE IF EXISTS public.product;
DROP TABLE IF EXISTS public.project_file_pattern;
DROP TABLE IF EXISTS public.lock_file_parser;
DROP TABLE IF EXISTS public.custom_license;
DROP TABLE IF EXISTS public.manufacturer;
"#;

const FLAKE_SOURCE_HASH_INDEX: (&str, &str) = (
    "idx_evaluation_flake_source_hash",
    "ON public.evaluation USING btree (substr(flake_source, length('/nix/store/') + 1, 32)) \
     WHERE flake_source IS NOT NULL",
);

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    fn use_transaction(&self) -> Option<bool> {
        Some(false)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let (name, definition) = FLAKE_SOURCE_HASH_INDEX;
        run(
            manager,
            vec![
                CREATE_TABLES_SQL.to_owned(),
                drop_index_sql(name),
                create_index_sql(name, definition),
            ],
        )
        .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        run(
            manager,
            vec![
                drop_index_sql(FLAKE_SOURCE_HASH_INDEX.0),
                DROP_TABLES_SQL.to_owned(),
            ],
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_migration_builds_its_evaluation_index_outside_a_transaction() {
        assert_eq!(Migration.use_transaction(), Some(false));
    }
}
