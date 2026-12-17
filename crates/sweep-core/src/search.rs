//! Parallel file/directory search (`find`), extension breakdown (`stats`),
//! and 3-stage duplicate large-file detection (`dupes`).
//!
//! All three use `ignore::WalkParallel` with zero-syscall `DirEntry::metadata()`
//! on Windows and never follow symlinks or Windows reparse points.

use crate::model::SCHEMA_VERSION;
use crate::scanner::{display_path, metadata_is_link_or_reparse};
use ignore::{WalkBuilder, WalkState};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ============================================================================
// 1. `sweep find`
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FindSort {
    Size,
    Mtime,
    Name,
}

impl FindSort {
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().as_str() {
            "size" => Some(Self::Size),
            "mtime" | "age" | "time" => Some(Self::Mtime),
            "name" => Some(Self::Name),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct FindOptions {
    pub extensions: Vec<String>,
    pub name_contains: Option<String>,
    pub glob: Option<String>,
    pub min_bytes: u64,
    pub max_bytes: Option<u64>,
    pub older_than: Option<Duration>,
    pub newer_than: Option<Duration>,
    pub files_only: bool,
    pub dirs_only: bool,
    pub same_filesystem: bool,
    pub sort: FindSort,
    pub top: usize,
}

impl Default for FindOptions {
    fn default() -> Self {
        Self {
            extensions: Vec::new(),
            name_contains: None,
            glob: None,
            min_bytes: 0,
            max_bytes: None,
            older_than: None,
            newer_than: None,
            files_only: false,
            dirs_only: false,
            same_filesystem: false,
            sort: FindSort::Size,
            top: 50,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindEntry {
    pub path: PathBuf,
    pub bytes: u64,
    pub is_dir: bool,
    pub modified_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FindReport {
    pub schema_version: u32,
    pub root: PathBuf,
    pub matched_total: usize,
    pub total_bytes: u64,
    pub skipped_errors: u64,
    pub entries: Vec<FindEntry>,
}

/// Expand built-in file categories (`video`, `archive`, `model`, `image`,
/// `audio`, `installer`, `disk-image`, `log`) into lowercase extensions.
pub fn category_extensions(category: &str) -> Option<&'static [&'static str]> {
    match category.to_ascii_lowercase().as_str() {
        "video" => Some(&[
            "mp4", "mkv", "mov", "avi", "webm", "wmv", "flv", "m4v", "ts",
        ]),
        "archive" => Some(&[
            "zip", "7z", "rar", "tar", "gz", "tgz", "bz2", "xz", "zst", "cab",
        ]),
        "model" | "ai" => Some(&[
            "gguf",
            "safetensors",
            "ckpt",
            "pt",
            "pth",
            "onnx",
            "bin",
            "pb",
            "tflite",
        ]),
        "image" => Some(&[
            "png", "jpg", "jpeg", "webp", "bmp", "tiff", "tif", "psd", "exr", "hdr", "raw",
        ]),
        "audio" => Some(&["mp3", "wav", "flac", "aac", "ogg", "m4a", "opus", "wma"]),
        "installer" => Some(&[
            "exe", "msi", "msix", "appx", "dmg", "pkg", "deb", "rpm", "apk", "aab",
        ]),
        "disk-image" | "vm" => Some(&["iso", "img", "vhd", "vhdx", "vmdk", "qcow2", "vdi"]),
        "log" => Some(&["log", "dmp", "mdmp", "etl", "trace"]),
        _ => None,
    }
}

/// Simple case-insensitive glob matcher supporting `*` and `?`.
pub fn glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    glob_matches_compiled(&p, text)
}

fn glob_matches_compiled(p: &[char], text: &str) -> bool {
    let t: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0, 0);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0;
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn cmp_find_entries(a: &FindEntry, b: &FindEntry, sort: FindSort) -> std::cmp::Ordering {
    match sort {
        FindSort::Size => b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)),
        FindSort::Mtime => a
            .modified_unix_secs
            .cmp(&b.modified_unix_secs)
            .then_with(|| b.bytes.cmp(&a.bytes))
            .then_with(|| a.path.cmp(&b.path)),
        FindSort::Name => a.path.cmp(&b.path),
    }
}

struct FindShard {
    local: Vec<FindEntry>,
    matched_total: usize,
    total_bytes: u64,
    top: usize,
    sort: FindSort,
    out: Arc<Mutex<(Vec<FindEntry>, usize, u64)>>,
}

impl FindShard {
    fn maybe_compact(&mut self) {
        if self.top == 0 {
            self.local.clear();
            return;
        }
        let limit = self.top.saturating_mul(4).max(1024);
        if self.local.len() >= limit {
            let sort = self.sort;
            let keep = self.top;
            self.local
                .select_nth_unstable_by(keep, |a, b| cmp_find_entries(a, b, sort));
            self.local.truncate(keep);
        }
    }
}

impl Drop for FindShard {
    fn drop(&mut self) {
        if self.top > 0 && self.local.len() > self.top {
            let sort = self.sort;
            let keep = self.top;
            self.local
                .select_nth_unstable_by(keep, |a, b| cmp_find_entries(a, b, sort));
            self.local.truncate(keep);
        }
        if let Ok(mut guard) = self.out.lock() {
            guard.0.append(&mut self.local);
            guard.1 = guard.1.saturating_add(self.matched_total);
            guard.2 = guard.2.saturating_add(self.total_bytes);
        }
    }
}

pub fn find_entries(root: &Path, opts: &FindOptions) -> io::Result<FindReport> {
    let canon = std::fs::canonicalize(root)?;
    if !canon.is_dir() {
        return Err(io::Error::other(format!(
            "find root is not a directory: {}",
            root.display()
        )));
    }
    // Fail loudly if the explicit root itself cannot be listed.
    std::fs::read_dir(&canon)?;

    let now = SystemTime::now();
    let older_cutoff = match opts.older_than {
        Some(d) => match now.checked_sub(d) {
            Some(c) => Some(c),
            // Duration exceeds SystemTime epoch -> nothing can be older.
            None => {
                return Ok(FindReport {
                    schema_version: SCHEMA_VERSION,
                    root: display_path(&canon),
                    matched_total: 0,
                    total_bytes: 0,
                    skipped_errors: 0,
                    entries: Vec::new(),
                });
            }
        },
        None => None,
    };
    let newer_cutoff = opts.newer_than.and_then(|d| now.checked_sub(d));

    let exts: Vec<String> = opts
        .extensions
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    let name_needle = opts.name_contains.as_ref().map(|s| s.to_ascii_lowercase());
    let glob_compiled: Option<Vec<char>> = opts
        .glob
        .as_ref()
        .map(|p| p.to_ascii_lowercase().chars().collect());

    let mut builder = WalkBuilder::new(&canon);
    builder
        .hidden(false)
        .git_ignore(false)
        .ignore(false)
        .git_exclude(false)
        .git_global(false)
        .parents(false)
        .follow_links(false)
        .same_file_system(opts.same_filesystem)
        .threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(16)));

    let results: Arc<Mutex<(Vec<FindEntry>, usize, u64)>> =
        Arc::new(Mutex::new((Vec::new(), 0, 0)));
    let skipped_errors = Arc::new(AtomicU64::new(0));
    let exts: Arc<Vec<String>> = Arc::new(exts);
    let name_needle: Arc<Option<String>> = Arc::new(name_needle);
    let glob_compiled: Arc<Option<Vec<char>>> = Arc::new(glob_compiled);
    let files_only = opts.files_only;
    let dirs_only = opts.dirs_only;
    let min_bytes = opts.min_bytes;
    let max_bytes = opts.max_bytes;
    let top = opts.top;
    let sort = opts.sort;

    builder.build_parallel().run(|| {
        let mut shard = FindShard {
            local: Vec::new(),
            matched_total: 0,
            total_bytes: 0,
            top,
            sort,
            out: Arc::clone(&results),
        };
        let skipped_errors = Arc::clone(&skipped_errors);
        let exts = Arc::clone(&exts);
        let name_needle = Arc::clone(&name_needle);
        let glob_compiled = Arc::clone(&glob_compiled);
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            if entry.path_is_symlink() {
                return WalkState::Skip;
            }
            let Ok(meta) = entry.metadata() else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if metadata_is_link_or_reparse(&meta) {
                return WalkState::Skip;
            }
            let is_dir = meta.is_dir();
            if files_only && is_dir {
                return WalkState::Continue;
            }
            if dirs_only && !is_dir {
                return WalkState::Continue;
            }
            let bytes = if is_dir { 0 } else { meta.len() };
            if !is_dir {
                if bytes < min_bytes {
                    return WalkState::Continue;
                }
                if let Some(max) = max_bytes {
                    if bytes > max {
                        return WalkState::Continue;
                    }
                }
            } else if min_bytes > 0 || max_bytes.is_some() {
                return WalkState::Continue;
            }
            let file_name = entry.file_name().to_string_lossy();
            if !exts.is_empty() {
                if is_dir {
                    return WalkState::Continue;
                }
                let ext = entry
                    .path()
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(str::to_ascii_lowercase);
                if !ext.as_deref().is_some_and(|e| exts.iter().any(|x| x == e)) {
                    return WalkState::Continue;
                }
            }
            if let Some(needle) = name_needle.as_deref() {
                if !file_name.to_ascii_lowercase().contains(needle) {
                    return WalkState::Continue;
                }
            }
            if let Some(pat) = glob_compiled.as_deref() {
                if !glob_matches_compiled(pat, &file_name) {
                    return WalkState::Continue;
                }
            }
            let mtime_res = meta.modified();
            if older_cutoff.is_some() || newer_cutoff.is_some() {
                let Ok(mtime) = mtime_res else {
                    return WalkState::Continue;
                };
                if let Some(cutoff) = older_cutoff {
                    if mtime > cutoff {
                        return WalkState::Continue;
                    }
                }
                if let Some(cutoff) = newer_cutoff {
                    if mtime < cutoff {
                        return WalkState::Continue;
                    }
                }
            }
            let modified_unix_secs = mtime_res
                .ok()
                .and_then(|m| m.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            shard.matched_total = shard.matched_total.saturating_add(1);
            shard.total_bytes = shard.total_bytes.saturating_add(bytes);
            if shard.top > 0 {
                shard.local.push(FindEntry {
                    path: display_path(entry.path()),
                    bytes,
                    is_dir,
                    modified_unix_secs,
                });
                shard.maybe_compact();
            }
            WalkState::Continue
        })
    });

    let (mut entries, matched_total, total_bytes) = results
        .lock()
        .map(|mut g| (std::mem::take(&mut g.0), g.1, g.2))
        .unwrap_or_default();
    entries.sort_by(|a, b| cmp_find_entries(a, b, opts.sort));
    entries.truncate(opts.top);
    Ok(FindReport {
        schema_version: SCHEMA_VERSION,
        root: display_path(&canon),
        matched_total,
        total_bytes,
        skipped_errors: skipped_errors.load(Ordering::Relaxed),
        entries,
    })
}

// ============================================================================
// 2. `sweep stats` — Extension / File-Type Breakdown
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionStat {
    pub extension: String,
    pub bytes: u64,
    pub files: u64,
    pub percent: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StatsReport {
    pub schema_version: u32,
    pub root: PathBuf,
    pub total_bytes: u64,
    pub total_files: u64,
    pub skipped_errors: u64,
    pub extensions: Vec<ExtensionStat>,
}

type ExtMap = HashMap<String, (u64, u64)>;

struct StatsShard {
    map: ExtMap,
    out: Arc<Mutex<Vec<ExtMap>>>,
}

impl Drop for StatsShard {
    fn drop(&mut self) {
        if !self.map.is_empty() {
            if let Ok(mut guard) = self.out.lock() {
                guard.push(std::mem::take(&mut self.map));
            }
        }
    }
}

pub fn extension_stats(
    root: &Path,
    top: usize,
    min_bytes: u64,
    same_fs: bool,
) -> io::Result<StatsReport> {
    let canon = std::fs::canonicalize(root)?;
    if !canon.is_dir() {
        return Err(io::Error::other(format!(
            "stats root is not a directory: {}",
            root.display()
        )));
    }
    std::fs::read_dir(&canon)?;

    let mut builder = WalkBuilder::new(&canon);
    builder
        .hidden(false)
        .git_ignore(false)
        .ignore(false)
        .git_exclude(false)
        .git_global(false)
        .parents(false)
        .follow_links(false)
        .same_file_system(same_fs)
        .threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(16)));

    let shards: Arc<Mutex<Vec<ExtMap>>> = Arc::new(Mutex::new(Vec::new()));
    let skipped_errors = Arc::new(AtomicU64::new(0));
    builder.build_parallel().run(|| {
        let mut shard = StatsShard {
            map: HashMap::new(),
            out: Arc::clone(&shards),
        };
        let skipped_errors = Arc::clone(&skipped_errors);
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            if entry.path_is_symlink() {
                return WalkState::Skip;
            }
            let Ok(meta) = entry.metadata() else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if metadata_is_link_or_reparse(&meta) {
                return WalkState::Skip;
            }
            if !meta.is_file() {
                return WalkState::Continue;
            }
            let ext = entry
                .path()
                .extension()
                .and_then(|e| e.to_str())
                .map(|s| format!(".{}", s.to_ascii_lowercase()))
                .unwrap_or_else(|| "(no ext)".to_string());
            let slot = shard.map.entry(ext).or_insert((0, 0));
            slot.0 = slot.0.saturating_add(meta.len());
            slot.1 = slot.1.saturating_add(1);
            WalkState::Continue
        })
    });

    let mut merged: ExtMap = HashMap::new();
    if let Ok(mut list) = shards.lock() {
        for part in list.drain(..) {
            for (k, (b, f)) in part {
                let slot = merged.entry(k).or_insert((0, 0));
                slot.0 = slot.0.saturating_add(b);
                slot.1 = slot.1.saturating_add(f);
            }
        }
    }
    let mut total_bytes = 0u64;
    let mut total_files = 0u64;
    for &(b, f) in merged.values() {
        total_bytes = total_bytes.saturating_add(b);
        total_files = total_files.saturating_add(f);
    }
    let mut extensions: Vec<ExtensionStat> = merged
        .into_iter()
        .filter(|(_, (b, _))| *b >= min_bytes)
        .map(|(extension, (bytes, files))| {
            let percent = if total_bytes > 0 {
                ((bytes as f64 / total_bytes as f64) * 1000.0).round() / 10.0
            } else {
                0.0
            };
            ExtensionStat {
                extension,
                bytes,
                files,
                percent,
            }
        })
        .collect();
    extensions.sort_by(|a, b| {
        b.bytes
            .cmp(&a.bytes)
            .then_with(|| a.extension.cmp(&b.extension))
    });
    extensions.truncate(top);

    Ok(StatsReport {
        schema_version: SCHEMA_VERSION,
        root: display_path(&canon),
        total_bytes,
        total_files,
        skipped_errors: skipped_errors.load(Ordering::Relaxed),
        extensions,
    })
}

// ============================================================================
// 3. `sweep dupes` — 3-Stage Fast Duplicate Large-File Finder (Hardlink-Safe)
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupeGroup {
    pub sha256: String,
    pub bytes_each: u64,
    pub wasted_bytes: u64,
    pub paths: Vec<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DupeReport {
    pub schema_version: u32,
    pub root: PathBuf,
    pub min_bytes: u64,
    pub total_groups: usize,
    pub total_wasted_bytes: u64,
    pub skipped_errors: u64,
    pub groups: Vec<DupeGroup>,
}

type PartialKey = (u64, [u8; 32]);
type FileId = (u64, u64);
type PartialEntry = (PartialKey, Option<FileId>, PathBuf);

struct SizeShard {
    local: Vec<(u64, PathBuf)>,
    out: Arc<Mutex<Vec<(u64, PathBuf)>>>,
}

impl Drop for SizeShard {
    fn drop(&mut self) {
        if !self.local.is_empty() {
            if let Ok(mut guard) = self.out.lock() {
                guard.append(&mut self.local);
            }
        }
    }
}

/// 3-stage duplicate finder (hardlink-aware & no-follow safe):
/// 1. Group files `>= min_bytes` by exact byte length (unique sizes eliminated with 0 reads).
/// 2. Open with no-follow flags, capture `(volume, file_index)` identity to collapse
///    hardlinks pointing to the same physical inode, and hash first+last 64 KiB in parallel.
/// 3. Full streaming SHA-256 in parallel only on partial-hash collisions, verifying byte length.
pub fn find_dupes(
    root: &Path,
    min_bytes: u64,
    top: usize,
    same_fs: bool,
) -> io::Result<DupeReport> {
    let canon = std::fs::canonicalize(root)?;
    if !canon.is_dir() {
        return Err(io::Error::other(format!(
            "dupes root is not a directory: {}",
            root.display()
        )));
    }
    std::fs::read_dir(&canon)?;

    let min_bytes = min_bytes.max(1);
    let mut builder = WalkBuilder::new(&canon);
    builder
        .hidden(false)
        .git_ignore(false)
        .ignore(false)
        .git_exclude(false)
        .git_global(false)
        .parents(false)
        .follow_links(false)
        .same_file_system(same_fs)
        .threads(std::thread::available_parallelism().map_or(4, |n| n.get().min(16)));

    let collected: Arc<Mutex<Vec<(u64, PathBuf)>>> = Arc::new(Mutex::new(Vec::new()));
    let skipped_errors = Arc::new(AtomicU64::new(0));
    builder.build_parallel().run(|| {
        let mut shard = SizeShard {
            local: Vec::new(),
            out: Arc::clone(&collected),
        };
        let skipped_errors = Arc::clone(&skipped_errors);
        Box::new(move |entry| {
            let Ok(entry) = entry else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if entry.depth() == 0 {
                return WalkState::Continue;
            }
            if entry.path_is_symlink() {
                return WalkState::Skip;
            }
            let Ok(meta) = entry.metadata() else {
                skipped_errors.fetch_add(1, Ordering::Relaxed);
                return WalkState::Continue;
            };
            if metadata_is_link_or_reparse(&meta) {
                return WalkState::Skip;
            }
            if meta.is_file() && meta.len() >= min_bytes {
                shard.local.push((meta.len(), entry.path().to_path_buf()));
            }
            WalkState::Continue
        })
    });

    // Stage 1: bucket by size.
    let mut by_size: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    if let Ok(mut list) = collected.lock() {
        for (sz, path) in list.drain(..) {
            by_size.entry(sz).or_default().push(path);
        }
    }
    let size_candidates: Vec<(u64, PathBuf)> = by_size
        .into_iter()
        .filter(|(_, paths)| paths.len() >= 2)
        .flat_map(|(sz, paths)| paths.into_iter().map(move |p| (sz, p)))
        .collect();

    // Stage 2: partial hash (first 64 KiB + last 64 KiB) + file identity in parallel.
    let err_ref = &skipped_errors;
    let partial_hashed: Vec<PartialEntry> = size_candidates
        .into_par_iter()
        .filter_map(|(sz, p)| match partial_sha256_and_id(&p, sz) {
            Ok((h, fid)) => Some(((sz, h), fid, p)),
            Err(_) => {
                err_ref.fetch_add(1, Ordering::Relaxed);
                None
            }
        })
        .collect();

    // Collapse hardlinks sharing the same non-zero (volume, file_index) inside each bucket.
    let mut by_partial: HashMap<PartialKey, Vec<PathBuf>> = HashMap::new();
    let mut seen_ids: HashMap<PartialKey, HashSet<FileId>> = HashMap::new();
    for (key, fid, path) in partial_hashed {
        if let Some(id) = fid {
            if !seen_ids.entry(key).or_default().insert(id) {
                continue;
            }
        }
        by_partial.entry(key).or_default().push(path);
    }

    let full_candidates: Vec<(u64, PathBuf)> = by_partial
        .into_iter()
        .filter(|(_, paths)| paths.len() >= 2)
        .flat_map(|((sz, _), paths)| paths.into_iter().map(move |p| (sz, p)))
        .collect();

    // Stage 3: full streaming SHA-256 in parallel, verifying exact byte length.
    let full_hashed: Vec<((u64, String), PathBuf)> = full_candidates
        .into_par_iter()
        .filter_map(|(sz, p)| match full_sha256_checked(&p, sz) {
            Ok(Some(h)) => Some(((sz, h), p)),
            Ok(None) => None, // File changed size between Stage 1 and Stage 3.
            Err(_) => {
                err_ref.fetch_add(1, Ordering::Relaxed);
                None
            }
        })
        .collect();

    let mut by_full: HashMap<(u64, String), Vec<PathBuf>> = HashMap::new();
    for (key, path) in full_hashed {
        by_full.entry(key).or_default().push(display_path(&path));
    }

    let mut groups: Vec<DupeGroup> = by_full
        .into_iter()
        .filter(|(_, paths)| paths.len() >= 2)
        .map(|((bytes_each, sha256), mut paths)| {
            paths.sort();
            let wasted_bytes = bytes_each.saturating_mul((paths.len() - 1) as u64);
            DupeGroup {
                sha256,
                bytes_each,
                wasted_bytes,
                paths,
            }
        })
        .collect();
    groups.sort_by(|a, b| {
        b.wasted_bytes
            .cmp(&a.wasted_bytes)
            .then_with(|| a.sha256.cmp(&b.sha256))
    });
    let total_groups = groups.len();
    let total_wasted_bytes = groups
        .iter()
        .fold(0u64, |acc, g| acc.saturating_add(g.wasted_bytes));
    groups.truncate(top);

    Ok(DupeReport {
        schema_version: SCHEMA_VERSION,
        root: display_path(&canon),
        min_bytes,
        total_groups,
        total_wasted_bytes,
        skipped_errors: skipped_errors.load(Ordering::Relaxed),
        groups,
    })
}

fn open_regular_no_follow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        opts.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || metadata_is_link_or_reparse(&meta) {
        return Err(io::Error::other("not a regular file"));
    }
    Ok(file)
}

#[cfg(windows)]
fn file_identity(file: &File) -> Option<(u64, u64)> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: `file` keeps the handle live; `info` is valid writable storage.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return None;
    }
    let vol = u64::from(info.dwVolumeSerialNumber);
    let idx = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
    if vol == 0 && idx == 0 {
        None
    } else {
        Some((vol, idx))
    }
}

#[cfg(unix)]
fn file_identity(file: &File) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let meta = file.metadata().ok()?;
    let (dev, ino) = (meta.dev(), meta.ino());
    if dev == 0 && ino == 0 {
        None
    } else {
        Some((dev, ino))
    }
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        match file.read(&mut buf[total..]) {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(total)
}

fn partial_sha256_and_id(path: &Path, len: u64) -> io::Result<([u8; 32], Option<FileId>)> {
    const SAMPLE: usize = 64 * 1024;
    let mut file = open_regular_no_follow(path)?;
    let fid = file_identity(&file);
    let mut hasher = Sha256::new();
    hasher.update(len.to_le_bytes());
    let mut buf = vec![0u8; SAMPLE];
    let n = read_up_to(&mut file, &mut buf)?;
    hasher.update(&buf[..n]);
    if len > SAMPLE as u64 {
        let tail_start = len.saturating_sub(SAMPLE as u64);
        file.seek(SeekFrom::Start(tail_start))?;
        let m = read_up_to(&mut file, &mut buf)?;
        hasher.update(&buf[..m]);
    }
    Ok((hasher.finalize().into(), fid))
}

fn full_sha256_checked(path: &Path, expected_len: u64) -> io::Result<Option<String>> {
    let mut file = open_regular_no_follow(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total = total.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    if total != expected_len {
        return Ok(None);
    }
    Ok(Some(format!("{:x}", hasher.finalize())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn glob_matches_wildcards_case_insensitively() {
        assert!(glob_matches("*.LOG", "App.log"));
        assert!(glob_matches("node_*", "node_modules"));
        assert!(glob_matches("file_?.bin", "file_3.bin"));
        assert!(!glob_matches("*.mp4", "video.mkv"));
    }

    #[test]
    fn find_stats_and_dupes_work_and_ignore_hardlinks() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir_all(tmp.path().join("a")).unwrap();
        fs::create_dir_all(tmp.path().join("b")).unwrap();
        let data = vec![42u8; 2048];
        let p1 = tmp.path().join("a/copy1.mp4");
        fs::write(&p1, &data).unwrap();
        fs::write(tmp.path().join("b/copy2.mp4"), &data).unwrap();
        // Create a hardlink to p1: must NOT be counted as an extra duplicate copy.
        let _ = fs::hard_link(&p1, tmp.path().join("b/hardlink.mp4"));
        fs::write(tmp.path().join("a/unique.zip"), vec![7u8; 1024]).unwrap();

        let found = find_entries(
            tmp.path(),
            &FindOptions {
                extensions: vec!["mp4".into()],
                min_bytes: 1000,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(found.matched_total >= 2);

        let stats = extension_stats(tmp.path(), 10, 1, false).unwrap();
        assert_eq!(stats.extensions[0].extension, ".mp4");

        let dupes = find_dupes(tmp.path(), 1024, 10, false).unwrap();
        assert_eq!(dupes.total_groups, 1);
        // Only 2 distinct physical files (p1 + copy2), NOT 3!
        assert_eq!(dupes.groups[0].paths.len(), 2);
        assert_eq!(dupes.total_wasted_bytes, 2048);
    }
}
