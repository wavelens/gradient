/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::get_or_insert::insert_row_or_return_stored_row_on_conflict;
use gradient_types::*;
use sea_orm::sea_query::Expr;
use sea_orm::{
    ColumnTrait, ConnectionTrait, DbErr, EntityTrait, IntoActiveModel, QueryFilter, QueryOrder,
};

pub async fn add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals<
    C: ConnectionTrait,
>(
    db: &C,
    approval: MForkPullRequestApproval,
) -> Result<MForkPullRequestApproval, DbErr> {
    delete_stale_commit_approvals(
        db,
        approval.task,
        approval.pr_number as u64,
        &approval.commit_hash,
        approval.created_at,
    )
    .await?;

    Ok(insert_row_or_return_stored_row_on_conflict(
        db,
        approval.into_active_model(),
        [
            CForkPullRequestApproval::Task,
            CForkPullRequestApproval::PrNumber,
            CForkPullRequestApproval::CommitHash,
        ],
    )
    .await?
    .stored_row)
}

pub async fn delete_stale_commit_approvals<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    commit_hash: &[u8],
    recorded_until: chrono::NaiveDateTime,
) -> Result<u64, DbErr> {
    Ok(EForkPullRequestApproval::delete_many()
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .filter(CForkPullRequestApproval::CommitHash.ne(commit_hash.to_vec()))
        .filter(CForkPullRequestApproval::ApprovedAt.is_null())
        .filter(CForkPullRequestApproval::CreatedAt.lte(recorded_until))
        .exec(db)
        .await?
        .rows_affected)
}

pub async fn is_commit_approved_by_maintainer_for_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    commit_hash: &[u8],
) -> Result<bool, DbErr> {
    Ok(EForkPullRequestApproval::find()
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .filter(CForkPullRequestApproval::CommitHash.eq(commit_hash.to_vec()))
        .filter(CForkPullRequestApproval::ApprovedAt.is_not_null())
        .one(db)
        .await?
        .is_some())
}

pub async fn is_commit_waiting_for_approval_for_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    commit_hash: &[u8],
) -> Result<bool, DbErr> {
    Ok(
        get_pending_pull_request_approval_for_task_commit(db, task, pr_number, commit_hash)
            .await?
            .is_some(),
    )
}

pub async fn list_waiting_approvals<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
) -> Result<Vec<MForkPullRequestApproval>, DbErr> {
    EForkPullRequestApproval::find()
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::ApprovedAt.is_null())
        .order_by_desc(CForkPullRequestApproval::CreatedAt)
        .all(db)
        .await
}

pub async fn get_newest_pending_pull_request_approval_for_task<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
) -> Result<Option<MForkPullRequestApproval>, DbErr> {
    EForkPullRequestApproval::find()
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .filter(CForkPullRequestApproval::ApprovedAt.is_null())
        .order_by_desc(CForkPullRequestApproval::CreatedAt)
        .one(db)
        .await
}

pub async fn get_pending_pull_request_approval_for_task_commit<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    commit_hash: &[u8],
) -> Result<Option<MForkPullRequestApproval>, DbErr> {
    EForkPullRequestApproval::find()
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .filter(CForkPullRequestApproval::CommitHash.eq(commit_hash.to_vec()))
        .filter(CForkPullRequestApproval::ApprovedAt.is_null())
        .one(db)
        .await
}

pub async fn find_approval_by_check_run_id<C: ConnectionTrait>(
    db: &C,
    check_run_id: i64,
) -> Result<Option<MForkPullRequestApproval>, DbErr> {
    EForkPullRequestApproval::find()
        .filter(CForkPullRequestApproval::CheckRunId.eq(check_run_id))
        .one(db)
        .await
}

/// Two simultaneous approvals can start only one evaluation because of the `approved_at IS NULL` filter.
pub async fn mark_pull_request_approval_approved<C: ConnectionTrait>(
    db: &C,
    approval: PullRequestApprovalId,
    maintainer_login: &str,
) -> Result<Option<MForkPullRequestApproval>, DbErr> {
    Ok(EForkPullRequestApproval::update_many()
        .col_expr(
            CForkPullRequestApproval::ApprovingMaintainerLogin,
            Expr::value(maintainer_login),
        )
        .col_expr(
            CForkPullRequestApproval::ApprovedAt,
            Expr::value(gradient_types::now()),
        )
        .filter(CForkPullRequestApproval::Id.eq(approval))
        .filter(CForkPullRequestApproval::ApprovedAt.is_null())
        .exec_with_returning(db)
        .await?
        .into_iter()
        .next())
}

pub async fn mark_pull_request_approval_waiting<C: ConnectionTrait>(
    db: &C,
    task: TaskId,
    pr_number: u64,
    commit_hash: &[u8],
    maintainer_login: &str,
) -> Result<Option<MForkPullRequestApproval>, DbErr> {
    Ok(EForkPullRequestApproval::update_many()
        .col_expr(
            CForkPullRequestApproval::ApprovingMaintainerLogin,
            Expr::value(Option::<String>::None),
        )
        .col_expr(
            CForkPullRequestApproval::ApprovedAt,
            Expr::value(Option::<chrono::NaiveDateTime>::None),
        )
        .filter(CForkPullRequestApproval::Task.eq(task))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .filter(CForkPullRequestApproval::CommitHash.eq(commit_hash.to_vec()))
        .filter(CForkPullRequestApproval::ApprovedAt.is_not_null())
        .filter(CForkPullRequestApproval::ApprovingMaintainerLogin.eq(maintainer_login))
        .exec_with_returning(db)
        .await?
        .into_iter()
        .next())
}

pub async fn delete_approvals_for_tasks<C: ConnectionTrait>(
    db: &C,
    tasks: &[TaskId],
    pr_number: u64,
) -> Result<u64, DbErr> {
    Ok(EForkPullRequestApproval::delete_many()
        .filter(CForkPullRequestApproval::Task.is_in(tasks.iter().copied()))
        .filter(CForkPullRequestApproval::PrNumber.eq(pr_number as i64))
        .exec(db)
        .await?
        .rows_affected)
}

pub async fn store_approval_check_run_id<C: ConnectionTrait>(
    db: &C,
    approval: PullRequestApprovalId,
    check_run_id: i64,
) -> Result<(), DbErr> {
    EForkPullRequestApproval::update_many()
        .col_expr(
            CForkPullRequestApproval::CheckRunId,
            Expr::value(check_run_id),
        )
        .filter(CForkPullRequestApproval::Id.eq(approval))
        .exec(db)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_fixtures::database::TestDatabase;
    use gradient_fixtures::shape::shape;
    use gradient_fixtures::test_date;
    use gradient_types::triggers::TriggerType;

    const APPROVAL_TEST_PULL_REQUEST_NUMBER: u64 = 7;

    async fn create_test_database_with_task_and_pull_request_trigger()
    -> (TestDatabase, TaskId, TaskTriggerId) {
        let (evaluation, trigger) = (EvaluationId::now_v7(), TaskTriggerId::now_v7());
        let db = shape()
            .evaluation(evaluation)
            .trigger(
                trigger,
                TriggerType::ReporterPullRequest,
                serde_json::json!({}),
                true,
                None,
            )
            .into_database()
            .await;
        let task = db.task_of(evaluation).await;
        (db, task, trigger)
    }

    fn build_pending_fork_pull_request_approval(
        task: TaskId,
        trigger: TaskTriggerId,
        commit_hash: u8,
        minutes: i64,
    ) -> MForkPullRequestApproval {
        MForkPullRequestApproval {
            id: PullRequestApprovalId::now_v7(),
            task,
            trigger,
            pr_number: APPROVAL_TEST_PULL_REQUEST_NUMBER as i64,
            pr_author: "external".into(),
            commit_hash: vec![commit_hash; 20],
            created_at: test_date() + chrono::Duration::minutes(minutes),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn storing_pending_approval_for_new_commit_removes_older_pending_approvals_keeps_approved_approvals_and_returns_existing_row_for_same_commit()
     {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        let approved =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, 1, 0),
            )
            .await
            .expect("the first commit is stored");
        mark_pull_request_approval_approved(&conn, approved.id, "maintainer")
            .await
            .expect("the first commit is approved");
        let replaced =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, 2, 1),
            )
            .await
            .expect("the second commit is stored");

        let newest =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, 3, 2),
            )
            .await
            .expect("the third commit is stored");
        let again =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, 3, 3),
            )
            .await
            .expect("the third commit is stored again");

        assert_eq!(again.id, newest.id);
        let mut kept: Vec<_> = db
            .rows::<EForkPullRequestApproval>()
            .await
            .into_iter()
            .map(|row| row.id)
            .collect();
        kept.sort();
        let mut expected = vec![approved.id, newest.id];
        expected.sort();
        assert_eq!(kept, expected);
        assert!(!kept.contains(&replaced.id));
        let pending = get_newest_pending_pull_request_approval_for_task(
            &conn,
            task,
            APPROVAL_TEST_PULL_REQUEST_NUMBER,
        )
        .await
        .expect("the pending approval loads");
        assert_eq!(pending.map(|row| row.id), Some(newest.id));
        db.finish().await;
    }

    #[tokio::test]
    async fn an_event_received_earlier_keeps_the_newer_waiting_commit() {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        for (commit, received_at_minute) in [(2, 1), (1, 0)] {
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, commit, received_at_minute),
            )
            .await
            .expect("the commit is stored");
        }

        let newest = get_newest_pending_pull_request_approval_for_task(
            &conn,
            task,
            APPROVAL_TEST_PULL_REQUEST_NUMBER,
        )
        .await
        .expect("the pending approval loads");
        assert_eq!(newest.map(|row| row.commit_hash), Some(vec![2; 20]));
        db.finish().await;
    }

    #[tokio::test]
    async fn test_approve_marks_approval_approved_second_approve_returns_none_and_find_by_check_run_id()
     {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        let pending =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &conn,
                build_pending_fork_pull_request_approval(task, trigger, 1, 0),
            )
            .await
            .expect("the commit is stored");
        store_approval_check_run_id(&conn, pending.id, 4242)
            .await
            .expect("the check run id is stored");
        let approved_before = is_commit_approved_by_maintainer_for_task(
            &conn,
            task,
            APPROVAL_TEST_PULL_REQUEST_NUMBER,
            &[1; 20],
        )
        .await
        .expect("the approval state loads");
        let pending_for_commit = get_pending_pull_request_approval_for_task_commit(
            &conn,
            task,
            APPROVAL_TEST_PULL_REQUEST_NUMBER,
            &[1; 20],
        )
        .await
        .expect("the pending approval of the commit loads");
        let pending_for_other_commit = get_pending_pull_request_approval_for_task_commit(
            &conn,
            task,
            APPROVAL_TEST_PULL_REQUEST_NUMBER,
            &[2; 20],
        )
        .await
        .expect("the pending approval of another commit loads");

        let first = mark_pull_request_approval_approved(&conn, pending.id, "maintainer")
            .await
            .expect("the first approval succeeds");
        let second = mark_pull_request_approval_approved(&conn, pending.id, "other")
            .await
            .expect("the second approval succeeds");

        assert!(!approved_before);
        assert_eq!(pending_for_commit.map(|row| row.id), Some(pending.id));
        assert!(pending_for_other_commit.is_none());
        assert!(
            get_pending_pull_request_approval_for_task_commit(
                &conn,
                task,
                APPROVAL_TEST_PULL_REQUEST_NUMBER,
                &[1; 20]
            )
            .await
            .expect("the pending approval of the approved commit loads")
            .is_none()
        );
        assert_eq!(
            first.and_then(|row| row.approving_maintainer_login),
            Some("maintainer".to_owned())
        );
        assert!(second.is_none());
        assert!(
            is_commit_approved_by_maintainer_for_task(
                &conn,
                task,
                APPROVAL_TEST_PULL_REQUEST_NUMBER,
                &[1; 20]
            )
            .await
            .expect("the approval state loads")
        );
        assert!(
            !is_commit_approved_by_maintainer_for_task(
                &conn,
                task,
                APPROVAL_TEST_PULL_REQUEST_NUMBER,
                &[2; 20]
            )
            .await
            .expect("the approval state loads")
        );
        let found = find_approval_by_check_run_id(&conn, 4242)
            .await
            .expect("the lookup succeeds");
        assert_eq!(found.map(|row| row.id), Some(pending.id));
        db.finish().await;
    }

    #[tokio::test]
    async fn get_pending_pull_request_approval_for_task_commit_returns_row_for_named_commit_and_none_for_unknown_commit_or_other_pull_request_number()
     {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        let mut inserted = Vec::new();
        for (commit_hash, minutes) in [(1, 0), (2, 1)] {
            inserted.push(
                crate::rows::insert::<EForkPullRequestApproval, _>(
                    &conn,
                    build_pending_fork_pull_request_approval(task, trigger, commit_hash, minutes),
                )
                .await
                .expect("the pending approval is written"),
            );
        }

        let mut found = Vec::new();
        for (pr_number, commit_hash) in [
            (APPROVAL_TEST_PULL_REQUEST_NUMBER, [1; 20]),
            (APPROVAL_TEST_PULL_REQUEST_NUMBER, [2; 20]),
            (APPROVAL_TEST_PULL_REQUEST_NUMBER, [3; 20]),
            (APPROVAL_TEST_PULL_REQUEST_NUMBER + 1, [1; 20]),
        ] {
            found.push(
                get_pending_pull_request_approval_for_task_commit(
                    &conn,
                    task,
                    pr_number,
                    &commit_hash,
                )
                .await
                .expect("the pending approval of the commit loads")
                .map(|row| row.id),
            );
        }

        assert_eq!(
            found,
            vec![Some(inserted[0].id), Some(inserted[1].id), None, None]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn only_the_maintainer_who_approved_a_commit_can_put_it_back_to_waiting() {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        let row = crate::rows::insert::<EForkPullRequestApproval, _>(
            &conn,
            build_pending_fork_pull_request_approval(task, trigger, 1, 0),
        )
        .await
        .unwrap();
        mark_pull_request_approval_approved(&conn, row.id, "maintainer")
            .await
            .unwrap();
        let waiting = async || {
            is_commit_waiting_for_approval_for_task(
                &conn,
                task,
                APPROVAL_TEST_PULL_REQUEST_NUMBER,
                &[1; 20],
            )
            .await
            .unwrap()
        };

        let mut withdrawn = Vec::new();
        for (commit_hash, login) in [(1, "other"), (2, "maintainer"), (1, "maintainer")] {
            let changed = mark_pull_request_approval_waiting(
                &conn,
                task,
                APPROVAL_TEST_PULL_REQUEST_NUMBER,
                &[commit_hash; 20],
                login,
            )
            .await
            .unwrap();
            withdrawn.push((changed.is_some(), waiting().await));
        }

        assert_eq!(
            withdrawn,
            vec![(false, false), (false, false), (true, true)]
        );
        db.finish().await;
    }

    #[tokio::test]
    async fn waiting_commits_are_listed_newest_first_until_their_pull_request_closes() {
        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let conn = db.connection();
        let mut ids = Vec::new();
        for (pr_offset, commit_hash) in [(0, 1), (1, 2), (2, 3)] {
            let mut row = build_pending_fork_pull_request_approval(
                task,
                trigger,
                commit_hash,
                i64::from(commit_hash),
            );
            row.pr_number += pr_offset;
            ids.push(
                crate::rows::insert::<EForkPullRequestApproval, _>(&conn, row)
                    .await
                    .unwrap()
                    .id,
            );
        }
        mark_pull_request_approval_approved(&conn, ids[1], "maintainer")
            .await
            .unwrap();
        let listed = async || {
            list_waiting_approvals(&conn, task)
                .await
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect::<Vec<_>>()
        };

        let before = listed().await;
        let deleted = delete_approvals_for_tasks(&conn, &[task], APPROVAL_TEST_PULL_REQUEST_NUMBER)
            .await
            .unwrap();

        assert_eq!(before, vec![ids[2], ids[0]]);
        assert_eq!(deleted, 1);
        assert_eq!(listed().await, vec![ids[2]]);
        db.finish().await;
    }

    #[tokio::test]
    async fn concurrent_webhook_events_for_same_fork_pull_request_commit_store_exactly_one_pending_approval_and_return_same_row_id()
     {
        use sea_orm::TransactionTrait;

        let (db, task, trigger) = create_test_database_with_task_and_pull_request_trigger().await;
        let first = db.connection().begin().await.unwrap();
        let stored_first =
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &first,
                build_pending_fork_pull_request_approval(task, trigger, 1, 0),
            )
            .await
            .expect("the first event stores the commit");
        let lock_waits = format!(
            "SELECT wait_event_type FROM pg_stat_activity WHERE datname = '{}' AND wait_event_type = 'Lock'",
            db.name()
        );
        let commit_first_once_second_waits = async {
            let mut polls = 0;
            while db.texts(&lock_waits).await.is_empty() {
                polls += 1;
                assert!(
                    polls < 200,
                    "The second event did not wait for the lock that the first uncommitted event held."
                );
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            first.commit().await.unwrap();
        };
        let connection = db.connection();
        let (stored_second, ()) = tokio::join!(
            add_pending_approval_for_pull_request_commit_and_remove_older_pending_approvals(
                &connection,
                build_pending_fork_pull_request_approval(task, trigger, 1, 1),
            ),
            commit_first_once_second_waits
        );

        let stored_second = stored_second.expect("the second event stores the commit");
        assert_eq!(stored_second.id, stored_first.id);
        let rows = db.rows::<EForkPullRequestApproval>().await;
        assert_eq!(rows.len(), 1, "{rows:?}");
        assert!(rows[0].approved_at.is_none());
        db.finish().await;
    }
}
