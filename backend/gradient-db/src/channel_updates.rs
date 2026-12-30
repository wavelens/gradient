/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, anyhow};
use chrono::NaiveDateTime;
use gradient_entity::evaluation::{EvaluationKind, EvaluationStatus};
use gradient_entity::pending_delivery::PendingDeliveryKind;
use gradient_storage::channel_tarball::write_tarball_from_nar;
use gradient_storage::channel_tarball_key;
use gradient_types::input::redact_credentials;
use gradient_types::*;
use sea_orm::sea_query::{LockType, OnConflict};
use sea_orm::{
    ColumnTrait, ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult,
    IntoActiveModel, QueryFilter, QueryOrder, QuerySelect, TransactionTrait, Value,
};
use tokio::io::AsyncRead;

use crate::DbContext;
use crate::evaluations::sbom::not_sbom;
use crate::store_path_content_variant_reader_choice::highest_ranked_trusted_content_variant_by_store_path_hash_for_project;

pub struct ChannelAdvanceCandidate<'a> {
    pub task: &'a MTask,
    pub evaluation: &'a MEvaluation,
    pub commit_hash: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewestHeadEvaluation {
    pub commit_hash: Vec<u8>,
    pub created_at: NaiveDateTime,
}

#[derive(Debug, Clone)]
pub struct ApprovedChannelMove {
    pub task: MTask,
    pub evaluation: MEvaluation,
    pub commit_hash: Vec<u8>,
    pub evaluation_created_at: NaiveDateTime,
}

/// Decide whether a channel task can advance to an evaluation in `candidate`. These conditions apply.
/// - The evaluation state is `Completed`.
/// - The branch is the task's `channel_branch`. The repository is the task's repository. The evaluation does not come from a pull request.
/// - The kind is `Normal`, `Retry`, or `DrvRecovery`.
/// - The wildcard is the task's wildcard.
/// - The commit is the commit of `newest_head`. This commit is not the current commit.
/// - `newest_head` is no older than `evaluation_created_at` of `current_update`.
pub fn channel_should_advance(
    candidate: &ChannelAdvanceCandidate,
    newest_head: Option<&NewestHeadEvaluation>,
    current_update: Option<&MChannelUpdate>,
) -> bool {
    let (task, evaluation) = (candidate.task, candidate.evaluation);
    let Some(channel_branch) = task
        .channel_branch
        .as_deref()
        .filter(|_| task.kind == TaskKind::BuildAndPublishChannel)
    else {
        return false;
    };
    let Some(newest_head) = newest_head else {
        return false;
    };
    evaluation.status == EvaluationStatus::Completed
        && evaluation.task == Some(task.id)
        && evaluation.branch == branch_key::branch(channel_branch)
        && redact_credentials(&evaluation.repository) == redact_credentials(&task.repository)
        && matches!(
            evaluation.kind,
            EvaluationKind::Normal | EvaluationKind::Retry | EvaluationKind::DrvRecovery
        )
        && evaluation.wildcard == task.wildcard
        && candidate.commit_hash == newest_head.commit_hash
        && current_update.is_none_or(|current| {
            current.commit_hash != candidate.commit_hash
                && newest_head.created_at >= current.evaluation_created_at
        })
}

pub async fn latest_normal_evaluation<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    channel_branch: &str,
) -> Result<Option<NewestHeadEvaluation>, DbErr> {
    let Some(evaluation) = EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(CEvaluation::Branch.eq(branch_key::branch(channel_branch)))
        .filter(CEvaluation::Kind.eq(EvaluationKind::Normal))
        .filter(CEvaluation::CommitWasBranchHead.eq(true))
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .one(db)
        .await?
    else {
        return Ok(None);
    };
    Ok(ECommit::find_by_id(evaluation.commit)
        .one(db)
        .await?
        .map(|commit| NewestHeadEvaluation {
            commit_hash: commit.hash,
            created_at: evaluation.created_at,
        }))
}

pub async fn latest_evaluation<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    channel_branch: &str,
) -> Result<Option<MEvaluation>, DbErr> {
    EEvaluation::find()
        .filter(CEvaluation::Task.eq(task))
        .filter(CEvaluation::Branch.eq(branch_key::branch(channel_branch)))
        .filter(not_sbom())
        .order_by_desc(CEvaluation::CreatedAt)
        .order_by_desc(CEvaluation::Id)
        .one(db)
        .await
}

pub async fn latest_channel_update<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Option<MChannelUpdate>, DbErr> {
    EChannelUpdate::find()
        .filter(CChannelUpdate::Task.eq(task))
        .order_by_desc(CChannelUpdate::AdvancedAt)
        .order_by_desc(CChannelUpdate::Id)
        .one(db)
        .await
}

pub async fn get_channel_update_by_id<C: ConnectionTrait>(
    db: &C,
    update: ChannelUpdateId,
) -> Result<Option<MChannelUpdate>, DbErr> {
    EChannelUpdate::find_by_id(update).one(db).await
}

pub async fn latest_for_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    limit: u64,
) -> Result<Vec<MChannelUpdate>, DbErr> {
    EChannelUpdate::find()
        .filter(CChannelUpdate::Task.eq(task))
        .order_by_desc(CChannelUpdate::AdvancedAt)
        .order_by_desc(CChannelUpdate::Id)
        .limit(limit)
        .all(db)
        .await
}

pub async fn pending_delivery_error_with_time<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Option<MPendingDelivery>, DbErr> {
    EPendingDelivery::find()
        .filter(CPendingDelivery::Kind.eq(PendingDeliveryKind::ChannelAdvance))
        .filter(CPendingDelivery::Key.starts_with(format!("{task}:")))
        .filter(CPendingDelivery::DeliveredAt.is_null())
        .filter(CPendingDelivery::LastError.is_not_null())
        .order_by_desc(CPendingDelivery::CreatedAt)
        .one(db)
        .await
}

#[derive(Debug, Clone, FromQueryResult)]
pub struct ChannelUpdateRow {
    pub task: TaskId,
    pub name: String,
    pub display_name: String,
    pub channel_branch: String,
    pub update_id: Option<ChannelUpdateId>,
    pub update_evaluation: Option<EvaluationId>,
    pub update_commit_hash: Option<Vec<u8>>,
    pub update_advanced_at: Option<NaiveDateTime>,
    pub update_has_default_nix: Option<bool>,
    pub update_tarball: Option<String>,
    pub evaluation_id: Option<EvaluationId>,
    pub evaluation_status: Option<EvaluationStatus>,
    pub evaluation_created_at: Option<NaiveDateTime>,
    pub evaluation_graph_version: Option<i64>,
    pub evaluation_commit_hash: Option<Vec<u8>>,
}

fn project_channel_publishing_tasks_sql() -> String {
    format!(
        "SELECT t.id AS task, t.name, t.display_name, t.channel_branch, \
            u.id AS update_id, u.evaluation AS update_evaluation, u.commit_hash AS update_commit_hash, \
            u.advanced_at AS update_advanced_at, u.has_default_nix AS update_has_default_nix, u.tarball AS update_tarball, \
            e.id AS evaluation_id, e.status AS evaluation_status, e.created_at AS evaluation_created_at, \
            e.graph_version AS evaluation_graph_version, c.hash AS evaluation_commit_hash \
        FROM task t \
        LEFT JOIN LATERAL (SELECT cu.id, cu.evaluation, cu.commit_hash, cu.advanced_at, cu.has_default_nix, cu.tarball \
            FROM channel_update cu WHERE cu.task = t.id \
            ORDER BY cu.advanced_at DESC, cu.id DESC LIMIT 1) u ON true \
        LEFT JOIN LATERAL (SELECT ev.id, ev.status, ev.created_at, ev.graph_version, ev.commit \
            FROM evaluation ev WHERE ev.task = t.id AND ev.branch = '{branch_prefix}' || t.channel_branch AND {not_sbom} \
            ORDER BY ev.created_at DESC, ev.id DESC LIMIT 1) e ON true \
        LEFT JOIN commit c ON c.id = e.commit \
        WHERE t.project = $1 AND t.kind = {channel_kind} AND t.channel_branch IS NOT NULL \
        ORDER BY t.name",
        branch_prefix = branch_key::branch(""),
        not_sbom = crate::exclude_sbom_evaluations!("ev"),
        channel_kind = TaskKind::BuildAndPublishChannel as i16,
    )
}

crate::sql_fn! {
    PROJECT_CHANNEL_PUBLISHING_TASKS_WITH_LATEST_UPDATE_AND_EVALUATION = project_channel_publishing_tasks_sql,
        params = [ProjectId];
}

pub async fn channel_tasks_with_latest_state<C: ConnectionTrait>(
    db: &C,
    project: ProjectId,
) -> Result<Vec<ChannelUpdateRow>, DbErr> {
    ChannelUpdateRow::find_by_statement(
        PROJECT_CHANNEL_PUBLISHING_TASKS_WITH_LATEST_UPDATE_AND_EVALUATION
            .bind([Value::Uuid(Some(project.into_inner()))]),
    )
    .all(db)
    .await
}

pub async fn load_approved_channel_advance<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    evaluation: EvaluationId,
) -> Result<Option<ApprovedChannelMove>, DbErr> {
    let Some(task) = ETask::find_by_id(task).one(db).await? else {
        return Ok(None);
    };
    let Some(channel_branch) = task.channel_branch.as_deref() else {
        return Ok(None);
    };
    let Some(evaluation) = EEvaluation::find_by_id(evaluation).one(db).await? else {
        return Ok(None);
    };
    let Some(commit) = ECommit::find_by_id(evaluation.commit).one(db).await? else {
        return Ok(None);
    };
    let newest_head = latest_normal_evaluation(db, task.id, channel_branch).await?;
    let current_update = latest_channel_update(db, task.id).await?;
    let candidate = ChannelAdvanceCandidate {
        task: &task,
        evaluation: &evaluation,
        commit_hash: &commit.hash,
    };
    let Some(newest_head) = newest_head
        .filter(|head| channel_should_advance(&candidate, Some(head), current_update.as_ref()))
    else {
        return Ok(None);
    };
    Ok(Some(ApprovedChannelMove {
        task,
        evaluation,
        commit_hash: commit.hash,
        evaluation_created_at: newest_head.created_at,
    }))
}

pub async fn try_insert_channel_update<C>(
    db: &C,
    approved: &ApprovedChannelMove,
    update: ChannelUpdateId,
    tarball: &str,
    has_default_nix: bool,
) -> Result<bool, DbErr>
where
    C: TransactionTrait<Transaction = DatabaseTransaction>,
{
    let txn = db.begin().await?;
    ETask::find_by_id(approved.task.id)
        .lock(LockType::NoKeyUpdate)
        .one(&txn)
        .await?;
    let Some(fresh) =
        load_approved_channel_advance(&txn, approved.task.id, approved.evaluation.id).await?
    else {
        txn.rollback().await?;
        return Ok(false);
    };
    let inserted = EChannelUpdate::insert(
        MChannelUpdate {
            id: update,
            task: fresh.task.id,
            evaluation: Some(fresh.evaluation.id),
            commit_hash: fresh.commit_hash,
            advanced_at: now(),
            evaluation_created_at: fresh.evaluation_created_at,
            tarball: Some(tarball.to_owned()),
            has_default_nix,
        }
        .into_active_model(),
    )
    .on_conflict(
        OnConflict::columns([CChannelUpdate::Task, CChannelUpdate::Evaluation])
            .do_nothing()
            .to_owned(),
    )
    .exec_without_returning(&txn)
    .await?;
    txn.commit().await?;
    Ok(inserted == 1)
}

pub async fn open_trusted_source_nar(
    ctx: &DbContext,
    project: ProjectId,
    source: &str,
) -> Result<impl AsyncRead + Unpin + use<>> {
    let hash = store_path_hash(source)
        .ok_or_else(|| anyhow!("evaluation source {source} isn't a path in the Nix store"))?;
    let variants = highest_ranked_trusted_content_variant_by_store_path_hash_for_project(
        &ctx.worker_db,
        project,
        &[hash.to_owned()],
    )
    .await?;
    let variant = variants.get(hash).ok_or_else(|| {
        anyhow!("the server storage has no trusted copy of the evaluation source {source} yet")
    })?;
    ctx.storage
        .nar_storage
        .open_uncompressed(&variant.nar_object_storage_key)
        .await?
        .ok_or_else(|| anyhow!("stored object for evaluation source {source} doesn't exist"))
}

/// Move the channel of the task to evaluation on approval from the advance rule. Build a tarball from the stored source NAR. Upload the tarball. Insert the `channel_update` row under the task's lock. Two runs for the same evaluation add one row. The pending delivery queue can retry errors.
pub async fn publish_channel_update(
    ctx: &DbContext,
    task: TaskId,
    evaluation: EvaluationId,
) -> Result<()> {
    let Some(approved) = load_approved_channel_advance(&ctx.worker_db, task, evaluation).await?
    else {
        return Ok(());
    };
    let source = approved
        .evaluation
        .flake_source
        .as_deref()
        .ok_or_else(|| anyhow!("completed evaluation has no store path for its source"))?;
    let nar = open_trusted_source_nar(ctx, approved.task.project, source).await?;
    let written = write_tarball_from_nar(
        nar,
        &tarball_top_dir_name(&approved.task.name, &approved.commit_hash),
        &generated_flake_paths(&approved.evaluation),
    )
    .await
    .context("build the channel tarball")?;

    let update = ChannelUpdateId::now_v7();
    let key = channel_tarball_key(task.into_inner(), update.into_inner());
    let storage = &ctx.storage.nar_storage;
    storage.upload_tarball(&key, &written.tarball_path).await?;
    let inserted = try_insert_channel_update(
        &ctx.worker_db,
        &approved,
        update,
        &key,
        written.has_default_nix,
    )
    .await;
    if !matches!(inserted, Ok(true))
        && let Err(error) = storage.delete_channel_tarball(&key).await
    {
        tracing::warn!(
            error = %error,
            %key,
            "failed to delete the channel tarball after the channel_update insert failed, so later runs of deep garbage collection remove it."
        );
    }
    inserted?;
    Ok(())
}

fn generated_flake_paths(evaluation: &MEvaluation) -> Vec<String> {
    if !evaluation.flake_generated {
        return Vec::new();
    }
    let flake_dir = RepositoryLocation::of(&evaluation.repository).flake_dir;
    ["flake.nix", "flake.lock"]
        .into_iter()
        .map(|name| match flake_dir {
            Some(dir) => format!("{dir}/{name}"),
            None => name.to_owned(),
        })
        .collect()
}

fn tarball_top_dir_name(task_name: &str, commit_hash: &[u8]) -> String {
    let mut short: String = commit_hash.iter().map(|b| format!("{b:02x}")).collect();
    short.truncate(7);
    format!("{task_name}-{short}")
}

fn store_path_hash(path: &str) -> Option<&str> {
    gradient_util::store_path::strip_store_prefix(path)
        .split_once('-')
        .map(|(hash, _)| hash)
        .filter(|hash| !hash.is_empty() && !hash.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use sea_orm::ActiveModelTrait as _;
    use std::io::Read as _;

    const HEAD_COMMIT: &[u8] = &[0xa1; 20];

    #[tokio::test]
    async fn last_failed_delivery_of_a_task_is_found_through_an_index() {
        let database = TestDatabase::create().await;
        let query = "EXPLAIN SELECT * FROM pending_delivery WHERE kind = 7 AND key LIKE 'task:%' \
             AND delivered_at IS NULL AND last_error IS NOT NULL ORDER BY created_at DESC LIMIT 1";
        let plan = database.texts(query).await.join("\n");
        assert!(
            plan.contains("idx-pending_delivery-failed_undelivered"),
            "{plan}"
        );
        database.finish().await;
    }

    const OLDER_COMMIT: &[u8] = &[0x0b; 20];
    const NON_HEAD_COMMIT: &[u8] = &[0xc3; 20];
    const REPOSITORY: &str = "https://example.org/channel/repo";
    const SOURCE_HASH: &str = "7777777777777777777777777777777z";

    fn advance_passing_models() -> (MTask, MEvaluation) {
        let task = MTask {
            id: TaskId::now_v7(),
            kind: TaskKind::BuildAndPublishChannel,
            channel_branch: Some("main".into()),
            repository: REPOSITORY.into(),
            wildcard: "*".into(),
            ..Default::default()
        };
        let evaluation = MEvaluation {
            id: EvaluationId::now_v7(),
            task: Some(task.id),
            status: EvaluationStatus::Completed,
            kind: EvaluationKind::Normal,
            branch: branch_key::branch("main"),
            repository: REPOSITORY.into(),
            wildcard: "*".into(),
            ..Default::default()
        };
        (task, evaluation)
    }

    fn head(created_at: i64) -> NewestHeadEvaluation {
        NewestHeadEvaluation {
            commit_hash: HEAD_COMMIT.to_vec(),
            created_at: chrono::DateTime::from_timestamp(created_at, 0)
                .unwrap()
                .naive_utc(),
        }
    }

    fn current(commit_hash: &[u8], evaluation_created_at: i64) -> MChannelUpdate {
        MChannelUpdate {
            commit_hash: commit_hash.to_vec(),
            evaluation_created_at: head(evaluation_created_at).created_at,
            ..Default::default()
        }
    }

    fn advances(
        task: &MTask,
        evaluation: &MEvaluation,
        commit_hash: &[u8],
        newest_head: Option<NewestHeadEvaluation>,
        current_update: Option<MChannelUpdate>,
    ) -> bool {
        let candidate = ChannelAdvanceCandidate {
            task,
            evaluation,
            commit_hash,
        };
        channel_should_advance(&candidate, newest_head.as_ref(), current_update.as_ref())
    }

    #[test]
    fn every_condition_holding_advances_the_channel() {
        let (task, evaluation) = advance_passing_models();
        assert!(advances(
            &task,
            &evaluation,
            HEAD_COMMIT,
            Some(head(10)),
            None
        ));
        assert!(advances(
            &task,
            &evaluation,
            HEAD_COMMIT,
            Some(head(10)),
            Some(current(OLDER_COMMIT, 10))
        ));
    }

    #[test]
    fn a_task_that_publishes_no_channel_or_an_evaluation_that_is_not_completed_blocks() {
        let (task, evaluation) = advance_passing_models();
        let build_only = MTask {
            kind: TaskKind::BuildOnly,
            ..task.clone()
        };
        let without_branch = MTask {
            channel_branch: None,
            ..task.clone()
        };
        let failed = MEvaluation {
            status: EvaluationStatus::Failed,
            ..evaluation.clone()
        };
        let building = MEvaluation {
            status: EvaluationStatus::Building,
            ..evaluation.clone()
        };
        assert!(!advances(
            &build_only,
            &evaluation,
            HEAD_COMMIT,
            Some(head(1)),
            None
        ));
        assert!(!advances(
            &without_branch,
            &evaluation,
            HEAD_COMMIT,
            Some(head(1)),
            None
        ));
        assert!(!advances(&task, &failed, HEAD_COMMIT, Some(head(1)), None));
        assert!(!advances(
            &task,
            &building,
            HEAD_COMMIT,
            Some(head(1)),
            None
        ));
    }

    #[test]
    fn another_branch_repository_task_or_a_pull_request_blocks() {
        let (task, evaluation) = advance_passing_models();
        for blocked in [
            MEvaluation {
                branch: branch_key::branch("develop"),
                ..evaluation.clone()
            },
            MEvaluation {
                branch: branch_key::pull_request(1),
                ..evaluation.clone()
            },
            MEvaluation {
                repository: "https://example.org/fork/repo".into(),
                ..evaluation.clone()
            },
            MEvaluation {
                task: Some(TaskId::now_v7()),
                ..evaluation.clone()
            },
        ] {
            assert!(
                !advances(&task, &blocked, HEAD_COMMIT, Some(head(1)), None),
                "{blocked:?}"
            );
        }
    }

    #[test]
    fn only_normal_retry_and_drv_recovery_evaluations_advance() {
        let (task, evaluation) = advance_passing_models();
        for (kind, expected) in [
            (EvaluationKind::Normal, true),
            (EvaluationKind::Retry, true),
            (EvaluationKind::DrvRecovery, true),
            (EvaluationKind::InputUpdate, false),
            (EvaluationKind::Ssh, false),
            (EvaluationKind::Sbom, false),
        ] {
            let evaluation = MEvaluation {
                kind,
                ..evaluation.clone()
            };
            assert_eq!(
                advances(&task, &evaluation, HEAD_COMMIT, Some(head(1)), None),
                expected,
                "{kind:?}"
            );
        }
    }

    #[test]
    fn a_wildcard_other_than_the_task_wildcard_blocks() {
        let (task, evaluation) = advance_passing_models();
        let one_attribute = MEvaluation {
            wildcard: "packages.x86_64-linux.hello".into(),
            ..evaluation
        };
        assert!(!advances(
            &task,
            &one_attribute,
            HEAD_COMMIT,
            Some(head(1)),
            None
        ));
    }

    #[test]
    fn a_commit_other_than_the_newest_head_or_the_current_commit_blocks() {
        let (task, evaluation) = advance_passing_models();
        assert!(!advances(&task, &evaluation, HEAD_COMMIT, None, None));
        assert!(!advances(
            &task,
            &evaluation,
            OLDER_COMMIT,
            Some(head(1)),
            None
        ));
        assert!(!advances(
            &task,
            &evaluation,
            HEAD_COMMIT,
            Some(head(1)),
            Some(current(HEAD_COMMIT, 1))
        ));
    }

    #[test]
    fn a_newest_head_older_than_the_current_update_blocks() {
        let (task, evaluation) = advance_passing_models();
        assert!(!advances(
            &task,
            &evaluation,
            HEAD_COMMIT,
            Some(head(5)),
            Some(current(OLDER_COMMIT, 6))
        ));
        assert!(advances(
            &task,
            &evaluation,
            HEAD_COMMIT,
            Some(head(6)),
            Some(current(OLDER_COMMIT, 6))
        ));
    }

    #[test]
    fn the_top_directory_and_generated_files_follow_the_flake_directory() {
        assert_eq!(
            tarball_top_dir_name("stable", HEAD_COMMIT),
            "stable-a1a1a1a"
        );
        let generated = MEvaluation {
            repository: format!("{REPOSITORY}?dir=nix/channel"),
            flake_generated: true,
            ..Default::default()
        };
        assert_eq!(
            generated_flake_paths(&generated),
            ["nix/channel/flake.nix", "nix/channel/flake.lock"]
        );
        assert!(
            generated_flake_paths(&MEvaluation {
                flake_generated: false,
                ..generated
            })
            .is_empty()
        );
        assert_eq!(store_path_hash("/nix/store/abc-source"), Some("abc"));
        assert_eq!(store_path_hash("/tmp/x"), None);
    }

    async fn make_task_evaluation_db() -> (
        TestDatabase,
        DbContext,
        tempfile::TempDir,
        TaskId,
        EvaluationId,
    ) {
        let head = EvaluationId::now_v7();
        let db = shape()
            .evaluation(head)
            .repository(REPOSITORY)
            .task_option(|task| {
                task.name = "stable".into();
                task.kind = TaskKind::BuildAndPublishChannel;
                task.channel_branch = Some("main".into());
            })
            .evaluation_option(|evaluation| {
                evaluation.branch = branch_key::branch("main");
                evaluation.commit_was_branch_head = true;
                evaluation.flake_generated = true;
                evaluation.flake_source = Some(format!("/nix/store/{SOURCE_HASH}-source"));
            })
            .commit_hash(HEAD_COMMIT)
            .cached_path(SOURCE_HASH, "source")
            .mark_cached_path_built_by_team_worker()
            .into_database()
            .await;
        let storage = tempfile::tempdir().unwrap();
        let (ctx, _) = crate::test_ctx::ctx_at(db.connection(), storage.path()).await;

        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("default.nix"), b"{ }: { }\n").unwrap();
        std::fs::write(source.path().join("flake.nix"), b"generated").unwrap();
        std::fs::write(source.path().join("flake.lock"), b"generated").unwrap();
        std::fs::create_dir(source.path().join("lib")).unwrap();
        std::fs::write(source.path().join("lib/x.nix"), b"1").unwrap();
        let mut stream = harmonia_file_nar::NarByteStream::new(source.path().to_path_buf());
        let mut nar = Vec::new();
        while let Some(chunk) = stream.next().await {
            nar.extend_from_slice(&chunk.unwrap());
        }
        let key = db
            .cached_path(SOURCE_HASH)
            .await
            .unwrap()
            .nar_object_storage_key;
        ctx.storage
            .nar_storage
            .put(&key, zstd::encode_all(&nar[..], 0).unwrap())
            .await
            .unwrap();
        let task = db.task_of(head).await;
        (db, ctx, storage, task, head)
    }

    async fn queued_channel_advances(db: &TestDatabase) -> Vec<String> {
        db.texts("SELECT key FROM pending_delivery WHERE kind = 10 ORDER BY created_at, key")
            .await
    }

    async fn insert_completed_retry(
        db: &TestDatabase,
        of: EvaluationId,
        commit_hash: Option<&[u8]>,
    ) -> EvaluationId {
        let conn = db.connection();
        let previous = EEvaluation::find_by_id(of)
            .one(&conn)
            .await
            .unwrap()
            .unwrap();
        let mut commit = previous.commit;
        if let Some(hash) = commit_hash {
            let row = MCommit {
                hash: hash.to_vec(),
                ..gradient_fixtures::rows::build_request_commit()
            };
            commit = row.id;
            ECommit::insert(row.into_active_model())
                .exec_without_returning(&conn)
                .await
                .unwrap();
        }
        let retry = EvaluationId::now_v7();
        EEvaluation::insert(
            MEvaluation {
                id: retry,
                commit,
                status: EvaluationStatus::Completed,
                kind: EvaluationKind::Retry,
                previous: Some(of),
                created_at: now(),
                ..previous
            }
            .into_active_model(),
        )
        .exec_without_returning(&conn)
        .await
        .unwrap();
        retry
    }

    async fn tarball_paths(ctx: &DbContext, key: &str) -> Vec<String> {
        let (_, mut stream) = ctx
            .storage
            .nar_storage
            .open_channel_tarball_stream(key)
            .await
            .unwrap()
            .unwrap();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            bytes.extend_from_slice(&chunk.unwrap());
        }
        let mut archive = tar::Archive::new(zstd::stream::read::Decoder::new(&bytes[..]).unwrap());
        let mut paths: Vec<String> = archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                entry.read_to_end(&mut Vec::new()).unwrap();
                entry.path().unwrap().to_string_lossy().into_owned()
            })
            .collect();
        paths.sort();
        paths
    }

    fn stored_tarballs(storage: &tempfile::TempDir, task: TaskId) -> usize {
        std::fs::read_dir(storage.path().join(format!("channel-tarballs/{task}")))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }

    #[tokio::test]
    async fn completing_an_evaluation_of_a_channel_task_queues_one_channel_advance() {
        let (db, ctx, _storage, task, head) = make_task_evaluation_db().await;
        assert!(queued_channel_advances(&db).await.is_empty());

        db.execute(&format!(
            "UPDATE evaluation SET status = 5 WHERE id = '{head}'"
        ))
        .await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 5 WHERE id = '{head}'"
        ))
        .await;
        let retry = insert_completed_retry(&db, head, None).await;
        assert_eq!(
            queued_channel_advances(&db).await,
            [format!("{task}:{head}"), format!("{task}:{retry}")]
        );

        db.execute(&format!("UPDATE task SET kind = 0 WHERE id = '{task}'"))
            .await;
        insert_completed_retry(&db, head, None).await;
        assert_eq!(queued_channel_advances(&db).await.len(), 2);
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn publishing_the_head_stores_a_tarball_with_one_top_directory_and_no_generated_files() {
        let (db, ctx, _storage, task, head) = make_task_evaluation_db().await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 5 WHERE id = '{head}'"
        ))
        .await;

        publish_channel_update(&ctx, task, head).await.unwrap();

        let updates = db.rows::<EChannelUpdate>().await;
        let [update] = updates.as_slice() else {
            panic!("{updates:?}");
        };
        let evaluation = EEvaluation::find_by_id(head)
            .one(&db.connection())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                update.task,
                update.evaluation,
                update.commit_hash.as_slice(),
                update.evaluation_created_at,
                update.has_default_nix,
            ),
            (task, Some(head), HEAD_COMMIT, evaluation.created_at, true)
        );
        let key = update.tarball.clone().unwrap();
        assert_eq!(
            tarball_paths(&ctx, &key).await,
            [
                "stable-a1a1a1a/",
                "stable-a1a1a1a/default.nix",
                "stable-a1a1a1a/lib/",
                "stable-a1a1a1a/lib/x.nix",
            ]
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn repeated_and_concurrent_deliveries_advance_the_channel_once() {
        let (db, ctx, storage, task, head) = make_task_evaluation_db().await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 5 WHERE id = '{head}'"
        ))
        .await;

        let (first, second) = tokio::join!(
            publish_channel_update(&ctx, task, head),
            publish_channel_update(&ctx, task, head)
        );
        first.unwrap();
        second.unwrap();
        publish_channel_update(&ctx, task, head).await.unwrap();

        assert_eq!(db.rows::<EChannelUpdate>().await.len(), 1);
        assert_eq!(stored_tarballs(&storage, task), 1);
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_retry_of_the_head_inserted_as_completed_advances_the_channel() {
        let (db, ctx, _storage, task, head) = make_task_evaluation_db().await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 6 WHERE id = '{head}'"
        ))
        .await;
        publish_channel_update(&ctx, task, head).await.unwrap();
        assert!(db.rows::<EChannelUpdate>().await.is_empty());

        let retry = insert_completed_retry(&db, head, None).await;
        assert_eq!(
            queued_channel_advances(&db).await,
            [format!("{task}:{retry}")]
        );
        publish_channel_update(&ctx, task, retry).await.unwrap();

        let updates = db.rows::<EChannelUpdate>().await;
        assert_eq!(
            updates.iter().map(|u| u.evaluation).collect::<Vec<_>>(),
            [Some(retry)]
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_retry_of_an_older_commit_does_not_advance_the_channel() {
        let (db, ctx, storage, task, head) = make_task_evaluation_db().await;

        let retry = insert_completed_retry(&db, head, Some(OLDER_COMMIT)).await;
        publish_channel_update(&ctx, task, retry).await.unwrap();

        assert!(db.rows::<EChannelUpdate>().await.is_empty());
        assert_eq!(stored_tarballs(&storage, task), 0);
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_manual_run_of_an_explicit_commit_is_never_the_newest_head() {
        let (db, ctx, storage, task, head) = make_task_evaluation_db().await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 5 WHERE id = '{head}'"
        ))
        .await;
        let manual = insert_completed_retry(&db, head, Some(NON_HEAD_COMMIT)).await;
        let mut row = EEvaluation::find_by_id(manual)
            .one(&db.connection())
            .await
            .unwrap()
            .unwrap()
            .into_active_model();
        row.kind = sea_orm::Set(EvaluationKind::Normal);
        row.previous = sea_orm::Set(None);
        row.commit_was_branch_head = sea_orm::Set(false);
        row.update(&db.connection()).await.unwrap();

        let newest = latest_normal_evaluation(&db.connection(), task, "main")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(newest.commit_hash, HEAD_COMMIT);
        publish_channel_update(&ctx, task, manual).await.unwrap();
        assert!(db.rows::<EChannelUpdate>().await.is_empty());
        assert_eq!(stored_tarballs(&storage, task), 0);

        publish_channel_update(&ctx, task, head).await.unwrap();
        let updates = db.rows::<EChannelUpdate>().await;
        assert_eq!(
            updates.iter().map(|u| u.evaluation).collect::<Vec<_>>(),
            [Some(head)]
        );
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn a_source_missing_from_server_storage_fails_for_a_retry_and_adds_no_update() {
        let (db, ctx, storage, task, head) = make_task_evaluation_db().await;
        db.execute(&format!(
            "UPDATE evaluation SET status = 5, flake_source = '/nix/store/{}-source' \
             WHERE id = '{head}'",
            "8".repeat(32)
        ))
        .await;

        assert!(publish_channel_update(&ctx, task, head).await.is_err());

        assert!(db.rows::<EChannelUpdate>().await.is_empty());
        assert_eq!(stored_tarballs(&storage, task), 0);
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }

    #[tokio::test]
    async fn retention_removes_the_tarball_of_update_21_and_older() {
        let (db, ctx, storage, task, _) = make_task_evaluation_db().await;
        let start = now();
        let mut keys = Vec::new();
        for minute in 0..22 {
            let update = ChannelUpdateId::now_v7();
            let key = channel_tarball_key(task.into_inner(), update.into_inner());
            let staged = storage.path().join("staged");
            std::fs::write(&staged, b"tarball").unwrap();
            ctx.storage
                .nar_storage
                .upload_tarball(&key, &staged)
                .await
                .unwrap();
            EChannelUpdate::insert(
                MChannelUpdate {
                    id: update,
                    task,
                    commit_hash: vec![minute],
                    advanced_at: start + chrono::Duration::minutes(minute.into()),
                    evaluation_created_at: start,
                    tarball: Some(key.clone()),
                    ..Default::default()
                }
                .into_active_model(),
            )
            .exec_without_returning(&db.connection())
            .await
            .unwrap();
            keys.push(key);
        }

        crate::maintenance::gc::cleanup_old_channel_tarballs(&ctx)
            .await
            .unwrap();
        crate::maintenance::gc::cleanup_old_channel_tarballs(&ctx)
            .await
            .unwrap();

        let history = latest_for_task(&db.connection(), task, 100).await.unwrap();
        let kept: Vec<Option<String>> = history.iter().map(|u| u.tarball.clone()).collect();
        let expected: Vec<Option<String>> = keys
            .iter()
            .rev()
            .enumerate()
            .map(|(rank, key)| (rank < 20).then(|| key.clone()))
            .collect();
        assert_eq!(kept, expected);
        for (rank, key) in keys.iter().rev().enumerate() {
            let stored = ctx
                .storage
                .nar_storage
                .open_channel_tarball_stream(key)
                .await
                .unwrap()
                .is_some();
            assert_eq!(stored, rank < 20, "update {}", rank + 1);
        }
        crate::test_ctx::settle(ctx).await;
        db.finish().await;
    }
}
