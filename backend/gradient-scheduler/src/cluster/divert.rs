/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_db::scheduling::cluster::MemberOf;
use gradient_entity::cluster_job::ClusterJobStatus;
use gradient_types::ids::{DerivationBuildId, EvaluationId, ExecJobId};
use sea_orm::{ConnectionTrait, DbErr};

use crate::jobs::{build_job_key, eval_job_key, exec_job_key};

pub(crate) enum Route {
    Single,
    Member(Box<MemberOf>),
    Held,
    Dead,
}

pub(crate) struct Membership {
    by_key: HashMap<String, MemberOf>,
}

impl Membership {
    pub(crate) async fn load<C: ConnectionTrait>(
        db: &C,
        evaluations: &[EvaluationId],
        shared_builds: &[DerivationBuildId],
        exec_jobs: &[ExecJobId],
    ) -> Result<Self, DbErr> {
        let by_key = gradient_db::scheduling::cluster::cluster_membership(
            db,
            evaluations,
            shared_builds,
            exec_jobs,
        )
        .await?
        .into_iter()
        .filter_map(|of| {
            let member = &of.member;
            let key = match (member.evaluation, member.derivation_build, member.exec_job) {
                (Some(e), _, _) => eval_job_key(e, member_index(&of)),
                (None, Some(a), _) => build_job_key(a),
                (None, None, Some(job)) => exec_job_key(job),
                (None, None, None) => return None,
            };
            Some((key, of))
        })
        .collect();
        Ok(Self { by_key })
    }

    pub(crate) fn eval_routes(&self, evaluation: EvaluationId) -> Vec<(u16, String, Route)> {
        let mut routes: Vec<(u16, String, Route)> = self
            .by_key
            .iter()
            .filter(|(_, of)| of.member.evaluation == Some(evaluation))
            .map(|(key, of)| (member_index(of), key.clone(), self.route(key)))
            .collect();
        if routes.is_empty() || self.has_failed_split(evaluation) {
            routes.clear();
            routes.push((0, eval_job_key(evaluation, 0), Route::Single));
        }

        routes.sort_by_key(|(index, ..)| *index);
        routes
    }

    pub(crate) fn has_cluster(&self, evaluation: EvaluationId) -> bool {
        self.by_key
            .values()
            .any(|of| of.member.evaluation == Some(evaluation))
    }

    fn has_failed_split(&self, evaluation: EvaluationId) -> bool {
        self.by_key.values().any(|of| {
            of.member.evaluation == Some(evaluation)
                && of.member.eval_index.is_some()
                && of.cluster.status == ClusterJobStatus::Failed
        })
    }

    pub(crate) fn route(&self, key: &str) -> Route {
        match self.by_key.get(key).map(|of| (of, of.cluster.status)) {
            None | Some((_, ClusterJobStatus::Completed)) => Route::Single,
            Some((of, ClusterJobStatus::Queued)) => Route::Member(Box::new(of.clone())),
            Some((_, ClusterJobStatus::Running)) => Route::Held,
            Some((_, ClusterJobStatus::Failed | ClusterJobStatus::Aborted)) => Route::Dead,
        }
    }
}

fn member_index(of: &MemberOf) -> u16 {
    of.member
        .eval_index
        .and_then(|index| u16::try_from(index).ok())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_types::ids::ClusterJobId;

    fn membership(status: ClusterJobStatus) -> Membership {
        let mut of = crate::cluster::book::book_tests::member_of(ClusterJobId::now_v7(), 1);
        of.cluster.status = status;
        Membership {
            by_key: HashMap::from([("build:a".to_owned(), of)]),
        }
    }

    #[test]
    fn a_member_routes_by_its_clusters_status() {
        let route = |status| membership(status).route("build:a");

        assert!(matches!(route(ClusterJobStatus::Queued), Route::Member(_)));
        assert!(matches!(route(ClusterJobStatus::Running), Route::Held));
        assert!(matches!(route(ClusterJobStatus::Completed), Route::Single));
        assert!(matches!(route(ClusterJobStatus::Failed), Route::Dead));
        assert!(matches!(route(ClusterJobStatus::Aborted), Route::Dead));
        assert!(matches!(
            membership(ClusterJobStatus::Queued).route("eval:x"),
            Route::Single
        ));
    }
}
