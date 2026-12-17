# Changelog

## v0.8.0 — 2026-12-17

- **New `sweep find <PATH>` parallel search & filter:** Search across drives/folders by `--ext`, built-in `--category` (`video`, `archive`, `model`, `image`, `audio`, `installer`, `disk-image`, `log`), `--glob`, `--name`, `--min-size`/`--max-size`, `--older-than`/`--newer-than`, `--files-only`/`--dirs-only`, `--sort size|mtime|name`, and `--json`.
- **New `sweep stats <PATH>` (WizTree-style extension breakdown):** Parallel thread-local aggregation ranking file extensions by total bytes, file count, and disk percentage (`--json` ready).
- **New `sweep dupes <PATH>` (3-stage fast duplicate large-file finder):** Size-bucket → parallel first+last 64 KiB partial SHA-256 → full SHA-256 only on collisions, ranked by wasted bytes.
- **3 New High-Value Detectors:**
  - `system-caches`: Windows CrashDumps, NVIDIA `DXCache` / `GLCache`, and Windows Delivery Optimization cache (`Manual`).
  - `creative-caches`: Adobe Media Cache (`Safe`), Android AVD Emulators (`Manual`), and WSL2 distro virtual disks `ext4.vhdx` (`Manual`).
  - `extra-pkg-caches`: Maven `~/.m2/repository`, Conda/Mamba `pkgs`, Scoop download cache, and macOS Xcode `DerivedData`.

## v0.7.0 — 2026-12-17

- **Single-syscall Windows snapshot probes (`probe_handle`):** Combined `file.metadata()` and `identity()` into a single `GetFileInformationByHandle` call per file/directory with version-stable binary metadata digests (no `DefaultHasher` on `SystemTime`).
- **Ultra-fast disposable deletion (`sweep rm --fast`):** Opt-in `--fast` flag skips the double-walk snapshot+recheck on disposable directories while keeping all protected-path guardrails, TOCTOU ancestor/symlink re-checks, progress reporting, and parallel NTFS `POSIX_SEMANTICS` deletion.
- **New `ai-caches` detector:** Detects HuggingFace Hub (`HF_HUB_CACHE` / `HF_HOME`), PyTorch (`TORCH_HOME`), Whisper, Ollama (`Manual`), LM Studio (`Manual`), Codex old standalone releases (keeping newest non-empty release), and Codex generated images (`Manual`).
- **Stale project filter (`--older-than <DURATION>`):** Filter `sweep clean` and `sweep detectors` to only targets with no files modified more recently than e.g. `30d`, `7d`, `24h`, or `2w` (parallelized with `rayon`, fail-closed on links and errors, Windows long-path safe).
- **Disk bloat tracker (`sweep diff`):** Compare two `sweep scan --json` snapshots (or one snapshot against `--live` disk) to pinpoint exactly which directories grew or shrank (`--json` ready for AI agents).
- **Cross-platform Release CI (`.github/workflows/release.yml`):** Automated Windows x64, Linux x64, and macOS arm64 builds + `SHA256SUMS.txt` on `v*` tags.

## v0.6.0 — 2026-12-17

- **Parallel Windows NTFS Fast-Delete (`POSIX_SEMANTICS`):** Permanent directory and file deletion on Windows 10/11 now uses `FileDispositionInfoEx` (`FILE_DISPOSITION_FLAG_DELETE | FILE_DISPOSITION_FLAG_POSIX_SEMANTICS | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE`) across parallel rayon workers, deleting read-only files in a single syscall with immediate directory-entry unlinking, zero-syscall `WIN32_FIND_DATAW` entry metadata, proper Windows directory-symlink handling, and automatic per-tree fallback on non-NTFS volumes.
- **New `sweep rm <PATH>...` fast-delete command:** Delete arbitrary huge directories (like old `node_modules` or build archives) using `sweep`'s parallel fast-delete engine while keeping dry-run by default, confirmation prompts, snapshot drift verification, and strict protected-path guardrails (refusing drive roots, OS directories like `C:\Windows`/`System32`/`Program Files`, the user's home directory, and top-level personal/AppData folders).
- **Auto-clean idle `uv` & `Gradle` caches (`--include-caches`):** `sweep clean --include-caches --only caution` unlocks lock-verified idle `uv` caches and `Gradle` caches (older wrapper dists, older version caches, `modules-2`, and the newest Gradle version's regenerable `transforms/` directory) as removable `Caution` findings, re-verifying locks immediately before deletion and failing closed if a `uv` or Gradle daemon holds a lock.
- **Faster zero-syscall snapshot inventory:** Snapshot traversal on Windows reuses `DirEntry::metadata()` directly and pushes leaf files inline without per-file heap allocations or rayon task dispatch.

## v0.5.2 — 2026-12-03

- **Blazing-fast metadata snapshots by default (`--verify metadata`):** Saved plans (`--save-plan`) and executions (`--execute`) now default to parallel metadata fingerprinting (`relative path`, `entry type`, `size`, `mtime`/`ctime`, `readonly`, and `volume + file index/inode`) without reading gigabytes of cache file contents — cutting 70+ GiB plan/recheck times from minutes to seconds while still catching added, removed, renamed, resized, modified, or replaced entries and refusing links/reparse points.
- **Opt-in full byte hashing (`--verify content`):** Full SHA-256 content verification remains available via `--verify content`, and `--from-plan` always rechecks using the exact mode recorded in the saved plan (covered by `plan_id` checksum).
- **Parallel directory inventory & larger read buffer:** Snapshot directory traversal now runs in parallel across the shared rayon pool (up to 16 workers) with deterministic sorted path folding, and content mode uses a 256 KiB read buffer.

## v0.5.1 — 2026-11-25

- Plain dry-run previews (`sweep clean` without `--execute` or `--save-plan`) skip snapshot hashing completely.
- Respects `PNPM_HOME` / `PNPM_STORE_DIR` environment variables in pnpm cache detection.

## v0.5.0 — 2026-10-26

- Full-content fingerprints now use a shared pool of at most eight workers,
  deterministic per-entry SHA-256 digests, streamed reads, and fewer metadata/
  identity opens. Windows identity probes request metadata access rather than
  content access. Files are checked through their read handles and reopened names;
  directories are revalidated after the full content pass.
- Cleanup prints stage/fingerprint progress for humans; `--progress` enables stderr
  progress alongside JSON. Clean JSON adds stage timings and executed receipts add
  separate recheck/deletion worker timings.
- Saved-plan schema is now **2**. v0.4.0 plans must be recreated and reviewed; they
  cannot silently execute with the new fingerprint format. Receipt schema stays 1.
- Added deterministic-worker, progress, changed-file, and old-plan regressions,
  plus a read-only profiling example and local performance methodology.

## v0.4.0 — 2026-10-23

- `clean --save-plan FILE` writes a checksummed, fingerprinted preview without
  overwriting an existing file. `clean --from-plan FILE` reuses only its reviewed
  targets, without detector rediscovery. CLI receipts echo the saved `plan_id`.
- All cleanup plans now snapshot full file contents, entry metadata, and filesystem
  identities before review. Each target is rechecked immediately before deletion;
  changed or unreadable targets are refused whole, including after interactive
  confirmation. Other unchanged targets can proceed. This is not an atomic
  filesystem transaction; stop writers before cleaning.
- Saved-plan execution preserves deletion-mode and safety gates. Plans inside
  deletion targets, malformed/checksum-modified plans, and plans missing snapshots
  are refused. Plan files are trusted local input, not signed authorization tokens.
- Full-content validation adds I/O. The published v0.3.1 demo/benchmark predates it.

## v0.3.1 — 2026-09-26

- npm cleanup now removes only the regenerable `_cacache` download store. Running tools installed under `_npx` remain available; moving the whole npm cache could fail on Windows while those tools were active.

## v0.3.0 — 2026-09-26

- Scans now flag incomplete traversal, group access errors, show retry paths, and offer `--strict`. `--allocated` reports file allocation separately from logical sizes and drive capacity.
- Added read-only `review` for large paths outside known project artifact findings. Project detectors are the default for responsive reviews; `--all-detectors` includes global caches.
- Detector output ranks known cleanup candidates and notes rebuild costs. Executed clean receipts record available space before and after on affected volumes.
- Added `bin` on Windows: named drives, dry-run by default, explicit confirmation for permanent Recycle Bin emptying. `clean` never empties the bin automatically.
- Gradle version caches and distributions are now manual-only findings because version order cannot prove an active daemon has released them.

The new JSON fields are additive; `schema_version` remains 1. `review` and `bin` have their own JSON reports. Physical free-space changes can differ from logical byte counts, especially for hard links, sparse files, and Recycle Bin moves.

## v0.2.0 — 2026-09-15

- Parallel one-pass deletion, live cleanup progress, expanded detectors, and lock-aware uv cache reporting.
