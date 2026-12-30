/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use chrono::NaiveDateTime;
use gradient_entity::product_release::ReleaseReadFailure;
use gradient_fixtures::database::TestDatabase;
use gradient_fixtures::shape::shape;
use sea_orm::{ActiveModelTrait, IntoActiveModel};

use super::*;

struct ReleaseRows {
    db: TestDatabase,
    evaluation: EvaluationId,
    task: TaskId,
}

fn day(day: u32) -> NaiveDateTime {
    chrono::NaiveDate::from_ymd_opt(2027, 1, 1)
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .expect("a date")
        + chrono::Duration::days(i64::from(day))
}

impl ReleaseRows {
    async fn new() -> Self {
        let evaluation = EvaluationId::now_v7();
        let db = shape()
            .evaluation(evaluation)
            .evaluation_status(EvaluationStatus::Completed)
            .branch("refs/tags/v1")
            .commit_hash(&[1; 20])
            .into_database()
            .await;
        Self {
            task: db.task_of(evaluation).await,
            evaluation,
            db,
        }
    }

    async fn product(&self) -> ProductId {
        let id = ProductId::now_v7();
        MProduct {
            id,
            task: self.task,
            name: id.to_string(),
            ..Default::default()
        }
        .into_active_model()
        .insert(&self.db.connection())
        .await
        .expect("the product is inserted");
        id
    }

    async fn release(
        &self,
        product: ProductId,
        version: Option<&str>,
        change: impl FnOnce(&mut MProductRelease),
    ) -> ProductReleaseId {
        let mut release = MProductRelease {
            id: ProductReleaseId::now_v7(),
            product,
            version: version.map(str::to_owned),
            evaluation: Some(self.evaluation),
            serial: uuid::Uuid::now_v7(),
            created_at: gradient_types::now(),
            ..Default::default()
        };
        change(&mut release);
        release
            .into_active_model()
            .insert(&self.db.connection())
            .await
            .expect("the release is inserted")
            .id
    }
}

fn keys(keys: &[&str]) -> Option<Vec<String>> {
    Some(keys.iter().map(|key| (*key).to_owned()).collect())
}

#[tokio::test]
async fn a_product_lists_its_newest_ten_releases_and_every_older_one_that_needs_work() {
    let t = ReleaseRows::new().await;
    let conn = t.db.connection();
    let product = t.product().await;
    let mut numbered = Vec::new();
    for number in 0..18 {
        let id = t
            .release(product, Some(&number.to_string()), |release| {
                release.created_at = day(number);
                match number {
                    0 | 1 => release.failure = Some(ReleaseReadFailure::NotBuilt),
                    2 | 3 => release.open_question_keys = keys(&["a"]),
                    4 => {
                        release.open_question_keys = keys(&[]);
                        release.numbers_key = Some(String::new());
                    }
                    5 => {
                        release.open_question_keys = keys(&[]);
                        release.numbers_key = Some("lock_reader_timed_out".to_owned());
                    }
                    6 | 7 => {
                        release.open_question_keys = keys(&[]);
                        release.numbers_key = Some(String::new());
                        release.all_packages_known = Some(false);
                    }
                    _ => {}
                }
            })
            .await;
        numbered.push(id);
    }
    t.db.insert_released_sbom(numbered[1]).await;
    t.db.insert_released_sbom(numbered[3]).await;
    t.db.insert_released_sbom(numbered[7]).await;
    let next = t
        .release(product, None, |release| release.created_at = day(0))
        .await;
    let small = t.product().await;
    let only = t.release(small, Some("1"), |_| {}).await;
    let empty = t.product().await;
    let unread = t.product().await;
    let without_build = t
        .release(unread, Some("deleted build"), |release| {
            release.evaluation = None;
        })
        .await;
    for number in 0..11 {
        t.release(unread, Some(&number.to_string()), |_| {}).await;
    }

    let groups = release_groups_by_product(&conn, &[product, small, empty, unread])
        .await
        .expect("the groups");
    let ids = |product| {
        groups[&product]
            .iter()
            .map(|row| row.id)
            .collect::<Vec<_>>()
    };
    let mut expected = vec![next];
    expected.extend(numbered[8..].iter().rev());
    expected.extend([numbered[6], numbered[5], numbered[2], numbered[0]]);
    assert_eq!(ids(product), expected);
    assert!(groups[&product].iter().all(|row| row.has_more));
    assert_eq!(ids(small), [only]);
    assert!(!groups[&small][0].has_more);
    assert!(!groups.contains_key(&empty));
    assert_eq!(groups[&unread].len(), 11);
    assert_eq!(groups[&unread][10].id, without_build);
    assert!(groups[&unread].iter().all(|row| row.has_more));

    let newest = newest_releases_by_product(&conn, &[product, unread])
        .await
        .expect("the newest releases");
    assert_eq!(newest[&product].older_releases_to_fix, 3);
    assert_eq!(newest[&unread].older_releases_to_fix, 1);

    let first = older_release_ids(&conn, product, None, 2)
        .await
        .expect("the newest");
    assert_eq!(first, [numbered[17], numbered[16]]);
    let last =
        t.db.find::<EProductRelease>(numbered[2])
            .await
            .expect("the release");
    let older = older_release_ids(&conn, product, Some(&last), 5)
        .await
        .expect("the older ones");
    assert_eq!(older, [numbered[1], numbered[0]]);
    t.db.finish().await;
}

#[tokio::test]
async fn releases_of_the_same_moment_are_paged_without_a_gap() {
    let t = ReleaseRows::new().await;
    let conn = t.db.connection();
    let product = t.product().await;
    for number in 0..5 {
        t.release(product, Some(&number.to_string()), |release| {
            release.created_at = day(1)
        })
        .await;
    }
    let all = older_release_ids(&conn, product, None, 9)
        .await
        .expect("all releases");
    let mut paged: Vec<ProductReleaseId> = Vec::new();
    loop {
        let last = match paged.last() {
            Some(id) => t.db.find::<EProductRelease>(*id).await,
            None => None,
        };
        let page = older_release_ids(&conn, product, last.as_ref(), 2)
            .await
            .expect("a page");
        if page.is_empty() {
            break;
        }
        paged.extend(page);
    }
    assert_eq!(paged.len(), 5);
    assert_eq!(paged, all);
    t.db.finish().await;
}

#[tokio::test]
async fn loaded_releases_have_the_number_of_their_open_questions() {
    let t = ReleaseRows::new().await;
    let product = t.product().await;
    let published = t
        .release(product, Some("published"), |release| {
            release.open_question_keys = keys(&["published"]);
            release.failure = Some(ReleaseReadFailure::ReadingError);
        })
        .await;
    t.db.insert_released_sbom(published).await;
    let next = t
        .release(product, None, |release| {
            release.open_question_keys = keys(&["same", "next"]);
        })
        .await;

    let rows = load_releases_for_ids(&t.db.connection(), &[next, published])
        .await
        .expect("the releases");
    assert_eq!(rows[0].release.id, next);
    assert_eq!(rows[0].open_questions, Some(2));
    assert_eq!(rows[1].open_questions, Some(1));
    let expected = MProductRelease {
        open_question_keys: None,
        ..t.db
            .find::<EProductRelease>(published)
            .await
            .expect("the release")
    };
    assert_eq!(rows[1].release, expected);
    t.db.finish().await;
}

#[tokio::test]
async fn the_newest_published_document_and_its_changes_are_found() {
    let t = ReleaseRows::new().await;
    let conn = t.db.connection();
    let product = t.product().await;
    let release = t
        .release(product, Some("1"), |release| {
            release.changed_since_published = Some(true);
        })
        .await;
    let other = t.release(product, Some("2"), |_| {}).await;
    t.db.insert_released_sbom(release).await;
    let second =
        t.db.find::<EReleasedSbom>(t.db.rows::<EReleasedSbom>().await[0].id)
            .await;
    MReleasedSbom {
        id: ReleasedSbomId::now_v7(),
        document_version: 2,
        published_at: day(2),
        open_questions: 3,
        ..second.expect("the first document")
    }
    .into_active_model()
    .insert(&conn)
    .await
    .expect("the second document");

    let newest = latest_released_sbom_number_and_date(&conn, &[release, other])
        .await
        .expect("the documents");
    assert_eq!(newest.len(), 1);
    assert_eq!(newest[&release].document_version, 2);
    assert_eq!(newest[&release].published_at, day(2));
    assert_eq!(newest[&release].open_questions, 3);
    let changed = changed_sbom_release_ids(&conn, product)
        .await
        .expect("the changed ones");
    assert_eq!(changed, [release]);
    t.db.finish().await;
}

#[tokio::test]
async fn releases_are_found_by_their_evaluation_and_built_package() {
    let build = EvaluationId::now_v7();
    let mut declared = shape()
        .evaluation(build)
        .evaluation_status(EvaluationStatus::Completed);
    for (number, attribute) in [
        (1, "packages.x86_64-linux.gateway"),
        (2, "packages.x86_64-linux.cli"),
    ] {
        declared = declared
            .derivation(&format!("{number:032}-package-1.0.drv"))
            .job()
            .entry_point(attribute);
    }
    let db = declared.into_database().await;
    let conn = db.connection();
    let numbered = db.insert_release_for_evaluation(build, Some("1")).await;
    let next = db.insert_release_for_evaluation(build, None).await;
    db.execute(&format!(
        "UPDATE product_release SET evaluation = NULL, next_release_build = '{build}' WHERE id = '{next}'"
    ))
    .await;

    let created = created_release_ids(&conn, build)
        .await
        .expect("the releases");
    assert_eq!(created, [next, numbered]);
    for (path, expected) in [
        (format!("{:032}-package-1.0.drv", 1), vec![next, numbered]),
        (format!("{:032}-package-1.0.drv", 2), vec![]),
    ] {
        let job = db.job(build, &path).await.expect("the job");
        let found = release_ids_for_build_job_package(&conn, &job)
            .await
            .expect("the releases");
        assert_eq!(found, expected, "{path}");
    }
    db.finish().await;
}

#[tokio::test]
async fn a_release_uses_an_older_tag_build_after_the_tag_moved_and_was_built() {
    let t = ReleaseRows::new().await;
    let conn = t.db.connection();
    let product = t.product().await;
    let tag = |name: &str| {
        let name = Some(name.to_owned());
        move |release: &mut MProductRelease| release.git_tag_name = name
    };
    let release = t.release(product, Some("1"), tag("v1")).await;
    let other = t.release(product, Some("2"), tag("v2")).await;
    let rebuilt = |ids: Vec<ProductReleaseId>| {
        let conn = &conn;
        async move {
            rebuilt_tag_release_ids(conn, &ids)
                .await
                .expect("the releases")
        }
    };
    let run = async |commit: u8, status| {
        let id = EvaluationId::now_v7();
        shape()
            .evaluation(id)
            .evaluation_status(status)
            .branch("refs/tags/v1")
            .commit_hash(&[commit; 20])
            .insert_into(&conn)
            .await;
        let change = format!(
            "UPDATE evaluation SET task = '{}' WHERE id = '{id}'",
            t.task
        );
        t.db.execute(&change).await;
        id
    };
    assert!(rebuilt(vec![release, other]).await.is_empty());
    run(1, EvaluationStatus::Completed).await;
    assert!(rebuilt(vec![release, other]).await.is_empty());

    let moved = run(2, EvaluationStatus::Building).await;
    assert!(rebuilt(vec![release, other]).await.is_empty());
    let running = running_tag_evaluations(&conn, t.task)
        .await
        .expect("the running tags");
    assert_eq!(running, [("v1".to_owned(), moved)]);

    let finished = format!(
        "UPDATE evaluation SET status = {} WHERE id = '{moved}'",
        i32::from(EvaluationStatus::Failed)
    );
    t.db.execute(&finished).await;
    assert_eq!(
        rebuilt(vec![release, other]).await,
        HashSet::from([release])
    );
    assert!(
        running_tag_evaluations(&conn, t.task)
            .await
            .expect("no tag")
            .is_empty()
    );
    t.db.finish().await;
}

#[tokio::test]
async fn one_reading_reports_its_progress_at_most_once_per_interval() {
    let t = ReleaseRows::new().await;
    let conn = t.db.connection();
    let release =
        t.db.insert_release_for_evaluation(t.evaluation, Some("1"))
            .await;
    t.db.execute(&format!(
        "UPDATE product_release SET sbom_evaluation = evaluation WHERE id = '{release}'"
    ))
    .await;
    let bus = EventBus::default();
    let mut events = bus.subscribe();
    let publisher = ReleaseStateRateLimitedPublisher::default();
    for _ in 0..2 {
        publisher
            .clone()
            .publish_if_due(&conn, &bus, t.evaluation)
            .await
            .expect("the event is sent");
    }
    let event = events.try_recv().expect("one event");
    assert!(matches!(
        event.event,
        Event::ReleaseStateChanged(StateChanged { release: changed, task })
            if changed == release && task == t.task
    ));
    assert!(events.try_recv().is_err());

    let start = Instant::now();
    let reading = EvaluationId::now_v7();
    let due = |after| publisher.is_due(reading, start + after);
    assert!(due(Duration::ZERO));
    assert!(!due(MIN_PUBLISH_INTERVAL / 2));
    assert!(publisher.is_due(EvaluationId::now_v7(), start));
    assert!(due(MIN_PUBLISH_INTERVAL));
    t.db.finish().await;
}
