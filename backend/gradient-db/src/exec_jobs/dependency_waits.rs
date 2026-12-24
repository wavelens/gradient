/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeMap;

use gradient_types::EntryPointId;
use gradient_types::wildcard::{OutputPathParts, Wildcard};

pub(super) type Dependencies = BTreeMap<EntryPointId, Vec<EntryPointId>>;

pub(super) fn direct_dependencies(
    app: EntryPointId,
    depends_on: &[String],
    attributes: &[(EntryPointId, OutputPathParts)],
) -> Result<Vec<EntryPointId>, String> {
    let others = || attributes.iter().filter(|(id, _)| *id != app);
    for pattern in depends_on.iter().filter(|p| !p.starts_with('!')) {
        let found = pattern.parse::<Wildcard>().is_ok_and(|wildcard| {
            let wildcard = wildcard.split();
            others().any(|(_, path)| wildcard.matches(path))
        });
        if !found {
            return Err(format!(
                "dependsOn pattern `{pattern}` matches no attribute of this evaluation"
            ));
        }
    }
    let wildcard = depends_on
        .join(",")
        .parse::<Wildcard>()
        .map_err(|_| "the dependsOn patterns could not be read".to_owned())?
        .split();
    Ok(others()
        .filter(|(_, path)| wildcard.matches(path))
        .map(|(id, _)| *id)
        .collect())
}

pub(super) fn all_entry_waits(direct: &Dependencies) -> Dependencies {
    let mut ids: Vec<EntryPointId> = direct.keys().copied().collect();
    let waiting = ids.len();
    ids.extend(direct.values().flatten());
    ids[waiting..].sort_unstable();
    let mut index: BTreeMap<EntryPointId, usize> = BTreeMap::new();
    let mut entry_points = Vec::new();
    for id in ids {
        index.entry(id).or_insert_with(|| {
            entry_points.push(id);
            entry_points.len() - 1
        });
    }

    let words = entry_points.len().div_ceil(64);
    let mut reached: Vec<Vec<u64>> = direct
        .values()
        .map(|dependencies| {
            let mut row = vec![0; words];
            for dependency in dependencies {
                let bit = index[dependency];
                row[bit / 64] |= 1 << (bit % 64);
            }
            row
        })
        .collect();
    for via in 0..waiting {
        let through = reached[via].clone();
        for row in reached.iter_mut().filter(|row| has_bit(row, via)) {
            for (word, more) in row.iter_mut().zip(&through) {
                *word |= more;
            }
        }
    }

    direct
        .keys()
        .zip(reached)
        .map(|(id, row)| {
            let waits = (0..entry_points.len())
                .filter(|bit| has_bit(&row, *bit))
                .map(|bit| entry_points[bit])
                .collect();
            (*id, waits)
        })
        .collect()
}

fn has_bit(row: &[u64], bit: usize) -> bool {
    row[bit / 64] & (1 << (bit % 64)) != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_thousand_apps_that_wait_for_each_other_are_resolved_within_seconds() {
        let ids: Vec<_> = (0..1000).map(|_| EntryPointId::now_v7()).collect();
        let direct = ids.iter().map(|id| (*id, ids.clone())).collect();

        let started = std::time::Instant::now();
        let waits = all_entry_waits(&direct);

        assert!(waits.values().all(|waits| waits.len() == ids.len()));
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
    }

    #[test]
    fn a_chain_waits_for_everything_below_it_and_not_for_itself() {
        let ids: Vec<_> = (0..100).map(|_| EntryPointId::now_v7()).collect();
        let direct = ids
            .windows(2)
            .map(|pair| (pair[0], vec![pair[1]]))
            .collect();

        let waits = all_entry_waits(&direct);

        for (position, id) in ids.iter().enumerate().take(99) {
            assert_eq!(waits[id], ids[position + 1..]);
        }
    }
}
