/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use chrono::NaiveDateTime;
use gradient_entity::cluster_job::{ClusterJobStatus, Model as MClusterJob};
use gradient_entity::cluster_member::Model as MClusterMember;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_entity::exec_job::ExecJobStatus;
use gradient_entity::ids::{ClusterJobId, ClusterMemberId};
use gradient_types::exec::{ExecDefaults, ExecSpec, exec_image_attr};
use gradient_types::wildcard::OutputPathParts;
use gradient_types::{
    CExecJob, DerivationId, EExecJob, EntryPointId, EvaluationId, ExecArgs, ExecJobId, MExecJob,
};
use sea_orm::prelude::Uuid;
use sea_orm::sea_query::OnConflict;
use sea_orm::{
    ConnectionTrait, DatabaseTransaction, DbErr, EntityTrait, FromQueryResult, IntoActiveModel,
    TransactionTrait, Value,
};
use std::sync::LazyLock;

use super::dependency_waits::{Dependencies, all_entry_waits, direct_dependencies};
use crate::chunked::insert_in_chunks;

const CLUSTER_RETRY_BUDGET: i32 = 3;
const NODE_ROLE: &str = "node";
const ROWS_PER_INSERT: usize = 1000;

#[derive(Debug, FromQueryResult)]
struct Candidate {
    entry_point: EntryPointId,
    program_derivation: DerivationId,
    architecture: String,
    exec: serde_json::Value,
    image_derivation: Option<DerivationId>,
    interactive_run: bool,
    existing_jobs: i64,
}

static CANDIDATES_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT e.id AS entry_point, e.derivation AS program_derivation, d.architecture, e.exec, \
         img.derivation AS image_derivation, \
         COALESCE((ev.run_options->>'interactive')::boolean, false) AS interactive_run, \
         (SELECT count(*) FROM exec_job o WHERE o.evaluation = $1) AS existing_jobs \
         FROM entry_point e \
         JOIN derivation d ON d.id = e.derivation \
         JOIN evaluation ev ON ev.id = e.evaluation AND NOT ev.only_evaluate \
              AND ev.status IN ({building}) \
         LEFT JOIN entry_point img ON img.evaluation = e.evaluation \
              AND img.eval = e.eval || '{image_suffix}' \
         WHERE e.evaluation = $1 AND e.exec IS NOT NULL \
         AND NOT EXISTS (SELECT 1 FROM exec_job r WHERE r.entry_point = e.id)",
        image_suffix = exec_image_attr(""),
        building =
            crate::sql::status::eval_in(&[EvaluationStatus::Building, EvaluationStatus::Waiting,]),
    )
});

#[derive(Debug, FromQueryResult)]
struct Attribute {
    entry_point: EntryPointId,
    eval: String,
    waits_for: Vec<Uuid>,
}

crate::sql_lazy! {
    EXEC_JOB_CANDIDATES = || CANDIDATES_SQL.as_str(),
        params = [EvaluationId];
}

crate::sql! {
    EVALUATION_ATTRIBUTES = "SELECT e.id AS entry_point, e.eval, \
         COALESCE(j.waits_for_entry_points, '{}') AS waits_for FROM entry_point e \
         LEFT JOIN exec_job j ON j.entry_point = e.id AND j.node_index = 0 \
         WHERE e.evaluation = $1",
        params = [EvaluationId];
}

const CYCLE_MESSAGE: &str = "dependsOn waits for an app that waits for this app";

pub async fn for_evaluation<C>(
    db: &C,
    evaluation: EvaluationId,
    limits: &ExecArgs,
) -> Result<Vec<MExecJob>, DbErr>
where
    C: ConnectionTrait + TransactionTrait<Transaction = DatabaseTransaction>,
{
    let evaluation_id = Value::Uuid(Some(evaluation.into_inner()));
    let mut candidates =
        Candidate::find_by_statement(EXEC_JOB_CANDIDATES.bind([evaluation_id.clone()]))
            .all(db)
            .await?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let specs: Vec<_> = candidates
        .iter_mut()
        .map(|candidate| read_spec(candidate, limits))
        .collect();
    let attributes = if candidates
        .iter()
        .zip(&specs)
        .any(|(candidate, spec)| uses_depends_on(candidate, spec))
    {
        Attribute::find_by_statement(EVALUATION_ATTRIBUTES.bind([evaluation_id]))
            .all(db)
            .await?
    } else {
        Vec::new()
    };
    let max_jobs = limits.max_jobs;
    let jobs = tokio::task::spawn_blocking(move || {
        jobs_of_candidates(evaluation, candidates, specs, &attributes, max_jobs)
    })
    .await
    .map_err(|error| DbErr::Custom(error.to_string()))?;

    let txn = db.begin().await?;
    let mut created = Vec::with_capacity(jobs.len());
    for rows in jobs.chunks(ROWS_PER_INSERT) {
        let rows = rows.iter().cloned().map(IntoActiveModel::into_active_model);
        let inserted = EExecJob::insert_many(rows)
            .on_conflict(
                OnConflict::columns([CExecJob::EntryPoint, CExecJob::NodeIndex])
                    .do_nothing()
                    .to_owned(),
            )
            .exec_with_returning(&txn)
            .await?;
        created.extend(inserted);
    }
    insert_clusters(&txn, &created).await?;
    txn.commit().await?;
    Ok(created)
}

fn read_spec(candidate: &mut Candidate, limits: &ExecArgs) -> Result<ExecSpec, String> {
    if let Some(message) = check_app_limits(&candidate.exec, limits) {
        candidate.exec = serde_json::json!({});
        return Err(message);
    }
    serde_json::from_value(candidate.exec.clone()).map_err(|error| {
        tracing::warn!(entry_point = %candidate.entry_point, %error, "exec spec does not decode");
        "the exec spec could not be read".to_owned()
    })
}

fn check_app_limits(exec: &serde_json::Value, limits: &ExecArgs) -> Option<String> {
    let (bytes, max) = (exec.to_string().len(), limits.max_spec_bytes);
    if bytes as u64 > max {
        return Some(format!(
            "The exec settings for the app have {bytes} bytes, but the server can allow at most {max} bytes (exec.maxSpecBytes)"
        ));
    }
    let patterns = exec["depends_on"].as_array().map_or(0, Vec::len);
    let max = limits.max_depends_on_patterns;
    (patterns as u64 > u64::from(max)).then(|| {
        format!(
            "The app has {patterns} dependsOn patterns. The server limit is {max} (exec.maxDependsOnPatterns)."
        )
    })
}

fn jobs_of_candidates(
    evaluation: EvaluationId,
    candidates: Vec<Candidate>,
    mut specs: Vec<Result<ExecSpec, String>>,
    attributes: &[Attribute],
    max_jobs: u32,
) -> Vec<MExecJob> {
    let existing = candidates
        .first()
        .map_or(0, |candidate| candidate.existing_jobs.unsigned_abs());
    let nodes = |spec: &Result<ExecSpec, String>| {
        spec.as_ref().map_or(1, |spec| u64::from(spec.nodes.max(1)))
    };
    let jobs = existing + specs.iter().map(nodes).sum::<u64>();
    if jobs > u64::from(max_jobs) {
        let message = format!(
            "This evaluation requested {jobs} exec jobs. Server limit: {max_jobs} per evaluation (exec.maxJobs)."
        );
        for spec in specs.iter_mut().filter(|spec| spec.is_ok()) {
            *spec = Err(message.clone());
        }
    }

    let mut waits_for = waits_for_of_candidates(&candidates, &specs, attributes);
    let waits_for_terminal = waits_for_terminal(&candidates);
    candidates
        .into_iter()
        .zip(specs)
        .flat_map(|(candidate, spec)| {
            let waits_for = waits_for
                .remove(&candidate.entry_point)
                .unwrap_or_else(|| Ok(Vec::new()));
            created_jobs(evaluation, candidate, spec, waits_for)
        })
        .map(|job| match waits_for_terminal {
            true => with_terminal_start(job),
            false => job,
        })
        .collect()
}

fn waits_for_terminal(candidates: &[Candidate]) -> bool {
    matches!(candidates, [only] if only.interactive_run)
}

fn with_terminal_start(mut job: MExecJob) -> MExecJob {
    if job.node_index == 0
        && job.status == ExecJobStatus::Created
        && let Some(spec) = job.spec.as_object_mut()
    {
        spec.insert("wait_for_terminal".to_owned(), true.into());
        spec.insert("ssh".to_owned(), true.into());
    }

    job
}

pub(crate) fn retries_of(spec: &ExecSpec) -> i32 {
    i32::try_from(spec.retries).unwrap_or(i32::MAX)
}

pub(crate) async fn insert_clusters<C: ConnectionTrait>(
    db: &C,
    created: &[MExecJob],
) -> Result<(), DbErr> {
    let now = gradient_types::now();
    let (clusters, members): (Vec<_>, Vec<_>) = nodes_by_entry_point(created)
        .values()
        .filter_map(|nodes| cluster_rows(nodes, now))
        .map(|(cluster, members)| (cluster.into_active_model(), members))
        .unzip();
    let members = members.into_iter().flatten();
    let members = members.map(IntoActiveModel::into_active_model).collect();
    insert_in_chunks(db, clusters, ROWS_PER_INSERT, None).await?;
    insert_in_chunks(db, members, ROWS_PER_INSERT, None).await
}

fn nodes_by_entry_point(created: &[MExecJob]) -> BTreeMap<EntryPointId, Vec<MExecJob>> {
    let mut by_entry_point: BTreeMap<EntryPointId, Vec<MExecJob>> = BTreeMap::new();
    for job in created {
        by_entry_point
            .entry(job.entry_point)
            .or_default()
            .push(job.clone());
    }
    for nodes in by_entry_point.values_mut() {
        nodes.sort_by_key(|job| job.node_index);
    }
    by_entry_point
}

pub fn cluster_rows(
    nodes: &[MExecJob],
    now: NaiveDateTime,
) -> Option<(MClusterJob, Vec<MClusterMember>)> {
    if nodes.len() < 2 {
        return None;
    }
    let cluster = MClusterJob {
        id: ClusterJobId::now_v7(),
        status: ClusterJobStatus::Queued,
        same_zone: true,
        attempts: 0,
        retry_budget: CLUSTER_RETRY_BUDGET,
        created_at: now,
        updated_at: now,
        ..Default::default()
    };
    let members = nodes
        .iter()
        .map(|node| MClusterMember {
            id: ClusterMemberId::now_v7(),
            cluster_job: cluster.id,
            exec_job: Some(node.id),
            role: NODE_ROLE.to_owned(),
            primary: false,
            pin: None,
            ..Default::default()
        })
        .collect();
    Some((cluster, members))
}

fn uses_depends_on(candidate: &Candidate, spec: &Result<ExecSpec, String>) -> bool {
    !candidate.interactive_run && spec.as_ref().is_ok_and(|spec| !spec.depends_on.is_empty())
}

fn waits_for_of_candidates(
    candidates: &[Candidate],
    specs: &[Result<ExecSpec, String>],
    attributes: &[Attribute],
) -> BTreeMap<EntryPointId, Result<Vec<EntryPointId>, String>> {
    let mut direct: Dependencies = attributes
        .iter()
        .filter(|attribute| !attribute.waits_for.is_empty())
        .map(|attribute| {
            let waits_for = attribute.waits_for.iter().copied().map(EntryPointId::new);
            (attribute.entry_point, waits_for.collect())
        })
        .collect();
    let paths: Vec<_> = attributes
        .iter()
        .map(|attribute| (attribute.entry_point, OutputPathParts::new(&attribute.eval)))
        .collect();
    let mut refused = BTreeMap::new();
    for (candidate, spec) in candidates.iter().zip(specs) {
        let (true, Ok(spec)) = (uses_depends_on(candidate, spec), spec) else {
            continue;
        };
        match direct_dependencies(candidate.entry_point, &spec.depends_on, &paths) {
            Ok(found) => {
                direct.insert(candidate.entry_point, found);
            }
            Err(message) => {
                refused.insert(candidate.entry_point, message);
            }
        }
    }

    let mut all_waits = all_entry_waits(&direct);
    candidates
        .iter()
        .map(|candidate| {
            let start = candidate.entry_point;
            let waits_for = refused.remove(&start).map(Err).unwrap_or_else(|| {
                let all = all_waits.remove(&start).unwrap_or_default();
                match all.contains(&start) {
                    true => Err(CYCLE_MESSAGE.to_owned()),
                    false => Ok(all),
                }
            });
            (start, waits_for)
        })
        .collect()
}

fn created_jobs(
    evaluation: EvaluationId,
    candidate: Candidate,
    spec: Result<ExecSpec, String>,
    waits_for: Result<Vec<EntryPointId>, String>,
) -> Vec<MExecJob> {
    let job = MExecJob {
        id: ExecJobId::now_v7(),
        evaluation,
        entry_point: candidate.entry_point,
        program_derivation: candidate.program_derivation,
        image_derivation: candidate.image_derivation,
        spec: candidate.exec,
        created_at: gradient_types::now(),
        ..Default::default()
    };
    match (spec, waits_for) {
        (Err(message), _) | (Ok(_), Err(message)) => vec![failed_job(job, &message)],
        (Ok(spec), Ok(_)) if spec.image.is_some() && job.image_derivation.is_none() => {
            vec![failed_job(
                job,
                "the container image of this job is not part of the evaluation",
            )]
        }
        (Ok(spec), Ok(waits_for)) => {
            let node = MExecJob {
                requirement: serde_json::to_value(
                    spec.requirement_on(&candidate.architecture, &ExecDefaults::default()),
                )
                .unwrap_or_default(),
                retries_left: retries_of(&spec),
                status: ExecJobStatus::Created,
                waits_for_manual_start: spec.manual_start,
                waits_for_entry_points: waits_for.into_iter().map(Uuid::from).collect(),
                ..job
            };
            node_rows(node, spec.nodes)
        }
    }
}

fn node_rows(node: MExecJob, nodes: u32) -> Vec<MExecJob> {
    let Ok(count) = i16::try_from(nodes.max(1)) else {
        return vec![failed_job(node, "an exec job has at most 32767 nodes")];
    };
    (0..count)
        .map(|node_index| MExecJob {
            id: if node_index == 0 {
                node.id
            } else {
                ExecJobId::now_v7()
            },
            node_index,
            ..node.clone()
        })
        .collect()
}

fn failed_job(job: MExecJob, message: &str) -> MExecJob {
    MExecJob {
        status: ExecJobStatus::Failed,
        message: Some(message.to_owned()),
        finished_at: Some(job.created_at),
        requirement: serde_json::json!({}),
        ..job
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn limits() -> ExecArgs {
        ExecArgs {
            enable: true,
            max_output_bytes_per_job: 0,
            max_jobs: 10,
            max_depends_on_patterns: 3,
            max_spec_bytes: 1000,
        }
    }

    fn created(mut candidates: Vec<Candidate>) -> Vec<(ExecJobStatus, Option<String>)> {
        let specs = candidates
            .iter_mut()
            .map(|candidate| read_spec(candidate, &limits()))
            .collect();
        let evaluation = EvaluationId::now_v7();
        jobs_of_candidates(evaluation, candidates, specs, &[], limits().max_jobs)
            .into_iter()
            .map(|job| (job.status, job.message))
            .collect()
    }

    #[test]
    fn every_app_of_an_evaluation_with_too_many_jobs_fails_with_the_limit() {
        let nodes = |nodes| {
            let spec = ExecSpec {
                nodes,
                ..ExecSpec::default()
            };
            candidate(serde_json::to_value(spec).unwrap())
        };
        let message = |jobs: u32| {
            Some(format!(
                "This evaluation requested {jobs} exec jobs. Server limit: 10 per evaluation (exec.maxJobs)."
            ))
        };

        assert_eq!(
            created(vec![nodes(9), nodes(0)]),
            vec![(ExecJobStatus::Created, None); 10]
        );
        assert_eq!(
            created(vec![nodes(9), nodes(2)]),
            vec![(ExecJobStatus::Failed, message(11)); 2]
        );
        assert_eq!(
            created(vec![nodes(4000)]),
            vec![(ExecJobStatus::Failed, message(4000))]
        );
        let added_by_a_continuation = Candidate {
            existing_jobs: 10,
            ..nodes(1)
        };
        assert_eq!(
            created(vec![added_by_a_continuation]),
            vec![(ExecJobStatus::Failed, message(11))]
        );
    }

    #[test]
    fn an_app_over_a_limit_of_its_settings_fails_alone() {
        let spec = ExecSpec {
            depends_on: vec!["checks.*.*".into(); 4],
            ..ExecSpec::default()
        };
        let too_many_patterns = candidate(serde_json::to_value(spec).unwrap());
        let mut exec = serde_json::to_value(ExecSpec::default()).unwrap();
        exec["program"] = "a".repeat(1000).into();
        let mut too_large = candidate(exec);

        let small = candidate(serde_json::to_value(ExecSpec::default()).unwrap());
        let jobs = created(vec![too_many_patterns, small]);
        assert_eq!(
            jobs,
            vec![
                (
                    ExecJobStatus::Failed,
                    Some("The app has 4 dependsOn patterns. The server limit is 3 (exec.maxDependsOnPatterns).".into())
                ),
                (ExecJobStatus::Created, None),
            ]
        );
        assert!(read_spec(&mut too_large, &limits()).is_err());
        assert_eq!(too_large.exec, serde_json::json!({}));
    }

    fn candidate(exec: serde_json::Value) -> Candidate {
        Candidate {
            entry_point: EntryPointId::now_v7(),
            program_derivation: DerivationId::now_v7(),
            architecture: "x86_64-linux".into(),
            exec,
            image_derivation: None,
            interactive_run: false,
            existing_jobs: 0,
        }
    }

    fn created_without_dependencies(
        evaluation: EvaluationId,
        mut candidate: Candidate,
    ) -> Vec<MExecJob> {
        let spec = read_spec(&mut candidate, &limits());
        created_jobs(evaluation, candidate, spec, Ok(Vec::new()))
    }

    fn attribute(eval: &str) -> Attribute {
        Attribute {
            entry_point: EntryPointId::now_v7(),
            eval: eval.into(),
            waits_for: Vec::new(),
        }
    }

    fn app(depends_on: &[&str]) -> (Candidate, Result<ExecSpec, String>) {
        let spec = ExecSpec {
            depends_on: depends_on.iter().map(|p| (*p).to_owned()).collect(),
            ..ExecSpec::default()
        };
        (candidate(serde_json::to_value(&spec).unwrap()), Ok(spec))
    }

    fn attribute_of(app: &Candidate, eval: &str) -> Attribute {
        Attribute {
            entry_point: app.entry_point,
            ..attribute(eval)
        }
    }

    #[test]
    fn depends_on_waits_for_every_other_matching_attribute_of_the_evaluation() {
        let check = attribute("checks.x86_64-linux.unit");
        let slow = attribute("checks.x86_64-linux.slow");
        let package = attribute("packages.x86_64-linux.web");
        let (deploy, deploy_spec) = app(&["checks.x86_64-linux.*", "!checks.x86_64-linux.slow"]);
        let (alone, alone_spec) = app(&[]);
        let (deploy_id, alone_id, check_id) =
            (deploy.entry_point, alone.entry_point, check.entry_point);
        let deploy_attribute = attribute_of(&deploy, "checks.x86_64-linux.deploy");

        let found = waits_for_of_candidates(
            &[deploy, alone],
            &[deploy_spec, alone_spec],
            &[check, slow, package, deploy_attribute],
        );

        assert_eq!(found[&deploy_id], Ok(vec![check_id]));
        assert_eq!(found[&alone_id], Ok(Vec::new()));
    }

    #[test]
    fn a_follower_waits_for_everything_its_dependencies_wait_for() {
        let earlier = attribute("checks.x86_64-linux.unit");
        let manual = Attribute {
            waits_for: vec![earlier.entry_point.into_inner()],
            ..attribute("apps.x86_64-linux.manual")
        };
        let (middle, middle_spec) = app(&["apps.x86_64-linux.manual"]);
        let (last, last_spec) = app(&["apps.x86_64-linux.middle"]);
        let expected =
            BTreeSet::from([earlier.entry_point, manual.entry_point, middle.entry_point]);
        let last_id = last.entry_point;
        let attributes = [
            attribute_of(&middle, "apps.x86_64-linux.middle"),
            attribute_of(&last, "apps.x86_64-linux.last"),
            earlier,
            manual,
        ];

        let found =
            waits_for_of_candidates(&[middle, last], &[middle_spec, last_spec], &attributes);

        let waits_for = found[&last_id].clone().expect("no failure");
        assert_eq!(waits_for.into_iter().collect::<BTreeSet<_>>(), expected);
    }

    #[test]
    fn apps_that_wait_for_each_other_fail_and_their_followers_do_not() {
        let (a, a_spec) = app(&["apps.x86_64-linux.b"]);
        let (b, b_spec) = app(&["apps.x86_64-linux.a"]);
        let (c, c_spec) = app(&["apps.x86_64-linux.a"]);
        let ids = [a.entry_point, b.entry_point, c.entry_point];
        let attributes = [
            attribute_of(&a, "apps.x86_64-linux.a"),
            attribute_of(&b, "apps.x86_64-linux.b"),
            attribute_of(&c, "apps.x86_64-linux.c"),
        ];

        let mut found = waits_for_of_candidates(&[a, b, c], &[a_spec, b_spec, c_spec], &attributes);

        assert_eq!(found[&ids[0]], Err(CYCLE_MESSAGE.to_owned()));
        assert_eq!(found[&ids[1]], Err(CYCLE_MESSAGE.to_owned()));
        assert!(found[&ids[2]].is_ok());

        let (cyclic, spec) = app(&["apps.*.*"]);
        let waits_for = found.remove(&ids[0]).unwrap();
        let jobs = created_jobs(EvaluationId::now_v7(), cyclic, spec, waits_for);
        assert_eq!(
            (jobs[0].status, jobs[0].message.as_deref()),
            (ExecJobStatus::Failed, Some(CYCLE_MESSAGE))
        );
    }

    #[test]
    fn a_pattern_without_a_match_fails_the_job_unless_the_evaluation_is_an_interactive_run() {
        let check = attribute("checks.x86_64-linux.unit");
        let (deploy, deploy_spec) = app(&["checks.x86_64-linux.*", "nixosTests.*"]);
        let interactive = Candidate {
            entry_point: EntryPointId::now_v7(),
            interactive_run: true,
            ..candidate(deploy.exec.clone())
        };
        let interactive_spec =
            serde_json::from_value(interactive.exec.clone()).map_err(|_| String::new());
        let (deploy_id, interactive_id) = (deploy.entry_point, interactive.entry_point);

        let found = waits_for_of_candidates(
            &[deploy, interactive],
            &[deploy_spec, interactive_spec],
            &[check],
        );

        assert_eq!(
            found[&deploy_id],
            Err("dependsOn pattern `nixosTests.*` matches no attribute of this evaluation".into())
        );
        assert_eq!(found[&interactive_id], Ok(Vec::new()));
    }

    #[test]
    fn a_pattern_matching_only_the_app_itself_fails_the_job() {
        let (deploy, spec) = app(&["apps.x86_64-linux.*"]);
        let itself = Attribute {
            entry_point: deploy.entry_point,
            eval: "apps.x86_64-linux.deploy".into(),
            ..attribute("apps.x86_64-linux.deploy")
        };
        let deploy_id = deploy.entry_point;

        let found = waits_for_of_candidates(&[deploy], &[spec], &[itself]);

        assert!(found[&deploy_id].is_err());
    }

    #[test]
    fn every_node_waits_for_the_same_entry_points() {
        let (job, spec) = app(&["checks.*.*"]);
        let waits_for = vec![EntryPointId::now_v7()];
        let spec = spec.map(|spec| ExecSpec { nodes: 2, ..spec });

        let jobs = created_jobs(EvaluationId::now_v7(), job, spec, Ok(waits_for.clone()));

        assert!(
            jobs.iter()
                .all(|job| job.waits_for_entry_points == [waits_for[0].into_inner()])
        );
        assert_eq!(jobs.len(), 2);
    }

    fn node_row(node_index: i16) -> MExecJob {
        MExecJob {
            id: ExecJobId::now_v7(),
            node_index,
            ..Default::default()
        }
    }

    #[test]
    fn a_spec_that_does_not_decode_fails_its_job_instead_of_dropping_it() {
        let jobs = created_without_dependencies(
            EvaluationId::now_v7(),
            candidate(serde_json::json!({ "nodes": "two" })),
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].status, ExecJobStatus::Failed);
        assert_eq!(
            jobs[0].message.as_deref(),
            Some("the exec spec could not be read")
        );
        assert!(jobs[0].finished_at.is_some());
    }

    #[test]
    fn a_decoded_spec_waits_for_its_builds_with_its_retries() {
        let jobs = created_without_dependencies(
            EvaluationId::now_v7(),
            candidate(
                serde_json::to_value(ExecSpec {
                    retries: 2,
                    ..ExecSpec::default()
                })
                .unwrap(),
            ),
        );
        assert_eq!(
            jobs.iter()
                .map(|job| (job.status, job.retries_left, job.node_index))
                .collect::<Vec<_>>(),
            vec![(ExecJobStatus::Created, 2, 0)]
        );
    }

    #[test]
    fn only_a_single_interactive_run_job_waits_for_its_terminal() {
        let interactive = || Candidate {
            interactive_run: true,
            ..candidate(serde_json::json!({}))
        };

        assert!(waits_for_terminal(&[interactive()]));
        assert!(!waits_for_terminal(&[interactive(), interactive()]));
        assert!(!waits_for_terminal(&[candidate(serde_json::json!({}))]));
    }

    #[test]
    fn node_zero_of_a_multi_node_job_holds_the_terminal_start() {
        let jobs = created_without_dependencies(
            EvaluationId::now_v7(),
            candidate(
                serde_json::to_value(ExecSpec {
                    nodes: 2,
                    ..ExecSpec::default()
                })
                .unwrap(),
            ),
        );
        let waiting: Vec<(bool, Option<bool>)> = jobs
            .into_iter()
            .map(with_terminal_start)
            .map(|job| {
                let spec = serde_json::from_value::<ExecSpec>(job.spec).unwrap();
                (spec.wait_for_terminal, spec.ssh)
            })
            .collect();

        assert_eq!(waiting, vec![(true, Some(true)), (false, None)]);
    }

    #[test]
    fn every_node_of_a_manual_spec_waits_for_a_manual_start() {
        let jobs = created_without_dependencies(
            EvaluationId::now_v7(),
            candidate(
                serde_json::to_value(ExecSpec {
                    nodes: 2,
                    manual_start: true,
                    ..ExecSpec::default()
                })
                .unwrap(),
            ),
        );
        assert_eq!(
            jobs.iter()
                .map(|job| (job.status, job.waits_for_manual_start))
                .collect::<Vec<_>>(),
            vec![(ExecJobStatus::Created, true); 2]
        );
    }

    #[test]
    fn every_node_gets_its_own_row_of_the_same_entry_point() {
        let jobs = created_without_dependencies(
            EvaluationId::now_v7(),
            candidate(
                serde_json::to_value(ExecSpec {
                    nodes: 3,
                    ..ExecSpec::default()
                })
                .unwrap(),
            ),
        );
        assert_eq!(
            jobs.iter().map(|job| job.node_index).collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert!(
            jobs.iter()
                .all(|job| job.entry_point == jobs[0].entry_point)
        );
        assert_ne!(jobs[0].id, jobs[1].id);
    }

    #[test]
    fn two_nodes_get_a_same_zone_cluster_with_one_member_each() {
        let nodes = [node_row(0), node_row(1)];
        let (cluster, members) = cluster_rows(&nodes, gradient_types::now()).expect("cluster");
        assert!(cluster.same_zone);
        assert_eq!(
            (cluster.retry_budget, cluster.attempts, cluster.status),
            (3, 0, ClusterJobStatus::Queued)
        );
        assert_eq!(
            members.iter().map(|m| m.exec_job).collect::<Vec<_>>(),
            vec![Some(nodes[0].id), Some(nodes[1].id)]
        );
        assert!(members.iter().all(|m| m.role == "node"
            && !m.primary
            && m.pin.is_none()
            && m.cluster_job == cluster.id));
        assert!(cluster_rows(&nodes[..1], gradient_types::now()).is_none());
    }
}
