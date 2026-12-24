/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::MUser;
use sea_orm::{ConnectionTrait, DbErr};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReservedNameKind {
    Project = 0,
    Cache = 1,
}

crate::sql! {
    NAME_IS_RESERVED_FOR_OTHERS = "SELECT EXISTS (SELECT 1 FROM reserved_name \
         WHERE kind = $1 AND name = $2 AND reserved_until > (now() AT TIME ZONE 'UTC') \
         AND NOT $3 = ANY(former_members)) AS is_reserved",
        params = [Int(0), Text("name"), UserId],
        tier = Hot;
}

pub async fn is_reserved_for_others<C: ConnectionTrait>(
    db: &C,
    kind: ReservedNameKind,
    name: &str,
    user: &MUser,
) -> Result<bool, DbErr> {
    if user.superuser {
        return Ok(false);
    }
    db.query_one_raw(NAME_IS_RESERVED_FOR_OTHERS.bind([
        (kind as i32).into(),
        name.into(),
        user.id.into(),
    ]))
    .await?
    .map_or(Ok(false), |row| row.try_get("", "is_reserved"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::{
        cache, project, project_user, role, team, team_project, team_user, user,
    };
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::rows;
    use gradient_types::consts::BASE_ROLE_VIEW_ID;
    use gradient_types::{EProject, UserId};

    async fn former_member_and_stranger(db: &TestDatabase) -> (MUser, MUser) {
        let conn = db.connection();
        let stranger = MUser {
            id: UserId::now_v7(),
            username: "stranger".into(),
            email: "stranger@example.com".into(),
            ..rows::user()
        };
        crate::rows::insert::<user::Entity, _>(&conn, rows::user())
            .await
            .unwrap();
        crate::rows::insert::<user::Entity, _>(&conn, stranger.clone())
            .await
            .unwrap();
        crate::rows::insert::<role::Entity, _>(&conn, rows::view_role())
            .await
            .unwrap();
        crate::rows::insert::<project::Entity, _>(&conn, rows::project())
            .await
            .unwrap();
        crate::rows::insert::<project_user::Entity, _>(
            &conn,
            rows::project_member(BASE_ROLE_VIEW_ID),
        )
        .await
        .unwrap();
        (rows::user(), stranger)
    }

    async fn is_project_reserved(db: &TestDatabase, name: &str, user: &MUser) -> bool {
        is_reserved_for_others(&db.connection(), ReservedNameKind::Project, name, user)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn renamed_project_name_is_reserved_until_a_project_takes_the_name() {
        let db = TestDatabase::create().await;
        let (member, stranger) = former_member_and_stranger(&db).await;
        let old = rows::project().name;
        assert!(!is_project_reserved(&db, &old, &stranger).await);

        db.execute("UPDATE public.project SET description = 'changed', name = name")
            .await;
        assert!(!is_project_reserved(&db, &old, &stranger).await);
        db.execute("UPDATE public.project SET name = 'renamed'")
            .await;

        assert!(is_project_reserved(&db, &old, &stranger).await);
        assert!(!is_project_reserved(&db, &old, &member).await);
        let superuser = MUser {
            superuser: true,
            ..stranger.clone()
        };
        assert!(!is_project_reserved(&db, &old, &superuser).await);
        assert!(
            !is_reserved_for_others(&db.connection(), ReservedNameKind::Cache, &old, &stranger)
                .await
                .unwrap()
        );

        crate::rows::insert::<project::Entity, _>(
            &db.connection(),
            project::Model {
                id: gradient_types::ProjectId::now_v7(),
                ..rows::project()
            },
        )
        .await
        .unwrap();
        assert!(!is_project_reserved(&db, &old, &stranger).await);
        db.finish().await;
    }

    #[tokio::test]
    async fn deleted_project_name_is_reserved_for_90_days_also_for_team_members() {
        let db = TestDatabase::create().await;
        let conn = db.connection();
        let (member, stranger) = former_member_and_stranger(&db).await;
        let colleague = MUser {
            id: UserId::now_v7(),
            username: "colleague".into(),
            email: "colleague@example.com".into(),
            ..rows::user()
        };
        crate::rows::insert::<user::Entity, _>(&conn, colleague.clone())
            .await
            .unwrap();
        crate::rows::insert::<team::Entity, _>(&conn, rows::team())
            .await
            .unwrap();
        crate::rows::insert::<team_user::Entity, _>(
            &conn,
            team_user::Model {
                user: colleague.id,
                ..rows::team_member(gradient_types::TeamRole::Member)
            },
        )
        .await
        .unwrap();
        crate::rows::insert::<team_project::Entity, _>(
            &conn,
            team_project::Model {
                id: gradient_types::TeamProjectId::now_v7(),
                team: rows::team().id,
                project: rows::project().id,
                role: Some(BASE_ROLE_VIEW_ID),
                includes_users: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

        crate::rows::delete_with_cascade::<EProject>(&conn, rows::project())
            .await
            .unwrap();

        let name = rows::project().name;
        assert!(is_project_reserved(&db, &name, &stranger).await);
        assert!(!is_project_reserved(&db, &name, &member).await);
        assert!(!is_project_reserved(&db, &name, &colleague).await);
        db.execute(
            "UPDATE public.reserved_name SET reserved_until = reserved_until - interval '89 days'",
        )
        .await;
        assert!(is_project_reserved(&db, &name, &stranger).await);
        db.execute(
            "UPDATE public.reserved_name SET reserved_until = reserved_until - interval '1 day'",
        )
        .await;
        assert!(!is_project_reserved(&db, &name, &stranger).await);

        crate::rows::insert::<cache::Entity, _>(&conn, rows::cache())
            .await
            .unwrap();
        db.execute("DELETE FROM public.cache").await;
        assert_eq!(
            db.texts("SELECT name::text FROM public.reserved_name")
                .await,
            [rows::cache().name]
        );
        db.finish().await;
    }
}
