/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared("SET LOCAL lock_timeout = '5s'")
            .await?;
        db.execute_unprepared(
            "DROP TRIGGER IF EXISTS team_user_before_insert_or_update_remap_source_2_to_3 \
                 ON public.team_user; \
             DROP FUNCTION IF EXISTS public.set_team_user_source_from_scim_group_to_sign_in_sync()",
        )
        .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"CREATE FUNCTION public.set_team_user_source_from_scim_group_to_sign_in_sync()
                   RETURNS trigger LANGUAGE plpgsql AS $$
                   BEGIN
                       IF NEW.source = 2 AND (
                           NOT EXISTS (SELECT 1 FROM public."user" u
                                       WHERE u.id = NEW."user" AND u.account_origin = 2)
                           OR NOT EXISTS (SELECT 1 FROM public.team t
                                          WHERE t.id = NEW.team AND t.scim_group IS NOT NULL)
                       ) THEN
                           NEW.source := 3;
                       END IF;
                       RETURN NEW;
                   END;
                   $$;
                   CREATE TRIGGER team_user_before_insert_or_update_remap_source_2_to_3
                       BEFORE INSERT OR UPDATE OF source ON public.team_user FOR EACH ROW
                       EXECUTE FUNCTION public.set_team_user_source_from_scim_group_to_sign_in_sync();"#,
            )
            .await?;
        Ok(())
    }
}
