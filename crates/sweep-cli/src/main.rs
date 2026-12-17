//! sweep: find what's eating your disk and clean it safely.
//!
//! Exit codes: 0 = success (even when nothing was found),
//! 2 = finished with per-item errors, 1 = fatal error.

use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use std::collections::BTreeSet;
use std::io::Write;
use std::path::PathBuf;
use sweep_core::cleaner;
use sweep_core::detectors::{self, Ctx};
use sweep_core::model::{CleanOptions, Safety, ScanOptions};
use sweep_core::recycle;
use sweep_core::scanner::{self, display_path, format_bytes, parse_size};

#[derive(Parser)]
#[command(
    name = "sweep",
    version,
    about = "Find what's eating your disk and clean it safely"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Rank the largest directories/files under PATH.
    Scan {
        /// Root to scan.
        path: PathBuf,
        /// How many entries to show.
        #[arg(long, default_value_t = 30)]
        top: usize,
        /// Hide entries below this size (e.g. 10MB, 1GiB).
        #[arg(long, default_value = "1MB", value_parser = parse_size)]
        min_size: u64,
        /// List individual files at/above this size.
        #[arg(long, default_value = "10MB", value_parser = parse_size)]
        min_file: u64,
        /// Stay on the same filesystem as PATH.
        #[arg(long)]
        same_fs: bool,
        /// Also query allocated bytes per file (slower; hard links can count twice).
        #[arg(long)]
        allocated: bool,
        /// Exit with code 2 when any scan entry could not be read.
        #[arg(long)]
        strict: bool,
        /// Machine-readable output (stable schema for agents).
        #[arg(long)]
        json: bool,
    },
    /// Show large paths that no cleanup detector recognizes; review only.
    Review {
        path: PathBuf,
        #[arg(long, default_value_t = 20)]
        top: usize,
        #[arg(long, default_value = "500MB", value_parser = parse_size)]
        min_size: u64,
        #[arg(long)]
        json: bool,
        #[arg(long)]
        strict: bool,
        /// Include global cache detectors (slower; useful for drive-wide review).
        #[arg(long)]
        all_detectors: bool,
    },
    /// List known caches / build output and their safety labels.
    Detectors {
        /// Machine-readable output.
        #[arg(long)]
        json: bool,
        /// Extra roots walked for project artifacts (repeatable).
        #[arg(long, num_args = 1..)]
        roots: Vec<PathBuf>,
        /// Skip Docker detection (useful when the daemon is down).
        #[arg(long)]
        no_docker: bool,
        /// Include lock-verified idle uv & Gradle caches as removable Caution findings.
        #[arg(long)]
        include_caches: bool,
        /// Only include RemovePath findings with no files modified more recently than DURATION (e.g. 30d, 7d, 24h).
        #[arg(long, value_parser = detectors::parse_duration)]
        older_than: Option<std::time::Duration>,
    },
    /// Delete detector findings. Dry-run unless --execute is given.
    Clean {
        /// Actually delete. Without it: plan + report only.
        #[arg(long)]
        execute: bool,
        /// Save a fingerprinted dry-run plan for later review (never overwrites).
        #[arg(long, conflicts_with_all = ["execute", "from_plan"])]
        save_plan: Option<PathBuf>,
        /// Report cleanup stages and fingerprint progress to stderr (also with --json).
        #[arg(long)]
        progress: bool,
        /// Use a saved plan without discovering new cleanup targets.
        #[arg(long, conflicts_with_all = ["save_plan", "id", "roots", "no_docker"])]
        from_plan: Option<PathBuf>,
        /// Skip the confirmation prompt (required together with --json --execute).
        #[arg(long)]
        yes: bool,
        /// Machine-readable receipt.
        #[arg(long)]
        json: bool,
        /// Delete permanently instead of moving to Recycle Bin/Trash.
        #[arg(long)]
        permanent: bool,
        /// Safety ceiling: safe, caution, or all (danger still needs --force).
        #[arg(long, default_value = "safe")]
        only: String,
        /// Allow `danger` items (e.g. anything holding live data).
        #[arg(long)]
        force: bool,
        /// Only these detector ids (repeatable, e.g. --id pub-cache).
        #[arg(long)]
        id: Vec<String>,
        /// Extra roots walked for project artifacts (repeatable).
        #[arg(long, num_args = 1..)]
        roots: Vec<PathBuf>,
        /// Skip Docker detection.
        #[arg(long)]
        no_docker: bool,
        /// Drift verification mode for snapshots: `metadata` (fast: path, size, mtime, file ID) or `content` (full SHA-256 byte hash).
        #[arg(long, conflicts_with = "from_plan")]
        verify: Option<String>,
        /// Include lock-verified idle uv & Gradle caches as removable Caution findings (pair with `--only caution`).
        #[arg(long, conflicts_with = "from_plan")]
        include_caches: bool,
        /// Only include RemovePath findings with no files modified more recently than DURATION (e.g. 30d, 7d, 24h).
        #[arg(long, conflicts_with = "from_plan", value_parser = detectors::parse_duration)]
        older_than: Option<std::time::Duration>,
    },
    /// Fast-delete explicit file or directory paths using sweep's parallel engine. Dry-run unless --execute is given.
    Rm {
        /// Paths to delete (files or directories).
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Actually delete. Without it: preview only.
        #[arg(long)]
        execute: bool,
        /// Delete permanently via sweep's parallel fast-delete engine (default: Recycle Bin/Trash).
        #[arg(long)]
        permanent: bool,
        /// Skip pre-delete snapshot/recheck double-walk for maximum speed on disposable directories (protected-path & symlink guardrails still enforced).
        #[arg(long)]
        fast: bool,
        /// Skip the confirmation prompt (required together with --json --execute).
        #[arg(long)]
        yes: bool,
        /// Machine-readable receipt.
        #[arg(long)]
        json: bool,
        /// Report stages and progress to stderr (also with --json).
        #[arg(long)]
        progress: bool,
        /// Drift verification mode for snapshots: `metadata` (fast default) or `content` (full SHA-256).
        #[arg(long, conflicts_with = "fast")]
        verify: Option<String>,
    },
    /// Compare two `sweep scan --json` snapshots (or one snapshot against live disk) to see what grew.
    Diff {
        /// Path to the earlier `sweep scan --json` report.
        before: PathBuf,
        /// Path to the later `sweep scan --json` report (omit when using --live).
        after: Option<PathBuf>,
        /// Scan `before.root` live right now instead of reading a second JSON file.
        #[arg(long, conflicts_with = "after")]
        live: bool,
        /// Max diff entries to show.
        #[arg(long, default_value_t = 20)]
        top: usize,
        /// Hide changes smaller than this magnitude (e.g. 10MB, 500MB).
        #[arg(long, default_value = "10MB", value_parser = parse_size)]
        min_delta: u64,
        /// Machine-readable JSON diff report.
        #[arg(long)]
        json: bool,
    },
    /// Fast parallel search & filter by extension, category, glob, name, size, or age.
    Find {
        /// Root directory to search.
        path: PathBuf,
        /// Filter by comma-separated extensions (e.g. --ext mp4,zip,apk).
        #[arg(long, value_delimiter = ',')]
        ext: Vec<String>,
        /// Built-in file category: video, archive, model, image, audio, installer, disk-image, log.
        #[arg(long)]
        category: Option<String>,
        /// Case-insensitive substring match on file/directory name.
        #[arg(long)]
        name: Option<String>,
        /// Case-insensitive glob match on file/directory name (supports * and ?).
        #[arg(long)]
        glob: Option<String>,
        /// Minimum file size (e.g. 100MB, 1GiB).
        #[arg(long, default_value = "0", value_parser = parse_size)]
        min_size: u64,
        /// Maximum file size (e.g. 10GB).
        #[arg(long, value_parser = parse_size)]
        max_size: Option<u64>,
        /// Only match entries modified older than DURATION (e.g. 30d, 12h).
        #[arg(long, value_parser = detectors::parse_duration)]
        older_than: Option<std::time::Duration>,
        /// Only match entries modified newer than DURATION (e.g. 7d, 24h).
        #[arg(long, value_parser = detectors::parse_duration)]
        newer_than: Option<std::time::Duration>,
        /// Match files only.
        #[arg(long, conflicts_with = "dirs_only")]
        files_only: bool,
        /// Match directories only.
        #[arg(long, conflicts_with = "files_only")]
        dirs_only: bool,
        /// Stay on the same filesystem as PATH.
        #[arg(long)]
        same_fs: bool,
        /// Sort results by: size (default, largest first), mtime (oldest first), or name.
        #[arg(long, default_value = "size")]
        sort: String,
        /// Maximum number of results to display.
        #[arg(long, default_value_t = 50)]
        top: usize,
        /// Machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// WizTree-style disk breakdown by file extension.
    Stats {
        /// Root directory to analyze.
        path: PathBuf,
        /// Top N extensions to display.
        #[arg(long, default_value_t = 25)]
        top: usize,
        /// Hide extensions totaling less than this size.
        #[arg(long, default_value = "1MB", value_parser = parse_size)]
        min_size: u64,
        /// Stay on the same filesystem as PATH.
        #[arg(long)]
        same_fs: bool,
        /// Machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Fast 3-stage duplicate large-file finder (size -> partial hash -> full SHA-256).
    Dupes {
        /// Root directory to scan for duplicates.
        path: PathBuf,
        /// Minimum file size to consider (default 10MB).
        #[arg(long, default_value = "10MB", value_parser = parse_size)]
        min_size: u64,
        /// Maximum duplicate groups to show (ranked by wasted bytes).
        #[arg(long, default_value_t = 25)]
        top: usize,
        /// Stay on the same filesystem as PATH.
        #[arg(long)]
        same_fs: bool,
        /// Machine-readable JSON report.
        #[arg(long)]
        json: bool,
    },
    /// Inspect or explicitly empty the Recycle Bin on selected drives.
    Bin {
        /// Drive letter to inspect or empty (repeatable, e.g. --drive C --drive D).
        #[arg(long, required = true, value_parser = parse_drive)]
        drive: Vec<char>,
        /// Permanently delete the selected drives' Recycle Bin contents.
        #[arg(long)]
        execute: bool,
        /// Skip the confirmation prompt (required with --json --execute).
        #[arg(long)]
        yes: bool,
        /// Machine-readable receipt.
        #[arg(long)]
        json: bool,
    },
}

fn main() {
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("sweep: {e:#}");
            std::process::exit(1);
        }
    }
}

fn run() -> Result<i32> {
    let cli = Cli::parse();
    match cli.command {
        Command::Scan {
            path,
            top,
            min_size,
            min_file,
            same_fs,
            allocated,
            strict,
            json,
        } => {
            let opts = ScanOptions {
                top,
                min_bytes: min_size,
                min_file_bytes: min_file,
                same_filesystem: same_fs,
            };
            let report = scanner::scan_dir_with_allocated(&path, &opts, None, allocated)
                .with_context(|| format!("cannot scan {}", path.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print_scan_human(&report);
            }
            Ok(if strict && !report.complete { 2 } else { 0 })
        }
        Command::Review {
            path,
            top,
            min_size,
            json,
            strict,
            all_detectors,
        } => {
            let opts = ScanOptions {
                // Filter recognized findings after ranking. Keep every
                // eligible entry so recognized paths cannot exhaust a
                // fixed pre-filter cap and hide unknown large paths.
                top: usize::MAX,
                min_bytes: min_size,
                min_file_bytes: min_size,
                same_filesystem: true,
            };
            let report = scanner::scan_dir(&path, &opts, None)
                .with_context(|| format!("cannot review {}", path.display()))?;
            let ctx = build_ctx(&[path], true, false)?;
            let project_ids = [
                "cargo",
                "pycache",
                "pytest-caches",
                "vite-build",
                "angular-build",
                "dotnet-build",
                "flutter-build",
                "nextjs-build",
            ];
            let findings = if all_detectors {
                detectors::scan_all(&ctx)
            } else {
                detectors::scan_selected(&ctx, &project_ids.map(str::to_string))
            };
            let known: Vec<PathBuf> = findings
                .iter()
                .filter_map(|finding| match &finding.action {
                    sweep_core::CleanAction::RemovePath { path } => Some(display_path(path)),
                    _ => None,
                })
                .collect();
            let review: Vec<_> = report
                .entries
                .iter()
                .filter(|entry| entry.depth > 0)
                .filter(|entry| !known.iter().any(|path| entry.path.starts_with(path)))
                .take(top)
                .collect();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema_version": sweep_core::model::SCHEMA_VERSION,
                        "root": report.root,
                        "complete": report.complete,
                        "issues": report.issues,
                        "retry_paths": report.retry_paths,
                        "warnings": report.warnings,
                        "warnings_suppressed": report.warnings_suppressed,
                        "review_only": true,
                        "entries": review,
                    }))?
                );
            } else {
                println!("Large unclassified paths (review only; no deletion action):");
                for entry in review {
                    println!(
                        "  {:>10}  {}",
                        format_bytes(entry.bytes),
                        entry.path.display()
                    );
                }
                if !report.complete {
                    println!(
                        "Scan was partial: {} permission denied, {} vanished, {} other.",
                        report.issues.permission_denied,
                        report.issues.not_found,
                        report.issues.other
                    );
                }
            }
            Ok(if strict && !report.complete { 2 } else { 0 })
        }
        Command::Detectors {
            json,
            roots,
            no_docker,
            include_caches,
            older_than,
        } => {
            let ctx = build_ctx(&roots, no_docker, include_caches)?;
            let mut findings = detectors::scan_all(&ctx);
            if let Some(min_age) = older_than {
                findings = detectors::filter_older_than(findings, min_age);
            }
            let recommendations = recommendations(&findings);
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "schema_version": sweep_core::model::SCHEMA_VERSION,
                        "findings": findings,
                        "total_bytes": findings.iter().map(|f| f.bytes).sum::<u64>(),
                        "recommendations": recommendations.iter().map(|f| serde_json::json!({
                            "path": match &f.action {
                                sweep_core::CleanAction::RemovePath { path } => Some(path),
                                _ => None,
                            },
                            "label": f.label,
                            "bytes": f.bytes,
                            "safety": f.safety,
                            "rebuild_note": rebuild_note(f),
                        })).collect::<Vec<_>>(),
                    }))?
                );
            } else {
                print_findings_human(&findings);
            }
            Ok(0)
        }
        Command::Clean {
            execute,
            save_plan,
            progress,
            from_plan,
            yes,
            json,
            permanent,
            only,
            force,
            id,
            roots,
            no_docker,
            verify,
            include_caches,
            older_than,
        } => {
            let include = Safety::parse_level(&only)
                .with_context(|| format!("--only must be safe, caution or all (got {only})"))?;
            let snapshot_mode = match verify.as_deref().unwrap_or("metadata") {
                "metadata" => sweep_core::snapshot::SnapshotMode::Metadata,
                "content" => sweep_core::snapshot::SnapshotMode::Content,
                other => bail!("--verify must be metadata or content (got {other})"),
            };
            if json && execute && !yes {
                bail!("refusing --execute --json without --yes: agents must opt in explicitly");
            }
            let opts = CleanOptions {
                execute,
                to_trash: !permanent,
                include,
                force_danger: force,
            };
            let cleanup_started = std::time::Instant::now();
            let mut discovery_seconds = 0.0;
            let planning_started;
            let (plan, plan_id) = if let Some(path) = &from_plan {
                planning_started = std::time::Instant::now();
                let saved = sweep_core::saved_plan::SavedPlan::read(path)
                    .with_context(|| format!("cannot load reviewed plan {}", path.display()))?;
                let ids: Vec<_> = saved
                    .plan
                    .items
                    .iter()
                    .map(|item| item.finding.detector_id.clone())
                    .collect();
                validate_ids(&ids)?;
                (saved.plan, Some(saved.plan_id))
            } else {
                validate_ids(&id)?;
                let ctx = build_ctx(&roots, no_docker, include_caches)?;
                let discovery_started = std::time::Instant::now();
                let mut findings = cleanup_stage("Discovering", progress || !json, |_| {
                    detectors::scan_selected(&ctx, &id)
                })?;
                if let Some(min_age) = older_than {
                    findings = detectors::filter_older_than(findings, min_age);
                }
                discovery_seconds = discovery_started.elapsed().as_secs_f64();
                planning_started = std::time::Instant::now();
                let needs_snapshot = execute || save_plan.is_some();
                let plan = if needs_snapshot {
                    cleanup_stage("Fingerprinting preview", progress || !json, |counters| {
                        cleaner::plan_with_mode_and_progress(
                            &findings,
                            &opts,
                            snapshot_mode,
                            Some(counters),
                        )
                    })?
                } else {
                    cleanup_stage("Planning preview", progress || !json, |_| {
                        cleaner::plan_preview(&findings, &opts)
                    })?
                };
                if let Some(path) = &save_plan {
                    let saved = sweep_core::saved_plan::SavedPlan::new(plan)?;
                    saved
                        .write_new(path)
                        .with_context(|| format!("cannot save plan {}", path.display()))?;
                    (saved.plan, Some(saved.plan_id))
                } else {
                    (plan, None)
                }
            };
            let planning_seconds = planning_started.elapsed().as_secs_f64();
            if json {
                let execution_started = std::time::Instant::now();
                let receipt = cleanup_stage(
                    if execute {
                        "Rechecking and cleaning"
                    } else {
                        "Preview"
                    },
                    progress,
                    |counters| {
                        cleaner::execute_with_snapshot_progress(&plan, &opts, None, Some(counters))
                    },
                )?;
                let mut output = serde_json::to_value(&receipt)?;
                output["timings"] = serde_json::json!({
                    "discovery_seconds": discovery_seconds,
                    "planning_seconds": planning_seconds,
                    "execution_seconds": execution_started.elapsed().as_secs_f64(),
                    "total_seconds": cleanup_started.elapsed().as_secs_f64(),
                });
                if let Some(id) = &plan_id {
                    output["plan_id"] = serde_json::json!(id);
                }
                println!("{}", serde_json::to_string_pretty(&output)?);
                return Ok(if receipt.errors.is_empty() { 0 } else { 2 });
            }
            // Human flow: always show the dry-run plan first, confirm, then act.
            let dry = CleanOptions {
                execute: false,
                ..opts
            };
            let preview = cleaner::execute(&plan, &dry);
            print_receipt_human(&preview, &dry);
            if let Some(id) = &plan_id {
                println!("Plan ID: {id}");
            }
            if !execute || preview.removed.is_empty() {
                return Ok(0);
            }
            if !yes && !confirm_human()? {
                println!("Aborted. Nothing deleted.");
                return Ok(0);
            }
            let started = std::time::Instant::now();
            let (tx, rx) = std::sync::mpsc::sync_channel::<cleaner::CleanProgress>(64);
            let printer = std::thread::spawn(move || {
                while let Ok(ev) = rx.recv() {
                    eprintln!(
                        "  [{:>3}/{}] {:>10}  {}{}",
                        ev.done,
                        ev.total,
                        format_bytes(ev.bytes),
                        if ev.ok { "" } else { "FAILED  " },
                        ev.label
                    );
                }
            });
            let receipt = cleanup_stage("Rechecking and cleaning", true, |counters| {
                cleaner::execute_with_snapshot_progress(&plan, &opts, Some(tx), Some(counters))
            })?;
            printer
                .join()
                .map_err(|_| anyhow::anyhow!("cleanup progress thread panicked"))?;
            print_receipt_human(&receipt, &opts);
            eprintln!("Elapsed: {:.1}s", started.elapsed().as_secs_f64());
            Ok(if receipt.errors.is_empty() { 0 } else { 2 })
        }
        Command::Rm {
            paths,
            execute,
            permanent,
            fast,
            yes,
            json,
            progress,
            verify,
        } => run_rm(
            &paths,
            execute,
            permanent,
            fast,
            yes,
            json,
            progress,
            verify.as_deref(),
        ),
        Command::Diff {
            before,
            after,
            live,
            top,
            min_delta,
            json,
        } => run_diff(&before, after.as_deref(), live, top, min_delta, json),
        Command::Find {
            path,
            ext,
            category,
            name,
            glob,
            min_size,
            max_size,
            older_than,
            newer_than,
            files_only,
            dirs_only,
            same_fs,
            sort,
            top,
            json,
        } => {
            let had_ext_flag = !ext.is_empty();
            let mut extensions: Vec<String> = ext
                .into_iter()
                .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                .filter(|e| !e.is_empty())
                .collect();
            if had_ext_flag && extensions.is_empty() {
                bail!("--ext must specify at least one non-empty file extension");
            }
            if let Some(cat) = &category {
                let Some(cat_exts) = sweep_core::search::category_extensions(cat) else {
                    bail!("unknown --category `{cat}` (use: video, archive, model, image, audio, installer, disk-image, log)");
                };
                extensions.extend(cat_exts.iter().map(|s| (*s).to_string()));
            }
            if let Some(max) = max_size {
                if min_size > max {
                    bail!("--min-size cannot exceed --max-size");
                }
            }
            if dirs_only && (min_size > 0 || max_size.is_some()) {
                bail!("--dirs-only cannot be combined with --min-size or --max-size (use `sweep scan` for directory sizes)");
            }
            if let (Some(old), Some(new)) = (older_than, newer_than) {
                if old >= new {
                    bail!("--older-than must be strictly smaller than --newer-than to match a non-empty age range");
                }
            }
            let sort = sweep_core::search::FindSort::parse(&sort)
                .with_context(|| format!("--sort must be size, mtime, or name (got {sort})"))?;
            let opts = sweep_core::search::FindOptions {
                extensions,
                name_contains: name,
                glob,
                min_bytes: min_size,
                max_bytes: max_size,
                older_than,
                newer_than,
                files_only,
                dirs_only,
                same_filesystem: same_fs,
                sort,
                top,
            };
            let report = sweep_core::search::find_entries(&path, &opts)
                .with_context(|| format!("cannot search {}", path.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Found {} matches ({}) under {} (showing {}):",
                    report.matched_total,
                    format_bytes(report.total_bytes),
                    report.root.display(),
                    report.entries.len()
                );
                println!("{:-<64}", "");
                for e in &report.entries {
                    let kind = if e.is_dir { "d" } else { "f" };
                    let size_col = if e.is_dir {
                        "-".to_string()
                    } else {
                        format_bytes(e.bytes)
                    };
                    println!("{:>10}  [{kind}]  {}", size_col, e.path.display());
                }
                if report.skipped_errors > 0 {
                    eprintln!(
                        "Note: skipped {} unreadable entries (permission denied or vanished).",
                        report.skipped_errors
                    );
                }
            }
            Ok(0)
        }
        Command::Stats {
            path,
            top,
            min_size,
            same_fs,
            json,
        } => {
            let report = sweep_core::search::extension_stats(&path, top, min_size, same_fs)
                .with_context(|| format!("cannot compute stats for {}", path.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Extension breakdown for {} ({} across {} files):",
                    report.root.display(),
                    format_bytes(report.total_bytes),
                    report.total_files
                );
                println!("{:-<64}", "");
                for e in &report.extensions {
                    println!(
                        "{:>10}  {:>5.1}%  {:>8} files  {}",
                        format_bytes(e.bytes),
                        e.percent,
                        e.files,
                        e.extension
                    );
                }
                if report.skipped_errors > 0 {
                    eprintln!(
                        "Note: skipped {} unreadable entries (permission denied or vanished).",
                        report.skipped_errors
                    );
                }
            }
            Ok(0)
        }
        Command::Dupes {
            path,
            min_size,
            top,
            same_fs,
            json,
        } => {
            let report = sweep_core::search::find_dupes(&path, min_size, top, same_fs)
                .with_context(|| format!("cannot scan duplicates in {}", path.display()))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                println!(
                    "Duplicate files (>= {}) in {}: {} groups, {} wasted:",
                    format_bytes(report.min_bytes),
                    report.root.display(),
                    report.total_groups,
                    format_bytes(report.total_wasted_bytes)
                );
                println!("{:-<64}", "");
                for g in &report.groups {
                    let short_hash = g.sha256.get(..12).unwrap_or(&g.sha256);
                    println!(
                        "{:>10} wasted ({} × {} copies) [{}]",
                        format_bytes(g.wasted_bytes),
                        format_bytes(g.bytes_each),
                        g.paths.len(),
                        short_hash
                    );
                    for p in &g.paths {
                        println!("    {}", p.display());
                    }
                }
                if report.skipped_errors > 0 {
                    eprintln!(
                        "Note: skipped {} unreadable entries (permission denied or vanished).",
                        report.skipped_errors
                    );
                }
            }
            Ok(0)
        }
        Command::Bin {
            drive,
            execute,
            yes,
            json,
        } => run_bin(&drive, execute, yes, json),
    }
}

/// Keep stdout exclusively for receipts; one update per second avoids per-file I/O.
fn cleanup_stage<T>(
    label: &str,
    enabled: bool,
    work: impl FnOnce(&sweep_core::snapshot::SnapshotProgress) -> T,
) -> Result<T> {
    let counters = sweep_core::snapshot::SnapshotProgress::default();
    if !enabled {
        return Ok(work(&counters));
    }
    let started = std::time::Instant::now();
    eprintln!("{label}...");
    std::thread::scope(|scope| -> Result<T> {
        let (stop, rx) = std::sync::mpsc::channel::<()>();
        let counter_ref = &counters;
        let printer = std::thread::Builder::new()
            .name("sweep-progress".into())
            .spawn_scoped(scope, move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    rx.recv_timeout(std::time::Duration::from_secs(1))
                {
                    let (files, bytes) = counter_ref.counts();
                    eprintln!(
                        "  {label}: {files} files checked, {} read, {:.1}s",
                        format_bytes(bytes),
                        started.elapsed().as_secs_f64()
                    );
                }
            })?;
        let result = work(&counters);
        drop(stop);
        printer
            .join()
            .map_err(|_| anyhow::anyhow!("cleanup progress thread panicked"))?;
        let (files, bytes) = counters.counts();
        eprintln!(
            "  {label}: {files} files checked, {} read in {:.2}s",
            format_bytes(bytes),
            started.elapsed().as_secs_f64()
        );
        Ok(result)
    })
}

#[allow(clippy::too_many_arguments)]
fn run_rm(
    paths: &[PathBuf],
    execute: bool,
    permanent: bool,
    fast: bool,
    yes: bool,
    json: bool,
    progress: bool,
    verify: Option<&str>,
) -> Result<i32> {
    let snapshot_mode = match verify.unwrap_or("metadata") {
        "metadata" => sweep_core::snapshot::SnapshotMode::Metadata,
        "content" => sweep_core::snapshot::SnapshotMode::Content,
        other => bail!("--verify must be metadata or content (got {other})"),
    };
    if json && execute && !yes {
        bail!("refusing --execute --json without --yes: agents must opt in explicitly");
    }
    let opts = CleanOptions {
        execute,
        to_trash: !permanent,
        include: sweep_core::model::IncludeLevel::Caution,
        force_danger: false,
    };
    let total_started = std::time::Instant::now();
    if fast && execute {
        if !json {
            println!(
                "Fast-delete ({}) targets ({}):",
                if permanent {
                    "permanent!"
                } else {
                    "Recycle Bin"
                },
                paths.len()
            );
            for p in paths {
                println!("  - {}", p.display());
            }
            if !yes && !confirm_human()? {
                println!("Aborted. Nothing deleted.");
                return Ok(0);
            }
        }
        let execution_started = std::time::Instant::now();
        let receipt = if progress || !json {
            let (tx, rx) = std::sync::mpsc::sync_channel::<cleaner::CleanProgress>(64);
            let printer = std::thread::spawn(move || {
                while let Ok(ev) = rx.recv() {
                    eprintln!(
                        "  [{:>3}/{}] {:>10}  {}{}",
                        ev.done,
                        ev.total,
                        format_bytes(ev.bytes),
                        if ev.ok { "" } else { "FAILED  " },
                        ev.label
                    );
                }
            });
            let r = cleaner::execute_fast_rm(paths, !permanent, Some(tx));
            printer
                .join()
                .map_err(|_| anyhow::anyhow!("fast-rm progress thread panicked"))?;
            r
        } else {
            cleaner::execute_fast_rm(paths, !permanent, None)
        };
        if json {
            let mut output = serde_json::to_value(&receipt)?;
            output["timings"] = serde_json::json!({
                "planning_seconds": 0.0,
                "execution_seconds": execution_started.elapsed().as_secs_f64(),
                "total_seconds": total_started.elapsed().as_secs_f64(),
            });
            println!("{}", serde_json::to_string_pretty(&output)?);
        } else {
            print_receipt_human(&receipt, &opts);
            eprintln!("Elapsed: {:.2}s", execution_started.elapsed().as_secs_f64());
        }
        return Ok(if receipt.errors.is_empty() { 0 } else { 2 });
    }
    let planning_started = std::time::Instant::now();
    let plan = if execute {
        cleanup_stage("Fingerprinting preview", progress || !json, |counters| {
            cleaner::plan_paths(paths, &opts, Some(snapshot_mode), Some(counters))
        })?
    } else {
        cleanup_stage("Planning preview", progress || !json, |_| {
            cleaner::plan_paths(paths, &opts, None, None)
        })?
    };
    let planning_seconds = planning_started.elapsed().as_secs_f64();
    if json {
        let execution_started = std::time::Instant::now();
        let receipt = cleanup_stage(
            if execute {
                "Rechecking and deleting"
            } else {
                "Preview"
            },
            progress,
            |counters| cleaner::execute_with_snapshot_progress(&plan, &opts, None, Some(counters)),
        )?;
        let mut output = serde_json::to_value(&receipt)?;
        output["timings"] = serde_json::json!({
            "planning_seconds": planning_seconds,
            "execution_seconds": execution_started.elapsed().as_secs_f64(),
            "total_seconds": total_started.elapsed().as_secs_f64(),
        });
        println!("{}", serde_json::to_string_pretty(&output)?);
        return Ok(if receipt.errors.is_empty() { 0 } else { 2 });
    }
    let dry = CleanOptions {
        execute: false,
        ..opts
    };
    let preview = cleaner::execute(&plan, &dry);
    print_receipt_human(&preview, &dry);
    if !execute || preview.removed.is_empty() {
        return Ok(0);
    }
    if !yes && !confirm_human()? {
        println!("Aborted. Nothing deleted.");
        return Ok(0);
    }
    let started = std::time::Instant::now();
    let (tx, rx) = std::sync::mpsc::sync_channel::<cleaner::CleanProgress>(64);
    let printer = std::thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            eprintln!(
                "  [{:>3}/{}] {:>10}  {}{}",
                ev.done,
                ev.total,
                format_bytes(ev.bytes),
                if ev.ok { "" } else { "FAILED  " },
                ev.label
            );
        }
    });
    let receipt = cleanup_stage("Rechecking and deleting", true, |counters| {
        cleaner::execute_with_snapshot_progress(&plan, &opts, Some(tx), Some(counters))
    })?;
    printer
        .join()
        .map_err(|_| anyhow::anyhow!("cleanup progress thread panicked"))?;
    print_receipt_human(&receipt, &opts);
    eprintln!("Elapsed: {:.2}s", started.elapsed().as_secs_f64());
    Ok(if receipt.errors.is_empty() { 0 } else { 2 })
}

fn run_diff(
    before_path: &std::path::Path,
    after_path: Option<&std::path::Path>,
    live: bool,
    top: usize,
    min_delta: u64,
    json: bool,
) -> Result<i32> {
    let before_bytes = std::fs::read(before_path)
        .with_context(|| format!("cannot read before snapshot {}", before_path.display()))?;
    let before: sweep_core::ScanReport = serde_json::from_slice(&before_bytes)
        .with_context(|| format!("invalid scan JSON in {}", before_path.display()))?;
    let after: sweep_core::ScanReport = if live {
        // Match the `before` snapshot's entry cap so unchanged entries below
        // `before`'s cutoff are not falsely reported as Added.
        let opts = ScanOptions {
            top: before.entries.len().max(top),
            min_bytes: min_delta.min(1024 * 1024),
            min_file_bytes: 10 * 1024 * 1024,
            same_filesystem: true,
        };
        let live_report = scanner::scan_dir(&before.root, &opts, None)
            .with_context(|| format!("cannot live-scan {}", before.root.display()))?;
        if !live_report.complete && !json {
            eprintln!(
                "Warning: live scan was partial ({} permission denied, {} vanished); some entries may appear removed.",
                live_report.issues.permission_denied, live_report.issues.not_found
            );
        }
        live_report
    } else if let Some(ap) = after_path {
        let after_bytes = std::fs::read(ap)
            .with_context(|| format!("cannot read after snapshot {}", ap.display()))?;
        let parsed: sweep_core::ScanReport = serde_json::from_slice(&after_bytes)
            .with_context(|| format!("invalid scan JSON in {}", ap.display()))?;
        if parsed.root != before.root {
            bail!(
                "snapshot roots differ ({} vs {}); compare snapshots of the same root",
                before.root.display(),
                parsed.root.display()
            );
        }
        parsed
    } else {
        bail!("provide either AFTER snapshot JSON or --live");
    };
    let report = sweep_core::diff::compare_reports(&before, &after, top, min_delta);
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        let sign = if report.delta_bytes >= 0 { "+" } else { "-" };
        println!(
            "Disk diff on {}: {} → {} ({}{})",
            report.root.display(),
            format_bytes(report.before_total_bytes),
            format_bytes(report.after_total_bytes),
            sign,
            format_bytes(report.delta_bytes.unsigned_abs())
        );
        println!("{:-<64}", "");
        if report.entries.is_empty() {
            println!("No changes at or above {}.", format_bytes(min_delta));
        } else {
            for e in &report.entries {
                let s = if e.delta_bytes >= 0 { "+" } else { "-" };
                let tag = match e.status {
                    sweep_core::diff::DiffStatus::Added => "ADDED  ",
                    sweep_core::diff::DiffStatus::Grew => "GREW   ",
                    sweep_core::diff::DiffStatus::Shrank => "SHRANK ",
                    sweep_core::diff::DiffStatus::Removed => "REMOVED",
                };
                println!(
                    "  {:>10}  [{}]  {}",
                    format!("{s}{}", format_bytes(e.delta_bytes.unsigned_abs())),
                    tag,
                    e.path.display()
                );
            }
        }
    }
    Ok(0)
}

fn parse_drive(value: &str) -> Result<char, String> {
    let letter = value.strip_suffix(':').unwrap_or(value);
    if letter.len() != 1 || !letter.as_bytes()[0].is_ascii_alphabetic() {
        return Err("drive must be a single letter such as C or D".to_string());
    }
    Ok(char::from(letter.as_bytes()[0]).to_ascii_uppercase())
}

fn bin_available(drive: char) -> Option<u64> {
    fs4::statvfs(format!("{drive}:\\"))
        .ok()
        .map(|stats| stats.available_space())
}

fn run_bin(drives: &[char], execute: bool, yes: bool, json: bool) -> Result<i32> {
    if json && execute && !yes {
        bail!("refusing --execute --json without --yes");
    }
    let drives: BTreeSet<char> = drives.iter().copied().collect();
    let mut before = Vec::new();
    for drive in drives {
        let stats = recycle::query(drive)
            .with_context(|| format!("cannot inspect {drive}: Recycle Bin"))?;
        before.push((drive, stats, bin_available(drive)));
    }
    if !json {
        println!("Recycle Bin (permanent deletion requires --execute):");
        for (drive, stats, _) in &before {
            println!(
                "  {drive}:  {} in {} items",
                format_bytes(stats.bytes),
                stats.items
            );
        }
    }
    if execute && !yes && !confirm_human()? {
        println!("Aborted. Recycle Bin unchanged.");
        return Ok(0);
    }
    let mut errors = Vec::new();
    let mut results = Vec::new();
    for (drive, stats, available_before) in before {
        let mut error = None;
        let mut after = None;
        let mut available_after = None;
        if execute {
            if stats.items > 0 {
                if let Err(err) = recycle::empty(drive) {
                    error = Some(err.to_string());
                    errors.push(format!("{drive}: {err}"));
                }
            }
            match recycle::query(drive) {
                Ok(value) => {
                    if error.is_none() && value.items > 0 {
                        let message = format!("{drive}: {} Recycle Bin items remain", value.items);
                        errors.push(message.clone());
                        error = Some(message);
                    }
                    after = Some(value);
                }
                Err(err) => {
                    errors.push(format!("{drive}: cannot verify emptying: {err}"));
                    error = Some(err.to_string());
                }
            }
            available_after = bin_available(drive);
        }
        if !json && execute {
            if let Some(err) = &error {
                println!("  {drive}: FAILED: {err}");
            } else if let Some(remaining) = after {
                println!(
                    "  {drive}: {} items remain; available space {} -> {}",
                    remaining.items,
                    available_before
                        .map(format_bytes)
                        .unwrap_or_else(|| "unknown".to_string()),
                    available_after
                        .map(format_bytes)
                        .unwrap_or_else(|| "unknown".to_string())
                );
            }
        }
        results.push(serde_json::json!({
            "drive": drive,
            "before": stats,
            "after": after,
            "available_before": available_before,
            "available_after": available_after,
            "error": error,
        }));
    }
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "schema_version": sweep_core::model::SCHEMA_VERSION,
                "dry_run": !execute,
                "drives": results,
                "errors": errors,
            }))?
        );
    } else if !execute {
        println!("DRY RUN — nothing emptied. Re-run with --execute to act.");
    }
    Ok(if errors.is_empty() { 0 } else { 2 })
}

/// Human clean flow needs confirmation BEFORE deleting, so it plans first,
/// asks, then executes. The JSON flow stays single-shot for agents.
fn confirm_human() -> Result<bool> {
    print!("Delete as listed above? [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().eq_ignore_ascii_case("y"))
}

fn validate_ids(ids: &[String]) -> Result<()> {
    let detectors = detectors::all_detectors();
    for id in ids {
        if !detectors.iter().any(|d| d.id() == id) {
            bail!("unknown detector --id: {id}");
        }
    }
    Ok(())
}

fn build_ctx(roots: &[PathBuf], no_docker: bool, include_managed_caches: bool) -> Result<Ctx> {
    let mut ctx = Ctx::from_env();
    if !roots.is_empty() {
        // --roots REPLACES the default (current directory); invalid entries
        // fail loudly instead of silently scanning somewhere unexpected.
        let mut kept = Vec::new();
        for root in roots {
            if root.is_dir() {
                kept.push(root.clone());
            } else {
                bail!("--roots entry is not a directory: {}", root.display());
            }
        }
        ctx.project_roots = kept;
    }
    if no_docker {
        ctx.docker_enabled = false;
    }
    ctx.include_managed_caches = include_managed_caches;
    Ok(ctx)
}

fn print_scan_human(report: &sweep_core::ScanReport) {
    println!(
        "{}  {} {} logical bytes in {} files / {} dirs",
        report.root.display(),
        if report.complete {
            "complete:"
        } else {
            "PARTIAL:"
        },
        format_bytes(report.total_bytes),
        report.total_files,
        report.total_dirs
    );
    if !report.complete {
        println!("Some entries could not be read; the measured total is incomplete.");
    }
    if let Some(volume) = &report.volume {
        println!(
            "Volume: {} used / {} total; {} available (filesystem accounting)",
            format_bytes(volume.total_bytes.saturating_sub(volume.free_bytes)),
            format_bytes(volume.total_bytes),
            format_bytes(volume.available_bytes)
        );
    }
    if let Some(allocated) = report.allocated_bytes {
        println!(
            "Allocated file entries: {} (hard links may count more than once)",
            format_bytes(allocated)
        );
    }
    println!("{:-<64}", "");
    for e in &report.entries {
        let kind = if e.is_dir { "d" } else { "f" };
        println!(
            "{:>10}  [{kind}]  {}{}",
            format_bytes(e.bytes),
            "  ".repeat(e.depth.min(8)),
            e.path.display()
        );
    }
    print_warnings(&report.warnings, report.warnings_suppressed);
    if !report.complete {
        println!(
            "Issues: {} permission denied, {} vanished, {} other",
            report.issues.permission_denied, report.issues.not_found, report.issues.other
        );
        for path in report.retry_paths.iter().take(5) {
            println!("  Retry after resolving access: {}", path.display());
        }
    }
}

fn safety_tag(safety: Safety) -> &'static str {
    match safety {
        Safety::Safe => "SAFE  ",
        Safety::Caution => "CAUTION",
        Safety::Danger => "DANGER",
    }
}

fn print_findings_human(findings: &[sweep_core::Finding]) {
    if findings.is_empty() {
        println!("Nothing cleanable found. Your disk is already lean.");
        return;
    }
    let total: u64 = findings.iter().map(|f| f.bytes).sum();
    println!(
        "Detected: {} logical bytes across {} items\n",
        format_bytes(total),
        findings.len()
    );
    let recommended = recommendations(findings);
    if !recommended.is_empty() {
        println!("Review first (regeneration can take time or bandwidth):");
        for finding in recommended.iter().take(5) {
            println!(
                "  {:>10}  [{}]  {} — {}",
                format_bytes(finding.bytes),
                safety_tag(finding.safety),
                finding.label,
                rebuild_note(finding)
            );
        }
        println!();
    }
    for f in findings {
        println!(
            "{:>10}  [{}]  {}",
            format_bytes(f.bytes),
            safety_tag(f.safety),
            f.label
        );
        if let sweep_core::CleanAction::RemovePath { path } = &f.action {
            println!("             {}", display_path(path).display());
        }
        println!(
            "             {} ({})",
            f.detail.lines().next().unwrap_or(""),
            f.detector_id
        );
    }
    println!("\nRun `sweep clean` for a dry-run plan, `sweep clean --execute` to act.");
}

fn recommendations(findings: &[sweep_core::Finding]) -> Vec<&sweep_core::Finding> {
    let mut candidates: Vec<_> = findings
        .iter()
        .filter(|finding| matches!(finding.action, sweep_core::CleanAction::RemovePath { .. }))
        .filter(|finding| finding.safety != Safety::Danger)
        .collect();
    candidates.sort_by(|a, b| a.safety.cmp(&b.safety).then(b.bytes.cmp(&a.bytes)));
    candidates.truncate(10);
    candidates
}

fn rebuild_note(finding: &sweep_core::Finding) -> &'static str {
    match finding.detector_id.as_str() {
        "cargo" | "flutter-build" | "dotnet-build" | "gradle" => {
            "project builds may need to run again"
        }
        "js-caches" | "pip-cache" | "pub-cache" | "go-cache" | "nextjs-build" => {
            "packages or generated assets may need downloading or rebuilding"
        }
        "browser-cache" => "browser may download or recreate this data",
        "agent-artifacts" => "old task output or history may be useful",
        _ => "regeneration may take time or bandwidth",
    }
}

fn print_receipt_human(receipt: &sweep_core::CleanReceipt, opts: &CleanOptions) {
    if receipt.dry_run {
        println!(
            "DRY RUN — nothing deleted. Re-run with --execute to act (default destination: {}).\n",
            if opts.to_trash {
                "Recycle Bin"
            } else {
                "permanent!"
            }
        );
    }
    if !receipt.removed.is_empty() {
        println!(
            "{} {} in logical file sizes ({}):",
            if receipt.dry_run {
                "Would remove"
            } else {
                "Removed"
            },
            format_bytes(receipt.freed_bytes),
            receipt.removed.len()
        );
        for r in &receipt.removed {
            println!(
                "  {:>10}  [{}]  [{}]  {}",
                format_bytes(r.bytes),
                r.via,
                safety_tag(r.safety),
                display_path(&r.path).display()
            );
        }
    }
    if !receipt.skipped.is_empty() {
        println!("\nSkipped:");
        for s in &receipt.skipped {
            println!(
                "  - [{}] {}: {}",
                safety_tag(s.safety),
                s.label,
                s.reason.lines().next().unwrap_or("")
            );
        }
    }
    if !receipt.errors.is_empty() {
        println!("\nErrors:");
        for e in &receipt.errors {
            println!("  ! {e}");
        }
    }
    for change in &receipt.space_changes {
        if let Some(after) = change.available_after {
            let delta = i128::from(after) - i128::from(change.available_before);
            println!(
                "Available on {}: {} → {} ({:+} bytes; other activity may affect this)",
                display_path(&change.volume_root).display(),
                format_bytes(change.available_before),
                format_bytes(after),
                delta
            );
        } else {
            println!(
                "Available-space check failed after cleanup on {}",
                display_path(&change.volume_root).display()
            );
        }
    }
    if receipt.removed.is_empty() && receipt.skipped.is_empty() && receipt.errors.is_empty() {
        println!("Nothing to do.");
    }
}

fn print_warnings(warnings: &[String], suppressed: usize) {
    if warnings.is_empty() && suppressed == 0 {
        return;
    }
    println!(
        "\nWarnings ({} shown, {} suppressed):",
        warnings.len(),
        suppressed
    );
    for w in warnings.iter().take(5) {
        println!("  ! {w}");
    }
}
