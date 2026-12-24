/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

const NAMED_TABLES: [(&str, i32); 2] = [("project", 0), ("cache", 1)];

const TABLE_SQL: &str = r#"CREATE TABLE IF NOT EXISTS public.reserved_name (
    kind integer NOT NULL,
    name character varying NOT NULL,
    reserved_until timestamp without time zone NOT NULL,
    former_members uuid[] NOT NULL,
    PRIMARY KEY (kind, name)
)"#;

const RELEASE_FUNCTION_SQL: &str = r#"CREATE OR REPLACE FUNCTION public.release_name_reservation() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
BEGIN
    DELETE FROM public.reserved_name WHERE kind = TG_ARGV[0]::integer AND name = NEW.name;
    RETURN NULL;
END;
$$"#;

fn save_function_sql(table: &str) -> String {
    format!(
        r#"CREATE OR REPLACE FUNCTION public.save_old_{table}_name_with_members() RETURNS trigger
    LANGUAGE plpgsql
    AS $$
DECLARE
    current_time_utc timestamp := now() AT TIME ZONE 'UTC';
BEGIN
    DELETE FROM public.reserved_name WHERE reserved_until <= current_time_utc;
    INSERT INTO public.reserved_name (kind, name, reserved_until, former_members)
    VALUES (
        TG_ARGV[0]::integer,
        OLD.name,
        current_time_utc + interval '90 days',
        ARRAY(SELECT DISTINCT a."user" FROM public.{table}_access a WHERE a.{table} = OLD.id)
    )
    ON CONFLICT (kind, name) DO UPDATE
    SET reserved_until = EXCLUDED.reserved_until, former_members = EXCLUDED.former_members;
    RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END;
END;
$$"#
    )
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(TABLE_SQL).await?;
        db.execute_unprepared(RELEASE_FUNCTION_SQL).await?;
        for (table, kind) in NAMED_TABLES {
            db.execute_unprepared(&save_function_sql(table)).await?;
            for statement in [
                format!(
                    "CREATE OR REPLACE TRIGGER save_old_name_before_delete BEFORE DELETE \
                     ON public.{table} FOR EACH ROW \
                     EXECUTE FUNCTION public.save_old_{table}_name_with_members({kind})"
                ),
                format!(
                    "CREATE OR REPLACE TRIGGER save_old_name_before_rename BEFORE UPDATE OF name \
                     ON public.{table} FOR EACH ROW WHEN (OLD.name IS DISTINCT FROM NEW.name) \
                     EXECUTE FUNCTION public.save_old_{table}_name_with_members({kind})"
                ),
                format!(
                    "CREATE OR REPLACE TRIGGER release_name_after_insert_or_rename \
                     AFTER INSERT OR UPDATE OF name ON public.{table} FOR EACH ROW \
                     EXECUTE FUNCTION public.release_name_reservation({kind})"
                ),
            ] {
                db.execute_unprepared(&statement).await?;
            }
        }
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        for (table, _) in NAMED_TABLES {
            for trigger in [
                "save_old_name_before_delete",
                "save_old_name_before_rename",
                "release_name_after_insert_or_rename",
            ] {
                db.execute_unprepared(&format!(
                    "DROP TRIGGER IF EXISTS {trigger} ON public.{table}"
                ))
                .await?;
            }
            db.execute_unprepared(&format!(
                "DROP FUNCTION IF EXISTS public.save_old_{table}_name_with_members()"
            ))
            .await?;
        }
        db.execute_unprepared("DROP FUNCTION IF EXISTS public.release_name_reservation()")
            .await?;
        db.execute_unprepared("DROP TABLE IF EXISTS public.reserved_name")
            .await?;
        Ok(())
    }
}
