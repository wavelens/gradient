/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation};
use serde::Serialize;

use super::measurement::OptimalWallMillis;

const WIDE_LAYER_DEPENDENCY_COUNT: usize = 5;
const DERIVATION_PICK_DRAWS: usize = 4;
const PLACEHOLDER_HASH: &str = "00000000000000000000000000000000";

pub(crate) struct TestGraphShape {
    pub chain_derivation_count: usize,
    pub wide_layer_count: usize,
    pub derivation_count: usize,
}

pub(crate) const SPEED_CHECK_GRAPH_PARAMETERS: TestGraphShape = TestGraphShape {
    chain_derivation_count: 200,
    wide_layer_count: 20,
    derivation_count: 20_000,
};

pub(crate) struct SyntheticGraph {
    pub derivations: Vec<DiscoveredDerivation>,
    pub chain_derivation_count: usize,
}

#[derive(Debug, Serialize, PartialEq, Eq, Default)]
pub(crate) struct ClosureSizeSummary {
    pub min: usize,
    pub median: usize,
    pub max: usize,
}

pub(super) struct SeededRandom(u64);

impl SeededRandom {
    pub(super) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub(super) fn next_below_bound(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % bound
    }
}

fn pick_min_random_index(random: &mut SeededRandom, bound: usize) -> usize {
    (0..DERIVATION_PICK_DRAWS)
        .map(|_| random.next_below_bound(bound))
        .min()
        .unwrap_or(0)
}

fn wide_layer_ranges(shape: &TestGraphShape) -> Vec<Range<usize>> {
    let chain = shape.chain_derivation_count.min(shape.derivation_count);
    let wide = shape.derivation_count - chain;
    let layers = shape.wide_layer_count.min(wide);
    let mut start = chain;
    (0..layers)
        .map(|layer| {
            let width = wide / layers + usize::from(layer < wide % layers);
            start += width;
            start - width..start
        })
        .collect()
}

fn choose_dependencies(
    random: &mut SeededRandom,
    shape: &TestGraphShape,
    layers: &[Range<usize>],
    index: usize,
) -> Vec<usize> {
    if index < shape.chain_derivation_count {
        return index.checked_sub(1).into_iter().collect();
    }
    let layer = layers
        .iter()
        .position(|range| range.contains(&index))
        .expect("every wide derivation lies in a layer");
    let mut chosen = vec![shape.chain_derivation_count - 1];
    if layer > 0 {
        let lower_layers = std::iter::once(layer - 1)
            .chain((1..WIDE_LAYER_DEPENDENCY_COUNT).map(|_| random.next_below_bound(layer)));
        for lower in lower_layers.collect::<Vec<_>>() {
            let range = &layers[lower];
            chosen.push(range.start + pick_min_random_index(random, range.len()));
        }
    }
    chosen.sort_unstable();
    chosen.dedup();
    chosen
}

fn build_reported_derivation_facts(
    index: usize,
    dependencies: Vec<String>,
) -> DiscoveredDerivation {
    let name = format!("pkg{index}");
    DiscoveredDerivation {
        attr: format!("pkgs.{name}"),
        drv_path: format!("/nix/store/{PLACEHOLDER_HASH}-{name}.drv"),
        outputs: vec![DerivationOutput {
            name: "out".into(),
            path: format!("/nix/store/{PLACEHOLDER_HASH}-{name}"),
        }],
        dependency_outputs: vec![vec!["out".into()]; dependencies.len()],
        dependencies,
        architecture: "x86_64-linux".into(),
        allow_substitutes: true,
        ..Default::default()
    }
}

pub(crate) fn make_synthetic_derivation_graph(seed: u64, shape: &TestGraphShape) -> SyntheticGraph {
    let mut random = SeededRandom::new(seed);
    let layers = wide_layer_ranges(shape);
    let count = shape.derivation_count;
    let mut derivations: Vec<DiscoveredDerivation> = Vec::with_capacity(count);
    for index in 0..count {
        let dependencies = choose_dependencies(&mut random, shape, &layers, index)
            .into_iter()
            .map(|earlier| derivations[earlier].drv_path.clone())
            .collect();
        let file = DerivationFileFromReportedFacts::from_reported_derivation_facts(
            &build_reported_derivation_facts(index, dependencies),
        );
        let mut derivation = file.derivation;
        derivation.drv_bytes = Some(file.text);
        derivations.push(derivation);
    }
    SyntheticGraph {
        derivations,
        chain_derivation_count: shape.chain_derivation_count.min(count),
    }
}

impl SyntheticGraph {
    pub fn dependency_indexes(&self) -> Vec<Vec<usize>> {
        let index_of: HashMap<_, _> = self
            .derivations
            .iter()
            .enumerate()
            .map(|(index, derivation)| (derivation.drv_path.as_str(), index))
            .collect();
        self.derivations
            .iter()
            .map(|derivation| {
                derivation
                    .dependencies
                    .iter()
                    .map(|dependency| index_of[dependency.as_str()])
                    .collect()
            })
            .collect()
    }
}

pub(crate) struct DependencyOutputs {
    index_by_drv_path: HashMap<String, usize>,
    output_paths: Vec<Vec<String>>,
    dependencies: Vec<Vec<usize>>,
}

impl DependencyOutputs {
    pub fn from_graph(graph: &SyntheticGraph, dependencies: Vec<Vec<usize>>) -> Self {
        Self {
            index_by_drv_path: graph
                .derivations
                .iter()
                .enumerate()
                .map(|(index, derivation)| (derivation.drv_path.clone(), index))
                .collect(),
            output_paths: graph
                .derivations
                .iter()
                .map(|derivation| derivation.outputs.iter().map(|o| o.path.clone()).collect())
                .collect(),
            dependencies,
        }
    }

    pub fn direct(&self, drv_path: &str) -> Vec<String> {
        self.index_by_drv_path
            .get(drv_path)
            .map(|index| self.outputs_of(&self.dependencies[*index]))
            .unwrap_or_default()
    }

    pub fn closure(&self, drv_path: &str, max_paths: usize) -> Vec<String> {
        let Some(start) = self.index_by_drv_path.get(drv_path) else {
            return Vec::new();
        };
        let mut seen = HashSet::new();
        let mut pending = self.dependencies[*start].clone();
        let mut closure = Vec::new();
        while let Some(index) = pending.pop() {
            if closure.len() >= max_paths {
                break;
            }
            if seen.insert(index) {
                closure.push(index);
                pending.extend(&self.dependencies[index]);
            }
        }
        self.outputs_of(&closure)
    }

    fn outputs_of(&self, indexes: &[usize]) -> Vec<String> {
        indexes
            .iter()
            .flat_map(|index| self.output_paths[*index].iter().cloned())
            .collect()
    }
}

pub(crate) fn compute_derivation_levels(dependencies: &[Vec<usize>]) -> Vec<usize> {
    let mut levels: Vec<usize> = Vec::with_capacity(dependencies.len());
    for earlier in dependencies {
        let deepest = earlier.iter().map(|index| levels[*index]).max();
        levels.push(1 + deepest.unwrap_or(0));
    }
    levels
}

pub(crate) fn optimal_phase_wall_time(
    dependencies: &[Vec<usize>],
    chain_derivation_count: usize,
    total_slots: usize,
    build_duration: Duration,
) -> OptimalWallMillis {
    let mut widths = BTreeMap::<(bool, usize), usize>::new();
    for (index, level) in compute_derivation_levels(dependencies)
        .into_iter()
        .enumerate()
    {
        *widths
            .entry((index >= chain_derivation_count, level))
            .or_default() += 1;
    }
    let mut rounds = [0u128; 2];
    for ((wide, _), width) in widths {
        rounds[usize::from(wide)] += width.div_ceil(total_slots) as u128;
    }
    let duration_ms = build_duration.as_millis();
    OptimalWallMillis {
        chain: rounds[0] * duration_ms,
        wide: rounds[1] * duration_ms,
    }
}

pub(crate) fn summarize_input_closure_sizes(
    dependencies: &[Vec<usize>],
    chain_derivation_count: usize,
) -> ClosureSizeSummary {
    let words = dependencies.len().div_ceil(64);
    let mut closures: Vec<Vec<u64>> = Vec::with_capacity(dependencies.len());
    for earlier in dependencies {
        let mut closure = vec![0u64; words];
        for &dependency in earlier {
            for (word, inherited) in closure.iter_mut().zip(&closures[dependency]) {
                *word |= inherited;
            }
            closure[dependency / 64] |= 1 << (dependency % 64);
        }
        closures.push(closure);
    }
    let mut sizes: Vec<usize> = closures[chain_derivation_count.min(closures.len())..]
        .iter()
        .map(|closure| closure.iter().map(|word| word.count_ones() as usize).sum())
        .collect();
    sizes.sort_unstable();
    ClosureSizeSummary {
        min: sizes.first().copied().unwrap_or(0),
        median: sizes.get(sizes.len() / 2).copied().unwrap_or(0),
        max: sizes.last().copied().unwrap_or(0),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::*;

    const TWO_THOUSAND: TestGraphShape = TestGraphShape {
        derivation_count: 2_000,
        ..SPEED_CHECK_GRAPH_PARAMETERS
    };

    #[test]
    fn the_same_seed_makes_the_same_graph() {
        let first = make_synthetic_derivation_graph(7, &TWO_THOUSAND);
        let second = make_synthetic_derivation_graph(7, &TWO_THOUSAND);
        assert_eq!(first.derivations, second.derivations);
    }

    #[test]
    fn every_dependency_points_at_an_earlier_derivation() {
        let graph = make_synthetic_derivation_graph(1, &SPEED_CHECK_GRAPH_PARAMETERS);
        assert_eq!(graph.derivations.len(), 20_000);
        for (index, earlier) in graph.dependency_indexes().iter().enumerate() {
            assert!(earlier.iter().all(|dependency| *dependency < index));
        }
    }

    #[test]
    fn the_first_200_derivations_form_a_strict_chain() {
        let graph = make_synthetic_derivation_graph(1, &TWO_THOUSAND);
        let dependencies = graph.dependency_indexes();
        assert_eq!(graph.chain_derivation_count, 200);
        assert!(dependencies[0].is_empty());
        for (index, earlier) in dependencies.iter().enumerate().take(200).skip(1) {
            assert_eq!(earlier, &vec![index - 1]);
        }
    }

    #[test]
    fn the_wide_phase_has_20_levels_of_near_equal_width() {
        let graph = make_synthetic_derivation_graph(1, &TWO_THOUSAND);
        let levels = compute_derivation_levels(&graph.dependency_indexes());
        let mut widths = BTreeMap::<usize, usize>::new();
        for level in &levels[200..] {
            *widths.entry(*level).or_default() += 1;
        }
        assert_eq!(
            widths.keys().copied().collect::<Vec<_>>(),
            (201..=220).collect::<Vec<_>>()
        );
        assert!(widths.values().all(|width| *width == 90), "{widths:?}");
    }

    #[test]
    fn every_wide_derivation_depends_on_the_chain_tip() {
        let graph = make_synthetic_derivation_graph(1, &TWO_THOUSAND);
        let dependencies = graph.dependency_indexes();
        for earlier in &dependencies[200..] {
            assert!(earlier.contains(&199), "{earlier:?}");
            assert!(earlier.len() <= 1 + WIDE_LAYER_DEPENDENCY_COUNT);
        }
        let wide_dependencies: BTreeSet<usize> =
            dependencies[200..].iter().flatten().copied().collect();
        assert!(wide_dependencies.iter().filter(|d| **d >= 200).count() > 500);
    }

    #[test]
    fn input_closures_are_nixpkgs_sized_at_the_committed_size() {
        let graph = make_synthetic_derivation_graph(20261211, &SPEED_CHECK_GRAPH_PARAMETERS);
        let summary = summarize_input_closure_sizes(&graph.dependency_indexes(), 200);
        assert_eq!(summary.min, 200, "{summary:?}");
        assert!((300..=3_000).contains(&summary.median), "{summary:?}");
        assert!(summary.max <= 10_000, "{summary:?}");
    }

    #[test]
    fn a_tiny_graph_has_a_chain_and_a_wide_phase() {
        let shape = TestGraphShape {
            chain_derivation_count: 4,
            wide_layer_count: 2,
            derivation_count: 12,
        };
        let graph = make_synthetic_derivation_graph(1, &shape);
        let levels = compute_derivation_levels(&graph.dependency_indexes());
        assert_eq!(levels, vec![1, 2, 3, 4, 5, 5, 5, 5, 6, 6, 6, 6]);
    }

    #[test]
    fn levels_count_the_longest_dependency_path() {
        let dependencies = vec![vec![], vec![0], vec![1], vec![0, 2], vec![0]];
        assert_eq!(
            compute_derivation_levels(&dependencies),
            vec![1, 2, 3, 4, 2]
        );
    }

    #[test]
    fn the_optimal_wall_time_takes_one_build_duration_per_round_of_slots() {
        let dependencies = vec![vec![], vec![0], vec![1], vec![1], vec![1], vec![2, 3]];
        let optimal = optimal_phase_wall_time(&dependencies, 2, 2, Duration::from_millis(100));
        assert_eq!((optimal.chain, optimal.wide), (200, 300));
    }

    #[test]
    fn the_closure_summary_covers_the_wide_derivations() {
        let dependencies = vec![vec![], vec![0], vec![1], vec![1], vec![1, 2], vec![4]];
        assert_eq!(
            summarize_input_closure_sizes(&dependencies, 2),
            ClosureSizeSummary {
                min: 2,
                median: 3,
                max: 4
            }
        );
    }

    #[test]
    fn every_derivation_has_its_file() {
        let shape = TestGraphShape {
            derivation_count: 250,
            ..SPEED_CHECK_GRAPH_PARAMETERS
        };
        let graph = make_synthetic_derivation_graph(1, &shape);
        for derivation in &graph.derivations {
            assert!(derivation.drv_bytes.is_some());
        }
    }
}
