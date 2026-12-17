//! Cleaning planner + executor.
//!
//! Safety contract (see SAFETY.md):
//! - Nothing happens without `execute: true` (dry-run is the default).
//! - `Danger` findings always need `force_danger`, even with `All`.
//! - Default destination is the OS Recycle Bin / Trash (`to_trash`).
//! - v1 only deletes paths. `RunCommand`/`Manual` findings are reported
//!   with instructions, never executed — running foreign CLIs with
//!   destructive flags deserves its own audited milestone.
//! - Symlinks are never deleted through: a swapped link between plan and
//!   execute turns into an error, not a delete.
//! - Structural guardrails refuse empty paths, filesystem roots and any
//!   path containing `..`, even if a detector ever emits one.

use crate::model::{
    CleanAction, CleanOptions, CleanReceipt, Disposition, Finding, PlannedItem, RemovedItem,
    SkippedItem, SCHEMA_VERSION,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CleanPlan {
    pub items: Vec<PlannedItem>,
    pub total_bytes: u64,
}

/// Build the plan: filter by safety level, refuse links and protected
/// paths, drop vanished paths, total bytes, and capture fail-closed snapshots.
pub fn plan(findings: &[Finding], opts: &CleanOptions) -> CleanPlan {
    plan_with_mode_and_progress(findings, opts, crate::snapshot::SnapshotMode::Content, None)
}

/// Fast preview-only plan for interactive dry-runs (`!execute` and no `--save-plan`):
/// runs all safety, symlink, ancestor, and nesting checks without hashing file contents.
/// Produced items have `snapshot: None`, so `execute()` still fails closed if ever executed.
pub fn plan_preview(findings: &[Finding], opts: &CleanOptions) -> CleanPlan {
    plan_inner(findings, opts, None, None)
}

pub fn plan_with_snapshot_progress(
    findings: &[Finding],
    opts: &CleanOptions,
    progress: Option<&crate::snapshot::SnapshotProgress>,
) -> CleanPlan {
    plan_with_mode_and_progress(
        findings,
        opts,
        crate::snapshot::SnapshotMode::Content,
        progress,
    )
}

pub fn plan_with_mode(
    findings: &[Finding],
    opts: &CleanOptions,
    mode: crate::snapshot::SnapshotMode,
) -> CleanPlan {
    plan_with_mode_and_progress(findings, opts, mode, None)
}

pub fn plan_with_mode_and_progress(
    findings: &[Finding],
    opts: &CleanOptions,
    mode: crate::snapshot::SnapshotMode,
    progress: Option<&crate::snapshot::SnapshotProgress>,
) -> CleanPlan {
    plan_inner(findings, opts, Some(mode), progress)
}

/// Plan explicit user-specified paths for `sweep rm`.
/// Applies strict protected-path guardrails (OS directories, drive roots,
/// user home and standard profile folders), ancestor link validation, and
/// optional snapshot capture before handing off to [`plan_inner`].
pub fn plan_paths(
    paths: &[PathBuf],
    opts: &CleanOptions,
    snapshot_mode: Option<crate::snapshot::SnapshotMode>,
    progress: Option<&crate::snapshot::SnapshotProgress>,
) -> CleanPlan {
    let mut findings = Vec::with_capacity(paths.len());
    let mut early_skips = Vec::new();
    for path in paths {
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| path.display().to_string());
        if let Some(reason) = is_protected_rm_path(path) {
            early_skips.push(PlannedItem {
                finding: Finding {
                    detector_id: "rm".to_string(),
                    label,
                    bytes: 0,
                    safety: crate::model::Safety::Caution,
                    detail: "Explicit path passed to `sweep rm`.".to_string(),
                    action: CleanAction::RemovePath { path: path.clone() },
                },
                snapshot: None,
                disposition: Disposition::Skipped { reason },
            });
            continue;
        }
        let bytes = if snapshot_mode.is_some() {
            // `plan_inner` populates `finding.bytes` from the snapshot; avoid a duplicate full walk.
            0
        } else {
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.is_file() => meta.len(),
                Ok(meta)
                    if meta.is_dir() && !crate::scanner::metadata_is_link_or_reparse(&meta) =>
                {
                    crate::scanner::size_of_dir(path).0
                }
                _ => 0,
            }
        };
        findings.push(Finding {
            detector_id: "rm".to_string(),
            label,
            bytes,
            safety: crate::model::Safety::Caution,
            detail: "Explicit path passed to `sweep rm`.".to_string(),
            action: CleanAction::RemovePath { path: path.clone() },
        });
    }
    let mut planned = plan_inner(&findings, opts, snapshot_mode, progress);
    planned.items.extend(early_skips);
    planned
}

/// Fast-path execution for `sweep rm --fast --execute`: skips the double-walk
/// snapshot + drift recheck while STILL enforcing all protected-path guardrails,
/// ancestor link/reparse validation, top-level symlink refusal, deduplication,
/// and volume space accounting.
pub fn execute_fast_rm(
    paths: &[PathBuf],
    to_trash: bool,
    progress: Option<std::sync::mpsc::SyncSender<CleanProgress>>,
) -> CleanReceipt {
    let mut receipt = CleanReceipt {
        schema_version: SCHEMA_VERSION,
        dry_run: false,
        freed_bytes: 0,
        removed: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
        space_changes: Vec::new(),
        execution_timings: None,
    };
    let mut valid_targets: Vec<(PathBuf, bool, String)> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for path in paths {
        let label = path
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|n| !n.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| path.display().to_string());
        if let Some(reason) = is_protected_rm_path(path) {
            receipt.skipped.push(SkippedItem {
                label,
                safety: crate::model::Safety::Caution,
                reason,
            });
            continue;
        }
        let is_dir = match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                receipt.skipped.push(SkippedItem {
                    label,
                    safety: crate::model::Safety::Caution,
                    reason: "path already gone".to_string(),
                });
                continue;
            }
            Err(e) => {
                receipt
                    .errors
                    .push(format!("{}: cannot stat path: {e}", path.display()));
                continue;
            }
            Ok(meta) if crate::scanner::metadata_is_link_or_reparse(&meta) => {
                receipt.skipped.push(SkippedItem {
                    label,
                    safety: crate::model::Safety::Caution,
                    reason: "refused: path is a symbolic link or reparse point".to_string(),
                });
                continue;
            }
            Ok(meta) => meta.is_dir(),
        };
        let canon = match std::fs::canonicalize(path) {
            Ok(c) => c,
            Err(e) => {
                receipt
                    .errors
                    .push(format!("{}: cannot resolve path: {e}", path.display()));
                continue;
            }
        };
        if !seen.insert(canon.clone()) {
            continue;
        }
        valid_targets.push((canon, is_dir, label));
    }
    // Drop nested children already covered by an ancestor target.
    let roots: Vec<PathBuf> = valid_targets.iter().map(|(p, _, _)| p.clone()).collect();
    let targets: Vec<(PathBuf, bool, String)> = valid_targets
        .into_iter()
        .filter(|(p, _, _)| !roots.iter().any(|other| p != other && p.starts_with(other)))
        .collect();

    if targets.is_empty() {
        return receipt;
    }

    let mut before = std::collections::BTreeMap::new();
    for (p, _, _) in &targets {
        if let Some(root) = crate::space::volume_root(p) {
            if let Ok(available) = fs4::available_space(&root) {
                before.entry(root).or_insert(available);
            }
        }
    }

    let total = targets.len();
    let done = std::sync::atomic::AtomicUsize::new(0);
    let deletion_micros = std::sync::atomic::AtomicU64::new(0);
    let via = if to_trash { "trash" } else { "permanent" };

    let run_one = |(path, is_dir, label): &(PathBuf, bool, String)| -> (Result<RemovedItem, String>, Vec<String>) {
        let mut warnings = Vec::new();
        // Re-verify ancestors and target link/type immediately before deletion
        // to close TOCTOU symlink/junction swap windows.
        if let Err(reason) = validate_ancestors(path) {
            return (Err(format!("{label} ({}): {reason}", path.display())), warnings);
        }
        match std::fs::symlink_metadata(path) {
            Ok(meta) if crate::scanner::metadata_is_link_or_reparse(&meta) => {
                return (
                    Err(format!(
                        "{label} ({}): refused: became a symbolic link or reparse point",
                        path.display()
                    )),
                    warnings,
                );
            }
            Ok(meta) if meta.is_dir() != *is_dir => {
                return (
                    Err(format!(
                        "{label} ({}): refused: entry type changed before deletion",
                        path.display()
                    )),
                    warnings,
                );
            }
            Ok(_) => {}
            Err(e) => {
                return (
                    Err(format!("{label} ({}): re-stat failed: {e}", path.display())),
                    warnings,
                );
            }
        }
        let started = std::time::Instant::now();
        let outcome: Result<u64, String> = if to_trash {
            let bytes = if *is_dir {
                crate::scanner::size_of_dir(path).0
            } else {
                std::fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0)
            };
            delete_path(path, *is_dir, true).map(|()| bytes)
        } else if *is_dir {
            let (bytes, mut errs) = delete_tree(path);
            if path.exists() {
                let detail = if errs.is_empty() {
                    "tree still exists after deletion".to_string()
                } else {
                    errs.join("; ")
                };
                Err(detail)
            } else {
                warnings.append(&mut errs);
                Ok(bytes)
            }
        } else {
            let len = std::fs::symlink_metadata(path).map(|m| m.len()).unwrap_or(0);
            delete_path(path, false, false).map(|()| len)
        };
        deletion_micros.fetch_add(
            started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        let ok = outcome.is_ok();
        let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        if let Some(tx) = &progress {
            let _ = tx.try_send(CleanProgress {
                done: n,
                total,
                bytes: outcome.as_ref().copied().unwrap_or(0),
                label: label.clone(),
                ok,
            });
        }
        match outcome {
            Ok(bytes) => (
                Ok(RemovedItem {
                    path: path.clone(),
                    bytes,
                    via: via.to_string(),
                    safety: crate::model::Safety::Caution,
                }),
                warnings,
            ),
            Err(e) => (Err(format!("{label} ({}): {e}", path.display())), warnings),
        }
    };

    let results: Vec<(Result<RemovedItem, String>, Vec<String>)> = if to_trash {
        targets.iter().map(run_one).collect()
    } else {
        use rayon::prelude::*;
        targets.par_iter().map(run_one).collect()
    };
    for (res, mut warnings) in results {
        receipt.errors.append(&mut warnings);
        match res {
            Ok(removed) => {
                receipt.freed_bytes = receipt.freed_bytes.saturating_add(removed.bytes);
                receipt.removed.push(removed);
            }
            Err(e) => receipt.errors.push(e),
        }
    }
    receipt.execution_timings = Some(crate::model::ExecutionTimings {
        recheck_worker_seconds: 0.0,
        deletion_worker_seconds: deletion_micros.load(std::sync::atomic::Ordering::Relaxed) as f64
            / 1_000_000.0,
    });
    receipt.space_changes = before
        .into_iter()
        .map(|(volume_root, available_before)| {
            let available_after = fs4::available_space(&volume_root).ok();
            crate::model::SpaceChange {
                volume_root,
                available_before,
                available_after,
            }
        })
        .collect();
    receipt
}

/// Guardrail for `sweep rm`: refuses roots, `..`, OS critical directories,
/// the user's home directory itself, and top-level user profile folders
/// (`Desktop`, `Documents`, `Downloads`, `Pictures`, `Videos`, `Music`,
/// `AppData`, `AppData\Local`, `AppData\Roaming`).
pub fn is_protected_rm_path(path: &Path) -> Option<String> {
    if let Some(reason) = refusal_reason(path) {
        return Some(reason);
    }
    if let Err(reason) = validate_ancestors(path) {
        return Some(reason);
    }
    let canon = match std::fs::canonicalize(path) {
        Ok(c) => c,
        Err(_) => return None, // Let plan_inner report NotFound / stat error cleanly.
    };
    let display = crate::scanner::display_path(&canon);

    // Check OS critical directories.
    #[cfg(windows)]
    {
        let norm = display.to_string_lossy().replace('/', "\\");
        let trimmed = norm.trim_end_matches('\\');
        // Drive root (e.g. "C:")
        if trimmed.len() <= 2 {
            return Some(format!(
                "refused: protected filesystem root: {}",
                display.display()
            ));
        }
        if let Some(rest) = trimmed.get(2..) {
            let protected_roots = [
                "\\windows",
                "\\windows\\system32",
                "\\windows\\syswow64",
                "\\program files",
                "\\program files (x86)",
                "\\programdata",
                "\\users",
                "\\system volume information",
                "\\$recycle.bin",
            ];
            let lower = rest.to_ascii_lowercase();
            if protected_roots.iter().any(|p| lower == *p) {
                return Some(format!(
                    "refused: protected system directory: {}",
                    display.display()
                ));
            }
        }
        if let Some(sysroot) = std::env::var_os("SystemRoot").filter(|v| !v.is_empty()) {
            if let Ok(sr) = std::fs::canonicalize(sysroot) {
                if canon == sr {
                    return Some(format!(
                        "refused: protected system directory: {}",
                        display.display()
                    ));
                }
            }
        }
    }
    #[cfg(not(windows))]
    {
        let protected_roots = [
            "/",
            "/etc",
            "/usr",
            "/usr/bin",
            "/usr/lib",
            "/usr/local",
            "/bin",
            "/sbin",
            "/lib",
            "/lib64",
            "/var",
            "/boot",
            "/dev",
            "/proc",
            "/sys",
            "/System",
            "/Library",
            "/Applications",
            "/Users",
            "/home",
            "/private",
            "/private/etc",
            "/private/var",
        ];
        let s = display.to_string_lossy();
        let trimmed = if s == "/" {
            "/"
        } else {
            s.trim_end_matches('/')
        };
        if protected_roots.iter().any(|p| trimmed == *p) {
            return Some(format!(
                "refused: protected system directory: {}",
                display.display()
            ));
        }
    }

    // Protect user home directory and its top-level personal/AppData folders.
    if let Some(base) = directories::BaseDirs::new() {
        let home = base.home_dir();
        let mut protected_home = vec![
            home.to_path_buf(),
            home.join("Desktop"),
            home.join("Documents"),
            home.join("Downloads"),
            home.join("Pictures"),
            home.join("Videos"),
            home.join("Music"),
            home.join("AppData"),
            home.join("AppData").join("Local"),
            home.join("AppData").join("Roaming"),
        ];
        if let Some(local) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
            protected_home.push(PathBuf::from(local));
        }
        if let Some(roaming) = std::env::var_os("APPDATA").filter(|v| !v.is_empty()) {
            protected_home.push(PathBuf::from(roaming));
        }
        #[cfg(target_os = "macos")]
        protected_home.push(home.join("Library"));
        for p in protected_home {
            if let Ok(cp) = std::fs::canonicalize(&p) {
                if canon == cp {
                    return Some(format!(
                        "refused: protected user directory: {}",
                        display.display()
                    ));
                }
            }
        }
    }

    None
}

fn plan_inner(
    findings: &[Finding],
    opts: &CleanOptions,
    snapshot_mode: Option<crate::snapshot::SnapshotMode>,
    progress: Option<&crate::snapshot::SnapshotProgress>,
) -> CleanPlan {
    let mut items = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut paths = HashSet::new();
    let resolved: Vec<_> = findings
        .iter()
        .map(|finding| action_path(finding).and_then(|path| std::fs::canonicalize(path).ok()))
        .collect();
    // Ancestors that are themselves eligible for removal in this run.
    // A filtered-out (e.g. CAUTION under `--only safe`) or non-path finding
    // must not hide an eligible child: it isn't being deleted, so the child
    // still needs its own plan entry.
    let eligible: Vec<PathBuf> = findings
        .iter()
        .zip(&resolved)
        .filter(|(finding, resolved)| {
            matches!(finding.action, CleanAction::RemovePath { .. })
                && opts.include.allows(finding.safety)
                && (finding.safety != crate::model::Safety::Danger || opts.force_danger)
                && resolved.is_some()
        })
        .filter_map(|(_, resolved)| resolved.clone())
        .collect();
    // Nested RemovePath findings that will NOT be deleted in this run
    // (filtered by level, danger-gated, or invalid). A candidate containing
    // any of these must itself be skipped: deleting it would wipe the
    // excluded child (e.g. a SAFE parent over a CAUTION child under
    // `--only safe`). This preserves the safety gate.
    let withheld: Vec<PathBuf> = findings
        .iter()
        .zip(&resolved)
        .filter_map(|(finding, resolved)| match (&finding.action, resolved) {
            (CleanAction::RemovePath { .. }, Some(path)) if !eligible.contains(path) => {
                Some(path.clone())
            }
            _ => None,
        })
        .collect();
    for finding in findings {
        if !opts.include.allows(finding.safety) {
            items.push(skip(finding, "filtered by --only level"));
            continue;
        }
        if finding.safety == crate::model::Safety::Danger && !opts.force_danger {
            items.push(skip(finding, "danger items need --force"));
            continue;
        }
        match &finding.action {
            CleanAction::RemovePath { path } => {
                if let Some(reason) = refusal_reason(path) {
                    items.push(skip(finding, &reason));
                    continue;
                }
                if let Err(reason) = validate_ancestors(path) {
                    items.push(skip(finding, &reason));
                    continue;
                }
                match std::fs::symlink_metadata(path) {
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        items.push(skip(finding, "path already gone"));
                        continue;
                    }
                    Err(e) => {
                        items.push(skip(finding, &format!("cannot stat path: {e}")));
                        continue;
                    }
                    Ok(meta) if crate::scanner::metadata_is_link_or_reparse(&meta) => {
                        items.push(skip(finding, "refused: path is a symbolic link"));
                        continue;
                    }
                    Ok(_) => {}
                }
                let path = match std::fs::canonicalize(path) {
                    Ok(path) => path,
                    Err(e) => {
                        items.push(skip(finding, &format!("cannot resolve path: {e}")));
                        continue;
                    }
                };
                // A parent containing an item excluded from this run cannot
                // be removed: it would wipe the excluded child. Skip first.
                if withheld
                    .iter()
                    .any(|kept| kept != &path && kept.starts_with(&path))
                {
                    items.push(skip(
                        finding,
                        "refused: contains an item excluded from this run",
                    ));
                    continue;
                }
                // Nested findings are covered by the broader delete: removing
                // the parent removes the children, so plan the parent once
                // and skip the descendants (bytes counted once, one trash
                // operation instead of hundreds). Only ancestors that are
                // themselves eligible in this run count — see `eligible`.
                if eligible
                    .iter()
                    .any(|other| path != *other && path.starts_with(other))
                {
                    items.push(skip(finding, "refused: covered by a broader finding"));
                    continue;
                }
                if findings.iter().zip(&resolved).any(|(other, resolved)| {
                    resolved.as_ref() == Some(&path) && other.safety > finding.safety
                }) {
                    items.push(skip(
                        finding,
                        "same path has a stricter safety classification",
                    ));
                    continue;
                }
                if !paths.insert(path.clone()) {
                    items.push(skip(finding, "duplicate path"));
                    continue;
                }
                let snapshot = if let Some(mode) = snapshot_mode {
                    match crate::snapshot::capture_mode_with_progress(&path, mode, progress) {
                        Ok(snapshot) => Some(snapshot),
                        Err(error) => {
                            items.push(skip(finding, &format!("cannot snapshot target: {error}")));
                            continue;
                        }
                    }
                } else {
                    None
                };
                let mut finding = finding.clone();
                finding.action = CleanAction::RemovePath { path };
                if let Some(ref snap) = snapshot {
                    finding.bytes = snap.bytes;
                }
                total_bytes = total_bytes.saturating_add(finding.bytes);
                items.push(PlannedItem {
                    finding,
                    snapshot,
                    disposition: Disposition::Remove {
                        via: if opts.to_trash {
                            "trash".to_string()
                        } else {
                            "permanent".to_string()
                        },
                    },
                });
            }
            CleanAction::RunCommand { description, .. } => {
                items.push(skip(
                    finding,
                    &format!("needs external command (v1 reports only): {description}"),
                ));
            }
            CleanAction::Manual { instructions } => {
                items.push(skip(
                    finding,
                    &format!("manual steps required: {instructions}"),
                ));
            }
        }
    }
    CleanPlan { items, total_bytes }
}

/// Structural refusal independent of any detector: roots, empties, `..`.
fn refusal_reason(path: &Path) -> Option<String> {
    if path.as_os_str().is_empty() {
        return Some("refused: empty path".to_string());
    }
    let mut normal_components = 0;
    for component in path.components() {
        match component {
            Component::ParentDir => return Some("refused: `..` in path".to_string()),
            Component::RootDir | Component::Prefix(_) => {}
            Component::Normal(_) => normal_components += 1,
            Component::CurDir => {}
        }
    }
    if normal_components == 0 {
        return Some("refused: filesystem root".to_string());
    }
    None
}

/// Check every existing component before resolving it; canonicalizing first
/// would hide a junction or symlink in a parent directory.
fn validate_ancestors(path: &Path) -> Result<(), String> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| e.to_string())?
            .join(path)
    };
    for ancestor in absolute.ancestors() {
        match std::fs::symlink_metadata(ancestor) {
            Ok(meta) if crate::scanner::metadata_is_link_or_reparse(&meta) => {
                return Err(format!(
                    "refused: symbolic link or reparse point: {}",
                    ancestor.display()
                ));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot inspect {}: {e}", ancestor.display())),
        }
    }
    Ok(())
}

fn skip(finding: &Finding, reason: &str) -> PlannedItem {
    PlannedItem {
        finding: finding.clone(),
        snapshot: None,
        disposition: Disposition::Skipped {
            reason: reason.to_string(),
        },
    }
}

/// Execute a plan. Dry-run (`execute: false`) returns the receipt without
/// touching anything. Real runs continue past single-item errors and
/// report them in `receipt.errors`.
///
/// The delete method comes from the plan's recorded `via`, never from a
/// second options struct, so a plan can't silently change meaning.
pub fn execute(plan: &CleanPlan, opts: &CleanOptions) -> CleanReceipt {
    execute_with_progress(plan, opts, None)
}

/// Progress event for one processed plan item (the human CLI prints these
/// live; agents ignore them and read the final receipt).
#[derive(Debug, Clone)]
pub struct CleanProgress {
    pub done: usize,
    pub total: usize,
    pub bytes: u64,
    pub label: String,
    pub ok: bool,
}

/// A validated deletion collected in phase 1, ready for phase 2.
struct Job {
    path: PathBuf,
    is_dir: bool,
    via: String,
    bytes: u64,
    label: String,
    safety: crate::model::Safety,
    snapshot: crate::snapshot::TreeSnapshot,
    detector_id: String,
}

/// Execute with optional per-item progress notifications.
///
/// Phase 1 validates every plan item cheaply (safety gates, ancestor
/// links, vanished paths, detector rechecks) and collects deletion jobs.
/// Phase 2 performs the destructive calls. Permanent plans run jobs in
/// parallel via rayon and each directory job uses a parallel one-pass
/// deleter ([`delete_tree`]) that counts bytes while unlinking — raw
/// `std::fs` primitives, no shell file-operation APIs, no separate sizing
/// walk. Trash plans stay sequential because the platform trash is a
/// shell service (COM `IFileOperation` on Windows). Receipts keep plan
/// order.
pub fn execute_with_progress(
    plan: &CleanPlan,
    opts: &CleanOptions,
    progress: Option<std::sync::mpsc::SyncSender<CleanProgress>>,
) -> CleanReceipt {
    execute_with_snapshot_progress(plan, opts, progress, None)
}

pub fn execute_with_snapshot_progress(
    plan: &CleanPlan,
    opts: &CleanOptions,
    progress: Option<std::sync::mpsc::SyncSender<CleanProgress>>,
    snapshot_progress: Option<&crate::snapshot::SnapshotProgress>,
) -> CleanReceipt {
    let mut receipt = CleanReceipt {
        schema_version: SCHEMA_VERSION,
        dry_run: !opts.execute,
        freed_bytes: 0,
        removed: Vec::new(),
        skipped: Vec::new(),
        errors: Vec::new(),
        space_changes: Vec::new(),
        execution_timings: None,
    };
    let mut jobs: Vec<Job> = Vec::new();
    for item in &plan.items {
        let Disposition::Remove { via } = &item.disposition else {
            if let Disposition::Skipped { reason } = &item.disposition {
                receipt.skipped.push(SkippedItem {
                    label: item.finding.label.clone(),
                    safety: item.finding.safety,
                    reason: reason.clone(),
                });
            }
            continue;
        };
        let Some(path) = action_path(&item.finding) else {
            receipt.errors.push(format!(
                "{}: plan/action mismatch (no path to remove)",
                item.finding.label
            ));
            continue;
        };
        if !matches!(via.as_str(), "trash" | "permanent") {
            receipt.errors.push(format!("unknown delete method: {via}"));
            continue;
        }
        if !opts.include.allows(item.finding.safety)
            || (item.finding.safety == crate::model::Safety::Danger && !opts.force_danger)
        {
            receipt.errors.push(format!(
                "{}: execution options exclude this safety level",
                item.finding.label
            ));
            continue;
        }
        if let Some(reason) = refusal_reason(&path) {
            receipt.errors.push(reason);
            continue;
        }
        if let Err(reason) = validate_ancestors(&path) {
            receipt.errors.push(reason);
            continue;
        }
        if !opts.execute {
            receipt.freed_bytes += item.finding.bytes;
            receipt.removed.push(RemovedItem {
                path,
                bytes: item.finding.bytes,
                via: via.clone(),
                safety: item.finding.safety,
            });
            continue;
        }
        if item.finding.detector_id == "pycache"
            && path.exists()
            && crate::detectors::pycache::backed_bytes(&path).is_none()
        {
            receipt.errors.push(format!(
                "{}: bytecode contents or sources changed after planning",
                path.display()
            ));
            continue;
        }
        if item.finding.detector_id == "temp"
            && path.exists()
            && !crate::detectors::temp::is_stale(&path)
        {
            receipt.errors.push(format!(
                "{}: temp contents changed or could not be verified",
                path.display()
            ));
            continue;
        }
        if item.finding.detector_id == "agent-artifacts"
            && path.exists()
            && !crate::detectors::agent::is_quiet(&path)
        {
            receipt.errors.push(format!(
                "{}: agent artifact changed recently; a task may be running",
                path.display()
            ));
            continue;
        }
        if item.finding.detector_id == "uv-cache"
            && path.exists()
            && crate::detectors::uv_cache::cache_in_use(&path) != Some(false)
        {
            receipt.errors.push(format!(
                "{}: uv cache lock is held; refusing deletion",
                path.display()
            ));
            continue;
        }
        if item.finding.detector_id == "gradle"
            && path.exists()
            && crate::detectors::gradle::cache_in_use(&path) != Some(false)
        {
            receipt.errors.push(format!(
                "{}: Gradle cache lock is held by an active daemon; refusing deletion",
                path.display()
            ));
            continue;
        }
        // Re-validate type at delete time (a swapped symlink must never be
        // deleted through). Sizing is deliberately NOT done here: it runs
        // inside the phase-2 job so it overlaps with other jobs' deletes
        // instead of adding a sequential walk per item.
        let is_dir = match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                receipt.skipped.push(SkippedItem {
                    label: item.finding.label.clone(),
                    safety: item.finding.safety,
                    reason: "vanished between plan and execute".to_string(),
                });
                continue;
            }
            Err(e) => {
                receipt.errors.push(format!(
                    "{} ({}): re-stat failed: {e}",
                    item.finding.label,
                    path.display()
                ));
                continue;
            }
            Ok(meta) if crate::scanner::metadata_is_link_or_reparse(&meta) => {
                receipt.errors.push(format!(
                    "{} ({}): refused: became a symbolic link after planning",
                    item.finding.label,
                    path.display()
                ));
                continue;
            }
            Ok(meta) => meta.is_dir(),
        };
        let Some(snapshot) = &item.snapshot else {
            receipt.errors.push(format!(
                "{}: missing reviewed snapshot; create a new plan",
                item.finding.label
            ));
            continue;
        };
        if (via == "trash") != opts.to_trash {
            receipt.errors.push(format!(
                "{}: deletion mode differs from reviewed plan",
                item.finding.label
            ));
            continue;
        }
        jobs.push(Job {
            path,
            is_dir,
            via: via.clone(),
            bytes: item.finding.bytes,
            label: item.finding.label.clone(),
            safety: item.finding.safety,
            snapshot: snapshot.clone(),
            detector_id: item.finding.detector_id.clone(),
        });
    }
    // Phase 2: each target is fully fingerprinted again immediately before
    // deletion. Independent permanent jobs still run in parallel. Trash jobs
    // stay sequential because the Windows shell service uses COM apartments.
    if opts.execute && !jobs.is_empty() {
        let mut before = std::collections::BTreeMap::new();
        for job in &jobs {
            if let Some(root) = crate::space::volume_root(&job.path) {
                if let Ok(available) = fs4::available_space(&root) {
                    before.entry(root).or_insert(available);
                }
            }
        }
        let total = jobs.len();
        let done = std::sync::atomic::AtomicUsize::new(0);
        let recheck_micros = std::sync::atomic::AtomicU64::new(0);
        let deletion_micros = std::sync::atomic::AtomicU64::new(0);
        let run = |job: &Job| -> (Result<RemovedItem, String>, Vec<String>) {
            let mut warnings: Vec<String> = Vec::new();
            let recheck_started = std::time::Instant::now();
            let valid = validate_ancestors(&job.path).and_then(|()| {
                let now = crate::snapshot::capture_mode_with_progress(
                    &job.path,
                    job.snapshot.mode,
                    snapshot_progress,
                )
                .map_err(|error| error.to_string())?;
                if now != job.snapshot {
                    return Err(
                        "contents or identity changed since preview; create and approve a new plan"
                            .to_string(),
                    );
                }
                if (job.detector_id == "pycache"
                    && crate::detectors::pycache::backed_bytes(&job.path).is_none())
                    || (job.detector_id == "temp" && !crate::detectors::temp::is_stale(&job.path))
                    || (job.detector_id == "agent-artifacts"
                        && !crate::detectors::agent::is_quiet(&job.path))
                    || (job.detector_id == "uv-cache"
                        && crate::detectors::uv_cache::cache_in_use(&job.path) != Some(false))
                    || (job.detector_id == "gradle"
                        && crate::detectors::gradle::cache_in_use(&job.path) != Some(false))
                {
                    return Err("detector safety conditions changed since preview".to_string());
                }
                Ok(())
            });
            recheck_micros.fetch_add(
                recheck_started
                    .elapsed()
                    .as_micros()
                    .min(u128::from(u64::MAX)) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            if let Err(error) = valid {
                return (
                    Err(format!("{} ({}): {error}", job.label, job.path.display())),
                    warnings,
                );
            }
            let deletion_started = std::time::Instant::now();
            let outcome: Result<u64, String> = if job.via == "trash" {
                // Use the just-verified size; an extra sizing walk would widen
                // the interval between the drift check and the OS move.
                delete_path(&job.path, job.is_dir, true).map(|()| job.snapshot.bytes)
            } else if job.is_dir {
                // Parallel one-pass delete: bytes counted while unlinking.
                let (bytes, mut errs) = delete_tree(&job.path);
                if job.path.exists() {
                    let detail = if errs.is_empty() {
                        "tree still exists after deletion".to_string()
                    } else {
                        errs.join("; ")
                    };
                    Err(detail)
                } else {
                    // Locked children are reported, but the item is done.
                    warnings.append(&mut errs);
                    Ok(bytes)
                }
            } else {
                let len = std::fs::symlink_metadata(&job.path)
                    .map(|m| m.len())
                    .unwrap_or(job.bytes);
                delete_path(&job.path, false, false).map(|()| len)
            };
            deletion_micros.fetch_add(
                deletion_started
                    .elapsed()
                    .as_micros()
                    .min(u128::from(u64::MAX)) as u64,
                std::sync::atomic::Ordering::Relaxed,
            );
            let ok = outcome.is_ok();
            let n = done.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if let Some(tx) = &progress {
                let _ = tx.try_send(CleanProgress {
                    done: n,
                    total,
                    bytes: outcome.as_ref().copied().unwrap_or(0),
                    label: job.label.clone(),
                    ok,
                });
            }
            match outcome {
                Ok(bytes_now) => (
                    Ok(RemovedItem {
                        path: job.path.clone(),
                        bytes: bytes_now,
                        via: job.via.clone(),
                        safety: job.safety,
                    }),
                    warnings,
                ),
                Err(e) => (
                    Err(format!("{} ({}): {e}", job.label, job.path.display())),
                    warnings,
                ),
            }
        };
        if jobs.iter().any(|j| j.via == "trash") {
            for job in &jobs {
                let (result, mut warnings) = run(job);
                receipt.errors.append(&mut warnings);
                match result {
                    Ok(removed) => {
                        receipt.freed_bytes += removed.bytes;
                        receipt.removed.push(removed);
                    }
                    Err(e) => receipt.errors.push(e),
                }
            }
        } else {
            use rayon::prelude::*;
            let results: Vec<(Result<RemovedItem, String>, Vec<String>)> =
                jobs.par_iter().map(run).collect();
            for (result, mut warnings) in results {
                receipt.errors.append(&mut warnings);
                match result {
                    Ok(removed) => {
                        receipt.freed_bytes += removed.bytes;
                        receipt.removed.push(removed);
                    }
                    Err(e) => receipt.errors.push(e),
                }
            }
        }
        receipt.execution_timings = Some(crate::model::ExecutionTimings {
            recheck_worker_seconds: recheck_micros.load(std::sync::atomic::Ordering::Relaxed)
                as f64
                / 1_000_000.0,
            deletion_worker_seconds: deletion_micros.load(std::sync::atomic::Ordering::Relaxed)
                as f64
                / 1_000_000.0,
        });
        receipt.space_changes = before
            .into_iter()
            .map(|(volume_root, available_before)| {
                let available_after = fs4::available_space(&volume_root).ok();
                crate::model::SpaceChange {
                    volume_root,
                    available_before,
                    available_after,
                }
            })
            .collect();
    }
    receipt
}
fn delete_path(path: &Path, is_dir: bool, to_trash: bool) -> Result<(), String> {
    if to_trash {
        return trash::delete(path).map_err(|e| e.to_string());
    }
    if is_dir {
        let (_, errs) = delete_tree(path);
        return if path.exists() {
            Err(if errs.is_empty() {
                "tree still exists after deletion".to_string()
            } else {
                errs.join("; ")
            })
        } else {
            Ok(())
        };
    }
    #[cfg(windows)]
    {
        if fast_unlink_windows(path, false).is_ok() {
            return Ok(());
        }
    }
    // remove_file fails on read-only files (git objects, caches);
    // clear the flag first — the trash path above doesn't need this.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let mut perms = meta.permissions();
        make_writable(&mut perms);
        let _ = std::fs::set_permissions(path, perms);
    }
    std::fs::remove_file(path).map_err(|e| e.to_string())
}

/// Delete one directory tree in a single parallel pass, returning the
/// bytes of files actually removed plus non-fatal errors (locked files
/// leave their siblings deleted).
///
/// Why this shape (see docs/SAFETY.md):
/// - Raw `std::fs` primitives only. Benchmarks of mass deletion on
///   Windows rank plain unlink loops (what `std::filesystem`/`del /f/s/q`
///   do) well ahead of shell APIs: `IFileOperation` ~2x slower and
///   `SHFileOperation` >7x slower for many small files.
/// - Subdirectories (and wide file batches) are processed in parallel via
///   rayon — the same trick that makes `robocopy /MT` the fastest mass
///   file tool on Windows. With NVMe the bottleneck is per-unlink
///   latency, not bandwidth, so concurrent subtrees scale.
/// - One pass total: bytes are accumulated while deleting, so there is no
///   separate sizing walk before the delete.
/// - Links and reparse points are never followed: the link itself is
///   removed, its target is untouched.
/// - Read-only attributes are cleared before unlinking (same behaviour
///   the old remove_dir_all path provided).
fn delete_tree(root: &Path) -> (u64, Vec<String>) {
    let posix_supported = std::sync::atomic::AtomicBool::new(true);
    delete_tree_inner(root, &posix_supported)
}

fn delete_tree_inner(
    root: &Path,
    posix_supported: &std::sync::atomic::AtomicBool,
) -> (u64, Vec<String>) {
    use rayon::prelude::*;
    let mut bytes = 0u64;
    let mut errors = Vec::new();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) => return (0, vec![format!("cannot list {}: {e}", root.display())]),
    };
    let mut files: Vec<(PathBuf, u64, bool)> = Vec::new();
    let mut subdirs: Vec<PathBuf> = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                errors.push(format!("{}: {e}", root.display()));
                continue;
            }
        };
        let path = entry.path();
        // On Windows, `DirEntry::metadata()` reads `WIN32_FIND_DATAW` directly
        // without following symlinks and with zero extra kernel syscalls.
        #[cfg(windows)]
        let meta_res = entry.metadata();
        #[cfg(not(windows))]
        let meta_res = std::fs::symlink_metadata(&path);
        let meta = match meta_res {
            Ok(meta) => meta,
            Err(e) => {
                errors.push(format!("{}: {e}", path.display()));
                continue;
            }
        };
        if meta.file_type().is_symlink() || crate::scanner::metadata_is_link_or_reparse(&meta) {
            // Remove the link itself; never descend into the target.
            // On Windows, `symlink_metadata().is_dir()` is false for directory
            // symlinks (`mklink /D`); check `FILE_ATTRIBUTE_DIRECTORY` instead.
            let result = unlink_reparse_or_link(&path, &meta, posix_supported);
            if let Err(e) = result {
                errors.push(format!("{}: {e}", path.display()));
            }
        } else if meta.is_dir() {
            subdirs.push(path);
        } else if meta.is_file() {
            files.push((path, meta.len(), meta.permissions().readonly()));
        } else if let Err(e) = std::fs::remove_file(&path) {
            // Unknown types (sockets, devices): best-effort unlink.
            errors.push(format!("{}: {e}", path.display()));
        }
    }
    // Wide leaf dirs unlink in parallel; narrow ones stay serial to avoid
    // task overhead. Threshold tuned for node_modules/cache leaf dirs.
    let file_results: Vec<Result<u64, String>> = if files.len() >= 16 {
        files
            .par_iter()
            .map(|(p, len, ro)| unlink_file(p, *len, *ro, posix_supported))
            .collect()
    } else {
        files
            .iter()
            .map(|(p, len, ro)| unlink_file(p, *len, *ro, posix_supported))
            .collect()
    };
    for result in file_results {
        match result {
            Ok(len) => bytes += len,
            Err(e) => errors.push(e),
        }
    }
    let sub_results: Vec<(u64, Vec<String>)> = subdirs
        .par_iter()
        .map(|dir| delete_tree_inner(dir, posix_supported))
        .collect();
    for (sub_bytes, mut sub_errors) in sub_results {
        bytes += sub_bytes;
        errors.append(&mut sub_errors);
    }
    if let Err(e) = remove_empty_dir(root, posix_supported) {
        errors.push(format!("cannot remove {}: {e}", root.display()));
    }
    (bytes, errors)
}

fn unlink_reparse_or_link(
    path: &Path,
    meta: &std::fs::Metadata,
    posix_supported: &std::sync::atomic::AtomicBool,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;
        let is_dir_link = (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0;
        if posix_supported.load(std::sync::atomic::Ordering::Relaxed) {
            match fast_unlink_windows(path, is_dir_link) {
                Ok(()) => return Ok(()),
                Err(e) if is_posix_unsupported(&e) => {
                    posix_supported.store(false, std::sync::atomic::Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
        if is_dir_link {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    }
    #[cfg(not(windows))]
    {
        let _ = posix_supported;
        if meta.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        }
    }
}

/// Remove an empty directory, using Windows POSIX-semantics disposition when
/// available (ignores read-only in a single syscall) with portable fallback.
fn remove_empty_dir(
    dir: &Path,
    posix_supported: &std::sync::atomic::AtomicBool,
) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        if posix_supported.load(std::sync::atomic::Ordering::Relaxed) {
            match fast_unlink_windows(dir, true) {
                Ok(()) => return Ok(()),
                Err(e) if is_posix_unsupported(&e) => {
                    posix_supported.store(false, std::sync::atomic::Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
    }
    #[cfg(not(windows))]
    let _ = posix_supported;
    if let Ok(meta) = std::fs::symlink_metadata(dir) {
        let mut perms = meta.permissions();
        if perms.readonly() {
            make_writable(&mut perms);
            let _ = std::fs::set_permissions(dir, perms);
        }
    }
    std::fs::remove_dir(dir)
}

/// Unlink one file, using Windows 10/11 POSIX-semantics disposition (single
/// syscall, ignores read-only attribute, unlinks entry immediately on close)
/// with portable fallback for filesystems that do not support FileDispositionInfoEx.
fn unlink_file(
    path: &Path,
    len: u64,
    is_readonly: bool,
    posix_supported: &std::sync::atomic::AtomicBool,
) -> Result<u64, String> {
    #[cfg(windows)]
    {
        if posix_supported.load(std::sync::atomic::Ordering::Relaxed) {
            match fast_unlink_windows(path, false) {
                Ok(()) => return Ok(len),
                Err(e) if is_posix_unsupported(&e) => {
                    posix_supported.store(false, std::sync::atomic::Ordering::Relaxed);
                }
                Err(_) => {}
            }
        }
    }
    #[cfg(not(windows))]
    let _ = posix_supported;
    if is_readonly {
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                make_writable(&mut perms);
                let _ = std::fs::set_permissions(path, perms);
            }
        }
    }
    std::fs::remove_file(path)
        .map(|()| len)
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(windows)]
fn is_posix_unsupported(err: &std::io::Error) -> bool {
    // ERROR_INVALID_FUNCTION (1), ERROR_NOT_SUPPORTED (50), ERROR_INVALID_PARAMETER (87)
    matches!(err.raw_os_error(), Some(1 | 50 | 87))
}

/// Fast NTFS unlink using `FileDispositionInfoEx` with POSIX semantics and
/// `IGNORE_READONLY_ATTRIBUTE`. Opens with `FILE_FLAG_OPEN_REPARSE_POINT` so
/// links/junctions are never followed.
#[cfg(windows)]
fn fast_unlink_windows(path: &Path, is_dir: bool) -> std::io::Result<()> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileDispositionInfoEx, SetFileInformationByHandle, DELETE, FILE_DISPOSITION_FLAG_DELETE,
        FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE, FILE_DISPOSITION_FLAG_POSIX_SEMANTICS,
        FILE_DISPOSITION_INFO_EX, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };

    let flags = FILE_FLAG_OPEN_REPARSE_POINT
        | if is_dir {
            FILE_FLAG_BACKUP_SEMANTICS
        } else {
            0
        };
    let file = std::fs::OpenOptions::new()
        .access_mode(DELETE)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .custom_flags(flags)
        .open(path)?;
    let info = FILE_DISPOSITION_INFO_EX {
        Flags: FILE_DISPOSITION_FLAG_DELETE
            | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS
            | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
    };
    // SAFETY: `file` keeps the handle live; `info` has exact size of FILE_DISPOSITION_INFO_EX.
    let ok = unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfoEx,
            (&info as *const FILE_DISPOSITION_INFO_EX).cast(),
            std::mem::size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Add owner-write without clobbering other bits. (`set_readonly(false)`
/// trips `clippy::permission_set_readonly_false` and is Windows-only in
/// spirit; this is portable and lint-clean on MSRV 1.74.)
#[cfg(windows)]
fn make_writable(perms: &mut std::fs::Permissions) {
    perms.set_readonly(false);
}

#[cfg(not(windows))]
fn make_writable(perms: &mut std::fs::Permissions) {
    use std::os::unix::fs::PermissionsExt;
    perms.set_mode(perms.mode() | 0o200);
}

fn action_path(finding: &Finding) -> Option<PathBuf> {
    match &finding.action {
        CleanAction::RemovePath { path } => Some(path.clone()),
        _ => None,
    }
}

/// Convenience: plan + execute in one call.
pub fn clean(findings: &[Finding], opts: &CleanOptions) -> CleanReceipt {
    let planned = plan(findings, opts);
    execute(&planned, opts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{IncludeLevel, Safety};
    use std::fs;

    fn finding(label: &str, path: &Path, bytes: u64, safety: Safety) -> Finding {
        Finding {
            detector_id: "test".to_string(),
            label: label.to_string(),
            bytes,
            safety,
            detail: String::new(),
            action: CleanAction::RemovePath {
                path: path.to_path_buf(),
            },
        }
    }

    fn opts() -> CleanOptions {
        CleanOptions {
            execute: true,
            to_trash: false,
            include: IncludeLevel::All,
            force_danger: true,
        }
    }

    #[test]
    fn dry_run_touches_nothing_but_totals() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("junk");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("f"), vec![0u8; 50]).unwrap();
        let findings = vec![finding("junk", &target, 50, Safety::Safe)];
        let dry = CleanOptions {
            execute: false,
            ..opts()
        };
        let receipt = clean(&findings, &dry);
        assert!(receipt.dry_run);
        assert_eq!(receipt.freed_bytes, 50);
        assert!(target.exists(), "dry run must not delete");
        assert!(receipt.space_changes.is_empty());
    }

    #[test]
    fn execute_permanent_deletes_and_counts_true_dir_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("junk");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("f"), vec![0u8; 50]).unwrap();
        // Lie in the finding: receipt must report real bytes (50), not 7.
        let findings = vec![finding("junk", &target, 7, Safety::Safe)];
        let receipt = clean(&findings, &opts());
        assert!(!receipt.dry_run);
        assert!(!target.exists());
        assert_eq!(receipt.removed.len(), 1);
        assert_eq!(receipt.removed[0].via, "permanent");
        assert_eq!(receipt.freed_bytes, 50);
        assert!(receipt.errors.is_empty());
        assert_eq!(receipt.space_changes.len(), 1);
        assert!(receipt.space_changes[0].available_after.is_some());
    }

    #[test]
    fn parallel_delete_removes_nested_tree_and_counts_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        fs::create_dir_all(root.join("a").join("b")).unwrap();
        fs::create_dir_all(root.join("c")).unwrap();
        fs::write(root.join("f1"), vec![0u8; 10]).unwrap();
        fs::write(root.join("a").join("f2"), vec![0u8; 20]).unwrap();
        fs::write(root.join("a").join("b").join("f3"), vec![0u8; 30]).unwrap();
        fs::write(root.join("c").join("f4"), vec![0u8; 40]).unwrap();
        let findings = vec![finding("tree", &root, 0, Safety::Safe)];
        let receipt = clean(&findings, &opts());
        assert!(!root.exists());
        assert!(receipt.errors.is_empty(), "{:?}", receipt.errors);
        assert_eq!(receipt.freed_bytes, 100);
        assert_eq!(receipt.removed.len(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn locked_target_is_rejected_without_deleting_free_siblings() {
        use std::os::windows::fs::OpenOptionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("tree");
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("locked.bin"), vec![0u8; 8]).unwrap();
        fs::write(root.join("sub").join("free.bin"), vec![0u8; 16]).unwrap();
        let findings = vec![finding("tree", &root, 0, Safety::Safe)];
        let plan = plan(&findings, &opts());
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(root.join("locked.bin"))
            .unwrap();
        let receipt = execute(&plan, &opts());
        // The whole target is refused when its reviewed snapshot cannot be verified.
        assert!(root.join("sub").join("free.bin").exists());
        assert!(root.join("locked.bin").exists());
        assert!(!receipt.errors.is_empty());
        assert!(receipt.removed.is_empty());
        drop(handle);
    }

    #[test]
    fn execute_deletes_readonly_files_permanently() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("ro.bin");
        fs::write(&target, vec![0u8; 32]).unwrap();
        let mut perms = fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        fs::set_permissions(&target, perms).unwrap();
        let findings = vec![finding("ro", &target, 32, Safety::Safe)];
        let receipt = clean(&findings, &opts());
        assert!(!target.exists());
        assert!(receipt.errors.is_empty());
    }

    #[test]
    fn danger_needs_force_and_level_all() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("db");
        fs::create_dir_all(&target).unwrap();
        let findings = vec![finding("db", &target, 10, Safety::Danger)];

        let no_force = CleanOptions {
            include: IncludeLevel::All,
            force_danger: false,
            ..opts()
        };
        let r = clean(&findings, &no_force);
        assert!(target.exists());
        assert!(r.removed.is_empty());

        let safe_only = CleanOptions {
            include: IncludeLevel::Safe,
            force_danger: true,
            ..opts()
        };
        let r = clean(&findings, &safe_only);
        assert!(target.exists());
        assert!(r.removed.is_empty());

        let r = clean(&findings, &opts());
        assert!(!target.exists());
        assert_eq!(r.removed.len(), 1);
    }

    #[test]
    fn caution_excluded_by_default_level() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("mods");
        fs::create_dir_all(&target).unwrap();
        let findings = vec![finding("mods", &target, 10, Safety::Caution)];
        let safe_only = CleanOptions {
            include: IncludeLevel::Safe,
            ..opts()
        };
        let r = clean(&findings, &safe_only);
        assert!(target.exists());
        assert_eq!(r.skipped.len(), 1);
    }

    #[test]
    fn guardrails_refuse_roots_empties_and_dotdot() {
        let roots: Vec<PathBuf> = if cfg!(windows) {
            vec![PathBuf::from(r"C:\")]
        } else {
            vec![PathBuf::from("/")]
        };
        for root in roots
            .into_iter()
            .chain([PathBuf::new(), PathBuf::from("/tmp/../x")])
        {
            let findings = vec![finding("evil", &root, 999, Safety::Safe)];
            let r = clean(&findings, &opts());
            assert!(r.removed.is_empty(), "must not plan {}", root.display());
            assert_eq!(r.skipped.len(), 1);
        }
    }

    #[test]
    fn symlinks_are_never_deleted_through() {
        let tmp = tempfile::tempdir().unwrap();
        let victim = tmp.path().join("victim");
        fs::create_dir_all(&victim).unwrap();
        fs::write(victim.join("keep"), vec![0u8; 16]).unwrap();
        let link = tmp.path().join("link");
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_dir(&victim, &link).is_ok();
        #[cfg(not(windows))]
        let made = std::os::unix::fs::symlink(&victim, &link).is_ok();
        if !made {
            // No privilege to create links (stock Windows): nothing to test.
            return;
        }
        let findings = vec![finding("link", &link, 16, Safety::Safe)];
        let r = clean(&findings, &opts());
        assert!(r.removed.is_empty());
        assert!(victim.join("keep").exists(), "victim must survive");
    }

    #[test]
    fn manual_and_command_findings_are_reported_never_run() {
        let findings = vec![
            Finding {
                detector_id: "docker".to_string(),
                label: "disk".to_string(),
                bytes: 100,
                safety: Safety::Caution,
                detail: String::new(),
                action: CleanAction::Manual {
                    instructions: "do it".to_string(),
                },
            },
            Finding {
                detector_id: "x".to_string(),
                label: "cmd".to_string(),
                bytes: 100,
                safety: Safety::Safe,
                detail: String::new(),
                action: CleanAction::RunCommand {
                    program: "rm".to_string(),
                    args: vec!["-rf".to_string(), "/".to_string()],
                    description: "evil".to_string(),
                },
            },
        ];
        let r = clean(&findings, &opts());
        assert!(r.removed.is_empty());
        assert_eq!(r.skipped.len(), 2);
    }
}
