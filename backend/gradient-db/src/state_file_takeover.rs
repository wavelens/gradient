/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TakenRowKey {
    Project(ProjectId),
    Cache(CacheId),
    Team(TeamId),
    Role(RoleId),
}

impl TakenRowKey {
    pub fn kind(self) -> &'static str {
        match self {
            Self::Project(_) => "project",
            Self::Cache(_) => "cache",
            Self::Team(_) => "team",
            Self::Role(_) => "role",
        }
    }
}

crate::sql! {
    SELECT_REMAINING_PROJECT_ACCESS = "SELECT 'member ' || u.username AS access \
         FROM project_user m JOIN \"user\" u ON u.id = m.\"user\" WHERE m.project = $1 \
         UNION ALL SELECT 'invitation of ' || u.username \
         FROM project_invitation i JOIN \"user\" u ON u.id = i.\"user\" WHERE i.project = $1 \
         UNION ALL SELECT 'team ' || t.name \
         FROM team_project g JOIN team t ON t.id = g.team WHERE g.project = $1 \
         UNION ALL SELECT 'worker ' || worker_id \
         FROM worker_registration WHERE peer_id = $1 AND NOT managed \
         UNION ALL SELECT 'API key ' || name \
         FROM api WHERE owned_by_project = $1 AND NOT managed AND revoked_at IS NULL \
         UNION ALL SELECT 'SSH key ' || name FROM ssh_key WHERE owned_by_project = $1 \
         UNION ALL SELECT 'webhook ' || name FROM webhook WHERE project = $1 AND active \
         ORDER BY access",
        params = [ProjectId],
        tier = Bulk;
    SELECT_REMAINING_CACHE_ACCESS = "SELECT 'member ' || u.username AS access \
         FROM cache_user m JOIN \"user\" u ON u.id = m.\"user\" WHERE m.cache = $1 \
         UNION ALL SELECT 'invitation of ' || u.username \
         FROM cache_invitation i JOIN \"user\" u ON u.id = i.\"user\" WHERE i.cache = $1 \
         UNION ALL SELECT 'team ' || t.name \
         FROM team_cache g JOIN team t ON t.id = g.team WHERE g.cache = $1 \
         UNION ALL SELECT 'project ' || p.name \
         FROM project_cache s JOIN project p ON p.id = s.project \
         WHERE s.cache = $1 AND NOT s.managed \
         UNION ALL SELECT 'API key ' || name \
         FROM api WHERE cache_id = $1 AND NOT managed AND revoked_at IS NULL \
         UNION ALL SELECT 'webhook ' || name FROM webhook WHERE cache = $1 AND active \
         ORDER BY access",
        params = [CacheId],
        tier = Bulk;
    SELECT_REMAINING_TEAM_ACCESS = "SELECT 'member ' || u.username AS access \
         FROM team_user m JOIN \"user\" u ON u.id = m.\"user\" WHERE m.team = $1 \
         UNION ALL SELECT 'invitation of ' || u.username \
         FROM team_invitation i JOIN \"user\" u ON u.id = i.\"user\" WHERE i.team = $1 \
         UNION ALL SELECT 'worker ' || worker_id FROM team_worker WHERE team = $1 AND NOT managed \
         UNION ALL SELECT 'webhook ' || name FROM webhook WHERE team = $1 AND active \
         ORDER BY access",
        params = [NewUuid],
        tier = Bulk;
    SELECT_REMAINING_ROLE_ACCESS = "SELECT 'member ' || u.username AS access \
         FROM project_user m JOIN \"user\" u ON u.id = m.\"user\" WHERE m.role = $1 \
         UNION ALL SELECT 'invitation of ' || u.username \
         FROM project_invitation i JOIN \"user\" u ON u.id = i.\"user\" WHERE i.role = $1 \
         UNION ALL SELECT 'team ' || t.name \
         FROM team_project g JOIN team t ON t.id = g.team WHERE g.role = $1 \
         ORDER BY access",
        params = [NewUuid],
        tier = Bulk;
}

pub async fn list_remaining_access_grants<C: ConnectionTrait>(
    db: &C,
    row: TakenRowKey,
) -> Result<Vec<String>, DbErr> {
    let (query, id): (_, Value) = match row {
        TakenRowKey::Project(id) => (&SELECT_REMAINING_PROJECT_ACCESS, id.into()),
        TakenRowKey::Cache(id) => (&SELECT_REMAINING_CACHE_ACCESS, id.into()),
        TakenRowKey::Team(id) => (&SELECT_REMAINING_TEAM_ACCESS, id.into()),
        TakenRowKey::Role(id) => (&SELECT_REMAINING_ROLE_ACCESS, id.into()),
    };
    db.query_all_raw(query.bind([id]))
        .await?
        .iter()
        .map(|row| row.try_get("", "access"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;

    #[tokio::test]
    async fn remaining_access_lists_people_keys_and_workers_of_the_row() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let role = rows::admin_role();
        let user = rows::user();
        crate::rows::insert::<EUser, _>(&conn, user.clone())
            .await
            .unwrap();
        crate::rows::insert::<ERole, _>(&conn, role.clone())
            .await
            .unwrap();
        crate::rows::insert::<EProject, _>(&conn, rows::project())
            .await
            .unwrap();
        crate::rows::insert::<ETeam, _>(&conn, rows::team())
            .await
            .unwrap();
        crate::rows::insert::<EProjectUser, _>(&conn, rows::project_member(role.id))
            .await
            .unwrap();
        crate::rows::insert::<ETeamUser, _>(
            &conn,
            MTeamUser {
                id: TeamUserId::now_v7(),
                team: rows::team().id,
                user: user.id,
                role: TeamRole::Admin,
                source: TeamMemberSource::Api,
            },
        )
        .await
        .unwrap();
        for (name, managed) in [("ci", false), ("declared", true)] {
            crate::rows::insert::<EApi, _>(
                &conn,
                MApi {
                    id: ApiId::now_v7(),
                    name: name.into(),
                    key: name.into(),
                    managed,
                    created_at: user.created_at,
                    last_used_at: user.created_at,
                    ..Default::default()
                }
                .set_owner_columns(ApiKeyOwner::Project(rows::project().id)),
            )
            .await
            .unwrap();
        }
        let member = format!("member {}", user.username);

        for (row, expected) in [
            (
                TakenRowKey::Project(rows::project().id),
                vec!["API key ci".to_owned(), member.clone()],
            ),
            (TakenRowKey::Team(rows::team().id), vec![member.clone()]),
            (TakenRowKey::Role(role.id), vec![member]),
            (TakenRowKey::Cache(CacheId::now_v7()), vec![]),
        ] {
            let access = list_remaining_access_grants(&conn, row).await.unwrap();
            assert_eq!(access, expected, "{row:?}");
        }
        db.finish().await;
    }
}
