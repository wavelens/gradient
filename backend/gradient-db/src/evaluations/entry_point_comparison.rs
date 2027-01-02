/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_types::*;
use sea_orm::{ConnectionTrait, DbErr, FromQueryResult};

crate::sql! {
    COMPARED_ENTRY_POINT_COUNTS = "SELECT coalesce(sum(entry_points), 0)::bigint AS entry_points, \
            coalesce(sum(previous_entry_points), 0)::bigint AS previous_entry_points, \
            count(*) FILTER (WHERE entry_points + previous_entry_points = 2) AS same_as_previous \
        FROM ( \
            SELECT count(*) FILTER (WHERE ep.evaluation = newer.id) AS entry_points, \
                count(*) FILTER (WHERE ep.evaluation = older.id) AS previous_entry_points \
            FROM evaluation newer \
            JOIN evaluation older ON older.id = newer.previous \
                AND older.task = newer.task AND older.wildcard = newer.wildcard \
            JOIN entry_point ep ON ep.evaluation IN (newer.id, older.id) \
            WHERE newer.id = $1 \
            GROUP BY ep.derivation, ep.eval) AS per_derivation",
        params = [EvaluationId],
        tier = Bulk;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, FromQueryResult)]
pub struct EvaluationComparisonCounts {
    pub entry_points: i64,
    pub previous_entry_points: i64,
    pub same_as_previous: i64,
}

impl EvaluationComparisonCounts {
    pub const fn same_entry_points(&self) -> bool {
        self.same_as_previous == self.entry_points
            && self.same_as_previous == self.previous_entry_points
    }
}

pub async fn compare_entry_points_with_previous<C: ConnectionTrait>(
    db: &C,
    evaluation: EvaluationId,
) -> Result<Option<EvaluationComparisonCounts>, DbErr> {
    let counts = EvaluationComparisonCounts::find_by_statement(
        COMPARED_ENTRY_POINT_COUNTS.bind([evaluation.into()]),
    )
    .one(db)
    .await?;
    Ok(counts.filter(|counts| counts.previous_entry_points > 0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gradient_entity::evaluation::EvaluationStatus;
    use gradient_fixtures::shape::shape;

    #[tokio::test]
    async fn reports_changed_added_removed_and_unchanged_entry_point_counts_against_previous_evaluation()
     {
        let drv = |letter: &str, name: &str| format!("/nix/store/{}-{name}.drv", letter.repeat(32));
        let (same, old, new) = (drv("a", "same"), drv("b", "old"), drv("c", "new"));
        let evaluations: [EvaluationId; 4] = std::array::from_fn(|_| EvaluationId::now_v7());
        let entry_points = [
            vec![("same", &same), ("changed", &old), ("removed", &same)],
            vec![("same", &same), ("changed", &new), ("added", &same)],
            vec![("same", &same), ("changed", &new), ("added", &same)],
            vec![("same", &same)],
        ];
        let mut seed = shape();
        for (index, entry_points) in entry_points.into_iter().enumerate() {
            seed = seed
                .evaluation(evaluations[index])
                .evaluation_status(EvaluationStatus::Completed);
            if index > 0 {
                seed = seed.same_task_as(evaluations[0]).evaluation_option(|row| {
                    row.previous = Some(evaluations[index - 1]);
                });
            }
            if index == 3 {
                seed = seed.evaluation_option(|row| row.wildcard = "checks.*".into());
            }
            for (attr, path) in entry_points {
                seed = seed.derivation(path).entry_point(attr);
            }
        }
        let db = seed.into_database().await;

        let mut found = Vec::new();
        for evaluation in evaluations {
            let counts = compare_entry_points_with_previous(&db.connection(), evaluation).await;
            found.push(counts.unwrap());
        }
        db.finish().await;

        let counts = |same_as_previous| {
            Some(EvaluationComparisonCounts {
                entry_points: 3,
                previous_entry_points: 3,
                same_as_previous,
            })
        };
        assert_eq!(found, [None, counts(1), counts(3), None]);
        assert!(!found[1].unwrap().same_entry_points());
        assert!(found[2].unwrap().same_entry_points());
    }
}
