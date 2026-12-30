/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_entity::build::BuildStatus;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::store_path::StorePath;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

const NEWEST_RUNS: u32 = 200;

/// Commits sort by their latest run as branch head. A retry of an older commit can never overtake a newer commit.
fn runs_by_commit_of_branch_head_sql() -> String {
    let normal = i32::from(EvaluationKind::Normal);
    let kinds = [
        EvaluationKind::Normal,
        EvaluationKind::DrvRecovery,
        EvaluationKind::Retry,
    ]
    .map(|kind| i32::from(kind).to_string())
    .join(", ");
    format!(
        "WITH run AS (SELECT e.id, e.status, e.wildcard, e.commit, e.created_at, e.only_evaluate, \
                e.kind = {normal} AND e.commit_was_branch_head AS is_head \
            FROM evaluation e JOIN task t ON t.id = e.task \
            WHERE e.task = $1 AND e.branch = $2 AND e.repository = t.repository AND e.kind IN ({kinds}) \
            ORDER BY e.created_at DESC, e.id DESC LIMIT {NEWEST_RUNS}), \
        head AS (SELECT commit, max(created_at) AS headed_at FROM run WHERE is_head GROUP BY commit)"
    )
}

fn branch_runs_sql() -> String {
    let runs = runs_by_commit_of_branch_head_sql();
    format!(
        "{runs} \
        SELECT run.id AS evaluation, run.status AS evaluation_status, run.wildcard, c.hash AS commit, \
            COALESCE(bj.status_at_evaluation_end, db.status) AS build_status, \
            o.hash AS output_hash, o.package AS output_package \
        FROM head JOIN run ON run.commit = head.commit JOIN \"commit\" c ON c.id = run.commit \
            LEFT JOIN entry_point ep ON ep.evaluation = run.id AND ep.eval = $3 \
            LEFT JOIN build_job bj ON bj.evaluation = run.id AND bj.derivation = ep.derivation \
            LEFT JOIN derivation_build db ON db.id = bj.derivation_build \
            LEFT JOIN derivation_output o ON o.derivation = ep.derivation AND o.name = 'out' \
        ORDER BY head.headed_at DESC, run.created_at DESC, run.id DESC"
    )
}

crate::sql_fn! {
    BRANCH_RUNS = branch_runs_sql,
        params = [TaskId, Text("refs/heads/main"), Text("packages.x86_64-linux.default")],
        tier = Bulk;

    BRANCH_BUILDS_FOR_RELEASE = || format!(
        "{runs} \
        SELECT run.id, run.wildcard, run.created_at \
        FROM head JOIN run ON run.commit = head.commit JOIN \"commit\" c ON c.id = run.commit \
        WHERE run.status IN ({finished}) AND NOT run.only_evaluate AND c.hash <> '' \
        ORDER BY head.headed_at DESC, run.created_at DESC, run.id DESC",
        runs = runs_by_commit_of_branch_head_sql(),
        finished = crate::sql::status::eval_in(&[EvaluationStatus::Completed, EvaluationStatus::Failed]),
    ),
        params = [TaskId, Text("refs/heads/main")];
}

#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct BranchBuildForRelease {
    pub id: EvaluationId,
    pub wildcard: String,
    pub created_at: chrono::NaiveDateTime,
}

pub async fn load_branch_builds_for_release<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
) -> Result<Vec<BranchBuildForRelease>, DbErr> {
    BranchBuildForRelease::find_by_statement(
        BRANCH_BUILDS_FOR_RELEASE
            .bind([task.into_inner().into(), branch_key::branch(branch).into()]),
    )
    .all(db)
    .await
}

#[derive(Clone, Debug, PartialEq, Eq, FromQueryResult)]
pub struct BranchCommitEvaluation {
    pub evaluation: EvaluationId,
    pub evaluation_status: EvaluationStatus,
    pub wildcard: String,
    pub commit: Vec<u8>,
    pub build_status: Option<BuildStatus>,
    pub output_hash: Option<String>,
    pub output_package: Option<String>,
}

impl BranchCommitEvaluation {
    pub fn store_path(&self) -> Option<StorePath> {
        let (hash, package) = (self.output_hash.as_ref()?, self.output_package.as_ref()?);
        Some(StorePath::from_hash_and_name_without_validation(
            hash, package,
        ))
    }

    fn may_contain(&self, attribute: &str) -> bool {
        self.build_status.is_some()
            || self
                .wildcard
                .parse::<Wildcard>()
                .map_or(true, |wildcard| wildcard.matches(attribute))
    }

    fn is_deployable(&self) -> bool {
        self.output_hash.is_some()
            && self
                .build_status
                .is_some_and(BuildStatus::is_terminal_success)
    }

    fn is_undecided(&self) -> bool {
        self.evaluation_status.is_active()
            && self
                .build_status
                .is_none_or(|status| !BuildStatus::TERMINAL.contains(&status))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewestFinishedBuild {
    pub newest: Option<BranchCommitEvaluation>,
    pub deployable: Option<BranchCommitEvaluation>,
    pub newer_run_in_progress: bool,
}

fn summarize_branch_runs(
    runs: Vec<BranchCommitEvaluation>,
    attribute: &str,
) -> NewestFinishedBuild {
    let runs: Vec<_> = runs
        .into_iter()
        .filter(|run| run.may_contain(attribute))
        .collect();
    let deployable = runs.iter().position(BranchCommitEvaluation::is_deployable);

    NewestFinishedBuild {
        newer_run_in_progress: runs[..deployable.unwrap_or(runs.len())]
            .iter()
            .any(BranchCommitEvaluation::is_undecided),
        deployable: deployable.map(|at| runs[at].clone()),
        newest: runs.into_iter().next(),
    }
}

pub async fn load_branch_runs<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    branch: &str,
    attribute: &str,
) -> Result<NewestFinishedBuild, DbErr> {
    let runs = BranchCommitEvaluation::find_by_statement(BRANCH_RUNS.bind([
        task.into_inner().into(),
        branch_key::branch(branch).into(),
        attribute.into(),
    ]))
    .all(db)
    .await?;
    Ok(summarize_branch_runs(runs, attribute))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::{Shape, shape};

    const SYSTEM: &str = "nixosConfigurations.web.config.system.build.toplevel";
    const MAIN: &str = "refs/heads/main";

    struct Run {
        commit: u8,
        branch: &'static str,
        kind: EvaluationKind,
        evaluation: EvaluationStatus,
        build: Option<BuildStatus>,
    }

    const FINISHED: Run = Run {
        commit: 1,
        branch: MAIN,
        kind: EvaluationKind::Normal,
        evaluation: EvaluationStatus::Completed,
        build: Some(BuildStatus::Completed),
    };

    fn declare(shape: Shape, first: EvaluationId, id: EvaluationId, at: usize, run: &Run) -> Shape {
        let mut shape = shape.evaluation(id);
        if id != first {
            shape = shape.same_task_as(first);
        }
        shape = shape
            .commit_hash(&[run.commit; 20])
            .evaluation_status(run.evaluation)
            .evaluation_option(|e| {
                e.branch = run.branch.into();
                e.kind = run.kind;
                e.commit_was_branch_head = true;
                e.wildcard = "nixosConfigurations.*.config.system.build.toplevel".into();
                e.created_at += chrono::Duration::minutes(at as i64);
            });
        match run.build {
            Some(status) => shape
                .derivation(&format!("{at:032}-system.drv"))
                .output(&format!("{at:032}"))
                .build_status(status)
                .job()
                .entry_point(SYSTEM),
            None => shape,
        }
    }

    async fn insert(runs: &[Run]) -> (TestDatabase, Vec<EvaluationId>) {
        let ids: Vec<EvaluationId> = runs.iter().map(|_| EvaluationId::now_v7()).collect();
        let mut declared = shape();
        for (at, run) in runs.iter().enumerate() {
            declared = declare(declared, ids[0], ids[at], at, run);
        }
        let db = declared.into_database().await;
        db.execute(
            "UPDATE evaluation e SET repository = t.repository FROM task t WHERE t.id = e.task",
        )
        .await;
        db.execute(
            "UPDATE evaluation e SET commit = (SELECT min(s.id::text)::uuid FROM \"commit\" s \
             WHERE s.hash = c.hash) FROM \"commit\" c WHERE c.id = e.commit",
        )
        .await;
        (db, ids)
    }

    async fn answer(runs: &[Run]) -> (Option<usize>, Option<usize>, bool) {
        let (db, ids) = insert(runs).await;
        let found = load_branch_runs(&db.connection(), db.task_of(ids[0]).await, "main", SYSTEM)
            .await
            .expect("the query runs");
        db.finish().await;
        let index = |run: &Option<BranchCommitEvaluation>| {
            run.as_ref()
                .map(|run| ids.iter().position(|id| *id == run.evaluation).unwrap())
        };
        (
            index(&found.newest),
            index(&found.deployable),
            found.newer_run_in_progress,
        )
    }

    #[tokio::test]
    async fn builds_for_a_release_are_finished_and_the_newest_commit_comes_first() {
        let commit = |commit, evaluation| Run {
            commit,
            evaluation,
            ..FINISHED
        };
        let (db, ids) = insert(&[
            commit(1, EvaluationStatus::Completed),
            commit(2, EvaluationStatus::Failed),
            commit(3, EvaluationStatus::Aborted),
            commit(4, EvaluationStatus::Building),
            Run {
                kind: EvaluationKind::Retry,
                ..commit(1, EvaluationStatus::Completed)
            },
            Run {
                branch: "pull/7",
                ..commit(5, EvaluationStatus::Completed)
            },
        ])
        .await;
        let task = db.task_of(ids[0]).await;
        let found = load_branch_builds_for_release(&db.connection(), task, "main")
            .await
            .expect("the query runs");
        let found: Vec<EvaluationId> = found.into_iter().map(|build| build.id).collect();
        assert_eq!(found, [ids[1], ids[4], ids[0]]);
        db.finish().await;
    }

    #[tokio::test]
    async fn pull_requests_tags_other_branches_and_input_updates_are_never_deployed() {
        let foreign = |branch, kind| Run {
            commit: 9,
            branch,
            kind,
            ..FINISHED
        };
        let found = answer(&[
            FINISHED,
            foreign("pull/7", EvaluationKind::Normal),
            foreign("refs/tags/main", EvaluationKind::Normal),
            foreign("refs/heads/feature", EvaluationKind::Normal),
            foreign("none", EvaluationKind::Normal),
            foreign(MAIN, EvaluationKind::InputUpdate),
            foreign(MAIN, EvaluationKind::Ssh),
        ])
        .await;

        assert_eq!(found, (Some(0), Some(0), false));
    }

    #[tokio::test]
    async fn retry_of_older_commit_never_replaces_the_newer_commit() {
        let found = answer(&[
            FINISHED,
            Run {
                commit: 2,
                ..FINISHED
            },
            Run {
                kind: EvaluationKind::Retry,
                ..FINISHED
            },
        ])
        .await;

        assert_eq!(found, (Some(1), Some(1), false));
    }

    #[tokio::test]
    async fn retry_of_the_newest_commit_is_deployed_after_its_first_run_failed() {
        let found = answer(&[
            FINISHED,
            Run {
                commit: 2,
                build: Some(BuildStatus::FailedPermanent),
                evaluation: EvaluationStatus::Failed,
                ..FINISHED
            },
            Run {
                commit: 2,
                kind: EvaluationKind::Retry,
                ..FINISHED
            },
        ])
        .await;

        assert_eq!(found, (Some(2), Some(2), false));
    }

    #[tokio::test]
    async fn unfinished_newest_run_leaves_the_last_finished_build_deployable() {
        let found = answer(&[
            FINISHED,
            Run {
                commit: 2,
                evaluation: EvaluationStatus::EvaluatingFlake,
                build: None,
                ..FINISHED
            },
        ])
        .await;

        assert_eq!(found, (Some(1), Some(0), true));
    }

    #[tokio::test]
    async fn finished_system_of_a_run_with_other_failed_builds_is_deployable() {
        let found = answer(&[
            FINISHED,
            Run {
                commit: 2,
                evaluation: EvaluationStatus::Failed,
                ..FINISHED
            },
        ])
        .await;

        assert_eq!(found, (Some(1), Some(1), false));
    }

    #[test]
    fn run_whose_wildcard_excludes_the_attribute_is_ignored() {
        let run = |wildcard: &str, build_status| BranchCommitEvaluation {
            evaluation: EvaluationId::now_v7(),
            evaluation_status: EvaluationStatus::Completed,
            wildcard: wildcard.into(),
            commit: vec![1; 20],
            build_status,
            output_hash: Some("0".repeat(32)),
            output_package: Some("system".into()),
        };
        let system = run(
            "nixosConfigurations.*.config.system.build.toplevel",
            Some(BuildStatus::Completed),
        );
        let found = summarize_branch_runs(vec![run("packages.*.*", None), system.clone()], SYSTEM);

        assert_eq!(found.newest, Some(system));
    }
}
