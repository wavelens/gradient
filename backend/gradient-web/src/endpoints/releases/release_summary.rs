/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};

use futures::{StreamExt, TryStreamExt};
use gradient_api_types::{NewestPublishedDocument, ReleaseState, ReleaseSummary, UnreadableBuild};
use gradient_db::DbContext;
use gradient_db::deliveries::release_sbom::{
    enqueue_finish_release_sbom, enqueue_release_open_question_count,
};
use gradient_db::evaluations::compute_pipeline::{StorePathReadCounts, load_read_counts};
use gradient_db::evaluations::sbom::{
    evaluation_error_text, newest_evaluations_by_source_without_row_lock,
};
use gradient_db::lookup::by_ids;
use gradient_db::product_releases::{
    ProductReleaseWithQuestionCount, PublishedSbomVersion, latest_released_sbom_number_and_date,
    load_releases_for_ids, rebuilt_tag_release_ids,
};
use gradient_db::sbom::release_values::{
    hash_release_dependencies, is_counted_with_rules_of, open_questions_can_change,
};
use gradient_db::users::usernames_by_id;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_scheduler::Scheduler;
use gradient_types::input::vec_to_hex;
use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr};

use super::published::api_key_names_by_id;
use crate::error::WebResult;
use crate::helpers::OptionExt;
use crate::resource::Resource;

const MAX_CONCURRENT_EVALUATIONS: usize = 4;

struct ReleaseSummaryInputs {
    builds: HashMap<EvaluationId, MEvaluation>,
    commits: HashMap<CommitId, MCommit>,
    sbom_evaluations: HashMap<EvaluationId, MEvaluation>,
    evaluation_errors_by_id: HashMap<ProductReleaseId, String>,
    read_counts: HashMap<EvaluationId, StorePathReadCounts>,
    no_worker: bool,
    published: HashMap<ProductReleaseId, PublishedSbomVersion>,
    rebuilt_tags: HashSet<ProductReleaseId>,
    usernames: HashMap<UserId, String>,
    api_key_names: HashMap<ApiId, String>,
}

pub(crate) async fn build_release_summary(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    release: ProductReleaseId,
    show_people: bool,
) -> WebResult<ReleaseSummary> {
    build_release_summaries(db, scheduler, project, &[release], show_people)
        .await?
        .pop()
        .or_not_found(Resource::Release)
}

pub(crate) async fn build_release_summaries(
    db: &DbContext,
    scheduler: &Scheduler,
    project: ProjectId,
    ids: &[ProductReleaseId],
    show_people: bool,
) -> WebResult<Vec<ReleaseSummary>> {
    let rows = load_releases_for_ids(&db.web_db, ids).await?;
    let inputs = ReleaseSummaryInputs::load(db, scheduler, project, &rows, show_people).await?;
    if let Err(error) =
        queue_open_question_count_updates(&db.web_db, &rows, &inputs.sbom_evaluations).await
    {
        tracing::warn!(%error, "Failed to queue a new count of open questions. The release list shows the previous count.");
    }
    Ok(rows.into_iter().map(|row| inputs.summary(row)).collect())
}

fn shown_build(release: &MProductRelease) -> Option<EvaluationId> {
    release.evaluation.or(release.next_release_build)
}

impl ReleaseSummaryInputs {
    async fn load(
        db: &DbContext,
        scheduler: &Scheduler,
        project: ProjectId,
        rows: &[ProductReleaseWithQuestionCount],
        show_people: bool,
    ) -> WebResult<Self> {
        let db = &db.web_db;
        let ids: Vec<ProductReleaseId> = rows.iter().map(|row| row.release.id).collect();
        let builds: Vec<EvaluationId> = rows
            .iter()
            .flat_map(|row| [row.release.evaluation, row.release.next_release_build])
            .flatten()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let sbom_evaluations = newest_evaluations_by_source_without_row_lock(db, &builds).await?;
        let builds = by_ids::<EEvaluation, _>(db, &builds).await?;
        let commits: Vec<CommitId> = builds.values().map(|build| build.commit).collect();
        let mut unread = rows
            .iter()
            .filter(|row| row.open_questions.is_none())
            .filter_map(|row| sbom_evaluations.get(&shown_build(&row.release)?));
        let no_worker = unread.any(|evaluation| evaluation.status.is_active())
            && no_worker_can_read_sbom(scheduler, project).await;
        let evaluation_errors_by_id = load_evaluation_errors_by_release(db, rows).await?;
        let reading = load_reading_evaluation_ids(
            rows,
            &evaluation_errors_by_id,
            &sbom_evaluations,
            no_worker,
        );
        let people = || rows.iter().map(|row| &row.release).filter(|_| show_people);
        Ok(Self {
            commits: by_ids::<ECommit, _>(db, &commits).await?,
            read_counts: load_read_counts_by_evaluation(db, reading).await?,
            evaluation_errors_by_id,
            published: latest_released_sbom_number_and_date(db, &ids).await?,
            rebuilt_tags: rebuilt_tag_release_ids(db, &ids).await?,
            usernames: usernames_by_id(db, people().map(|release| release.created_by)).await?,
            api_key_names: api_key_names_by_id(
                db,
                people().map(|release| release.created_by_api_key_id),
            )
            .await,
            builds,
            sbom_evaluations,
            no_worker,
        })
    }

    fn commit_hash(&self, build: EvaluationId) -> Option<String> {
        let commit = self.commits.get(&self.builds.get(&build)?.commit)?;
        Some(vec_to_hex(&commit.hash))
    }

    fn failed_newest_commit(&self, release: &MProductRelease) -> Option<UnreadableBuild> {
        let shows_older_build = release.version.is_none() && release.evaluation.is_some();
        let failure = release.failure.filter(|_| shows_older_build)?;
        let build = release.next_release_build.or(release.evaluation)?;
        Some(UnreadableBuild {
            commit: self.commit_hash(build)?,
            failure,
            message: release.error.clone().unwrap_or_default(),
        })
    }

    fn summary(&self, row: ProductReleaseWithQuestionCount) -> ReleaseSummary {
        let release = &row.release;
        let build = shown_build(release);
        let sbom_evaluation = build.and_then(|build| self.sbom_evaluations.get(&build));
        let read_counts = sbom_evaluation.and_then(|sbom| self.read_counts.get(&sbom.id));
        let state = compute_release_state(
            &row,
            self.evaluation_errors_by_id.get(&release.id),
            sbom_evaluation.map(|sbom| sbom.status),
            read_counts.copied(),
            self.no_worker,
        );
        let git_ref = build
            .and_then(|build| branch_key::branch_or_tag_name(&self.builds.get(&build)?.branch))
            .map(str::to_owned);
        let published = self.published.get(&release.id);
        ReleaseSummary {
            id: release.id,
            product: release.product,
            evaluation: build,
            commit: build.and_then(|build| self.commit_hash(build)),
            git_ref,
            state,
            reading_newer_build: release.evaluation.is_some()
                && release.next_release_build.is_some()
                && release.failure.is_none(),
            failed_newest_commit: self.failed_newest_commit(release),
            published: published.map(|published| NewestPublishedDocument {
                document_version: published.document_version.unsigned_abs(),
                published_at: published.published_at,
                open_questions: published.open_questions.unsigned_abs(),
            }),
            changed_since_published: release.changed_since_published.unwrap_or(false),
            uses_older_tag_build: self.rebuilt_tags.contains(&release.id),
            created_by: release
                .created_by
                .and_then(|user| self.usernames.get(&user).cloned()),
            created_by_key: release
                .created_by_api_key_id
                .and_then(|key| self.api_key_names.get(&key).cloned()),
            git_tag_name: row.release.git_tag_name,
            version: row.release.version,
            packages: row.release.packages,
            unlisted_reason: row.release.unlisted_reason,
        }
    }
}

fn compute_release_state(
    row: &ProductReleaseWithQuestionCount,
    evaluation_error: Option<&String>,
    sbom_evaluation: Option<EvaluationStatus>,
    read_counts: Option<StorePathReadCounts>,
    no_worker: bool,
) -> ReleaseState {
    let release = &row.release;
    let is_next = release.version.is_none();
    if shown_build(release).is_none() {
        return if is_next {
            ReleaseState::NoFinishedBuild
        } else {
            ReleaseState::BuildRemoved
        };
    }
    let failure = release
        .failure
        .filter(|_| !is_next || release.evaluation.is_none());
    if let Some(failure) = failure {
        return ReleaseState::Failed {
            message: release.error.clone().unwrap_or_default(),
            failure,
        };
    }
    if let Some(message) = evaluation_error {
        return ReleaseState::Failed {
            message: message.clone(),
            failure: ReleaseReadFailure::ReadingError,
        };
    }
    if let Some(open_questions) = row.open_questions {
        return ReleaseState::Ready {
            open_questions: open_questions.unsigned_abs(),
            open_questions_can_change: open_questions_can_change(release.numbers_key.as_deref()),
            has_unread_lock_files: release.numbers_key.is_none(),
            all_packages_known: release.all_packages_known.unwrap_or(false),
        };
    }
    match sbom_evaluation {
        None | Some(EvaluationStatus::Queued | EvaluationStatus::Waiting) => {
            ReleaseState::Waiting { no_worker }
        }
        Some(status) if status.is_active() && no_worker => ReleaseState::Waiting { no_worker },
        Some(_) => {
            let counts = read_counts.unwrap_or(StorePathReadCounts { done: 0, total: 0 });
            ReleaseState::Reading {
                done: counts.done as u64,
                total: counts.total as u64,
            }
        }
    }
}

async fn no_worker_can_read_sbom(scheduler: &Scheduler, project: ProjectId) -> bool {
    scheduler
        .all_connected_workers()
        .await
        .is_ok_and(|workers| {
            !workers.iter().any(|worker| {
                worker.protocol_version >= gradient_wire::SBOM_COLLECTION_SINCE
                    && worker.project_access.contains(&project)
            })
        })
}

fn load_reading_evaluation_ids(
    rows: &[ProductReleaseWithQuestionCount],
    evaluation_errors_by_id: &HashMap<ProductReleaseId, String>,
    sbom_evaluations: &HashMap<EvaluationId, MEvaluation>,
    no_worker: bool,
) -> HashSet<EvaluationId> {
    rows.iter()
        .filter_map(|row| {
            let evaluation = sbom_evaluations.get(&shown_build(&row.release)?)?;
            let error = evaluation_errors_by_id.get(&row.release.id);
            let status = Some(evaluation.status);
            let state = compute_release_state(row, error, status, None, no_worker);
            matches!(state, ReleaseState::Reading { .. }).then_some(evaluation.id)
        })
        .collect()
}

async fn load_evaluation_errors_by_release<C: ConnectionTrait>(
    db: &C,
    rows: &[ProductReleaseWithQuestionCount],
) -> Result<HashMap<ProductReleaseId, String>, DbErr> {
    let linked: Vec<(ProductReleaseId, EvaluationId)> = rows
        .iter()
        .filter_map(|row| Some((row.release.id, row.release.sbom_evaluation?)))
        .collect();
    let ids: Vec<EvaluationId> = linked.iter().map(|(_, evaluation)| *evaluation).collect();
    let evaluations = by_ids::<EEvaluation, _>(db, &ids).await?;
    let mut errors = HashMap::new();
    for (release, evaluation) in linked {
        if let Some(evaluation) = evaluations.get(&evaluation)
            && let Some(error) = evaluation_error_text(db, evaluation).await?
        {
            errors.insert(release, error);
        }
    }
    Ok(errors)
}

async fn load_read_counts_by_evaluation<C: ConnectionTrait>(
    db: &C,
    evaluations: HashSet<EvaluationId>,
) -> Result<HashMap<EvaluationId, StorePathReadCounts>, DbErr> {
    futures::stream::iter(evaluations)
        .map(|id| async move { Ok((id, load_read_counts(db, id).await?)) })
        .buffer_unordered(MAX_CONCURRENT_EVALUATIONS)
        .try_collect()
        .await
}

async fn queue_open_question_count_updates<C: ConnectionTrait>(
    db: &C,
    rows: &[ProductReleaseWithQuestionCount],
    sbom_evaluations: &HashMap<EvaluationId, MEvaluation>,
) -> Result<(), DbErr> {
    let (finished, releases): (Vec<EvaluationId>, Vec<MProductRelease>) = rows
        .iter()
        .filter(|row| row.open_questions.is_some() && row.release.failure.is_none())
        .filter_map(|row| {
            let sbom_evaluation = sbom_evaluations.get(&row.release.evaluation?)?;
            let is_finished = sbom_evaluation.status.is_terminal();
            is_finished.then(|| (sbom_evaluation.id, row.release.clone()))
        })
        .unzip();
    if releases.is_empty() {
        return Ok(());
    }
    let hashes = hash_release_dependencies(db, &releases).await?;
    let mut outdated: BTreeMap<EvaluationId, bool> = BTreeMap::new();
    for (sbom_evaluation, release) in finished.into_iter().zip(&releases) {
        let numbers_key = release.numbers_key.as_deref();
        let hash = hashes.get(&release.id);
        if hash.is_some_and(|hash| !is_counted_with_rules_of(numbers_key, hash)) {
            *outdated.entry(sbom_evaluation).or_default() |=
                !open_questions_can_change(numbers_key);
        }
    }
    for (sbom_evaluation, has_changed) in outdated {
        if has_changed {
            enqueue_finish_release_sbom(db, sbom_evaluation).await?;
        } else {
            enqueue_release_open_question_count(db, sbom_evaluation).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release(
        version: Option<&str>,
        change: impl FnOnce(&mut MProductRelease),
    ) -> ProductReleaseWithQuestionCount {
        let mut release = MProductRelease {
            version: version.map(str::to_owned),
            evaluation: Some(EvaluationId::now_v7()),
            numbers_key: Some("counted".to_owned()),
            all_packages_known: Some(true),
            ..Default::default()
        };
        change(&mut release);
        ProductReleaseWithQuestionCount {
            release,
            open_questions: None,
        }
    }

    fn ready(open_questions: u32, open_questions_can_change: bool) -> ReleaseState {
        ReleaseState::Ready {
            open_questions,
            open_questions_can_change,
            has_unread_lock_files: false,
            all_packages_known: true,
        }
    }

    #[test]
    fn a_reader_that_timed_out_leaves_no_unread_lock_files() {
        let state = |numbers_key: Option<&str>| {
            let mut counted = release(Some("2.4.0"), |release| {
                release.numbers_key = numbers_key.map(str::to_owned);
                release.all_packages_known = Some(numbers_key.is_some());
            });
            counted.open_questions = Some(3);
            compute_release_state(&counted, None, None, None, false)
        };
        assert_eq!(state(Some("counted")), ready(3, false));
        assert_eq!(state(Some("lock_reader_timed_out")), ready(3, true));
        assert_eq!(
            state(None),
            ReleaseState::Ready {
                open_questions: 3,
                open_questions_can_change: true,
                has_unread_lock_files: true,
                all_packages_known: false,
            }
        );
    }

    #[test]
    fn a_release_without_a_build_names_what_is_missing() {
        let state = |version| {
            let release = release(version, |release| release.evaluation = None);
            compute_release_state(&release, None, None, None, false)
        };
        assert_eq!(state(None), ReleaseState::NoFinishedBuild);
        assert_eq!(state(Some("2.4.0")), ReleaseState::BuildRemoved);
    }

    #[test]
    fn every_failure_is_shown_with_its_message() {
        for failure in [
            ReleaseReadFailure::NotBuilt,
            ReleaseReadFailure::FilesNotReadable,
            ReleaseReadFailure::ReadingError,
        ] {
            let fail = |release: &mut MProductRelease| {
                release.failure = Some(failure);
                release.error = Some("gateway was not built".to_owned());
            };
            let failed = ReleaseState::Failed {
                message: "gateway was not built".to_owned(),
                failure,
            };
            let numbered = release(Some("2.4.0"), fail);
            assert_eq!(
                compute_release_state(&numbered, None, None, None, false),
                failed
            );
            let first_reading = release(None, |release| {
                release.next_release_build = release.evaluation.take();
                fail(release);
            });
            assert_eq!(
                compute_release_state(&first_reading, None, None, None, false),
                failed
            );

            let mut read_before = release(None, fail);
            read_before.open_questions = Some(3);
            assert_eq!(
                compute_release_state(
                    &read_before,
                    None,
                    Some(EvaluationStatus::Failed),
                    None,
                    false
                ),
                ready(3, false),
                "{failure:?}"
            );
        }
    }

    #[test]
    fn an_unread_release_waits_until_a_worker_reads_its_store_paths() {
        let unread = release(Some("2.4.0"), |_| {});
        let counts = Some(StorePathReadCounts { done: 5, total: 9 });
        let waiting = |no_worker| ReleaseState::Waiting { no_worker };
        let reading = |done, total| ReleaseState::Reading { done, total };
        for (status, counts, no_worker, expected) in [
            (None, None, false, waiting(false)),
            (Some(EvaluationStatus::Queued), None, false, waiting(false)),
            (Some(EvaluationStatus::Queued), None, true, waiting(true)),
            (Some(EvaluationStatus::Waiting), None, true, waiting(true)),
            (
                Some(EvaluationStatus::Building),
                counts,
                true,
                waiting(true),
            ),
            (Some(EvaluationStatus::Building), None, false, reading(0, 0)),
            (
                Some(EvaluationStatus::Building),
                counts,
                false,
                reading(5, 9),
            ),
            (
                Some(EvaluationStatus::Completed),
                counts,
                true,
                reading(5, 9),
            ),
        ] {
            assert_eq!(
                compute_release_state(&unread, None, status, counts, no_worker),
                expected,
                "{status:?} {no_worker}"
            );
        }
    }

    #[test]
    fn read_store_paths_are_counted_only_for_releases_that_show_them() {
        let is_counted = |status, no_worker, change: fn(&mut MProductRelease)| {
            let release = release(Some("2.4.0"), change);
            let evaluation = MEvaluation {
                id: EvaluationId::now_v7(),
                status,
                ..Default::default()
            };
            let id = evaluation.id;
            let build = release.release.evaluation.expect("a build");
            let evaluations = HashMap::from([(build, evaluation)]);
            let releases = [release];
            load_reading_evaluation_ids(&releases, &HashMap::new(), &evaluations, no_worker)
                .contains(&id)
        };
        let fail = |release: &mut MProductRelease| {
            release.failure = Some(ReleaseReadFailure::ReadingError)
        };
        assert!(is_counted(EvaluationStatus::Building, false, |_| {}));
        assert!(is_counted(EvaluationStatus::Completed, true, |_| {}));
        assert!(!is_counted(EvaluationStatus::Building, true, |_| {}));
        assert!(!is_counted(EvaluationStatus::Queued, false, |_| {}));
        assert!(!is_counted(EvaluationStatus::Failed, false, fail));
    }

    #[test]
    fn a_release_that_is_read_again_keeps_its_question_count() {
        let mut read = release(Some("2.4.0"), |_| {});
        read.open_questions = Some(0);
        let status = Some(EvaluationStatus::Building);
        assert_eq!(
            compute_release_state(&read, None, status, None, true),
            ready(0, false)
        );
    }

    #[test]
    fn stored_values_of_a_failed_reading_are_not_shown_as_ready() {
        let error = "Reading the packages was aborted.".to_owned();
        for version in [None, Some("2.4.0")] {
            let mut read = release(version, |_| {});
            read.open_questions = Some(0);
            let status = Some(EvaluationStatus::Aborted);
            assert_eq!(
                compute_release_state(&read, Some(&error), status, None, false),
                ReleaseState::Failed {
                    message: error.clone(),
                    failure: ReleaseReadFailure::ReadingError
                },
                "{version:?}"
            );
        }
    }
}
