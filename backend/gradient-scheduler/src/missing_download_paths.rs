/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use gradient_db::store_path_content_variant_reader_choice::get_best_ranked_stored_copy_in_any_cache_for_each_store_path_hash;
use gradient_entity::ids::ProjectId;
use gradient_entity::store_path::{StoreHash, StorePath};
use gradient_entity::store_path_mapping::StorePathMapper;
use gradient_types::MCachedPath;
use gradient_wire::types::CacheInfo;
use gradient_wire::worker_store_path_bloom_filter::{
    WorkerStorePathBloomFilter, decode_store_path_hash_into_two_u64_words,
};
use sea_orm::{ConnectionTrait, DbErr};

const UNUSED_NODE_THRESHOLD: usize = 100_000;
const MAX_REFERENCE_LEVELS: usize = 1_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorePathNode {
    pub store_path_bloom_filter_probe_words: Option<[u64; 2]>,
    pub nar_size: u64,
    pub download_size: u64,
    pub references: Box<[Arc<StorePathNode>]>,
}

impl Drop for StorePathNode {
    fn drop(&mut self) {
        let mut released = std::mem::take(&mut self.references).into_vec();
        while let Some(node) = released.pop() {
            if let Some(mut node) = Arc::into_inner(node) {
                released.append(&mut std::mem::take(&mut node.references).into_vec());
            }
        }
    }
}

impl StorePathNode {
    pub fn without_references(probe_words: Option<[u64; 2]>, nar_size: u64) -> Arc<Self> {
        Arc::new(Self {
            store_path_bloom_filter_probe_words: probe_words,
            nar_size,
            download_size: nar_size,
            references: Box::default(),
        })
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PendingDownload {
    pub path_count: u32,
    pub nar_size: u64,
    pub download_size: u64,
}

pub fn store_holds(
    local_store: Option<&WorkerStorePathBloomFilter>,
    words: Option<[u64; 2]>,
) -> bool {
    local_store
        .zip(words)
        .is_some_and(|(filter, words)| filter.probably_contains_probe_words(words))
}

struct VisitedNodes {
    slots: Vec<usize>,
    count: usize,
}

impl VisitedNodes {
    fn with_expected_count(count: usize) -> Self {
        Self {
            slots: vec![0; (count * 2).next_power_of_two()],
            count: 0,
        }
    }

    fn insert(&mut self, node: &Arc<StorePathNode>) -> bool {
        if (self.count + 1) * 2 > self.slots.len() {
            let larger = vec![0; self.slots.len() * 2];
            for address in std::mem::replace(&mut self.slots, larger) {
                if address != 0 {
                    let slot = self.find_address_position(address);
                    self.slots[slot] = address;
                }
            }
        }
        let address = Arc::as_ptr(node).addr();
        let slot = self.find_address_position(address);
        let is_new = self.slots[slot] == 0;
        if is_new {
            self.slots[slot] = address;
            self.count += 1;
        }
        is_new
    }

    fn find_address_position(&self, address: usize) -> usize {
        let mask = self.slots.len() - 1;
        let mixed = address.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut slot = (mixed >> 32) & mask;
        while self.slots[slot] != 0 && self.slots[slot] != address {
            slot = (slot + 1) & mask;
        }
        slot
    }
}

/// A worker that has a store path also has all paths that it references. The search therefore stops
/// at every path that the worker already has.
pub fn collect_missing_paths<'a>(
    local_store: Option<&WorkerStorePathBloomFilter>,
    direct_inputs: &'a [Arc<StorePathNode>],
) -> Vec<&'a StorePathNode> {
    let mut visited = VisitedNodes::with_expected_count(direct_inputs.len().max(32));
    let mut missing: Vec<&StorePathNode> = Vec::with_capacity(direct_inputs.len());
    let mut nodes = direct_inputs;
    let mut next = 0;
    loop {
        for node in nodes {
            if visited.insert(node)
                && !store_holds(local_store, node.store_path_bloom_filter_probe_words)
            {
                missing.push(node);
            }
        }
        let Some(node) = missing.get(next) else {
            return missing;
        };
        nodes = &node.references;
        next += 1;
    }
}

pub fn missing_dependency_totals(
    local_store: Option<&WorkerStorePathBloomFilter>,
    direct_inputs: &[Arc<StorePathNode>],
) -> PendingDownload {
    collect_missing_paths(local_store, direct_inputs)
        .into_iter()
        .fold(PendingDownload::default(), |total, node| PendingDownload {
            path_count: total.path_count.saturating_add(1),
            nar_size: total.nar_size.saturating_add(node.nar_size),
            download_size: total.download_size.saturating_add(node.download_size),
        })
}

#[derive(Default)]
struct StorePathRecord {
    nar_size: u64,
    download_size: u64,
    referenced_hashes: Vec<String>,
}

impl StorePathRecord {
    fn from_stored_copy(copy: &MCachedPath) -> Self {
        let nar_size = u64::try_from(copy.nar_size).unwrap_or(0);
        Self {
            nar_size,
            download_size: copy
                .file_size
                .and_then(|bytes| u64::try_from(bytes).ok())
                .unwrap_or(nar_size),
            referenced_hashes: copy
                .references
                .as_deref()
                .unwrap_or_default()
                .split_whitespace()
                .filter_map(|reference| StorePath::parse_stored_hash(reference).ok())
                .filter(|hash| *hash != copy.hash)
                .map(str::to_owned)
                .collect(),
        }
    }
}

pub type NodesByHash = HashMap<String, Arc<StorePathNode>>;

struct NodesByProject {
    nodes: HashMap<Option<ProjectId>, NodesByHash>,
    remove_unused_threshold: usize,
}

impl Default for NodesByProject {
    fn default() -> Self {
        Self {
            nodes: HashMap::new(),
            remove_unused_threshold: UNUSED_NODE_THRESHOLD,
        }
    }
}

#[derive(Default)]
pub struct PendingBuildNodeMap {
    nodes_by_mapped_project: Mutex<NodesByProject>,
}

impl PendingBuildNodeMap {
    fn lock(&self) -> MutexGuard<'_, NodesByProject> {
        self.nodes_by_mapped_project
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub async fn load_missing_nodes(
        &self,
        db: &impl ConnectionTrait,
        project: ProjectId,
        mapper: Option<&StorePathMapper>,
        hashes: HashSet<String>,
    ) -> Result<NodesByHash, DbErr> {
        let mapper = mapper.filter(|mapper| !mapper.preserves_hashes());
        let mapped_project = mapper.map(|_| project);
        let mut nodes = NodesByHash::new();
        let mut records: HashMap<String, StorePathRecord> = HashMap::new();
        let mut unread = hashes.clone();
        for _ in 0..MAX_REFERENCE_LEVELS {
            if let Some(loaded) = self.lock().nodes.get(&mapped_project) {
                unread.retain(|hash| match loaded.get(hash) {
                    Some(node) => {
                        nodes.insert(hash.clone(), Arc::clone(node));
                        false
                    }
                    None => true,
                });
            }
            if unread.is_empty() {
                break;
            }
            let wanted: Vec<String> = unread.drain().collect();
            let copies =
                get_best_ranked_stored_copy_in_any_cache_for_each_store_path_hash(db, &wanted)
                    .await?;
            records.extend(wanted.iter().map(|hash| {
                let record = copies
                    .get(hash)
                    .map(StorePathRecord::from_stored_copy)
                    .unwrap_or_default();
                (hash.clone(), record)
            }));
            unread = wanted
                .iter()
                .filter_map(|hash| records.get(hash))
                .flat_map(|record| &record.referenced_hashes)
                .filter(|hash| !records.contains_key(*hash) && !nodes.contains_key(*hash))
                .cloned()
                .collect();
        }

        link_path_nodes(&mut nodes, &records, mapper);
        let mut loaded = self.lock();
        loaded.nodes.entry(mapped_project).or_default().extend(
            nodes
                .iter()
                .filter(|(hash, node)| records.contains_key(*hash) && node.nar_size > 0)
                .map(|(hash, node)| (hash.clone(), Arc::clone(node))),
        );
        remove_unused_nodes_over_limit(&mut loaded);
        drop(loaded);

        nodes.retain(|hash, _| hashes.contains(hash));
        Ok(nodes)
    }
}

fn link_path_nodes(
    nodes: &mut NodesByHash,
    records: &HashMap<String, StorePathRecord>,
    mapper: Option<&StorePathMapper>,
) {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut unlinked: Vec<(&str, bool)> =
        records.keys().map(|hash| (hash.as_str(), false)).collect();
    while let Some((hash, references_linked)) = unlinked.pop() {
        let Some(record) = records.get(hash) else {
            continue;
        };
        if references_linked {
            let node = StorePathNode {
                store_path_bloom_filter_probe_words: stored_hash_to_bloom_filter_probe_words(
                    mapper, hash,
                ),
                nar_size: record.nar_size,
                download_size: record.download_size,
                references: record
                    .referenced_hashes
                    .iter()
                    .filter_map(|reference| nodes.get(reference).cloned())
                    .collect(),
            };
            nodes.insert(hash.to_owned(), Arc::new(node));
        } else if visited.insert(hash) {
            unlinked.push((hash, true));
            unlinked.extend(
                record
                    .referenced_hashes
                    .iter()
                    .map(|reference| (reference.as_str(), false)),
            );
        }
    }
}

fn remove_unused_nodes_over_limit(loaded: &mut NodesByProject) {
    let node_count =
        |loaded: &NodesByProject| loaded.nodes.values().map(HashMap::len).sum::<usize>();
    if node_count(loaded) <= loaded.remove_unused_threshold {
        return;
    }
    let released: Vec<(Option<ProjectId>, String, Weak<StorePathNode>)> = loaded
        .nodes
        .drain()
        .flat_map(|(project, nodes)| {
            nodes
                .into_iter()
                .map(move |(hash, node)| (project, hash, Arc::downgrade(&node)))
        })
        .collect();
    for (project, hash, node) in released {
        if let Some(node) = node.upgrade() {
            loaded.nodes.entry(project).or_default().insert(hash, node);
        }
    }
    loaded.remove_unused_threshold = UNUSED_NODE_THRESHOLD.max(2 * node_count(loaded));
}

pub fn stored_store_path_to_bloom_filter_probe_words(
    mapper: Option<&StorePathMapper>,
    stored_path: &str,
) -> Option<[u64; 2]> {
    stored_hash_to_bloom_filter_probe_words(mapper, StorePath::parse_stored_hash(stored_path).ok()?)
}

fn stored_hash_to_bloom_filter_probe_words(
    mapper: Option<&StorePathMapper>,
    stored_hash: &str,
) -> Option<[u64; 2]> {
    match mapper.filter(|mapper| !mapper.preserves_hashes()) {
        Some(mapper) => decode_store_path_hash_into_two_u64_words(
            mapper
                .outbound_hash(StoreHash::parse(stored_hash).ok()?)
                .as_str(),
        ),
        None => decode_store_path_hash_into_two_u64_words(stored_hash),
    }
}

pub fn build_pending_job_shared_inputs_from_stored_path_and_cache_info_pairs_with_optional_project_store_path_mapping<
    'a,
>(
    mapper: Option<&StorePathMapper>,
    paths: impl IntoIterator<Item = (&'a str, Option<&'a CacheInfo>)>,
) -> Arc<[Arc<StorePathNode>]> {
    paths
        .into_iter()
        .map(|(path, stored)| {
            Arc::new(StorePathNode {
                store_path_bloom_filter_probe_words: stored_store_path_to_bloom_filter_probe_words(
                    mapper, path,
                ),
                nar_size: stored.map_or(0, |info| info.nar_size),
                download_size: stored.map_or(0, |info| info.file_size),
                references: Box::default(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: &str = "1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a";
    const LIB: &str = "2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b";
    const LIBC: &str = "3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c";
    const SOURCE: &str = "4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d";

    fn record(nar_size: u64, referenced_hashes: &[&str]) -> StorePathRecord {
        StorePathRecord {
            nar_size,
            download_size: nar_size / 2,
            referenced_hashes: referenced_hashes
                .iter()
                .map(|hash| (*hash).into())
                .collect(),
        }
    }

    fn linked(records: &[(&str, StorePathRecord)]) -> NodesByHash {
        let records = records
            .iter()
            .map(|(hash, record)| {
                (
                    (*hash).to_owned(),
                    StorePathRecord {
                        nar_size: record.nar_size,
                        download_size: record.download_size,
                        referenced_hashes: record.referenced_hashes.clone(),
                    },
                )
            })
            .collect();
        let mut nodes = NodesByHash::new();
        link_path_nodes(&mut nodes, &records, None);
        nodes
    }

    fn app_with_shared_libc() -> [Arc<StorePathNode>; 2] {
        let nodes = linked(&[
            (APP, record(1_000, &[LIB, LIBC])),
            (LIB, record(200, &[LIBC])),
            (LIBC, record(40, &[])),
            (SOURCE, record(8, &[])),
        ]);
        [Arc::clone(&nodes[APP]), Arc::clone(&nodes[SOURCE])]
    }

    fn totals(held: Option<&[&str]>, inputs: &[Arc<StorePathNode>]) -> (u32, u64, u64) {
        let store = held.map(|held| {
            let held: Vec<String> = held.iter().map(|hash| (*hash).to_owned()).collect();
            WorkerStorePathBloomFilter::from_store_path_hash_parts(&held)
        });
        let total = missing_dependency_totals(store.as_ref(), inputs);
        (total.path_count, total.nar_size, total.download_size)
    }

    #[test]
    fn a_shared_dependency_is_counted_once() {
        assert_eq!(totals(None, &app_with_shared_libc()), (4, 1_248, 624));
    }

    #[test]
    fn a_path_in_the_worker_store_brings_its_dependencies() {
        let inputs = app_with_shared_libc();
        assert_eq!(totals(Some(&[LIB, LIBC]), &inputs), (2, 1_008, 504));
        assert_eq!(totals(Some(&[APP, LIB, LIBC, SOURCE]), &inputs), (0, 0, 0));
    }

    #[test]
    fn paths_that_reference_each_other_are_linked_and_counted_once() {
        let nodes = linked(&[(APP, record(10, &[LIB])), (LIB, record(1, &[APP]))]);
        let inputs = [Arc::clone(&nodes[APP]), Arc::clone(&nodes[LIB])];
        let nar_size = totals(None, &inputs).1;
        assert!((11..=21).contains(&nar_size), "{nar_size}");
    }

    #[test]
    fn nodes_without_a_pending_build_are_removed_above_the_limit() {
        let nodes = linked(&[
            (APP, record(1_000, &[LIBC])),
            (LIBC, record(40, &[])),
            (SOURCE, record(8, &[])),
        ]);
        let pending = Arc::clone(&nodes[APP]);
        let mut loaded = NodesByProject {
            nodes: HashMap::from([(None, nodes)]),
            remove_unused_threshold: 3,
        };

        remove_unused_nodes_over_limit(&mut loaded);
        assert_eq!(loaded.nodes[&None].len(), 3);
        loaded.remove_unused_threshold = 2;
        remove_unused_nodes_over_limit(&mut loaded);

        let mut kept: Vec<&str> = loaded.nodes[&None].keys().map(String::as_str).collect();
        kept.sort_unstable();
        assert_eq!(kept, [APP, LIBC]);
        assert!(Arc::ptr_eq(&pending, &loaded.nodes[&None][APP]));
        assert_eq!(loaded.remove_unused_threshold, UNUSED_NODE_THRESHOLD);
    }

    #[test]
    fn a_very_long_reference_chain_is_freed_without_a_stack_overflow() {
        let mut newest = StorePathNode::without_references(None, 1);
        for _ in 0..1_000_000 {
            newest = Arc::new(StorePathNode {
                store_path_bloom_filter_probe_words: None,
                nar_size: 1,
                download_size: 1,
                references: Box::new([newest]),
            });
        }
        drop(newest);
    }
}
