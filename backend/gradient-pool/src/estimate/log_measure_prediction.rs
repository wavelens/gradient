/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::borrow::Cow;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};

use super::GroupKey;
use crate::score::weights::{FEW_SAMPLES_SPREAD, OUTPUT_COUNT_BUCKETS, RAM_UPPER_Z, RIDGE_PENALTY};

const MAX_ITERATIONS: usize = 200;
const CONVERGED_RESIDUAL_SHARE: f64 = 1e-5;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PackageProperty<'a> {
    Architecture(Cow<'a, str>),
    LocalBuildOnArchitecture(Cow<'a, str>),
    PreferLocalBuild,
    OutputCount(u32),
    RequiredFeature(Cow<'a, str>),
    InputName(Cow<'a, str>),
    Name(Cow<'a, str>),
    WordInName(Cow<'a, str>),
    LogInputCount,
}

impl PackageProperty<'_> {
    fn into_owned(self) -> PackageProperty<'static> {
        let own = |text: Cow<'_, str>| Cow::Owned(text.into_owned());
        match self {
            Self::Architecture(name) => PackageProperty::Architecture(own(name)),
            Self::LocalBuildOnArchitecture(name) => {
                PackageProperty::LocalBuildOnArchitecture(own(name))
            }
            Self::PreferLocalBuild => PackageProperty::PreferLocalBuild,
            Self::OutputCount(count) => PackageProperty::OutputCount(count),
            Self::RequiredFeature(name) => PackageProperty::RequiredFeature(own(name)),
            Self::InputName(name) => PackageProperty::InputName(own(name)),
            Self::Name(name) => PackageProperty::Name(own(name)),
            Self::WordInName(word) => PackageProperty::WordInName(own(word)),
            Self::LogInputCount => PackageProperty::LogInputCount,
        }
    }
}

fn distinct<'a>(names: impl Iterator<Item = &'a str>) -> Vec<Cow<'a, str>> {
    let mut names: Vec<&str> = names.collect();
    names.sort_unstable();
    names.dedup();
    names.into_iter().map(Cow::Borrowed).collect()
}

fn package_property_values(key: &GroupKey) -> Vec<(PackageProperty<'_>, f64)> {
    let mut present = vec![
        PackageProperty::Architecture(Cow::Borrowed(&key.architecture)),
        PackageProperty::OutputCount(key.traits.outputs.min(OUTPUT_COUNT_BUCKETS)),
        PackageProperty::Name(Cow::Borrowed(&key.pname)),
    ];
    if key.traits.prefer_local_build {
        present.push(PackageProperty::PreferLocalBuild);
        present.push(PackageProperty::LocalBuildOnArchitecture(Cow::Borrowed(
            &key.architecture,
        )));
    }
    let features = key.traits.required_features.iter();
    present.extend(
        distinct(features.map(String::as_str))
            .into_iter()
            .map(PackageProperty::RequiredFeature),
    );
    let inputs = distinct(key.input_pnames.iter().map(String::as_str));
    let input_count = inputs.len() as f64;
    present.extend(inputs.into_iter().map(PackageProperty::InputName));
    let words = key
        .pname
        .split(|c: char| matches!(c, '-' | '_' | '.' | '@') || c.is_whitespace() || c.is_numeric())
        .filter(|word| !word.is_empty());
    present.extend(distinct(words).into_iter().map(PackageProperty::WordInName));
    let mut values: Vec<_> = present.into_iter().map(|p| (p, 1.0)).collect();
    values.push((PackageProperty::LogInputCount, input_count.ln_1p()));
    values
}

#[derive(Clone, Debug, Default)]
pub(super) struct PropertyColumns(HashMap<PackageProperty<'static>, usize>);

impl PropertyColumns {
    pub fn of_every_package<'a>(
        keys: impl IntoIterator<Item = &'a GroupKey>,
    ) -> (Self, Vec<Vec<(usize, f64)>>) {
        let mut columns: HashMap<PackageProperty<'a>, usize> = HashMap::new();
        let rows = keys
            .into_iter()
            .map(|key| {
                package_property_values(key)
                    .into_iter()
                    .map(|(property, value)| {
                        let next = columns.len();
                        (*columns.entry(property).or_insert(next), value)
                    })
                    .collect()
            })
            .collect();
        let owned = columns
            .into_iter()
            .map(|(property, column)| (property.into_owned(), column))
            .collect();
        (Self(owned), rows)
    }

    pub fn row(&self, key: &GroupKey) -> Vec<(usize, f64)> {
        package_property_values(key)
            .into_iter()
            .filter_map(|(property, value)| Some((self.column(&property)?, value)))
            .collect()
    }

    fn column<'a>(&'a self, property: &PackageProperty<'a>) -> Option<usize> {
        let columns: &HashMap<PackageProperty<'a>, usize> = &self.0;
        columns.get(property).copied()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

pub(super) struct MeasuredPackage<'a> {
    pub pname: &'a str,
    pub row: &'a [(usize, f64)],
    pub log_value: f64,
}

#[derive(Clone, Debug)]
pub(super) struct MeasurementEstimate {
    weights: Vec<f64>,
    mean: f64,
    smallest: f64,
    largest: f64,
    spread: f64,
}

impl MeasurementEstimate {
    pub fn fit(packages: &[MeasuredPackage<'_>], columns: usize) -> Option<Self> {
        let all: Vec<&MeasuredPackage<'_>> = packages.iter().collect();
        let fitted = Self::fit_weights(&all, columns)?;
        let spread = two_way_split_rmse(&all, columns)
            .unwrap_or_else(|| root_mean_square(all.iter().map(|p| p.log_value - fitted.mean)));
        Some(Self { spread, ..fitted })
    }

    pub fn log_value(&self, row: &[(usize, f64)]) -> f64 {
        (self.mean + dot(row, &self.weights)).clamp(self.smallest, self.largest)
    }

    pub fn spread(&self, log_value: f64) -> f64 {
        let up_to_largest = (self.largest - log_value) / RAM_UPPER_Z;
        self.spread.min(up_to_largest).max(FEW_SAMPLES_SPREAD)
    }

    fn fit_weights(packages: &[&MeasuredPackage<'_>], columns: usize) -> Option<Self> {
        if packages.is_empty() {
            return None;
        }
        let mean = packages.iter().map(|p| p.log_value).sum::<f64>() / packages.len() as f64;
        let (smallest, largest) = packages
            .iter()
            .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), p| {
                (low.min(p.log_value), high.max(p.log_value))
            });
        Some(Self {
            weights: ridge_weights(packages, columns, mean),
            mean,
            smallest,
            largest,
            spread: 0.0,
        })
    }
}

fn two_way_split_rmse(packages: &[&MeasuredPackage<'_>], columns: usize) -> Option<f64> {
    let (even, odd): (Vec<_>, Vec<_>) = packages.iter().copied().partition(|p| {
        let mut hasher = DefaultHasher::new();
        p.pname.hash(&mut hasher);
        hasher.finish().is_multiple_of(2)
    });
    let from_even = MeasurementEstimate::fit_weights(&even, columns)?;
    let from_odd = MeasurementEstimate::fit_weights(&odd, columns)?;
    let errors = |fitted: MeasurementEstimate, unseen: Vec<&MeasuredPackage<'_>>| {
        unseen
            .into_iter()
            .map(|p| p.log_value - fitted.log_value(p.row))
            .collect::<Vec<_>>()
    };
    let mut all = errors(from_even, odd);
    all.extend(errors(from_odd, even));
    Some(root_mean_square(all.into_iter()))
}

fn root_mean_square(errors: impl ExactSizeIterator<Item = f64>) -> f64 {
    let count = errors.len().max(1) as f64;
    (errors.map(|e| e * e).sum::<f64>() / count).sqrt()
}

fn dot(row: &[(usize, f64)], weights: &[f64]) -> f64 {
    row.iter()
        .map(|(column, value)| value * weights[*column])
        .sum()
}

fn ridge_weights(packages: &[&MeasuredPackage<'_>], columns: usize, mean: f64) -> Vec<f64> {
    let mut diagonal = vec![RIDGE_PENALTY; columns];
    let mut residual = vec![0.0; columns];
    for package in packages {
        for (column, value) in package.row {
            diagonal[*column] += value * value;
            residual[*column] += value * (package.log_value - mean);
        }
    }

    let mut weights = vec![0.0; columns];
    let mut direction: Vec<f64> = residual.iter().zip(&diagonal).map(|(r, d)| r / d).collect();
    let mut error: f64 = residual.iter().zip(&direction).map(|(r, z)| r * z).sum();
    let converged = error * CONVERGED_RESIDUAL_SHARE;
    let mut product = vec![0.0; columns];
    for _ in 0..MAX_ITERATIONS {
        if error <= converged {
            break;
        }
        for (p, d) in product.iter_mut().zip(&direction) {
            *p = RIDGE_PENALTY * d;
        }
        for package in packages {
            let along_row = dot(package.row, &direction);
            for (column, value) in package.row {
                product[*column] += value * along_row;
            }
        }
        let curvature: f64 = direction.iter().zip(&product).map(|(d, p)| d * p).sum();
        let step = error / curvature;
        for (w, d) in weights.iter_mut().zip(&direction) {
            *w += step * d;
        }
        for (r, p) in residual.iter_mut().zip(&product) {
            *r -= step * p;
        }
        let next_error: f64 = residual.iter().zip(&diagonal).map(|(r, d)| r * r / d).sum();
        let carried = next_error / error;
        for ((d, r), scale) in direction.iter_mut().zip(&residual).zip(&diagonal) {
            *d = r / scale + carried * *d;
        }
        error = next_error;
    }
    weights
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::estimate::DerivationTraits;

    fn package(pname: &str, inputs: &[&str]) -> GroupKey {
        GroupKey {
            architecture: "x86_64-linux".into(),
            pname: pname.into(),
            input_pnames: inputs.iter().map(|i| (*i).to_owned()).collect(),
            traits: DerivationTraits::default(),
        }
    }

    fn fitted(built: &[(GroupKey, f64)]) -> (PropertyColumns, MeasurementEstimate) {
        let (columns, rows) = PropertyColumns::of_every_package(built.iter().map(|(key, _)| key));
        let packages: Vec<_> = built
            .iter()
            .zip(&rows)
            .map(|((key, log_value), row)| MeasuredPackage {
                pname: &key.pname,
                row,
                log_value: *log_value,
            })
            .collect();
        let estimate = MeasurementEstimate::fit(&packages, columns.len()).expect("some packages");
        (columns, estimate)
    }

    fn compiled_and_copied_packages() -> Vec<(GroupKey, f64)> {
        (0..40)
            .flat_map(|i| {
                let letter = char::from(b'a' + i % 26);
                [
                    (
                        package(&format!("{letter}{letter}{i}"), &["cc", "cmake"]),
                        10.0,
                    ),
                    (package(&format!("{letter}x{i}"), &["cc", "bash"]), 2.0),
                ]
            })
            .collect()
    }

    #[test]
    fn one_input_that_all_slow_packages_share_makes_an_unseen_package_slow() {
        let (columns, estimate) = fitted(&compiled_and_copied_packages());

        let slow = estimate.log_value(&columns.row(&package("new", &["cc", "cmake", "zlib"])));
        let fast = estimate.log_value(&columns.row(&package("other", &["cc", "bash"])));

        assert!(slow > 9.0 && slow <= 10.0, "{slow}");
        assert!((2.0..3.0).contains(&fast), "{fast}");
    }

    #[test]
    fn a_package_without_a_known_property_gets_the_mean() {
        let (columns, estimate) = fitted(&compiled_and_copied_packages());

        let mut unknown = package("nothing", &[]);
        unknown.architecture = "riscv64-linux".into();
        unknown.traits.outputs = 3;

        assert!((estimate.log_value(&columns.row(&unknown)) - 6.0).abs() < 1.0);
    }

    #[test]
    fn the_spread_is_the_error_on_packages_the_fit_did_not_see() {
        let (_, predictable) = fitted(&compiled_and_copied_packages());
        let without_inputs: Vec<_> = compiled_and_copied_packages()
            .into_iter()
            .map(|(key, value)| (package(&key.pname, &[]), value))
            .collect();
        let (_, unpredictable) = fitted(&without_inputs);

        assert!(predictable.spread < 1.0, "{}", predictable.spread);
        assert!(unpredictable.spread > 2.0, "{}", unpredictable.spread);
    }

    #[test]
    fn the_upper_estimate_stays_near_the_largest_measured_value() {
        let (_, estimate) = fitted(&[
            (package("small", &["bash"]), 1.0),
            (package("middle", &["cc"]), 5.0),
            (package("large", &["cmake"]), 10.0),
        ]);

        for log_value in [1.0, 5.0, 10.0] {
            let upper = log_value + RAM_UPPER_Z * estimate.spread(log_value);
            assert!(upper <= 10.0 + RAM_UPPER_Z * FEW_SAMPLES_SPREAD, "{upper}");
        }
    }
}
