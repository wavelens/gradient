/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashSet;

use gradient_api_types::{AnswerScope, PackageField};
use gradient_sbom::PRODUCT_ANSWER_KEY;
use gradient_types::version_compare::compare_release_versions;
use gradient_types::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnknownRelease(pub ProductReleaseId);

pub fn applies_to_one_release(answer_key: &str, field: PackageField) -> bool {
    match field {
        PackageField::Included | PackageField::AddedPackages => true,
        PackageField::License => answer_key == PRODUCT_ANSWER_KEY,
        _ => false,
    }
}

fn versions(releases: &[MProductRelease]) -> impl Iterator<Item = (&str, &MProductRelease)> {
    releases
        .iter()
        .filter_map(|release| Some((release.version.as_deref()?, release)))
}

fn next_release(releases: &[MProductRelease]) -> Option<&MProductRelease> {
    releases.iter().find(|release| release.version.is_none())
}

fn highest_version_below<'a>(
    releases: &'a [MProductRelease],
    below: Option<&str>,
) -> Option<&'a MProductRelease> {
    versions(releases)
        .filter(|(version, _)| {
            below.is_none_or(|below| compare_release_versions(version, below).is_lt())
        })
        .max_by(|(a, _), (b, _)| compare_release_versions(a, b))
        .map(|(_, release)| release)
}

fn answer_source_below<'a>(
    existing: &'a [MProductRelease],
    below: Option<&str>,
) -> Option<&'a MProductRelease> {
    let next = next_release(existing).filter(|_| below.is_none());
    next.or_else(|| highest_version_below(existing, below))
}

pub fn answer_source_release<'a>(
    existing: &'a [MProductRelease],
    new_version: Option<&str>,
) -> Option<&'a MProductRelease> {
    let Some(new_version) = new_version else {
        return highest_version_below(existing, None);
    };
    let not_lower = versions(existing)
        .map(|(version, _)| version)
        .filter(|version| compare_release_versions(version, new_version).is_ge());
    answer_source_below(
        existing,
        not_lower.min_by(|a, b| compare_release_versions(a, b)),
    )
}

fn next_release_if_highest_version(
    releases: &[MProductRelease],
    receiving: &[ProductReleaseId],
) -> Option<ProductReleaseId> {
    let highest = highest_version_below(releases, None)?;
    let next = next_release(releases)?;
    receiving.contains(&highest.id).then_some(next.id)
}

pub fn releases_receiving_answers(
    releases: &[MProductRelease],
    release: ProductReleaseId,
    others: &[ProductReleaseId],
) -> Result<Vec<ProductReleaseId>, UnknownRelease> {
    let known: HashSet<ProductReleaseId> = releases.iter().map(|release| release.id).collect();
    let mut receiving = vec![release];
    for other in others {
        if !known.contains(other) {
            return Err(UnknownRelease(*other));
        }
        if !receiving.contains(other) {
            receiving.push(*other);
        }
    }
    if let Some(next) = next_release_if_highest_version(releases, &receiving)
        && !receiving.contains(&next)
    {
        receiving.push(next);
    }
    Ok(receiving.split_off(1))
}

pub fn sort_releases_by_version(existing: &[MProductRelease]) -> Vec<&MProductRelease> {
    let mut ordered: Vec<_> = existing.iter().collect();
    ordered.sort_by(|a, b| match (&a.version, &b.version) {
        (Some(a), Some(b)) => compare_release_versions(a, b),
        (a, b) => a.is_none().cmp(&b.is_none()),
    });
    ordered
}

pub fn scope_of_stored_answer(
    existing: &[MProductRelease],
    release: &MProductRelease,
    stored: &HashSet<ProductReleaseId>,
) -> (AnswerScope, Vec<Option<String>>) {
    let ordered = sort_releases_by_version(existing);
    let own = release.version.as_deref();
    let is_later =
        |version: &str| own.is_some_and(|own| compare_release_versions(version, own).is_gt());
    let later = ordered
        .iter()
        .filter_map(|release| Some((release.version.as_deref()?, release.id)))
        .filter(|(version, _)| is_later(version));
    let limits = later.map(|(version, limit)| (Some(version), Some(limit)));

    let mut scope = AnswerScope::ThisReleaseOnly;
    let mut covered = HashSet::from([release.id]);
    let mut lower_with_answer = Vec::new();
    for (below, limit) in limits.chain([(None, None)]) {
        let source = answer_source_below(existing, below).map(|source| source.id);
        let Some(source) = source.filter(|source| stored.contains(source)) else {
            break;
        };
        covered.extend(lower_with_answer.drain(..));
        covered.insert(source);
        scope = AnswerScope::ThisReleaseAndLater {
            below_version: below.map(str::to_owned),
        };
        let Some(limit) = limit.filter(|limit| stored.contains(limit)) else {
            break;
        };
        lower_with_answer.push(limit);
    }

    let others = ordered
        .iter()
        .filter(|other| stored.contains(&other.id) && !covered.contains(&other.id))
        .map(|other| other.version.clone())
        .collect();
    (scope, others)
}

pub fn scope_of_new_answer(existing: &[MProductRelease], release: &MProductRelease) -> AnswerScope {
    let mut stored = HashSet::from([release.id]);
    stored.extend(next_release_if_highest_version(existing, &[release.id]));
    scope_of_stored_answer(existing, release, &stored).0
}

pub fn releases_for_answer(
    answer_key: &str,
    field: PackageField,
    release_scope: &AnswerScope,
) -> AnswerScope {
    if applies_to_one_release(answer_key, field) {
        release_scope.clone()
    } else {
        AnswerScope::AllProducts
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn release_named(version: Option<&str>) -> MProductRelease {
        MProductRelease {
            id: ProductReleaseId::now_v7(),
            version: version.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn answers_come_from_the_release_before_the_new_one() {
        for (existing, new_version, source) in [
            (
                &[Some("2.3.1"), Some("3.0.0"), None][..],
                Some("2.3.2"),
                Some(Some("2.3.1")),
            ),
            (
                &[Some("2.3.1"), Some("3.0.0"), None],
                Some("3.1.0"),
                Some(None),
            ),
            (
                &[Some("2.3.1"), Some("3.0.0")],
                Some("3.1.0"),
                Some(Some("3.0.0")),
            ),
            (&[Some("2.0.0")], Some("1.0.0"), None),
            (&[Some("2.0.0"), None], Some("1.0.0"), None),
            (&[Some("2.3.1"), Some("3.0.0")], None, Some(Some("3.0.0"))),
            (&[Some("2.10.0"), Some("2.9.0")], None, Some(Some("2.10.0"))),
            (
                &[Some("2.3.1"), Some("3.0.0-rc.1")],
                Some("3.0.0"),
                Some(Some("3.0.0-rc.1")),
            ),
            (
                &[Some("2.3.1"), Some("3.0.0")],
                Some("3.0.0-rc.1"),
                Some(Some("2.3.1")),
            ),
            (
                &[Some("3.0.0"), Some("3.0.0-rc.1")],
                None,
                Some(Some("3.0.0")),
            ),
            (&[None], Some("1.0.0"), Some(None)),
            (&[], Some("1.0.0"), None),
            (&[], None, None),
        ] {
            let existing: Vec<_> = existing
                .iter()
                .map(|version| release_named(*version))
                .collect();
            let found = answer_source_release(&existing, new_version);
            assert_eq!(
                found.map(|release| release.version.as_deref()),
                source,
                "{new_version:?}"
            );
        }
    }

    fn later(below: Option<&str>) -> AnswerScope {
        AnswerScope::ThisReleaseAndLater {
            below_version: below.map(str::to_owned),
        }
    }

    #[test]
    fn scope_of_a_new_answer_ends_at_the_next_higher_version() {
        let existing = [Some("3.0.0"), Some("2.3.1"), None, Some("1.10")].map(release_named);
        let [highest, middle, next, lowest] = &existing;
        for (release, scope) in [
            (lowest, later(Some("2.3.1"))),
            (middle, later(Some("3.0.0"))),
            (highest, later(None)),
            (next, later(None)),
        ] {
            let found = scope_of_new_answer(&existing, release);
            assert_eq!(found, scope, "{:?}", release.version);
        }
        let candidate = [Some("3.0.0-rc.1"), Some("3.0.0"), None].map(release_named);
        let found = scope_of_new_answer(&candidate, &candidate[0]);
        assert_eq!(found, later(Some("3.0.0")));
        let without_next = [Some("3.0.0"), Some("2.3.1")].map(release_named);
        let found = scope_of_new_answer(&without_next, &without_next[0]);
        assert_eq!(found, later(None));
    }

    #[test]
    fn scope_of_a_stored_answer_names_every_release_with_the_answer() {
        let existing = [Some("1.2"), Some("1.3"), Some("1.4"), None].map(release_named);
        let version = |at: usize| existing[at].version.clone();
        for (own, stored, scope, others) in [
            (0, &[0, 3][..], later(Some("1.3")), vec![None]),
            (3, &[0, 3], later(None), vec![version(0)]),
            (0, &[0, 1], later(Some("1.4")), vec![]),
            (0, &[0, 2, 3], later(Some("1.3")), vec![version(2), None]),
            (0, &[0, 1, 2, 3], later(None), vec![]),
            (2, &[2], AnswerScope::ThisReleaseOnly, vec![]),
            (2, &[0, 2], AnswerScope::ThisReleaseOnly, vec![version(0)]),
        ] {
            let ids = stored.iter().map(|at: &usize| existing[*at].id).collect();
            let found = scope_of_stored_answer(&existing, &existing[own], &ids);
            assert_eq!(found, (scope, others), "{own} {stored:?}");
        }
    }

    #[test]
    fn a_release_of_another_product_gets_no_answer() {
        let existing = [Some("1.2"), Some("1.3")].map(release_named);
        let [own, other] = [&existing[0], &existing[1]].map(|release| release.id);
        let unknown = ProductReleaseId::now_v7();
        let found = releases_receiving_answers(&existing, own, &[other, unknown]);
        assert_eq!(found, Err(UnknownRelease(unknown)));
    }

    #[test]
    fn a_saved_answer_has_the_scope_that_the_page_shows_before() {
        let existing = [Some("1.4"), None, Some("1.2"), Some("1.3")].map(release_named);
        let ordered = sort_releases_by_version(&existing);
        let versions = ordered.iter().map(|release| release.version.as_deref());
        let names = [Some("1.2"), Some("1.3"), Some("1.4"), None];
        assert_eq!(versions.collect::<Vec<_>>(), names);
        for (own, ticked, below, others) in [
            (0, &[1][..], Some("1.4"), &[][..]),
            (0, &[2], Some("1.3"), &[Some("1.4"), None]),
            (0, &[2, 1], None, &[]),
            (0, &[3], Some("1.3"), &[None]),
            (1, &[0], Some("1.4"), &[Some("1.2")]),
            (2, &[0], None, &[Some("1.2")]),
            (3, &[0], None, &[Some("1.2")]),
            (3, &[2, 1], None, &[Some("1.3"), Some("1.4")]),
        ] {
            let release = ordered[own];
            let ids: Vec<_> = ticked.iter().map(|at: &usize| ordered[*at].id).collect();
            let receiving = releases_receiving_answers(&existing, release.id, &ids)
                .expect("releases of the product");
            let stored = receiving.into_iter().chain([release.id]).collect();
            let found = scope_of_stored_answer(&existing, release, &stored);
            let others = others.iter().map(|name| name.map(str::to_owned));
            assert_eq!(found, (later(below), others.collect()), "{own} {ticked:?}");
        }
    }
}
