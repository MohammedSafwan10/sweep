# Sweep

**Agent-first disk intelligence & ultra-fast cleanup CLI. Built in Rust.**

![CI](https://github.com/MohammedSafwan10/sweep/actions/workflows/ci.yml/badge.svg)
![License: MIT](https://img.shields.io/badge/license-MIT-green)

Old builds, package caches, AI model hubs, and forgotten `node_modules` eat developer SSDs fast.
Sweep gives **coding agents** and developers a single zero-dependency Rust binary to **scan, search, break down extensions, find duplicates, diff disk bloat, detect 24 ecosystems, and fast-delete safely** — with structured `--json` (`schema_version: 1`) on every command.

**Scan → search/review → approve → clean → verify.** Cleanup is a **dry run by default** unless `--execute` is passed, and moves items to the Recycle Bin / system trash unless `--permanent` is explicitly requested.

### Demo: 31.43 GB cleanup — PowerShell 7 vs Sweep

![Animated cleanup comparison between PowerShell 7 and Sweep](docs/assets/sweep-demo.gif)

[Open the 40-second video](https://github.com/MohammedSafwan10/sweep/blob/main/docs/assets/sweep-demo.mp4)

## Measured Speed (v0.7.0+ Parallel NTFS `POSIX_SEMANTICS`)

Head-to-head on Windows 11 NVMe (**5,000 nested files / 20 MB tree**):

| Command | Wall-Clock Time | vs `cmd rmdir` |
| --- | ---: | ---: |
| **`sweep rm --permanent --fast`** | **347 ms** | **5.1× faster** |
| **`sweep rm --permanent`** *(default `--verify metadata`)* | **844 ms** | **2.1× faster** *(includes full snapshot + drift recheck)* |
| **`sweep rm --permanent --verify content`** *(full SHA-256)* | **1,087 ms** | **1.6× faster** |
| PowerShell `Remove-Item -Recurse -Force` | 1,530 ms | 1.16× |
| `cmd /c rmdir /s /q` | 1,769 ms | 1.0× baseline |

## Install

Download the latest binary (`sweep.exe`, `sweep-linux-x86_64`, or `sweep-macos-aarch64`) from [Releases](https://github.com/MohammedSafwan10/sweep/releases/latest), place it on your `PATH`, and run `sweep --version`. No installer, no daemon, no MCP server required.

Or build from source (Rust 1.88+):

```sh
cargo install --git https://github.com/MohammedSafwan10/sweep
```

## Give it to your coding agent

Point your agent to [docs/AGENTS.md](docs/AGENTS.md) or paste:

```text
Use Sweep for disk audits, bloat search, and developer-cache cleanup.
Read docs/AGENTS.md for the command/JSON contract. Always pass --json and check schema_version == 1.
Start with read-only commands (scan, find, stats, dupes, diff, detectors, review).
Show exact paths, safety labels, and rebuild costs before requesting human approval.
Never pass --execute --yes, --permanent, --fast, --force, or bin --execute without explicit approval.
```

## Commands

```sh
# Disk intelligence (100% read-only)
sweep scan <PATH> [--top 30] [--min-size 1MB] [--allocated] [--strict] [--json]
sweep find <PATH> [--ext mp4,zip] [--category video|archive|model|image|audio|installer|disk-image|log]
                  [--glob "*.log"] [--name TEXT] [--min-size 100MB] [--max-size 10GB]
                  [--older-than 30d] [--newer-than 7d] [--files-only|--dirs-only] [--sort size|mtime|name] [--json]
sweep stats <PATH> [--top 25] [--min-size 1MB] [--json]              # WizTree-style extension breakdown
sweep dupes <PATH> [--min-size 10MB] [--top 25] [--json]            # 3-stage duplicate large-file finder
sweep diff <BEFORE.json> [<AFTER.json> | --live] [--min-delta 10MB] [--json]
sweep review <PATH> [--top 20] [--min-size 500MB] [--all-detectors] [--json]
sweep detectors [--roots DIR...] [--include-caches] [--older-than 30d] [--no-docker] [--json]

# Safe cleanup (dry-run by default; Recycle Bin by default)
sweep clean [--id ID...] [--only safe|caution|all] [--include-caches] [--older-than 30d]
            [--roots DIR...] [--save-plan FILE | --from-plan FILE] [--verify metadata|content]
            [--permanent] [--execute] [--yes] [--progress] [--json]
sweep rm <PATH>... [--permanent] [--fast] [--verify metadata|content] [--execute] [--yes] [--json]
sweep bin --drive C [--drive D...] [--execute] [--yes] [--json]     # Windows Recycle Bin
```

## What it detects (24 Detectors)

| Ecosystem | Examples |
| --- | --- |
| **Rust** | Cargo registry downloads and project `target/` |
| **JavaScript / TypeScript** | npm `_cacache`, pnpm store, Yarn cache, `node_modules`, Next.js `.next`, Vite, Angular |
| **Flutter / Dart** | `build/`, `.dart_tool/`, `pub-cache` |
| **Python** | pip cache, `uv` cache (lock-verified `--include-caches`), source-backed `__pycache__`, pytest/ruff/mypy |
| **Go** | `GOCACHE`, `GOMODCACHE` |
| **Android / JVM / .NET** | Android SDK/NDK, Gradle caches & `transforms/` (lock-verified `--include-caches`), Maven `~/.m2`, `.NET` `bin/`/`obj/` |
| **AI / ML & Coding Agents** | HuggingFace Hub, PyTorch, Whisper, Ollama (`Manual`), LM Studio (`Manual`), Codex old releases & images, agent artifacts |
| **Creative / VMs / System** | Adobe Media Cache, Android AVDs (`Manual`), WSL2 `ext4.vhdx` (`Manual`), Windows CrashDumps, NVIDIA `DXCache`/`GLCache`, Delivery Optimization, Scoop, Conda, Xcode DerivedData, Docker disks, browser caches, stale temp, Windows Update |

## Safety Contract

- **Dry-run & Recycle Bin by default.** Nothing is deleted without `--execute`; permanent deletion requires `--permanent`.
- **Fail-closed snapshots:** `--save-plan` and `--execute` verify trees with fast single-syscall `--verify metadata` (path, type, size, timestamps, read-only, volume + file index/inode) by default, or full SHA-256 byte hashing with `--verify content`. Changed targets are refused intact.
- **No symlink/junction traversal:** Links and Windows reparse points are never followed; protected system & user profile roots (`C:\Windows`, `System32`, `Program Files`, `/etc`, `/usr`, `/private/etc`, home, `Desktop`/`Documents`/`AppData`) are refused by `sweep rm`.
- **Lock-aware managed caches:** `--include-caches` only unlocks `uv` and `Gradle` caches when locks are provably free, re-checking immediately before deletion.
- **Zero telemetry / zero network:** 100% local, auditable Rust.

Details: [docs/SAFETY.md](docs/SAFETY.md) · Agent Contract: [docs/AGENTS.md](docs/AGENTS.md) · Changelog: [CHANGELOG.md](CHANGELOG.md)

## License

MIT — [LICENSE-MIT](LICENSE-MIT).
