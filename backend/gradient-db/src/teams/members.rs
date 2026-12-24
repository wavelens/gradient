/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;

use crate::users::{ScimAccountAccess, scim_account_access_condition};
use sea_orm::sea_query::{Expr, ExprTrait, OnConflict};
use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, JoinType,
    PaginatorTrait, QueryFilter, QuerySelect, RelationTrait,
};
use std::collections::HashSet;

pub async fn sync_group_memberships<C: ConnectionTrait>(
    db: &C,
    user: UserId,
    groups: &[String],
) -> Result<(), DbErr> {
    let current = ETeamUser::find()
        .filter(CTeamUser::User.eq(user))
        .all(db)
        .await?;
    let present: HashSet<TeamId> = current.iter().map(|membership| membership.team).collect();
    let oidc_teams = ETeam::find()
        .filter(CTeam::OidcGroup.is_not_null())
        .filter(
            CTeam::OidcGroup
                .is_in(groups)
                .or(CTeam::Id.is_in(present.iter().copied())),
        )
        .all(db)
        .await?;
    let wanted: HashSet<TeamId> = oidc_teams
        .iter()
        .filter(|team| {
            team.oidc_group
                .as_ref()
                .is_some_and(|group| groups.contains(group))
        })
        .map(|team| team.id)
        .collect();
    let synced: HashSet<TeamId> = oidc_teams.iter().map(|team| team.id).collect();

    for membership in current {
        if membership.source == TeamMemberSource::SignInGroupSync
            && synced.contains(&membership.team)
            && !wanted.contains(&membership.team)
        {
            delete_idp_group_member_unless_last_admin(db, membership).await?;
        }
    }

    for team in wanted.difference(&present) {
        add_team_user_if_absent(
            db,
            MTeamUser {
                id: TeamUserId::now_v7(),
                team: *team,
                user,
                role: TeamRole::Member,
                source: TeamMemberSource::SignInGroupSync,
            },
        )
        .await?;
    }

    Ok(())
}

pub async fn membership<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
    user: UserId,
) -> Result<Option<MTeamUser>, DbErr> {
    ETeamUser::find()
        .filter(CTeamUser::Team.eq(team))
        .filter(CTeamUser::User.eq(user))
        .one(db)
        .await
}

pub async fn admin_count<C: ConnectionTrait>(db: &C, team: TeamId) -> Result<u64, DbErr> {
    ETeamUser::find()
        .filter(CTeamUser::Team.eq(team))
        .filter(CTeamUser::Role.eq(TeamRole::Admin))
        .count(db)
        .await
}

pub async fn members_of<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
) -> Result<Vec<(MTeamUser, Option<MUser>)>, DbErr> {
    ETeamUser::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::team_user::Relation::User.def(),
        )
        .select_also(gradient_entity::user::Entity)
        .filter(CTeamUser::Team.eq(team))
        .all(db)
        .await
}

pub async fn teams_of_user<C: ConnectionTrait>(
    db: &C,
    user: UserId,
) -> Result<Vec<(MTeamUser, Option<MTeam>)>, DbErr> {
    ETeamUser::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::team_user::Relation::Team.def(),
        )
        .select_also(gradient_entity::team::Entity)
        .filter(CTeamUser::User.eq(user))
        .all(db)
        .await
}

pub async fn add_member<C: ConnectionTrait>(
    db: &C,
    membership: MTeamUser,
) -> Result<MTeamUser, DbErr> {
    membership.into_active_model().insert(db).await
}

pub async fn add_team_user_if_absent<C: ConnectionTrait>(
    db: &C,
    membership: MTeamUser,
) -> Result<(), DbErr> {
    ETeamUser::insert(membership.into_active_model())
        .on_conflict(
            OnConflict::columns([CTeamUser::Team, CTeamUser::User])
                .do_nothing()
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn update_member<C: ConnectionTrait>(
    db: &C,
    membership: ATeamUser,
) -> Result<MTeamUser, DbErr> {
    membership.update(db).await
}

pub async fn remove_member<C: ConnectionTrait>(db: &C, membership: MTeamUser) -> Result<(), DbErr> {
    membership.into_active_model().delete(db).await?;
    Ok(())
}

pub async fn memberships_of<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
) -> Result<Vec<MTeamUser>, DbErr> {
    ETeamUser::find()
        .filter(CTeamUser::Team.eq(team))
        .all(db)
        .await
}

pub async fn upsert_scim_member<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
    user: UserId,
) -> Result<(), DbErr> {
    let membership = MTeamUser {
        id: TeamUserId::now_v7(),
        team,
        user,
        role: TeamRole::Member,
        source: TeamMemberSource::ScimGroup,
    };
    ETeamUser::insert(membership.into_active_model())
        .on_conflict(
            OnConflict::columns([CTeamUser::Team, CTeamUser::User])
                .update_column(CTeamUser::Source)
                .action_and_where(
                    Expr::col((gradient_entity::team_user::Entity, CTeamUser::Source))
                        .eq(TeamMemberSource::SignInGroupSync),
                )
                .to_owned(),
        )
        .exec_without_returning(db)
        .await?;
    Ok(())
}

pub async fn delete_idp_group_member_unless_last_admin<C: ConnectionTrait>(
    db: &C,
    membership: MTeamUser,
) -> Result<(), DbErr> {
    if membership.role == TeamRole::Admin {
        crate::lookup::lock_for_admin_change::<ETeam, _>(db, membership.team).await?;
        if admin_count(db, membership.team).await? <= 1 {
            tracing::warn!(
                team = %membership.team,
                user = %membership.user,
                "The last admin of this team left the group at the identity provider. The user stays in the team until the team has another admin."
            );
            return Ok(());
        }
    }
    remove_member(db, membership).await
}

pub async fn delete_old_group_memberships<C: ConnectionTrait>(
    db: &C,
    before: &MTeam,
    after: &MTeam,
) -> Result<(), DbErr> {
    let mut outdated = Vec::new();
    if before.oidc_group.is_some() && after.oidc_group.is_none() {
        outdated.push(TeamMemberSource::SignInGroupSync);
    }
    if before.scim_group.is_some() && before.scim_group != after.scim_group {
        outdated.push(TeamMemberSource::ScimGroup);
    }
    if outdated.is_empty() {
        return Ok(());
    }
    ETeamUser::delete_many()
        .filter(CTeamUser::Team.eq(after.id))
        .filter(CTeamUser::Source.is_in(outdated))
        .exec(db)
        .await?;
    Ok(())
}

pub async fn scim_memberships_of_team<C: ConnectionTrait>(
    db: &C,
    access: &ScimAccountAccess,
    team: TeamId,
) -> Result<Vec<MTeamUser>, DbErr> {
    ETeamUser::find()
        .join(
            JoinType::InnerJoin,
            gradient_entity::team_user::Relation::User.def(),
        )
        .filter(CTeamUser::Team.eq(team))
        .filter(scim_account_access_condition(access))
        .all(db)
        .await
}

pub async fn remove_group_member<C: ConnectionTrait>(
    db: &C,
    team: TeamId,
    user: UserId,
) -> Result<(), DbErr> {
    let membership = membership(db, team, user).await?;
    match membership.filter(|membership| is_group_source(membership.source)) {
        Some(membership) => delete_idp_group_member_unless_last_admin(db, membership).await,
        None => Ok(()),
    }
}

pub fn is_group_source(source: TeamMemberSource) -> bool {
    matches!(
        source,
        TeamMemberSource::ScimGroup | TeamMemberSource::SignInGroupSync
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::{all_statements, mock_db};
    use sea_orm::MockExecResult;

    fn team(group: &str) -> MTeam {
        MTeam {
            id: TeamId::now_v7(),
            oidc_group: Some(group.into()),
            ..Default::default()
        }
    }

    fn membership(team: TeamId, user: UserId, source: TeamMemberSource) -> MTeamUser {
        MTeamUser {
            id: TeamUserId::now_v7(),
            team,
            user,
            role: TeamRole::Member,
            source,
        }
    }

    struct TeamWithGroupMember {
        db: gradient_fixtures::database::TestDatabase,
        conn: sea_orm::DatabaseConnection,
        team: MTeam,
        user: UserId,
    }

    async fn team_with_group_member(
        role: TeamRole,
        source: TeamMemberSource,
    ) -> TeamWithGroupMember {
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let user = crate::rows::insert::<EUser, _>(&conn, gradient_fixtures::rows::user())
            .await
            .expect("the account is written")
            .id;
        let team = crate::rows::insert::<ETeam, _>(
            &conn,
            MTeam {
                scim_group: Some("eng".into()),
                created_by: None,
                ..team("eng")
            },
        )
        .await
        .expect("the team is written");
        crate::rows::insert::<ETeamUser, _>(
            &conn,
            MTeamUser {
                role,
                ..membership(team.id, user, source)
            },
        )
        .await
        .expect("the membership is written");
        TeamWithGroupMember {
            db,
            conn,
            team,
            user,
        }
    }

    async fn add_admin(conn: &sea_orm::DatabaseConnection, team: TeamId) {
        let admin = crate::rows::insert::<EUser, _>(
            conn,
            MUser {
                id: UserId::now_v7(),
                username: "other-admin".into(),
                email: "other-admin@x.io".into(),
                ..gradient_fixtures::rows::user()
            },
        )
        .await
        .expect("the admin is written");
        crate::rows::insert::<ETeamUser, _>(
            conn,
            MTeamUser {
                role: TeamRole::Admin,
                ..membership(team, admin.id, TeamMemberSource::Api)
            },
        )
        .await
        .expect("the admin joins the team");
    }

    #[tokio::test]
    async fn synced_admin_leaves_the_team_with_the_group_unless_no_other_admin_exists() {
        let t = team_with_group_member(TeamRole::Admin, TeamMemberSource::SignInGroupSync).await;

        sync_group_memberships(&t.conn, t.user, &[]).await.unwrap();
        assert!(membership_exists(&t).await, "the last admin stays");

        add_admin(&t.conn, t.team.id).await;
        sync_group_memberships(&t.conn, t.user, &[]).await.unwrap();
        assert!(!membership_exists(&t).await);
        t.db.finish().await;
    }

    async fn membership_exists(t: &TeamWithGroupMember) -> bool {
        super::membership(&t.conn, t.team.id, t.user)
            .await
            .unwrap()
            .is_some()
    }

    #[tokio::test]
    async fn scim_member_takes_over_the_sign_in_group_row_but_no_manual_row() {
        for (source, expected) in [
            (
                TeamMemberSource::SignInGroupSync,
                TeamMemberSource::ScimGroup,
            ),
            (TeamMemberSource::Api, TeamMemberSource::Api),
        ] {
            let t = team_with_group_member(TeamRole::Member, source).await;

            upsert_scim_member(&t.conn, t.team.id, t.user)
                .await
                .unwrap();

            let stored = super::membership(&t.conn, t.team.id, t.user).await.unwrap();
            assert_eq!(stored.unwrap().source, expected);
            t.db.finish().await;
        }
    }

    #[tokio::test]
    async fn members_of_a_group_leave_when_the_team_no_longer_names_the_group() {
        use TeamMemberSource::{Api, ScimGroup, SignInGroupSync};
        let renamed = || Some("renamed".to_owned());
        for (source, oidc_group, scim_group, stays) in [
            (SignInGroupSync, None, Some("eng".to_owned()), false),
            (SignInGroupSync, renamed(), Some("eng".to_owned()), true),
            (ScimGroup, Some("eng".to_owned()), None, false),
            (ScimGroup, Some("eng".to_owned()), renamed(), false),
            (ScimGroup, None, Some("eng".to_owned()), true),
            (Api, None, None, true),
        ] {
            let t = team_with_group_member(TeamRole::Member, source).await;
            let after = MTeam {
                oidc_group,
                scim_group,
                ..t.team.clone()
            };

            delete_old_group_memberships(&t.conn, &t.team, &after)
                .await
                .unwrap();

            assert_eq!(membership_exists(&t).await, stays, "{source:?} {after:?}");
            t.db.finish().await;
        }
    }

    #[tokio::test]
    async fn sign_in_keeps_scim_rows_of_teams_without_an_oidc_group() {
        let user = UserId::now_v7();
        let scim_only = MTeam {
            id: TeamId::now_v7(),
            scim_group: Some("acme".into()),
            ..Default::default()
        };
        let db = mock_db()
            .append_query_results([vec![membership(
                scim_only.id,
                user,
                TeamMemberSource::ScimGroup,
            )]])
            .append_query_results([Vec::<MTeam>::new()])
            .into_connection();

        sync_group_memberships(&db, user, &[]).await.expect("sync");

        let deleted = all_statements(db.into_transaction_log())
            .into_iter()
            .any(|s| s.sql.starts_with("DELETE"));
        assert!(!deleted, "a SCIM membership must survive an OIDC sign-in");
    }

    #[tokio::test]
    async fn sign_in_without_the_group_keeps_scim_rows_of_teams_with_an_oidc_group() {
        let user = UserId::now_v7();
        let both = MTeam {
            scim_group: Some("acme".into()),
            ..team("eng")
        };
        let db = mock_db()
            .append_query_results([vec![membership(both.id, user, TeamMemberSource::ScimGroup)]])
            .append_query_results([vec![both.clone()]])
            .into_connection();

        sync_group_memberships(&db, user, &[]).await.expect("sync");

        let deleted = all_statements(db.into_transaction_log())
            .into_iter()
            .any(|s| s.sql.starts_with("DELETE"));
        assert!(!deleted, "a SCIM membership must survive an OIDC sign-in");
    }

    #[tokio::test]
    async fn sign_in_joins_group_teams_and_leaves_lost_ones_but_keeps_manual_rows() {
        let user = UserId::now_v7();
        let (joined, left, manual) = (team("eng"), team("ops"), team("sales"));
        let db = mock_db()
            .append_query_results([vec![
                membership(left.id, user, TeamMemberSource::SignInGroupSync),
                membership(manual.id, user, TeamMemberSource::Api),
            ]])
            .append_query_results([vec![joined.clone(), left.clone(), manual.clone()]])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .append_exec_results([MockExecResult {
                last_insert_id: 0,
                rows_affected: 1,
            }])
            .into_connection();

        sync_group_memberships(&db, user, &["eng".to_string()])
            .await
            .expect("sync");

        let statements: Vec<String> = all_statements(db.into_transaction_log())
            .into_iter()
            .map(|s| s.sql)
            .collect();
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("DELETE FROM \"team_user\""))
                .count(),
            1
        );
        assert_eq!(
            statements
                .iter()
                .filter(|s| s.starts_with("INSERT INTO \"team_user\""))
                .count(),
            1
        );
    }
}
