/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, Utc};

use super::MergeState;
use super::packages::PackageFacts;
use crate::address::strip_secrets_from_address;
use crate::answers::{AnswerField, AnswerLookup, AnswerLookupResult};
use crate::model::{LicenseOrCreatorSuggestion, ValueSource, ValueWithSource};

impl MergeState<'_> {
    pub(super) fn share_places_by_version(&mut self) {
        let mut same_version: HashMap<(&str, Option<&str>), Vec<usize>> = HashMap::new();
        for (index, package) in self.packages.iter().enumerate() {
            let texts = &package.facts.current_texts;
            if texts.from_lock_or_list {
                let listed = (package.facts.answer_key.as_str(), texts.version.as_deref());
                same_version.entry(listed).or_default().push(index);
            }
        }

        let mut combined_places_by_lists: HashMap<Vec<*const [String]>, Arc<[String]>> =
            HashMap::new();
        let mut shared: Vec<(usize, Arc<[String]>)> = Vec::new();
        for packages in same_version.into_values() {
            let places_of =
                |package: usize| &self.packages[package].facts.current_texts.version_places;
            let mut lists: Vec<_> = packages
                .iter()
                .map(|&package| Arc::as_ptr(places_of(package)))
                .collect();
            lists.sort_unstable();
            lists.dedup();
            if lists.len() == 1 {
                continue;
            }
            let combined = combined_places_by_lists.entry(lists).or_insert_with(|| {
                let places = packages
                    .iter()
                    .flat_map(|&package| places_of(package).iter());
                let places: BTreeSet<&String> = places.collect();
                places.into_iter().cloned().collect()
            });
            shared.extend(
                packages
                    .iter()
                    .map(|&package| (package, Arc::clone(combined))),
            );
        }
        for (package, places) in shared {
            self.packages[package].facts.current_texts.version_places = places;
        }
    }
}

pub(super) fn decide_package_version(
    facts: &PackageFacts,
    product_version: Option<&ValueWithSource<String>>,
    answers: &AnswerLookup<'_>,
    is_asked: bool,
) -> Result<ValueWithSource<String>, Vec<LicenseOrCreatorSuggestion>> {
    let answer = answers.find(
        &facts.answer_key,
        AnswerField::Version,
        None,
        &facts.current_texts,
    );
    if let AnswerLookupResult::Applies(answer) = answer {
        if answer.value.is_null() {
            return Ok(version_from_date(facts.first_stored));
        }
        if let Some(version) = answer.value.as_str().filter(|version| !version.is_empty()) {
            return Ok(ValueWithSource {
                value: strip_secrets_from_address(version),
                source: answer.source(),
            });
        }
    }
    let found = facts.version.as_ref().or(product_version);
    let earlier = match answer {
        AnswerLookupResult::Outdated(answer) if is_asked => answer
            .value
            .as_str()
            .filter(|version| found.is_none_or(|found| found.value != *version))
            .map(|_| answer.make_answer_first_suggestion()),
        _ => None,
    };
    if earlier.is_none() {
        if let Some(found) = found {
            return Ok(found.clone());
        }
        if !facts.needs_version {
            return Ok(version_from_date(facts.first_stored));
        }
    }
    let found = found.map(|found| LicenseOrCreatorSuggestion {
        value: found.value.clone(),
        found_in: found.source.source_label().to_owned(),
        confidence: None,
    });
    Err(earlier.into_iter().chain(found).collect())
}

pub(super) fn is_date_only_version(version: &ValueWithSource<String>) -> bool {
    version.source == ValueSource::FirstStoredDate
}

fn version_from_date(date: DateTime<Utc>) -> ValueWithSource<String> {
    ValueWithSource {
        value: date.to_rfc3339_opts(SecondsFormat::Secs, true),
        source: ValueSource::FirstStoredDate,
    }
}
