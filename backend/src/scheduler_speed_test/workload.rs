/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;

use gradient_test_support::derivation_file_from_reported_facts::DerivationFileFromReportedFacts;
use gradient_util::nar::single_file_nar;
use gradient_wire::types::{DerivationOutput, DiscoveredDerivation};

const BASE_DERIVATION_COUNT: usize = 4;
const CHAIN_DEPENDENCY_WINDOW_SIZE: usize = 8;
const PLACEHOLDER_HASH: &str = "00000000000000000000000000000000";

pub(crate) struct SyntheticGraph {
    pub derivations: Vec<DiscoveredDerivation>,
    pub output_nars: HashMap<String, Vec<u8>>,
}

struct SeededRandom(u64);

impl SeededRandom {
    fn next_below_bound(&mut self, bound: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 33) as usize % bound
    }
}

fn choose_dependencies(random: &mut SeededRandom, index: usize) -> Vec<usize> {
    if index < BASE_DERIVATION_COUNT {
        return Vec::new();
    }
    let window_start = index.saturating_sub(CHAIN_DEPENDENCY_WINDOW_SIZE);
    let mut chosen = vec![index - 1 - random.next_below_bound(index - window_start)];
    for _ in 0..random.next_below_bound(4) {
        chosen.push(window_start + random.next_below_bound(index - window_start));
    }
    if random.next_below_bound(2) == 0 {
        chosen.push(random.next_below_bound(BASE_DERIVATION_COUNT));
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

pub(crate) fn make_synthetic_derivation_graph(seed: u64, count: usize) -> SyntheticGraph {
    let mut random = SeededRandom(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let mut derivations: Vec<DiscoveredDerivation> = Vec::with_capacity(count);
    let mut output_nars = HashMap::with_capacity(count);
    for index in 0..count {
        let dependencies = choose_dependencies(&mut random, index)
            .into_iter()
            .map(|earlier| derivations[earlier].drv_path.clone())
            .collect();
        let file = DerivationFileFromReportedFacts::from_reported_derivation_facts(
            &build_reported_derivation_facts(index, dependencies),
        );
        let mut derivation = file.derivation;
        derivation.drv_bytes = Some(file.text);
        for output in &derivation.outputs {
            output_nars.insert(
                output.path.clone(),
                single_file_nar(output.path.as_bytes(), false),
            );
        }
        derivations.push(derivation);
    }
    SyntheticGraph {
        derivations,
        output_nars,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn indexes_of_dependencies(graph: &SyntheticGraph) -> Vec<Vec<usize>> {
        let index_of: HashMap<_, _> = graph
            .derivations
            .iter()
            .enumerate()
            .map(|(index, derivation)| (derivation.drv_path.as_str(), index))
            .collect();
        graph
            .derivations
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

    fn longest_derivation_chain(dependencies: &[Vec<usize>]) -> usize {
        let mut depth = vec![1; dependencies.len()];
        for (index, earlier) in dependencies.iter().enumerate() {
            depth[index] = 1 + earlier.iter().map(|d| depth[*d]).max().unwrap_or(0);
        }
        depth.into_iter().max().unwrap_or(0)
    }

    #[test]
    fn the_same_seed_makes_the_same_graph() {
        let first = make_synthetic_derivation_graph(7, 500);
        let second = make_synthetic_derivation_graph(7, 500);
        assert_eq!(first.derivations, second.derivations);
    }

    #[test]
    fn every_dependency_points_at_an_earlier_derivation() {
        let graph = make_synthetic_derivation_graph(1, 20_000);
        assert_eq!(graph.derivations.len(), 20_000);
        for (index, earlier) in indexes_of_dependencies(&graph).iter().enumerate() {
            assert!(earlier.iter().all(|dependency| *dependency < index));
        }
    }

    #[test]
    fn the_graph_has_deep_chains_and_wide_fan_in() {
        let graph = make_synthetic_derivation_graph(1, 20_000);
        let dependencies = indexes_of_dependencies(&graph);
        let mut dependents = vec![0; dependencies.len()];
        for dependency in dependencies.iter().flatten() {
            dependents[*dependency] += 1;
        }
        assert!(longest_derivation_chain(&dependencies) >= 50);
        assert!(dependents.into_iter().max().unwrap() >= 1_000);
    }

    #[test]
    fn a_twelve_derivation_graph_has_a_dependency_chain() {
        let graph = make_synthetic_derivation_graph(1, 12);
        assert!(longest_derivation_chain(&indexes_of_dependencies(&graph)) >= 3);
    }

    #[test]
    fn every_output_has_a_nar_and_every_derivation_has_its_file() {
        let graph = make_synthetic_derivation_graph(1, 50);
        for derivation in &graph.derivations {
            assert!(derivation.drv_bytes.is_some());
            assert!(graph.output_nars.contains_key(&derivation.outputs[0].path));
        }
    }
}
