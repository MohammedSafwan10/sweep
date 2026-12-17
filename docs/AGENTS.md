# AGENTS.md — driving `sweep` from a coding agent

This is the machine contract (`schema_version: 1`). Human overview: `README.md`, safety model: `docs/SAFETY.md`.

## Rules (non-negotiable)

1. **Read-only first.** Always run `scan` / `find` / `stats` / `dupes` / `diff` / `detectors` and show the human exact paths, sizes, and safety labels before anything destructive.
2. **Dry-run by default.** `clean`, `rm`, and `bin` delete nothing without `--execute`. `--execute --json` **always** requires `--yes` — never pass `--yes` without explicit human approval for that exact scope.
3. **Never pass `--permanent`, `--fast`, `--force`, or `bin --execute`** without explicit human approval in this session.
4. **Pin `schema_version == 1`.** Stop and report if `schema_version` changes.
5. **Always pass `--json` and parse stdout.** Never screen-scrape human output. Add `--progress` for 1-second stderr progress updates while keeping stdout pure JSON.
6. **Scope deletes deliberately.** Prefer `--id <detector>` (unknown IDs exit 1), `--older-than <DURATION>` for stale artifacts, and `--save-plan` / `--from-plan` for reviewed multi-step runs.

## Commands (v0.8.0)

```sh
# Read-only disk intelligence
sweep scan <PATH> [--top 30] [--min-size 1MB] [--min-file 10MB] [--same-fs] [--allocated] [--strict] [--json]
sweep find <PATH> [--ext mp4,zip] [--category video|archive|model|image|audio|installer|disk-image|log]
                  [--glob "*.log"] [--name TEXT] [--min-size 0] [--max-size 10GB]
                  [--older-than 30d] [--newer-than 7d] [--files-only|--dirs-only]
                  [--same-fs] [--sort size|mtime|name] [--top 50] [--json]
sweep stats <PATH> [--top 25] [--min-size 1MB] [--same-fs] [--json]
sweep dupes <PATH> [--min-size 10MB] [--top 25] [--same-fs] [--json]
sweep diff <BEFORE.json> [<AFTER.json> | --live] [--top 20] [--min-delta 10MB] [--json]
sweep review <PATH> [--top 20] [--min-size 500MB] [--all-detectors] [--strict] [--json]
sweep detectors [--roots DIR...] [--include-caches] [--older-than 30d] [--no-docker] [--json]

# Destructive (dry-run unless --execute; trash unless --permanent)
sweep clean [--id ID...] [--only safe|caution|all] [--include-caches] [--older-than 30d]
            [--force] [--permanent] [--verify metadata|content]
            [--execute] [--yes] [--json] [--roots DIR...] [--no-docker]
            [--save-plan FILE | --from-plan FILE] [--progress]
sweep rm <PATH>... [--permanent] [--fast] [--verify metadata|content]
                   [--execute] [--yes] [--progress] [--json]
sweep bin --drive C [--drive D...] [--execute] [--yes] [--json]   # Windows
```

## Key Flags for Agents

- `--verify metadata|content`: Default is `metadata` (fast single-syscall path + size + mtime + volume/file-ID fingerprint, zero content reads). Use `content` for full SHA-256 byte verification.
- `--include-caches`: Unlocks lock-verified idle `uv` and `Gradle` caches (including newest Gradle `transforms/`) as `Caution` `remove_path` findings (pair with `--only caution`). Refuses deletion if a lock is acquired before execution.
- `--older-than <DURATION>`: Keeps only `remove_path` findings where **every** descendant is older than e.g. `30d`, `7d`, `24h`, `2w`. Fails closed on links/errors.
- `rm --fast`: Skips pre-delete snapshot+recheck double-walk on disposable directories for maximum parallel NTFS `POSIX_SEMANTICS` delete speed, while still enforcing protected-path and TOCTOU ancestor/symlink guardrails.
- `diff`: Compares two `scan --json` reports (or one report against `--live` disk) to rank what grew (`added`, `grew`, `shrank`, `removed`).

## Exit Codes

| Code | Meaning |
| --- | --- |
| `0` | Success (including empty findings and dry runs) |
| `1` | Fatal error: unreadable root, invalid flag/category/duration, unknown `--id`, `--execute --json` without `--yes` |
| `2` | CLI usage error OR partial scan (`--strict`) OR cleanup finished with per-item `errors[]` (check `removed[]` + `errors[]`) |

## JSON Contracts (`schema_version: 1`)

- **`scan --json`:** `{schema_version, root, complete, volume, total_bytes, allocated_bytes, total_files, total_dirs, warnings, issues, retry_paths, entries[]}`
- **`find --json`:** `{schema_version, root, matched_total, total_bytes, entries: [{path, bytes, is_dir, modified_unix_secs}]}`
- **`stats --json`:** `{schema_version, root, total_bytes, total_files, extensions: [{extension, bytes, files, percent}]}`
- **`dupes --json`:** `{schema_version, root, min_bytes, total_groups, total_wasted_bytes, groups: [{sha256, bytes_each, wasted_bytes, paths[]}]}`
- **`diff --json`:** `{schema_version, root, before_total_bytes, after_total_bytes, delta_bytes, entries: [{path, before_bytes, after_bytes, delta_bytes, status, is_dir}]}`
- **`detectors --json`:** `{schema_version, findings[], total_bytes, recommendations[]}`
- **`clean --json` / `rm --json`:** `{schema_version, dry_run, freed_bytes, removed[], skipped[], errors[], space_changes[], execution_timings, timings, plan_id?}`

## Recommended Agent Flow

```sh
# 1. Diagnose what's big or growing
sweep scan D:\Dev --top 20 --json
sweep stats D:\Dev --top 15 --json
sweep find D:\Dev --category video --min-size 100MB --json
sweep dupes D:\Dev --min-size 50MB --json

# 2. Preview & save a reviewed cleanup plan
sweep clean --roots D:\Dev --only caution --include-caches --older-than 30d --save-plan plan.json --json

# 3. Show exact paths & totals to human, then execute ONLY after approval
sweep clean --from-plan plan.json --execute --yes --json
```
