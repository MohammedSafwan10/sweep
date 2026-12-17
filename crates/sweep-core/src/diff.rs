//! Disk bloat diffing between two [`ScanReport`] snapshots.
//!
//! Designed for AI agents and scheduled audits: save `sweep scan PATH --json > before.json`,
//! then run `sweep diff before.json after.json --json` (or `--live`) to see exactly which
//! directories grew or shrank.

use crate::model::{ScanReport, SCHEMA_VERSION};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DiffStatus {
    Added,
    Grew,
    Shrank,
    Removed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffEntry {
    pub path: PathBuf,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub delta_bytes: i64,
    pub status: DiffStatus,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiffReport {
    pub schema_version: u32,
    pub root: PathBuf,
    pub before_total_bytes: u64,
    pub after_total_bytes: u64,
    pub delta_bytes: i64,
    pub entries: Vec<DiffEntry>,
}

/// Compare two [`ScanReport`]s and return entries whose `|delta_bytes| >= min_delta`,
/// ranked by largest positive growth first (then largest absolute change).
pub fn compare_reports(
    before: &ScanReport,
    after: &ScanReport,
    top: usize,
    min_delta: u64,
) -> DiffReport {
    let mut before_map: HashMap<&PathBuf, (u64, bool)> =
        HashMap::with_capacity(before.entries.len());
    for e in &before.entries {
        before_map.insert(&e.path, (e.bytes, e.is_dir));
    }
    let mut after_map: HashMap<&PathBuf, (u64, bool)> = HashMap::with_capacity(after.entries.len());
    for e in &after.entries {
        after_map.insert(&e.path, (e.bytes, e.is_dir));
    }

    let mut entries = Vec::new();
    for (path, &(after_bytes, is_dir)) in &after_map {
        let (before_bytes, status) = match before_map.get(path) {
            Some(&(b, _)) => {
                if after_bytes > b {
                    (b, DiffStatus::Grew)
                } else if after_bytes < b {
                    (b, DiffStatus::Shrank)
                } else {
                    continue;
                }
            }
            None => (0, DiffStatus::Added),
        };
        let delta = saturating_delta(before_bytes, after_bytes);
        if delta.unsigned_abs() >= min_delta {
            entries.push(DiffEntry {
                path: (*path).clone(),
                before_bytes,
                after_bytes,
                delta_bytes: delta,
                status,
                is_dir,
            });
        }
    }
    for (path, &(before_bytes, is_dir)) in &before_map {
        if !after_map.contains_key(path) {
            let delta = saturating_delta(before_bytes, 0);
            if delta.unsigned_abs() >= min_delta {
                entries.push(DiffEntry {
                    path: (*path).clone(),
                    before_bytes,
                    after_bytes: 0,
                    delta_bytes: delta,
                    status: DiffStatus::Removed,
                    is_dir,
                });
            }
        }
    }

    // Sort: positive growths first (largest first), then largest shrinks/removals first, then path.
    entries.sort_by(|a, b| {
        (b.delta_bytes >= 0)
            .cmp(&(a.delta_bytes >= 0))
            .then_with(|| {
                b.delta_bytes
                    .unsigned_abs()
                    .cmp(&a.delta_bytes.unsigned_abs())
            })
            .then_with(|| a.path.cmp(&b.path))
    });
    entries.truncate(top);

    DiffReport {
        schema_version: SCHEMA_VERSION,
        root: after.root.clone(),
        before_total_bytes: before.total_bytes,
        after_total_bytes: after.total_bytes,
        delta_bytes: saturating_delta(before.total_bytes, after.total_bytes),
        entries,
    }
}

fn saturating_delta(before: u64, after: u64) -> i64 {
    let diff = i128::from(after) - i128::from(before);
    diff.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{DirEntry, ScanIssues};

    fn fake_report(root: &str, total: u64, entries: Vec<(&str, u64)>) -> ScanReport {
        ScanReport {
            schema_version: SCHEMA_VERSION,
            root: PathBuf::from(root),
            complete: true,
            volume: None,
            total_bytes: total,
            allocated_bytes: None,
            total_files: entries.len() as u64,
            total_dirs: 1,
            warnings: Vec::new(),
            warnings_suppressed: 0,
            issues: ScanIssues::default(),
            retry_paths: Vec::new(),
            entries: entries
                .into_iter()
                .map(|(p, b)| DirEntry {
                    path: PathBuf::from(p),
                    bytes: b,
                    files: 1,
                    depth: 1,
                    is_dir: true,
                })
                .collect(),
        }
    }

    #[test]
    fn compare_reports_ranks_growth_added_and_removed() {
        let before = fake_report("C:\\", 1000, vec![("C:\\a", 500), ("C:\\old", 400)]);
        let after = fake_report("C:\\", 2500, vec![("C:\\a", 1500), ("C:\\new", 1000)]);
        let diff = compare_reports(&before, &after, 10, 100);
        assert_eq!(diff.delta_bytes, 1500);
        assert_eq!(diff.entries.len(), 3);
        assert_eq!(diff.entries[0].path, PathBuf::from("C:\\a"));
        assert_eq!(diff.entries[0].status, DiffStatus::Grew);
        assert_eq!(diff.entries[0].delta_bytes, 1000);
        assert_eq!(diff.entries[1].path, PathBuf::from("C:\\new"));
        assert_eq!(diff.entries[1].status, DiffStatus::Added);
        assert_eq!(diff.entries[2].path, PathBuf::from("C:\\old"));
        assert_eq!(diff.entries[2].status, DiffStatus::Removed);
        assert_eq!(diff.entries[2].delta_bytes, -400);
    }
}
