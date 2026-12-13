/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use gradient_wire::worker_store_path_bloom_filter::WorkerStorePathBloomFilter;

pub const SENT_DRV_FILTER_CAPACITY: usize = 500_000;

#[derive(Debug, Clone)]
pub struct ResettingDrvBloomFilter {
    filter: WorkerStorePathBloomFilter,
    inserted: usize,
    capacity: usize,
}

impl ResettingDrvBloomFilter {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            filter: WorkerStorePathBloomFilter::new_for_store_path_count(capacity),
            inserted: 0,
            capacity,
        }
    }

    pub fn insert(&mut self, probe_words: [u64; 2]) {
        if self.inserted >= self.capacity {
            *self = Self::with_capacity(self.capacity);
        }
        self.filter.insert_probe_words_into_filter(probe_words);
        self.inserted += 1;
    }

    pub fn probably_contains_probe_words(&self, probe_words: [u64; 2]) -> bool {
        self.filter.probably_contains_probe_words(probe_words)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sent_drv_file_filter_starts_empty_again_when_it_is_full() {
        let words: Vec<[u64; 2]> = (1..=5u64)
            .map(|at| [at.wrapping_mul(0x9E37_79B9_7F4A_7C15), at << 40 | at])
            .collect();
        let mut filter = ResettingDrvBloomFilter::with_capacity(4);

        for words in &words[..4] {
            filter.insert(*words);
        }
        assert!(
            words[..4]
                .iter()
                .all(|words| filter.probably_contains_probe_words(*words))
        );
        filter.insert(words[4]);

        assert!(filter.probably_contains_probe_words(words[4]));
        assert!(
            words[..4]
                .iter()
                .all(|words| !filter.probably_contains_probe_words(*words))
        );
    }
}
