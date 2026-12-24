/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::error::WebError;
use crate::resource::Resource;
use gradient_pool::ProjectAccess;
use gradient_types::MUser;
use sea_orm::ConnectionTrait;
use uuid::Uuid;

#[derive(Clone)]
pub enum MetricsScope {
    All,
    Projects(CallerProjectAccess),
}

#[derive(Clone, Default)]
pub struct CallerProjectAccess {
    readable: Vec<String>,
    member: Vec<String>,
    signed_in: bool,
}

fn has_all_of(current: &[String], admitted: &[String]) -> bool {
    admitted
        .iter()
        .all(|project| current.binary_search(project).is_ok())
}

impl MetricsScope {
    pub async fn resolve(
        db: &impl ConnectionTrait,
        user: &Option<MUser>,
    ) -> Result<Self, WebError> {
        Self::resolve_listed_projects(db, user, true).await
    }

    pub async fn resolve_listed_projects(
        db: &impl ConnectionTrait,
        user: &Option<MUser>,
        public_listing: bool,
    ) -> Result<Self, WebError> {
        if user.as_ref().is_some_and(|u| u.superuser) {
            return Ok(MetricsScope::All);
        }

        let mut readable: Vec<String> = Vec::new();
        if public_listing {
            for id in gradient_db::projects::public_ids(db).await? {
                readable.push(id.to_string());
            }
        }
        let mut member: Vec<String> = Vec::new();
        if let Some(u) = user {
            for id in gradient_db::projects::ids_reachable_by(db, u.id).await? {
                member.push(id.to_string());
            }
        }

        readable.extend(member.iter().cloned());
        readable.sort();
        readable.dedup();
        member.sort();
        member.dedup();
        Ok(MetricsScope::Projects(CallerProjectAccess {
            readable,
            member,
            signed_in: user.is_some(),
        }))
    }

    pub async fn recheck_metrics_scope_still_visible(
        &self,
        db: &impl ConnectionTrait,
        user: &Option<MUser>,
    ) -> Result<(), WebError> {
        if self.some_admitted_projects_are_no_longer_visible(&Self::resolve(db, user).await?) {
            return Err(WebError::not_found(Resource::Project));
        }
        Ok(())
    }

    fn some_admitted_projects_are_no_longer_visible(&self, current: &MetricsScope) -> bool {
        match (self, current) {
            (_, MetricsScope::All) => false,
            (MetricsScope::All, MetricsScope::Projects(_)) => true,
            (MetricsScope::Projects(admitted), MetricsScope::Projects(current)) => {
                !has_all_of(&current.readable, &admitted.readable)
                    || !has_all_of(&current.member, &admitted.member)
            }
        }
    }

    pub fn restrict_to_member_projects(&self) -> Self {
        match self {
            MetricsScope::All => MetricsScope::All,
            MetricsScope::Projects(access) => MetricsScope::Projects(CallerProjectAccess {
                readable: access.member.clone(),
                ..access.clone()
            }),
        }
    }

    pub fn can_see_all_project_counts(&self) -> bool {
        match self {
            MetricsScope::All => true,
            MetricsScope::Projects(access) => access.signed_in,
        }
    }

    pub fn is_all(&self) -> bool {
        matches!(self, MetricsScope::All)
    }

    pub fn allows(&self, project: &Uuid) -> bool {
        match self {
            MetricsScope::All => true,
            MetricsScope::Projects(access) => access.readable.contains(&project.to_string()),
        }
    }

    /// A worker with no authorization filter (open mode) is superuser-only.
    pub fn worker_projects(&self, project_access: &ProjectAccess) -> Option<Vec<Uuid>> {
        let ProjectAccess::OnlyListedProjects(peers) = project_access else {
            return self.is_all().then(Vec::new);
        };
        let visible: Vec<Uuid> = peers
            .iter()
            .map(|&p| Uuid::from(p))
            .filter(|p| self.allows(p))
            .collect();
        (self.is_all() || !visible.is_empty()).then_some(visible)
    }

    pub fn project_ids(&self) -> Option<Vec<Uuid>> {
        match self {
            MetricsScope::All => None,
            MetricsScope::Projects(access) => Some(
                access
                    .readable
                    .iter()
                    .filter_map(|p| p.parse().ok())
                    .collect(),
            ),
        }
    }

    pub fn project_in_list(&self) -> Option<String> {
        match self {
            MetricsScope::All => None,
            MetricsScope::Projects(access) => Some(
                access
                    .readable
                    .iter()
                    .map(|o| format!("'{o}'"))
                    .collect::<Vec<_>>()
                    .join(","),
            ),
        }
    }
}

#[cfg(test)]
impl CallerProjectAccess {
    pub fn member_of(mut projects: Vec<String>) -> Self {
        projects.sort();
        Self {
            readable: projects.clone(),
            member: projects,
            signed_in: true,
        }
    }

    pub fn visitor_of(mut projects: Vec<String>) -> Self {
        projects.sort();
        Self {
            readable: projects,
            ..Self::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::ids::ProjectId;
    use std::collections::HashSet;

    fn member_of(projects: Vec<String>) -> MetricsScope {
        MetricsScope::Projects(CallerProjectAccess::member_of(projects))
    }

    fn visitor_of(projects: Vec<String>) -> MetricsScope {
        MetricsScope::Projects(CallerProjectAccess::visitor_of(projects))
    }

    #[tokio::test]
    async fn lists_leave_public_projects_out_without_public_listing() {
        use gradient_fixtures::rows;
        let db = gradient_fixtures::database::TestDatabase::create().await;
        let conn = db.connection();
        gradient_db::rows::insert::<gradient_types::EUser, _>(&conn, rows::user())
            .await
            .expect("the user is written");
        let public = rows::public_project();
        gradient_db::rows::insert::<gradient_types::EProject, _>(&conn, public.clone())
            .await
            .expect("the project is written");
        let project = Uuid::from(public.id);

        for user in [None, Some(rows::user())] {
            let listed = MetricsScope::resolve_listed_projects(&conn, &user, true).await;
            assert!(listed.expect("a scope").allows(&project));
            let hidden = MetricsScope::resolve_listed_projects(&conn, &user, false).await;
            assert!(!hidden.expect("a scope").allows(&project));
            let direct = MetricsScope::resolve(&conn, &user).await.expect("a scope");
            assert!(direct.allows(&project));
            assert!(!direct.restrict_to_member_projects().allows(&project));
            assert_eq!(direct.can_see_all_project_counts(), user.is_some());
        }
        db.finish().await;
    }

    #[test]
    fn a_worker_is_seen_through_any_project_it_serves_and_names_only_those() {
        let mine = ProjectId::now_v7();
        let other = ProjectId::now_v7();
        let peers = ProjectAccess::OnlyListedProjects(HashSet::from([mine, other]));
        let member = member_of(vec![Uuid::from(mine).to_string()]);

        assert_eq!(member.worker_projects(&peers), Some(vec![Uuid::from(mine)]));
        assert_eq!(
            member_of(vec![Uuid::now_v7().to_string()]).worker_projects(&peers),
            None
        );
    }

    #[test]
    fn project_set_that_lost_projects_narrows_admitted_metrics_scope() {
        let mut ids: Vec<String> = (0..3).map(|_| Uuid::now_v7().to_string()).collect();
        ids.sort();
        let admitted = member_of(ids[..2].to_vec());

        assert!(
            admitted.some_admitted_projects_are_no_longer_visible(&member_of(ids[..1].to_vec()))
        );
        assert!(
            admitted.some_admitted_projects_are_no_longer_visible(&member_of(ids[1..].to_vec()))
        );
        assert!(!admitted.some_admitted_projects_are_no_longer_visible(&member_of(ids.clone())));
        assert!(
            !admitted.some_admitted_projects_are_no_longer_visible(&member_of(ids[..2].to_vec()))
        );
        assert!(
            admitted.some_admitted_projects_are_no_longer_visible(&visitor_of(ids.clone())),
            "a lost membership ends a stream that shows worker names"
        );
        assert!(!admitted.some_admitted_projects_are_no_longer_visible(&MetricsScope::All));
        assert!(MetricsScope::All.some_admitted_projects_are_no_longer_visible(&member_of(ids)));
    }

    #[test]
    fn an_open_mode_worker_is_superuser_only() {
        assert_eq!(
            MetricsScope::All.worker_projects(&ProjectAccess::AllProjects),
            Some(vec![])
        );
        assert_eq!(
            member_of(vec![]).worker_projects(&ProjectAccess::AllProjects),
            None
        );
    }
}
