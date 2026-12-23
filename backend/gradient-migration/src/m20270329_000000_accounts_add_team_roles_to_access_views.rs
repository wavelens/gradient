/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use sea_orm_migration::prelude::*;

fn project_access_view_sql(team_grant_filter: &str) -> String {
    format!(
        "CREATE OR REPLACE VIEW public.project_access AS \
         SELECT pu.project, pu.\"user\", pu.role, false AS via_team, NULL::uuid AS team \
         FROM public.project_user pu \
         UNION ALL \
         SELECT tp.project, tu.\"user\", tp.role, true AS via_team, tp.team \
         FROM public.team_project tp JOIN public.team_user tu ON tu.team = tp.team \
         WHERE tp.includes_users{team_grant_filter}"
    )
}

fn cache_access_view_sql(team_grant_filter: &str) -> String {
    format!(
        "CREATE OR REPLACE VIEW public.cache_access AS \
         SELECT cu.cache, cu.\"user\", cu.role, false AS via_team, NULL::uuid AS team \
         FROM public.cache_user cu \
         UNION ALL \
         SELECT tc.cache, tu.\"user\", tc.role, true AS via_team, tc.team \
         FROM public.team_cache tc JOIN public.team_user tu ON tu.team = tc.team{team_grant_filter}"
    )
}

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(&project_access_view_sql("")).await?;
        db.execute_unprepared(&cache_access_view_sql("")).await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let db = manager.get_connection();
        db.execute_unprepared(&project_access_view_sql(
            " AND NOT EXISTS (SELECT 1 FROM public.project_user pu \
             WHERE pu.project = tp.project AND pu.\"user\" = tu.\"user\")",
        ))
        .await?;
        db.execute_unprepared(&cache_access_view_sql(
            " WHERE NOT EXISTS (SELECT 1 FROM public.cache_user cu \
             WHERE cu.cache = tc.cache AND cu.\"user\" = tu.\"user\")",
        ))
        .await?;
        Ok(())
    }
}
