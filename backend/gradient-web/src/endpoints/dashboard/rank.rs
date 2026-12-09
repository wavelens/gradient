/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use crate::endpoints::evals::task_run_history::HistoryBar;
use chrono::NaiveDateTime;
use gradient_api_types::BuildStatusCounts;
use gradient_db::dashboard::TaskFactsRow;
use gradient_entity::evaluation::EvaluationStatus;
use gradient_types::{EvaluationId, WaitingReason};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Tier {
    StarredActive,
    Active,
    Starred,
    Team,
    Member,
}

impl Tier {
    pub fn of(starred: bool, active: bool, team: bool) -> Self {
        match (starred, active, team) {
            (true, true, _) => Tier::StarredActive,
            (false, true, _) => Tier::Active,
            (true, false, _) => Tier::Starred,
            (false, false, true) => Tier::Team,
            (false, false, false) => Tier::Member,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Filter {
    All,
    Failing,
    Starred,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Outcomes {
    pub ok: i64,
    pub failing: i64,
    pub skipped: i64,
    pub total: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, utoipa::ToSchema)]
pub struct Latest {
    pub id: EvaluationId,
    pub status: EvaluationStatus,
    pub commit: String,
    pub created_at: NaiveDateTime,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_reason: Option<WaitingReason>,
    #[serde(skip)]
    pub graph_version: i64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TaskFacts {
    pub project: String,
    pub project_display_name: String,
    pub task: String,
    pub task_display_name: String,
    pub starred: bool,
    pub active: bool,
    pub latest: Option<Latest>,
    pub previous: Option<EvaluationId>,
    pub recent_14d: i64,
    pub team: bool,
    pub speed_ms: Option<i64>,
}

impl From<TaskFactsRow> for TaskFacts {
    fn from(r: TaskFactsRow) -> Self {
        Self {
            latest: r.latest.map(|l| Latest {
                id: l.id,
                status: l.status,
                commit: l.commit,
                created_at: l.created_at,
                waiting_reason: l.waiting_reason,
                graph_version: l.graph_version,
            }),
            project: r.project,
            project_display_name: r.project_display_name,
            task: r.task,
            task_display_name: r.task_display_name,
            starred: r.starred,
            active: r.active,
            previous: r.previous,
            recent_14d: r.recent_14d,
            team: r.team,
            speed_ms: r.speed_ms,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, utoipa::ToSchema)]
pub struct TaskRow {
    pub project: String,
    pub project_display_name: String,
    pub task: String,
    pub task_display_name: String,
    pub starred: bool,
    pub active: bool,
    pub tier: Tier,
    pub latest: Option<Latest>,
    pub latest_evaluation_build_counts: Option<BuildStatusCounts>,
    pub delta: Option<i64>,
    pub speed_ms: Option<i64>,
    pub history: Vec<HistoryBar>,
    #[serde(skip)]
    failing: bool,
}

impl TaskRow {
    pub fn build(f: TaskFacts, outcomes: &HashMap<EvaluationId, Outcomes>) -> Self {
        let latest_outcomes = f.latest.as_ref().and_then(|l| outcomes.get(&l.id)).copied();
        let delta = f
            .latest
            .as_ref()
            .filter(|l| EvaluationStatus::TERMINAL.contains(&l.status))
            .and(latest_outcomes)
            .zip(f.previous.and_then(|p| outcomes.get(&p)))
            .map(|(l, p)| (l.failing + l.skipped) - (p.failing + p.skipped));
        let failing = match f.latest.as_ref().map(|l| l.status) {
            Some(EvaluationStatus::Failed) => true,
            Some(EvaluationStatus::Aborted) => false,
            _ => latest_outcomes.is_some_and(|o| o.failing + o.skipped > 0),
        };
        TaskRow {
            tier: Tier::of(f.starred, f.recent_14d > 0, f.team),
            latest_evaluation_build_counts: None,
            delta,
            failing,
            history: Vec::new(),
            project: f.project,
            project_display_name: f.project_display_name,
            task: f.task,
            task_display_name: f.task_display_name,
            starred: f.starred,
            active: f.active,
            latest: f.latest,
            speed_ms: f.speed_ms,
        }
    }

    pub fn matches(&self, filter: Filter) -> bool {
        match filter {
            Filter::All => true,
            Filter::Failing => self.failing,
            Filter::Starred => self.starred,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct Counts {
    pub all: usize,
    pub failing: usize,
    pub starred: usize,
}

impl Counts {
    pub fn default_filter(&self) -> Filter {
        if self.starred > 0 {
            Filter::Starred
        } else {
            Filter::All
        }
    }
}

pub fn counts(rows: &[TaskRow]) -> Counts {
    let n = |f| rows.iter().filter(|r| r.matches(f)).count();
    Counts {
        all: rows.len(),
        failing: n(Filter::Failing),
        starred: n(Filter::Starred),
    }
}

fn task_row_tie_break_key(row: &TaskRow) -> (&str, &str, &str, &str) {
    (
        &row.project_display_name,
        &row.task_display_name,
        &row.project,
        &row.task,
    )
}

pub fn rank(rows: &mut [TaskRow]) {
    rows.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then_with(|| {
                Reverse(a.latest.as_ref().map(|l| l.created_at))
                    .cmp(&Reverse(b.latest.as_ref().map(|l| l.created_at)))
            })
            .then_with(|| task_row_tie_break_key(a).cmp(&task_row_tie_break_key(b)))
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Paging {
    pub offset: usize,
    pub limit: usize,
}

impl Paging {
    pub fn from_query(page: Option<u64>, per_page: Option<u64>) -> Self {
        let limit = per_page.unwrap_or(10).clamp(1, 25) as usize;
        let page = usize::try_from(page.unwrap_or(1).max(1)).unwrap_or(usize::MAX);
        Paging {
            offset: (page - 1).saturating_mul(limit),
            limit,
        }
    }
}

pub fn history_len(requested: Option<u64>) -> u64 {
    requested.unwrap_or(30).clamp(1, 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(day: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 9, day)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap()
    }

    fn facts(
        task: &str,
        starred: bool,
        recent: i64,
        team: bool,
        latest: Option<(EvaluationStatus, u32)>,
    ) -> TaskFacts {
        TaskFacts {
            project: "p".into(),
            project_display_name: "P".into(),
            task: task.into(),
            task_display_name: task.to_uppercase(),
            starred,
            active: true,
            latest: latest.map(|(status, day)| Latest {
                id: EvaluationId::now_v7(),
                status,
                commit: "a1b2c3d".into(),
                created_at: at(day),
                waiting_reason: None,
                graph_version: 0,
            }),
            previous: Some(EvaluationId::now_v7()),
            recent_14d: recent,
            team,
            speed_ms: Some(60_000),
        }
    }

    fn outcomes(
        row: &TaskFacts,
        l_failing: i64,
        p_failing: i64,
    ) -> HashMap<EvaluationId, Outcomes> {
        let mut m = HashMap::new();
        if let Some(l) = &row.latest {
            m.insert(
                l.id,
                Outcomes {
                    ok: 10 - l_failing,
                    failing: l_failing,
                    skipped: 0,
                    total: 10,
                },
            );
        }
        if let Some(p) = row.previous {
            m.insert(
                p,
                Outcomes {
                    ok: 10 - p_failing,
                    failing: p_failing,
                    skipped: 0,
                    total: 10,
                },
            );
        }
        m
    }

    #[test]
    fn tiers_follow_star_then_activity_then_team() {
        assert_eq!(Tier::of(true, true, false), Tier::StarredActive);
        assert_eq!(Tier::of(false, true, true), Tier::Active);
        assert_eq!(Tier::of(true, false, true), Tier::Starred);
        assert_eq!(Tier::of(false, false, true), Tier::Team);
        assert_eq!(Tier::of(false, false, false), Tier::Member);
    }

    #[test]
    fn team_tasks_rank_after_starred_and_before_direct_memberships() {
        let mut rows: Vec<TaskRow> = vec![
            facts(
                "member",
                false,
                0,
                false,
                Some((EvaluationStatus::Completed, 21)),
            ),
            facts(
                "team",
                false,
                0,
                true,
                Some((EvaluationStatus::Completed, 1)),
            ),
            facts(
                "starred",
                true,
                0,
                false,
                Some((EvaluationStatus::Completed, 2)),
            ),
        ]
        .into_iter()
        .map(|f| TaskRow::build(f, &HashMap::new()))
        .collect();
        rank(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.task.as_str()).collect();
        assert_eq!(names, ["starred", "team", "member"]);
    }

    #[test]
    fn delta_is_failing_growth_once_latest_finished() {
        let f = facts(
            "a",
            false,
            1,
            false,
            Some((EvaluationStatus::Completed, 20)),
        );
        let o = outcomes(&f, 3, 1);
        assert_eq!(TaskRow::build(f, &o).delta, Some(2));
    }

    #[test]
    fn delta_waits_for_a_running_latest() {
        let f = facts("a", false, 1, false, Some((EvaluationStatus::Building, 20)));
        let o = outcomes(&f, 3, 1);
        assert_eq!(TaskRow::build(f, &o).delta, None);
    }

    #[test]
    fn delta_needs_a_previous() {
        let mut f = facts(
            "a",
            false,
            1,
            false,
            Some((EvaluationStatus::Completed, 20)),
        );
        let o = outcomes(&f, 3, 1);
        f.previous = None;
        assert_eq!(TaskRow::build(f, &o).delta, None);
    }

    #[test]
    fn row_without_evaluations() {
        let row = TaskRow::build(facts("a", false, 0, false, None), &HashMap::new());
        assert!(row.latest.is_none());
        assert_eq!(row.delta, None);
        assert_eq!(row.tier, Tier::Member);
        assert!(!row.matches(Filter::Failing));
    }

    #[test]
    fn failing_means_failed_or_failing_entry_points() {
        let f = facts("a", false, 1, false, Some((EvaluationStatus::Failed, 20)));
        assert!(TaskRow::build(f, &HashMap::new()).matches(Filter::Failing));
        let f = facts(
            "b",
            false,
            1,
            false,
            Some((EvaluationStatus::Completed, 20)),
        );
        let o = outcomes(&f, 1, 1);
        assert!(TaskRow::build(f, &o).matches(Filter::Failing));
    }

    #[test]
    fn entry_points_skipped_after_a_failed_dependency_keep_the_task_failing() {
        let f = facts(
            "a",
            false,
            1,
            false,
            Some((EvaluationStatus::Completed, 20)),
        );
        let mut o = outcomes(&f, 0, 0);
        let latest = f
            .latest
            .as_ref()
            .map(|l| l.id)
            .expect("a latest evaluation");
        o.insert(
            latest,
            Outcomes {
                ok: 6,
                failing: 0,
                skipped: 4,
                total: 10,
            },
        );
        let row = TaskRow::build(f, &o);
        assert!(row.matches(Filter::Failing));
        assert_eq!(row.delta, Some(4));
    }

    #[test]
    fn an_aborted_latest_evaluation_is_not_failing() {
        let f = facts("a", false, 1, false, Some((EvaluationStatus::Aborted, 20)));
        let o = outcomes(&f, 2, 0);
        assert!(!TaskRow::build(f, &o).matches(Filter::Failing));
    }

    #[test]
    fn rank_orders_tier_then_newest() {
        let mut rows: Vec<TaskRow> = vec![
            facts(
                "member",
                false,
                0,
                false,
                Some((EvaluationStatus::Completed, 21)),
            ),
            facts(
                "active_old",
                false,
                2,
                false,
                Some((EvaluationStatus::Completed, 10)),
            ),
            facts(
                "starred",
                true,
                0,
                false,
                Some((EvaluationStatus::Completed, 1)),
            ),
            facts(
                "active_new",
                false,
                2,
                false,
                Some((EvaluationStatus::Completed, 22)),
            ),
            facts(
                "both",
                true,
                1,
                false,
                Some((EvaluationStatus::Completed, 2)),
            ),
        ]
        .into_iter()
        .map(|f| TaskRow::build(f, &HashMap::new()))
        .collect();
        rank(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.task.as_str()).collect();
        assert_eq!(
            names,
            ["both", "active_new", "active_old", "starred", "member"]
        );
    }

    #[test]
    fn counts_cover_every_row() {
        let rows: Vec<TaskRow> = vec![
            facts("a", true, 1, false, Some((EvaluationStatus::Failed, 20))),
            facts(
                "b",
                false,
                1,
                false,
                Some((EvaluationStatus::Completed, 20)),
            ),
        ]
        .into_iter()
        .map(|f| TaskRow::build(f, &HashMap::new()))
        .collect();
        assert_eq!(
            counts(&rows),
            Counts {
                all: 2,
                failing: 1,
                starred: 1
            }
        );
    }

    #[test]
    fn paging_and_history_are_clamped() {
        assert_eq!(
            Paging::from_query(None, None),
            Paging {
                offset: 0,
                limit: 10
            }
        );
        assert_eq!(
            Paging::from_query(Some(0), Some(1000)),
            Paging {
                offset: 0,
                limit: 25
            }
        );
        assert_eq!(
            Paging::from_query(Some(3), Some(25)),
            Paging {
                offset: 50,
                limit: 25
            }
        );
        assert_eq!(
            Paging::from_query(Some(u64::MAX), Some(25)),
            Paging {
                offset: usize::MAX,
                limit: 25
            }
        );
        assert_eq!(history_len(None), 30);
        assert_eq!(history_len(Some(0)), 1);
        assert_eq!(history_len(Some(999)), 60);
    }

    #[test]
    fn rank_puts_tasks_without_evaluations_last_in_their_tier() {
        let mut rows: Vec<TaskRow> = vec![
            facts("never", true, 0, false, None),
            facts(
                "old",
                true,
                0,
                false,
                Some((EvaluationStatus::Completed, 1)),
            ),
        ]
        .into_iter()
        .map(|f| TaskRow::build(f, &HashMap::new()))
        .collect();
        rank(&mut rows);
        let names: Vec<&str> = rows.iter().map(|r| r.task.as_str()).collect();
        assert_eq!(names, ["old", "never"]);
    }
}
