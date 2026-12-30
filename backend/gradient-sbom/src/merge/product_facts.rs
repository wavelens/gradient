/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::BTreeSet;

use super::MergeState;
use super::contents::PackageEntryIndex;
use super::license::license_expression_from_user_answer;
use crate::LicenseExpression;
use crate::address::{strip_secrets_from_address, strip_url_secrets};
use crate::answers::{ADDED_INSIDE, ADDED_NOT_DELIVERED, AnswerField, PRODUCT_ANSWER_KEY};
use crate::input::MergeSbomInput;
use crate::model::{
    CompanyProduct, CreatorContact, CustomLicense, LicenseOrCreatorSuggestion, Manufacturer,
    OpenQuestion, OpenQuestionKind, PackageOrFile, ProductRelease, ValueSource, ValueWithSource,
};

pub(super) struct ResolvedProduct {
    pub(super) product: Option<CompanyProduct>,
    pub(super) release: Option<ProductRelease>,
    pub(super) manufacturer: Option<Manufacturer>,
    pub(super) creator: Option<ValueWithSource<CreatorContact>>,
    pub(super) license: Option<ValueWithSource<LicenseExpression>>,
    pub(super) version: Option<ValueWithSource<String>>,
}

impl MergeState<'_> {
    pub(super) fn compute_final_product(&self) -> ResolvedProduct {
        let answer = self.answers.applying(
            PRODUCT_ANSWER_KEY,
            AnswerField::License,
            &Default::default(),
        );
        let product = self.input.product.clone().map(|product| CompanyProduct {
            license: answer
                .and_then(license_expression_from_user_answer)
                .or(product.license),
            ..product
        });
        let release = self.input.release.clone().map(|release| ProductRelease {
            repository: release.repository.as_deref().and_then(strip_url_secrets),
            ..release
        });
        let manufacturer = self
            .input
            .manufacturer
            .as_ref()
            .map(|manufacturer| Manufacturer {
                name: manufacturer.name.clone(),
                contact: strip_secrets_from_address(&manufacturer.contact),
                security_contact: manufacturer
                    .security_contact
                    .as_deref()
                    .map(strip_secrets_from_address),
            });
        ResolvedProduct {
            creator: manufacturer.as_ref().map(|manufacturer| {
                with_product_source(CreatorContact {
                    name: Some(manufacturer.name.clone()),
                    email_or_url: manufacturer.contact.clone(),
                })
            }),
            license: product
                .as_ref()
                .and_then(|product| product.license.clone())
                .map(with_product_source),
            version: release
                .as_ref()
                .and_then(|release| release.version.clone())
                .map(with_product_source),
            product,
            release,
            manufacturer,
        }
    }

    pub(super) fn product_questions(
        &self,
        values: &ResolvedProduct,
        roots: &[&PackageOrFile],
    ) -> Vec<OpenQuestion> {
        let ask = |kind, field, question: Option<&str>, suggestions| OpenQuestion {
            package: PRODUCT_ANSWER_KEY.to_owned(),
            kind,
            field,
            question: question.map(str::to_owned),
            file: None,
            suggestions,
            same_license_file: Vec::new(),
            other_package_ids: Vec::new(),
            package_question_names: Vec::new(),
            missing_dependency_names: Vec::new(),
        };
        let mut questions = Vec::new();
        let added_inside = self.find_answer_with_added_packages(
            PRODUCT_ANSWER_KEY,
            ADDED_INSIDE,
            &Default::default(),
        );
        if let Some((answer, packages, _)) = added_inside {
            let missing = packages
                .as_ref()
                .map(|packages| PackageEntryIndex::new(packages).missing_dependencies());
            if missing.as_ref().is_none_or(|missing| !missing.is_empty()) {
                questions.push(OpenQuestion {
                    missing_dependency_names: missing.unwrap_or_default(),
                    ..ask(
                        OpenQuestionKind::AddedPackagesNeedReview,
                        AnswerField::AddedPackages,
                        Some(ADDED_INSIDE),
                        vec![answer.make_answer_first_suggestion()],
                    )
                });
            }
        }
        let Some(product) = &values.product else {
            return questions;
        };
        if values.manufacturer.is_none() {
            questions.push(ask(
                OpenQuestionKind::Manufacturer,
                AnswerField::Creator,
                None,
                Vec::new(),
            ));
        }
        if product.license.is_none() {
            let suggestion = match roots {
                [package] => package
                    .license
                    .as_ref()
                    .map(|license| LicenseOrCreatorSuggestion {
                        value: license.value.to_string(),
                        found_in: package.id.clone(),
                        confidence: None,
                    }),
                _ => None,
            };
            questions.push(ask(
                OpenQuestionKind::MissingLicense,
                AnswerField::License,
                None,
                suggestion.into_iter().collect(),
            ));
        }
        if !self.is_needed_software_answered {
            questions.push(ask(
                OpenQuestionKind::RequiredSoftwareNotDelivered,
                AnswerField::AddedPackages,
                Some(ADDED_NOT_DELIVERED),
                Vec::new(),
            ));
        }
        questions
    }
}

pub(super) fn referenced_custom_licenses(
    input: &MergeSbomInput,
    product: Option<&CompanyProduct>,
    packages: &[PackageOrFile],
) -> Vec<CustomLicense> {
    let licenses = packages
        .iter()
        .flat_map(|package| {
            let license = package.license.as_ref().map(|license| &license.value);
            license.into_iter().chain(&package.declared_license)
        })
        .chain(product.and_then(|product| product.license.as_ref()));
    let references: BTreeSet<&str> = licenses
        .flat_map(LicenseExpression::license_ref_ids)
        .collect();
    let mut used: Vec<CustomLicense> = input
        .custom_licenses
        .iter()
        .filter(|license| references.contains(license.license_ref.as_str()))
        .cloned()
        .collect();
    used.sort();
    used.dedup();
    used
}

pub(crate) fn with_product_source<T>(value: T) -> ValueWithSource<T> {
    ValueWithSource {
        value,
        source: ValueSource::CompanyConfigBuild,
    }
}
