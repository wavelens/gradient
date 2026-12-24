/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ColumnTrait, ConnectionTrait, DbErr, EntityTrait, QueryFilter};
use std::collections::HashSet;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ResolvedRecipients {
    pub allowed: Vec<String>,
    pub refused: Vec<String>,
}

pub async fn resolve_mail_recipients<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    recipients: &[String],
    allowed_domains: &[String],
) -> Result<ResolvedRecipients, DbErr> {
    let (teams, addresses): (Vec<String>, Vec<String>) = recipients
        .iter()
        .cloned()
        .partition(|recipient| recipient.starts_with("team:"));
    let refused = blocked_mail_recipients(db, &addresses, allowed_domains).await?;

    let mut allowed = addresses;
    allowed.retain(|address| !refused.contains(address));
    for name in teams.iter().filter_map(|team| team.strip_prefix("team:")) {
        allowed.extend(team_emails(db, project, name).await?);
    }
    allowed.sort();
    allowed.dedup();
    Ok(ResolvedRecipients { allowed, refused })
}

pub async fn blocked_mail_recipients<C: ConnectionTrait>(
    db: &C,
    addresses: &[String],
    allowed_domains: &[String],
) -> Result<Vec<String>, DbErr> {
    let mut blocked = addresses.to_vec();
    blocked.retain(|address| !is_in_domains(address, allowed_domains));
    if blocked.is_empty() {
        return Ok(blocked);
    }
    let confirmed: HashSet<String> = crate::users::active_with_confirmed_email(db, &blocked)
        .await?
        .into_iter()
        .map(|user| user.email.to_lowercase())
        .collect();
    blocked.retain(|address| !confirmed.contains(&address.to_lowercase()));
    Ok(blocked)
}

fn is_in_domains(address: &str, domains: &[String]) -> bool {
    gradient_types::input::validate_email(address).is_ok()
        && address.rsplit_once('@').is_some_and(|(_, domain)| {
            domains
                .iter()
                .any(|allowed| allowed.trim().eq_ignore_ascii_case(domain))
        })
}

pub async fn team_reaches_project_users<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<bool, DbErr> {
    Ok(granted_team(db, project, name).await?.is_some())
}

async fn granted_team<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<Option<TeamId>, DbErr> {
    let Some(team) = ETeam::find().filter(CTeam::Name.eq(name)).one(db).await? else {
        return Ok(None);
    };
    let granted = ETeamProject::find()
        .filter(CTeamProject::Team.eq(team.id))
        .filter(CTeamProject::Project.eq(project))
        .filter(CTeamProject::IncludesUsers.eq(true))
        .one(db)
        .await?
        .is_some();
    Ok(granted.then_some(team.id))
}

async fn team_emails<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
    name: &str,
) -> Result<Vec<String>, DbErr> {
    let Some(team) = granted_team(db, project, name).await? else {
        return Ok(Vec::new());
    };
    let users: Vec<UserId> = ETeamUser::find()
        .filter(CTeamUser::Team.eq(team))
        .all(db)
        .await?
        .into_iter()
        .map(|membership| membership.user)
        .collect();

    Ok(EUser::find()
        .filter(CUser::Id.is_in(users))
        .filter(CUser::Email.ne(""))
        .filter(CUser::EmailVerified.eq(true))
        .filter(CUser::Active.eq(true))
        .all(db)
        .await?
        .into_iter()
        .map(|user| user.email)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::mock::mock_db;

    #[tokio::test]
    async fn a_team_without_access_drops_out_and_the_rest_still_gets_mail() {
        let (granted, revoked) = (
            MTeam {
                id: TeamId::now_v7(),
                name: "eng".into(),
                ..Default::default()
            },
            MTeam {
                id: TeamId::now_v7(),
                name: "gone".into(),
                ..Default::default()
            },
        );
        let member = UserId::now_v7();
        let db = mock_db()
            .append_query_results([vec![MUser {
                email: "Ops@example.com".into(),
                ..Default::default()
            }]])
            .append_query_results([vec![granted.clone()]])
            .append_query_results([vec![MTeamProject {
                team: granted.id,
                includes_users: true,
                ..Default::default()
            }]])
            .append_query_results([vec![MTeamUser {
                team: granted.id,
                user: member,
                ..Default::default()
            }]])
            .append_query_results([vec![MUser {
                id: member,
                email: "alice@example.com".into(),
                email_verified: true,
                active: true,
                ..Default::default()
            }]])
            .append_query_results([vec![revoked]])
            .append_query_results([Vec::<MTeamProject>::new()])
            .into_connection();

        let recipients = resolve_mail_recipients(
            &db,
            ProjectId::now_v7(),
            &[
                "team:eng".into(),
                "ops@example.com".into(),
                "team:gone".into(),
                "stranger@example.net".into(),
                "release@lists.example.org".into(),
                "stranger@sub.lists.example.org".into(),
            ],
            &["Lists.example.org".into()],
        )
        .await
        .expect("resolve");

        assert_eq!(
            recipients,
            ResolvedRecipients {
                allowed: vec![
                    "alice@example.com".into(),
                    "ops@example.com".into(),
                    "release@lists.example.org".into(),
                ],
                refused: vec![
                    "stranger@example.net".into(),
                    "stranger@sub.lists.example.org".into(),
                ],
            }
        );
    }

    #[tokio::test]
    async fn members_without_an_email_address_are_left_out() {
        use gradient_fixtures::rows;
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        let team = crate::rows::insert::<ETeam, _>(
            &conn,
            MTeam {
                created_by: None,
                ..rows::team()
            },
        )
        .await
        .expect("the team is written");
        for (username, email) in [("alice", "alice@example.com"), ("bob", "")] {
            let user = crate::rows::insert::<EUser, _>(
                &conn,
                MUser {
                    id: UserId::now_v7(),
                    username: username.into(),
                    email: email.into(),
                    email_verified: true,
                    ..rows::user()
                },
            )
            .await
            .expect("the user is written");
            crate::rows::insert::<ETeamUser, _>(
                &conn,
                MTeamUser {
                    id: TeamUserId::now_v7(),
                    team: team.id,
                    user: user.id,
                    ..Default::default()
                },
            )
            .await
            .expect("the member is written");
        }
        let project = crate::rows::insert::<EProject, _>(
            &conn,
            MProject {
                created_by: None,
                ..rows::project()
            },
        )
        .await
        .expect("the project is written");
        crate::rows::insert::<ERole, _>(&conn, rows::view_role())
            .await
            .expect("the role is written");
        crate::rows::insert::<ETeamProject, _>(
            &conn,
            MTeamProject {
                id: TeamProjectId::now_v7(),
                team: team.id,
                project: project.id,
                role: Some(gradient_types::consts::BASE_ROLE_VIEW_ID),
                includes_users: true,
                created_at: gradient_types::now(),
                ..Default::default()
            },
        )
        .await
        .expect("the grant is written");

        let recipients =
            resolve_mail_recipients(&conn, project.id, &[format!("team:{}", team.name)], &[])
                .await
                .expect("resolve");

        assert_eq!(recipients.allowed, ["alice@example.com"]);
        assert!(recipients.refused.is_empty());
        db.finish().await;
    }
}
