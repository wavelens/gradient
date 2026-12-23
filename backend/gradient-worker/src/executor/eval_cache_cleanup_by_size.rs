/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const PROTECTED_FILE_AGE: Duration = Duration::from_secs(60 * 60);

struct CachedEvaluationFiles {
    paths: Vec<PathBuf>,
    bytes: u64,
    last_used: SystemTime,
}

pub(crate) fn trim_eval_cache(cache_dir: &Path, max_bytes: u64) -> io::Result<u64> {
    if max_bytes == 0 {
        return Ok(0);
    }
    let evaluations = list_cache_files_by_last_use(&cache_dir.join("eval-cache-v6"))?;
    let mut total: u64 = evaluations.iter().map(|files| files.bytes).sum();
    let mut deleted = 0;
    for files in evaluations {
        let is_protected = files
            .last_used
            .elapsed()
            .map_or(true, |age| age < PROTECTED_FILE_AGE);
        if total <= max_bytes || is_protected {
            break;
        }
        for path in &files.paths {
            not_found_as_none(std::fs::remove_file(path))?;
        }
        total -= files.bytes;
        deleted += files.bytes;
    }
    Ok(deleted)
}

fn list_cache_files_by_last_use(dir: &Path) -> io::Result<Vec<CachedEvaluationFiles>> {
    let Some(entries) = not_found_as_none(std::fs::read_dir(dir))? else {
        return Ok(Vec::new());
    };
    let mut by_fingerprint: HashMap<String, CachedEvaluationFiles> = HashMap::new();
    for entry in entries {
        let entry = entry?;
        let Some(metadata) = not_found_as_none(entry.metadata())?.filter(|m| m.is_file()) else {
            continue;
        };
        let last_used = metadata.modified()?.max(metadata.accessed()?);
        let name = entry.file_name().to_string_lossy().into_owned();
        let fingerprint = name.split('.').next().unwrap_or_default().to_owned();
        let files = by_fingerprint
            .entry(fingerprint)
            .or_insert_with(|| CachedEvaluationFiles {
                paths: Vec::new(),
                bytes: 0,
                last_used,
            });
        files.paths.push(entry.path());
        files.bytes += metadata.len();
        files.last_used = files.last_used.max(last_used);
    }
    let mut evaluations: Vec<_> = by_fingerprint.into_values().collect();
    evaluations.sort_unstable_by_key(|files| files.last_used);
    Ok(evaluations)
}

fn not_found_as_none<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{File, FileTimes};

    fn cache_file(dir: &Path, name: &str, bytes: usize, hours_unused: u64) {
        let path = dir.join("eval-cache-v6").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0; bytes]).unwrap();
        let used = SystemTime::now() - Duration::from_secs(hours_unused * 60 * 60);
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(used).set_accessed(used))
            .unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir.join("eval-cache-v6"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn the_least_recently_used_evaluations_leave_with_all_their_files() {
        let dir = tempfile::tempdir().unwrap();
        cache_file(dir.path(), "old.sqlite", 100, 30);
        cache_file(dir.path(), "old.sqlite-wal", 100, 30);
        cache_file(dir.path(), "written.sqlite", 100, 40);
        cache_file(dir.path(), "written.sqlite-wal", 100, 2);

        assert_eq!(trim_eval_cache(dir.path(), 200).unwrap(), 200);

        assert_eq!(names(dir.path()), ["written.sqlite", "written.sqlite-wal"]);
    }

    #[test]
    fn files_used_within_the_last_hour_stay_above_the_limit() {
        let dir = tempfile::tempdir().unwrap();
        cache_file(dir.path(), "used.sqlite", 100, 0);

        assert_eq!(trim_eval_cache(dir.path(), 1).unwrap(), 0);
        assert_eq!(names(dir.path()), ["used.sqlite"]);
    }

    #[test]
    fn no_limit_and_a_missing_directory_delete_nothing() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(trim_eval_cache(dir.path(), 1).unwrap(), 0);
        cache_file(dir.path(), "old.sqlite", 100, 30);

        assert_eq!(trim_eval_cache(dir.path(), 0).unwrap(), 0);
        assert_eq!(names(dir.path()), ["old.sqlite"]);
    }
}
