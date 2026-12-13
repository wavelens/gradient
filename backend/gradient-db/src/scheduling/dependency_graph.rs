/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

use gradient_types::{DerivationId, EvaluationId};
use gradient_wire::worker_store_path_bloom_filter::decode_store_path_hash_into_two_u64_words;

pub const MAX_STORED_DERIVATIONS: usize = 4_000_000;
const BATCH_ROOTS_PER_BITSET: usize = 64;

#[derive(Debug, Default)]
pub struct DependencyClosureWalk {
    pub resolved_root_nodes: Vec<(DerivationId, usize)>,
    pub unloaded_roots: Vec<DerivationId>,
    pub ordered_union_ids: Vec<DerivationId>,
    pub output_nar_sizes: Vec<Option<i64>>,
    dependency_start_offsets: Vec<usize>,
    dependency_indices: Vec<usize>,
    pub visited_node_count: usize,
}

impl DependencyClosureWalk {
    pub fn closure_byte_sizes(
        &self,
        node_bytes: impl Fn(usize, DerivationId, Option<i64>) -> i64,
    ) -> HashMap<DerivationId, i64> {
        let node_count = self.ordered_union_ids.len();
        let mut result = HashMap::with_capacity(self.resolved_root_nodes.len());
        if self.resolved_root_nodes.is_empty() {
            return result;
        }
        let weights: Vec<i64> = self
            .ordered_union_ids
            .iter()
            .zip(&self.output_nar_sizes)
            .enumerate()
            .map(|(index, (&id, &cached))| node_bytes(index, id, cached))
            .collect();
        let mut reach_masks = vec![0_u64; node_count];
        for chunk in self.resolved_root_nodes.chunks(BATCH_ROOTS_PER_BITSET) {
            reach_masks.fill(0);
            let mut chunk_totals = [0_i64; BATCH_ROOTS_PER_BITSET];
            for (bit_index, &(_, node_index)) in chunk.iter().enumerate() {
                reach_masks[node_index] |= 1_u64 << bit_index;
            }
            for node_index in 0..node_count {
                let mut mask = reach_masks[node_index];
                if mask == 0 {
                    continue;
                }
                let start = self.dependency_start_offsets[node_index];
                let end = self.dependency_start_offsets[node_index + 1];
                for &dependency_index in &self.dependency_indices[start..end] {
                    reach_masks[dependency_index] |= mask;
                }
                let weight = weights[node_index];
                if weight != 0 {
                    while mask != 0 {
                        let bit = usize::try_from(mask.trailing_zeros()).unwrap_or_default();
                        chunk_totals[bit] += weight;
                        mask &= mask - 1;
                    }
                }
            }
            for (bit_index, &(root_id, _)) in chunk.iter().enumerate() {
                result.insert(root_id, chunk_totals[bit_index]);
            }
        }
        result
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvaluationDerivation {
    pub id: DerivationId,
    pub hash: String,
    pub name: String,
    pub drv_file_reported: bool,
    pub build_dependency_ids: Vec<DerivationId>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InputClosureDerivation {
    pub id: DerivationId,
    pub hash: String,
    pub drv_name: String,
    pub bloom_probe_words: Option<[u64; 2]>,
}

#[derive(Clone, Default)]
pub struct DependencyGraph {
    shared_slots: Arc<RwLock<GraphSlots>>,
    staged_changes: Option<Arc<Mutex<Vec<PendingGraphChange>>>>,
}

impl std::fmt::Debug for DependencyGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DependencyGraph")
            .field("staged", &self.staged_changes.is_some())
            .finish_non_exhaustive()
    }
}

impl DependencyGraph {
    #[cfg(test)]
    pub fn new_for_test_with_smaller_derivation_limit(max_derivations_in_memory: usize) -> Self {
        let graph = Self::default();
        graph.write_guard().max_derivations_in_memory = max_derivations_in_memory;
        graph
    }

    pub fn add_derivations(
        &self,
        evaluation: Option<EvaluationId>,
        derivations: &[EvaluationDerivation],
    ) {
        let prepared = derivations.iter().map(DerivationToInsert::from).collect();
        self.apply_or_buffer_change(PendingGraphChange::AddDerivations(evaluation, prepared));
    }

    pub fn remove_deleted_derivations(&self, derivations: &[DerivationId]) {
        self.apply_or_buffer_change(PendingGraphChange::DerivationsRemoved(derivations.to_vec()));
    }

    pub fn store_output_sizes(&self, sizes: &[(DerivationId, i64)]) {
        self.apply_or_buffer_change(PendingGraphChange::StoreOutputSizes(sizes.to_vec()));
    }

    pub fn clear_output_sizes(&self, derivations: &[DerivationId]) {
        self.apply_or_buffer_change(PendingGraphChange::ClearOutputSizes(derivations.to_vec()));
    }

    pub fn reachable_build_derivations(
        &self,
        build: DerivationId,
    ) -> Option<Vec<InputClosureDerivation>> {
        let graph = self.read_guard();
        let slots = graph.reachable_slots(build)?;
        Some(
            slots[1..]
                .iter()
                .filter_map(|&slot| graph.derivation_slots[slot as usize].as_ref())
                .map(DerivationSlot::to_input_closure_derivation)
                .collect(),
        )
    }

    pub fn closure_member_ids(&self, build: DerivationId) -> Option<Vec<DerivationId>> {
        let graph = self.read_guard();
        let slots = graph.reachable_slots(build)?;
        Some(
            slots
                .iter()
                .filter_map(|&slot| graph.derivation_slots[slot as usize].as_ref())
                .map(|node| node.id)
                .collect(),
        )
    }

    pub fn collect_closure_batch(&self, roots: &[DerivationId]) -> DependencyClosureWalk {
        self.read_guard().walk_dependency_closure(roots)
    }

    pub fn dependencies_within(
        &self,
        derivations: &HashSet<DerivationId>,
    ) -> Option<Vec<(DerivationId, DerivationId)>> {
        let graph = self.read_guard();
        let requested_derivation_slots = derivations
            .iter()
            .map(|&derivation| {
                let slot = *graph.slot_by_derivation.get(&derivation)?;
                graph.derivation_slots[slot as usize]
                    .as_ref()
                    .filter(|node| node.drv_file_reported)
                    .map(|node| (slot, node))
            })
            .collect::<Option<Vec<_>>>()?;
        THREAD_VISIT_MARKS.with_borrow_mut(|marks| {
            marks.begin_walk(graph.derivation_slots.len());
            for &(slot, _) in &requested_derivation_slots {
                marks.mark_visited(slot);
            }
            let mut pairs = Vec::new();
            for (_, node) in &requested_derivation_slots {
                for &slot in &node.build_dependency_slots {
                    let dependency = graph.derivation_slots[slot as usize].as_ref()?.id;
                    if marks.was_visited(slot) {
                        pairs.push((node.id, dependency));
                    }
                }
            }
            Some(pairs)
        })
    }

    pub fn cached_output_bytes(&self, derivation: DerivationId) -> Option<i64> {
        let graph = self.read_guard();
        let slot = *graph.slot_by_derivation.get(&derivation)?;
        graph.derivation_slots[slot as usize]
            .as_ref()?
            .final_output_size_bytes
    }

    pub fn remove_evaluations_and_unreachable_derivations(&self, finished: &HashSet<EvaluationId>) {
        let mut graph = self.write_guard();
        graph
            .members_by_evaluation
            .retain(|evaluation, _| !finished.contains(evaluation));
        graph.free_unreachable_slots();
    }

    pub fn derivations_to_load(
        &self,
        derivations: impl IntoIterator<Item = DerivationId>,
    ) -> Vec<DerivationId> {
        let graph = self.read_guard();
        derivations
            .into_iter()
            .filter(|&derivation| graph.drv_node_if_reported(derivation).is_none())
            .collect()
    }

    pub fn evaluation_ids(&self) -> HashSet<EvaluationId> {
        self.read_guard()
            .members_by_evaluation
            .keys()
            .copied()
            .collect()
    }

    pub fn len(&self) -> usize {
        self.read_guard().slot_by_derivation.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn staged(&self) -> Self {
        Self {
            staged_changes: Some(self.staged_changes.clone().unwrap_or_default()),
            ..self.clone()
        }
    }

    pub fn unstaged(&self) -> Self {
        Self {
            staged_changes: None,
            ..self.clone()
        }
    }

    pub fn publish(&self) {
        let Some(staged) = &self.staged_changes else {
            return;
        };
        let changes = std::mem::take(&mut *staged.lock().unwrap_or_else(PoisonError::into_inner));
        if changes.is_empty() {
            return;
        }
        let mut graph = self.write_guard();
        changes
            .into_iter()
            .for_each(|change| graph.apply_change(change));
    }

    pub fn staged_change_count(&self) -> usize {
        self.staged_changes.as_ref().map_or(0, |staged| {
            staged.lock().unwrap_or_else(PoisonError::into_inner).len()
        })
    }

    pub fn truncate_staged_changes(&self, count: usize) {
        if let Some(staged) = &self.staged_changes {
            staged
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .truncate(count);
        }
    }

    fn apply_or_buffer_change(&self, change: PendingGraphChange) {
        match &self.staged_changes {
            Some(staged) => staged
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(change),
            None => self.write_guard().apply_change(change),
        }
    }

    fn read_guard(&self) -> RwLockReadGuard<'_, GraphSlots> {
        self.shared_slots
            .read()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn write_guard(&self) -> RwLockWriteGuard<'_, GraphSlots> {
        self.shared_slots
            .write()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

enum PendingGraphChange {
    AddDerivations(Option<EvaluationId>, Vec<DerivationToInsert>),
    DerivationsRemoved(Vec<DerivationId>),
    StoreOutputSizes(Vec<(DerivationId, i64)>),
    ClearOutputSizes(Vec<DerivationId>),
}

struct DerivationToInsert {
    slot_with_empty_dependencies: DerivationSlot,
    build_dependency_ids: Vec<DerivationId>,
}

impl From<&EvaluationDerivation> for DerivationToInsert {
    fn from(derivation: &EvaluationDerivation) -> Self {
        let mut build_dependency_ids = derivation.build_dependency_ids.clone();
        build_dependency_ids.sort_unstable();
        build_dependency_ids.dedup();
        Self {
            slot_with_empty_dependencies: DerivationSlot {
                id: derivation.id,
                hash: derivation.hash.as_str().into(),
                name: derivation.name.as_str().into(),
                bloom_probe_words: decode_store_path_hash_into_two_u64_words(&derivation.hash),
                drv_file_reported: derivation.drv_file_reported,
                build_dependency_slots: Box::default(),
                final_output_size_bytes: None,
            },
            build_dependency_ids,
        }
    }
}

struct DerivationSlot {
    id: DerivationId,
    hash: Box<str>,
    name: Box<str>,
    bloom_probe_words: Option<[u64; 2]>,
    drv_file_reported: bool,
    build_dependency_slots: Box<[u32]>,
    final_output_size_bytes: Option<i64>,
}

impl DerivationSlot {
    fn new_unreported_dependency(id: DerivationId) -> Self {
        Self {
            id,
            hash: Box::default(),
            name: Box::default(),
            bloom_probe_words: None,
            drv_file_reported: false,
            build_dependency_slots: Box::default(),
            final_output_size_bytes: None,
        }
    }

    fn to_input_closure_derivation(&self) -> InputClosureDerivation {
        InputClosureDerivation {
            id: self.id,
            hash: self.hash.to_string(),
            drv_name: format!("{}.drv", self.name),
            bloom_probe_words: self.bloom_probe_words,
        }
    }
}

// The graph can reuse a slot that became empty only after checks by `free_unreachable_slots` show that no remaining edge can reach it.
struct GraphSlots {
    derivation_slots: Vec<Option<DerivationSlot>>,
    free_slots: Vec<u32>,
    slot_by_derivation: HashMap<DerivationId, u32>,
    members_by_evaluation: HashMap<EvaluationId, Vec<u32>>,
    max_derivations_in_memory: usize,
}

impl Default for GraphSlots {
    fn default() -> Self {
        Self {
            derivation_slots: Vec::new(),
            free_slots: Vec::new(),
            slot_by_derivation: HashMap::new(),
            members_by_evaluation: HashMap::new(),
            max_derivations_in_memory: MAX_STORED_DERIVATIONS,
        }
    }
}

impl GraphSlots {
    fn apply_change(&mut self, change: PendingGraphChange) {
        match change {
            PendingGraphChange::AddDerivations(evaluation, derivations) => {
                let added: Vec<u32> = derivations
                    .into_iter()
                    .filter_map(|derivation| self.try_add_derivation(derivation))
                    .collect();
                if let Some(evaluation) = evaluation {
                    self.members_by_evaluation
                        .entry(evaluation)
                        .or_default()
                        .extend(added);
                }
            }
            PendingGraphChange::DerivationsRemoved(derivations) => {
                for derivation in derivations {
                    self.clear_derivation(derivation);
                }
            }
            PendingGraphChange::StoreOutputSizes(sizes) => {
                for (derivation, bytes) in sizes {
                    self.set_final_output_size(derivation, Some(bytes));
                }
            }
            PendingGraphChange::ClearOutputSizes(derivations) => {
                for derivation in derivations {
                    self.set_final_output_size(derivation, None);
                }
            }
        }
    }

    fn set_final_output_size(&mut self, derivation: DerivationId, bytes: Option<i64>) {
        if let Some(&slot) = self.slot_by_derivation.get(&derivation)
            && let Some(node) = &mut self.derivation_slots[slot as usize]
        {
            node.final_output_size_bytes = bytes;
        }
    }

    fn try_add_derivation(&mut self, derivation: DerivationToInsert) -> Option<u32> {
        let DerivationToInsert {
            slot_with_empty_dependencies: incoming,
            build_dependency_ids,
        } = derivation;
        let unknown = std::iter::once(&incoming.id)
            .chain(&build_dependency_ids)
            .filter(|id| !self.slot_by_derivation.contains_key(id))
            .count();
        if self.slot_by_derivation.len() + unknown > self.max_derivations_in_memory {
            self.clear_derivation(incoming.id);
            return None;
        }

        let slot = self.get_or_create_node_slot(incoming.id);
        let mut dependency_slots: Vec<u32> = build_dependency_ids
            .into_iter()
            .map(|dependency| self.get_or_create_node_slot(dependency))
            .collect();
        dependency_slots.sort_unstable();

        let node = self.derivation_slots[slot as usize]
            .as_mut()
            .expect("All slots in the index of ids hold their derivation.");
        if node.hash.is_empty() {
            node.hash = incoming.hash;
            node.name = incoming.name;
            node.bloom_probe_words = incoming.bloom_probe_words;
        }
        node.drv_file_reported |= incoming.drv_file_reported;
        merge_sorted_slots(&mut node.build_dependency_slots, &dependency_slots);
        Some(slot)
    }

    fn clear_derivation(&mut self, derivation: DerivationId) {
        if let Some(slot) = self.slot_by_derivation.remove(&derivation) {
            self.derivation_slots[slot as usize] = None;
        }
    }

    fn get_or_create_node_slot(&mut self, derivation: DerivationId) -> u32 {
        if let Some(&slot) = self.slot_by_derivation.get(&derivation) {
            return slot;
        }
        let node = Some(DerivationSlot::new_unreported_dependency(derivation));
        let slot = match self.free_slots.pop() {
            Some(slot) => {
                self.derivation_slots[slot as usize] = node;
                slot
            }
            None => {
                let slot = u32::try_from(self.derivation_slots.len()).expect(
                    "slot numbers stay below u32::MAX because the cap on the graph is MAX_STORED_DERIVATIONS",
                );
                self.derivation_slots.push(node);
                slot
            }
        };
        self.slot_by_derivation.insert(derivation, slot);
        slot
    }

    fn drv_node_if_reported(&self, derivation: DerivationId) -> Option<&DerivationSlot> {
        let slot = *self.slot_by_derivation.get(&derivation)?;
        self.derivation_slots[slot as usize]
            .as_ref()
            .filter(|node| node.drv_file_reported)
    }

    fn reachable_slots(&self, build: DerivationId) -> Option<Vec<u32>> {
        let start = *self.slot_by_derivation.get(&build)?;
        THREAD_VISIT_MARKS.with_borrow_mut(|marks| {
            marks.begin_walk(self.derivation_slots.len());
            marks.mark_visited(start);
            let mut reached = vec![start];
            let mut next = 0;
            while let Some(&slot) = reached.get(next) {
                next += 1;
                let node = self.derivation_slots[slot as usize]
                    .as_ref()
                    .filter(|node| node.drv_file_reported)?;
                for &dependency in &node.build_dependency_slots {
                    if marks.mark_visited(dependency) {
                        reached.push(dependency);
                    }
                }
            }
            Some(reached)
        })
    }

    fn walk_dependency_closure(&self, roots: &[DerivationId]) -> DependencyClosureWalk {
        if roots.is_empty() {
            return DependencyClosureWalk::default();
        }

        let mut unique_roots = Vec::with_capacity(roots.len());
        let mut seen_roots = HashSet::with_capacity(roots.len());
        for &root in roots {
            if seen_roots.insert(root) {
                unique_roots.push(root);
            }
        }

        THREAD_VISIT_MARKS.with_borrow_mut(|marks| {
            marks.begin_walk(self.derivation_slots.len());
            let mut discovered_slots: Vec<u32> = Vec::new();
            let mut is_complete: Vec<bool> = Vec::new();
            let mut post_order: Vec<usize> = Vec::new();
            let mut dfs_stack: Vec<(u32, usize, usize)> = Vec::new();
            let mut present_roots: Vec<(DerivationId, usize)> = Vec::new();
            let mut unloaded_roots: Vec<DerivationId> = Vec::new();

            for root in unique_roots {
                let Some(&start_slot) = self.slot_by_derivation.get(&root) else {
                    unloaded_roots.push(root);
                    continue;
                };
                let root_local_index = if marks.mark_visited(start_slot) {
                    let index = discovered_slots.len();
                    let index_u32 = u32::try_from(index).expect(
                        "visited nodes stay below u32::MAX because the cap on the graph is MAX_STORED_DERIVATIONS",
                    );
                    marks.store_discovery_index(start_slot, index_u32);
                    discovered_slots.push(start_slot);
                    is_complete.push(false);
                    dfs_stack.push((start_slot, index, 0));
                    index
                } else {
                    marks.local_discovery_index(start_slot) as usize
                };
                present_roots.push((root, root_local_index));

                while let Some(frame) = dfs_stack.last_mut() {
                    let (slot, local_idx, next_dep) = *frame;
                    let Some(node) = self.derivation_slots[slot as usize]
                        .as_ref()
                        .filter(|node| node.drv_file_reported)
                    else {
                        post_order.push(local_idx);
                        dfs_stack.pop();
                        continue;
                    };
                    if next_dep < node.build_dependency_slots.len() {
                        let dep_slot = node.build_dependency_slots[next_dep];
                        frame.2 += 1;
                        if marks.mark_visited(dep_slot) {
                            let dep_index = discovered_slots.len();
                            let dep_index_u32 = u32::try_from(dep_index).expect(
                                "visited nodes stay below u32::MAX because the cap on the graph is MAX_STORED_DERIVATIONS",
                            );
                            marks.store_discovery_index(dep_slot, dep_index_u32);
                            discovered_slots.push(dep_slot);
                            is_complete.push(false);
                            dfs_stack.push((dep_slot, dep_index, 0));
                        }
                    } else {
                        is_complete[local_idx] = node.build_dependency_slots.iter().all(|&dep| {
                            let dep_local = marks.local_discovery_index(dep) as usize;
                            is_complete[dep_local]
                        });
                        post_order.push(local_idx);
                        dfs_stack.pop();
                    }
                }
            }

            let visited_node_count = discovered_slots.len();
            let mut complete_roots: Vec<(DerivationId, usize)> = Vec::new();
            for (root, local_idx) in present_roots {
                if is_complete[local_idx] {
                    complete_roots.push((root, local_idx));
                } else {
                    unloaded_roots.push(root);
                }
            }
            if complete_roots.is_empty() {
                return DependencyClosureWalk {
                    unloaded_roots,
                    visited_node_count,
                    ..DependencyClosureWalk::default()
                };
            }

            let mut reached_by_resolved = vec![false; visited_node_count];
            if unloaded_roots.is_empty() {
                reached_by_resolved.fill(true);
            } else {
                for &(_, root_local_idx) in &complete_roots {
                    reached_by_resolved[root_local_idx] = true;
                }
                for &local_idx in post_order.iter().rev() {
                    if !reached_by_resolved[local_idx] {
                        continue;
                    }
                    let slot = discovered_slots[local_idx];
                    if let Some(node) = &self.derivation_slots[slot as usize] {
                        for &dep in &node.build_dependency_slots {
                            let dep_local = marks.local_discovery_index(dep) as usize;
                            reached_by_resolved[dep_local] = true;
                        }
                    }
                }
            }

            let mut topo_index_by_local = vec![usize::MAX; visited_node_count];
            let mut ordered_local_indices = Vec::with_capacity(visited_node_count);
            for &local_idx in post_order.iter().rev() {
                if reached_by_resolved[local_idx] {
                    topo_index_by_local[local_idx] = ordered_local_indices.len();
                    ordered_local_indices.push(local_idx);
                }
            }

            let union_len = ordered_local_indices.len();
            let mut ordered_union_ids = Vec::with_capacity(union_len);
            let mut output_nar_sizes = Vec::with_capacity(union_len);
            let mut dependency_start_offsets = Vec::with_capacity(union_len + 1);
            let mut dependency_indices = Vec::new();
            dependency_start_offsets.push(0);

            for &local_idx in &ordered_local_indices {
                let slot = discovered_slots[local_idx];
                let node = self.derivation_slots[slot as usize]
                    .as_ref()
                    .expect("All nodes in the resolved closure are in the graph.");
                ordered_union_ids.push(node.id);
                output_nar_sizes.push(node.final_output_size_bytes);
                for &dep in &node.build_dependency_slots {
                    let dep_local = marks.local_discovery_index(dep) as usize;
                    dependency_indices.push(topo_index_by_local[dep_local]);
                }
                dependency_start_offsets.push(dependency_indices.len());
            }

            let resolved_root_nodes = complete_roots
                .into_iter()
                .map(|(root, local_idx)| (root, topo_index_by_local[local_idx]))
                .collect();

            DependencyClosureWalk {
                resolved_root_nodes,
                unloaded_roots,
                ordered_union_ids,
                output_nar_sizes,
                dependency_start_offsets,
                dependency_indices,
                visited_node_count,
            }
        })
    }

    fn reachable_slot_flags(&mut self) -> Vec<bool> {
        let mut reachable = vec![false; self.derivation_slots.len()];
        let mut reached = Vec::new();
        for members in self.members_by_evaluation.values_mut() {
            members.retain(|&slot| self.derivation_slots[slot as usize].is_some());
            members.sort_unstable();
            members.dedup();
            for &slot in members.iter() {
                if !std::mem::replace(&mut reachable[slot as usize], true) {
                    reached.push(slot);
                }
            }
        }
        while let Some(slot) = reached.pop() {
            let Some(node) = &self.derivation_slots[slot as usize] else {
                continue;
            };
            for &dependency in &node.build_dependency_slots {
                if !std::mem::replace(&mut reachable[dependency as usize], true) {
                    reached.push(dependency);
                }
            }
        }
        reachable
    }

    fn free_unreachable_slots(&mut self) {
        let reachable = self.reachable_slot_flags();
        self.free_slots.clear();
        for (slot, kept) in (0_u32..).zip(reachable) {
            if kept {
                continue;
            }
            if let Some(node) = self.derivation_slots[slot as usize].take() {
                self.slot_by_derivation.remove(&node.id);
            }
            self.free_slots.push(slot);
        }
    }
}

fn merge_sorted_slots(existing: &mut Box<[u32]>, incoming: &[u32]) {
    if incoming
        .iter()
        .all(|slot| existing.binary_search(slot).is_ok())
    {
        return;
    }
    let mut merged = Vec::with_capacity(existing.len() + incoming.len());
    merged.extend_from_slice(existing);
    merged.extend_from_slice(incoming);
    merged.sort_unstable();
    merged.dedup();
    *existing = merged.into_boxed_slice();
}

#[derive(Default)]
struct WalkVisitMarks {
    last_visiting_walk: Vec<u32>,
    local_index: Vec<u32>,
    current_walk_number: u32,
}

impl WalkVisitMarks {
    fn begin_walk(&mut self, slot_count: usize) {
        if self.last_visiting_walk.len() < slot_count {
            self.last_visiting_walk.resize(slot_count, 0);
            self.local_index.resize(slot_count, 0);
        }
        self.current_walk_number = self.current_walk_number.wrapping_add(1);
        if self.current_walk_number == 0 {
            self.last_visiting_walk.fill(0);
            self.current_walk_number = 1;
        }
    }

    fn mark_visited(&mut self, slot: u32) -> bool {
        let mark = &mut self.last_visiting_walk[slot as usize];
        let first_visit = *mark != self.current_walk_number;
        *mark = self.current_walk_number;
        first_visit
    }

    fn was_visited(&self, slot: u32) -> bool {
        self.last_visiting_walk[slot as usize] == self.current_walk_number
    }

    fn store_discovery_index(&mut self, slot: u32, index: u32) {
        self.local_index[slot as usize] = index;
    }

    fn local_discovery_index(&self, slot: u32) -> u32 {
        self.local_index[slot as usize]
    }
}

thread_local! {
    static THREAD_VISIT_MARKS: RefCell<WalkVisitMarks> = RefCell::default();
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use std::time::{Duration, Instant};

    const NIX32_HASH: &str = "gkfmcqx2y2wd0m9ryddvbbzq8gb6d0m2";

    fn id(n: u128) -> DerivationId {
        DerivationId::new(uuid::Uuid::from_u128(n))
    }

    fn evaluation(n: u128) -> EvaluationId {
        EvaluationId::new(uuid::Uuid::from_u128(n))
    }

    fn named(n: u128, name: &str, dependencies: &[u128]) -> EvaluationDerivation {
        EvaluationDerivation {
            id: id(n),
            hash: format!("hash{n}"),
            name: name.to_owned(),
            drv_file_reported: true,
            build_dependency_ids: dependencies.iter().copied().map(id).collect(),
        }
    }

    fn reported(n: u128, dependencies: &[u128]) -> EvaluationDerivation {
        named(n, &format!("d{n}"), dependencies)
    }

    fn closure_ids(graph: &DependencyGraph, build: u128) -> Option<HashSet<DerivationId>> {
        graph
            .reachable_build_derivations(id(build))
            .map(|closure| closure.into_iter().map(|d| d.id).collect())
    }

    fn ids(numbers: &[u128]) -> HashSet<DerivationId> {
        numbers.iter().copied().map(id).collect()
    }

    #[test]
    fn a_diamond_closure_lists_the_shared_dependency_once() {
        let graph = DependencyGraph::default();
        let mut c = named(4, "c", &[]);
        c.hash = NIX32_HASH.to_owned();
        graph.add_derivations(
            None,
            &[
                named(1, "root", &[2, 3]),
                named(2, "a", &[4]),
                named(3, "b", &[4]),
                c,
            ],
        );

        let closure = graph.reachable_build_derivations(id(1)).expect("known");
        assert_eq!(closure.len(), 3);
        assert_eq!(
            closure.iter().map(|d| d.id).collect::<HashSet<_>>(),
            ids(&[2, 3, 4])
        );
        let shared = closure.iter().find(|d| d.id == id(4)).expect("c");
        assert_eq!(shared.drv_name, "c.drv");
        assert_eq!(shared.hash, NIX32_HASH);
        assert!(shared.bloom_probe_words.is_some());
        assert_eq!(
            shared.bloom_probe_words,
            decode_store_path_hash_into_two_u64_words(NIX32_HASH)
        );
    }

    #[test]
    fn a_closure_reaching_an_unwalked_derivation_is_unknown() {
        let graph = DependencyGraph::default();
        graph.add_derivations(None, &[reported(1, &[2])]);
        assert_eq!(closure_ids(&graph, 1), None);
        assert_eq!(graph.closure_member_ids(id(1)), None);

        graph.add_derivations(None, &[reported(2, &[])]);
        assert_eq!(closure_ids(&graph, 1), Some(ids(&[2])));
    }

    #[test]
    fn inserting_the_same_batch_twice_changes_nothing() {
        let graph = DependencyGraph::default();
        let batch = [reported(1, &[2, 3]), reported(2, &[3]), reported(3, &[])];
        let snapshot = |graph: &DependencyGraph| {
            (
                graph.len(),
                graph.evaluation_ids(),
                closure_ids(graph, 1),
                graph
                    .dependencies_within(&ids(&[1, 2, 3]))
                    .map(|pairs| pairs.into_iter().collect::<HashSet<_>>()),
            )
        };

        graph.add_derivations(Some(evaluation(1)), &batch);
        let once = snapshot(&graph);
        graph.add_derivations(Some(evaluation(1)), &batch);

        assert_eq!(snapshot(&graph), once);
        assert_eq!(once.0, 3);
        assert_eq!(
            once.3,
            Some(HashSet::from([
                (id(1), id(2)),
                (id(1), id(3)),
                (id(2), id(3))
            ]))
        );
    }

    #[test]
    fn an_edge_added_by_a_later_batch_joins_the_closure() {
        let graph = DependencyGraph::default();
        graph.add_derivations(None, &[reported(1, &[2]), reported(2, &[])]);
        graph.add_derivations(None, &[reported(1, &[3]), reported(3, &[])]);

        assert_eq!(closure_ids(&graph, 1), Some(ids(&[2, 3])));
        assert_eq!(
            graph.closure_member_ids(id(1)).map(HashSet::from_iter),
            Some(ids(&[1, 2, 3]))
        );
    }

    #[test]
    fn a_shared_derivation_survives_when_one_of_its_evaluations_is_dropped() {
        let graph = DependencyGraph::default();
        let (x, s, y) = (1, 2, 3);
        graph.add_derivations(Some(evaluation(1)), &[reported(x, &[s]), reported(s, &[])]);
        graph.add_derivations(Some(evaluation(2)), &[reported(y, &[s]), reported(s, &[])]);

        graph.remove_evaluations_and_unreachable_derivations(&HashSet::from([evaluation(1)]));

        assert_eq!(graph.evaluation_ids(), HashSet::from([evaluation(2)]));
        assert_eq!(graph.len(), 2);
        assert_eq!(closure_ids(&graph, x), None);
        assert_eq!(closure_ids(&graph, y), Some(ids(&[s])));
    }

    #[test]
    fn a_closure_through_a_removed_derivation_stays_unknown_after_its_slot_is_freed() {
        let graph = DependencyGraph::default();
        graph.add_derivations(Some(evaluation(1)), &[reported(1, &[2]), reported(2, &[])]);
        graph.remove_deleted_derivations(&[id(2)]);
        assert_eq!(closure_ids(&graph, 1), None);

        graph.remove_evaluations_and_unreachable_derivations(&HashSet::new());
        graph.add_derivations(None, &[reported(3, &[])]);

        assert_eq!(closure_ids(&graph, 1), None);
        assert_eq!(graph.dependencies_within(&ids(&[1, 3])), None);
        assert_eq!(closure_ids(&graph, 3), Some(HashSet::new()));
    }

    #[test]
    fn a_staged_insert_is_invisible_until_published() {
        let graph = DependencyGraph::default();
        let transaction = graph.staged();
        transaction
            .staged()
            .add_derivations(None, &[reported(1, &[2]), reported(2, &[])]);
        transaction.store_output_sizes(&[(id(2), 42)]);
        assert_eq!(closure_ids(&graph, 1), None);
        assert_eq!(graph.cached_output_bytes(id(2)), None);

        transaction.publish();
        assert_eq!(closure_ids(&graph, 1), Some(ids(&[2])));
        assert_eq!(graph.cached_output_bytes(id(2)), Some(42));

        let rolled_back = graph.staged();
        rolled_back.add_derivations(None, &[reported(3, &[])]);
        drop(rolled_back);
        graph
            .staged()
            .unstaged()
            .add_derivations(None, &[reported(4, &[])]);
        assert_eq!(closure_ids(&graph, 3), None);
        assert_eq!(closure_ids(&graph, 4), Some(HashSet::new()));
    }

    #[test]
    fn inserts_above_the_bound_are_dropped_and_their_closures_unknown() {
        let graph = DependencyGraph::new_for_test_with_smaller_derivation_limit(3);
        graph.add_derivations(None, &[reported(1, &[2]), reported(2, &[])]);
        graph.add_derivations(
            None,
            &[reported(3, &[4]), reported(4, &[]), reported(5, &[1])],
        );

        assert_eq!(graph.len(), 3);
        assert_eq!(closure_ids(&graph, 1), Some(ids(&[2])));
        assert_eq!(closure_ids(&graph, 3), None);
        assert_eq!(closure_ids(&graph, 5), None);

        graph.add_derivations(None, &[reported(2, &[6])]);

        assert_eq!(closure_ids(&graph, 2), None);
        assert_eq!(closure_ids(&graph, 1), None);
        assert_eq!(graph.closure_member_ids(id(1)), None);
        assert_eq!(graph.dependencies_within(&ids(&[1, 2])), None);
    }

    fn time_closure_of_chain(length: u128) -> Duration {
        let graph = DependencyGraph::default();
        let chain: Vec<_> = (0..length)
            .map(|n| {
                let next = if n + 1 < length { vec![n + 1] } else { vec![] };
                reported(n, &next)
            })
            .collect();
        graph.add_derivations(None, &chain);
        (0..3)
            .map(|_| {
                let started = Instant::now();
                let closure = graph.reachable_build_derivations(id(0)).expect("walked");
                let elapsed = started.elapsed();
                assert_eq!(closure.len() as u128, length - 1);
                elapsed
            })
            .min()
            .expect("three runs")
    }

    #[test]
    fn a_closure_walk_is_linear_in_the_closure() {
        let small = time_closure_of_chain(10_000);
        let large = time_closure_of_chain(100_000);

        assert!(large <= small * 20, "{small:?} -> {large:?}");
        assert!(large < Duration::from_secs(1), "{large:?}");
    }

    #[derive(Debug)]
    struct GeneratedGraph {
        dependencies: Vec<Vec<usize>>,
        missing: Vec<bool>,
        insert_order: Vec<usize>,
        batch_ends: Vec<bool>,
    }

    fn generated_graph() -> impl Strategy<Value = GeneratedGraph> {
        (1_usize..=60).prop_flat_map(|count| {
            let dependencies = (0..count)
                .map(|node| proptest::collection::vec(any::<bool>(), node))
                .collect::<Vec<_>>();
            (
                dependencies,
                proptest::collection::vec(proptest::bool::weighted(0.05), count),
                Just((0..count).collect::<Vec<_>>()).prop_shuffle(),
                proptest::collection::vec(proptest::bool::weighted(0.2), count),
            )
                .prop_map(|(edges, missing, insert_order, batch_ends)| {
                    GeneratedGraph {
                        dependencies: edges
                            .into_iter()
                            .map(|row| (0..row.len()).filter(|&d| row[d]).collect())
                            .collect(),
                        missing,
                        insert_order,
                        batch_ends,
                    }
                })
        })
    }

    fn naive_closure(generated: &GeneratedGraph, build: usize) -> Option<HashSet<DerivationId>> {
        let mut reached = HashSet::new();
        let mut pending = vec![build];
        while let Some(node) = pending.pop() {
            if generated.missing[node] {
                return None;
            }
            for &dependency in &generated.dependencies[node] {
                if reached.insert(dependency) {
                    pending.push(dependency);
                }
            }
        }
        Some(reached.into_iter().map(|n| id(n as u128)).collect())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 200,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        #[test]
        fn a_closure_equals_naive_reachability(generated in generated_graph()) {
            let graph = DependencyGraph::default();
            let mut batch = Vec::new();
            for &node in &generated.insert_order {
                if !generated.missing[node] {
                    let dependencies: Vec<u128> =
                        generated.dependencies[node].iter().map(|&d| d as u128).collect();
                    batch.push(reported(node as u128, &dependencies));
                }
                if generated.batch_ends[node] {
                    graph.add_derivations(Some(evaluation(1)), &std::mem::take(&mut batch));
                }
            }
            graph.add_derivations(Some(evaluation(1)), &batch);

            for node in 0..generated.dependencies.len() {
                prop_assert_eq!(closure_ids(&graph, node as u128), naive_closure(&generated, node));
            }
        }
    }
}
