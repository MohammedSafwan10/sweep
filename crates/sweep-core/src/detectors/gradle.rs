//! Gradle: stale wrapper distributions + stale version caches.
//!
//! Keeps the newest wrapper dist and newest version cache. Older versions
//! are reported for manual review: version order does not prove a cache is
//! idle (a build may still be using an older Gradle daemon).

use super::{dir_finding, Ctx, Detector};
use crate::model::{CleanAction, Finding, Safety};
use fs4::fs_std::FileExt;
use std::path::Path;

pub struct GradleDetector;

impl Detector for GradleDetector {
    fn id(&self) -> &'static str {
        "gradle"
    }
    fn label(&self) -> &'static str {
        "Gradle wrappers + caches"
    }

    fn scan(&self, ctx: &Ctx) -> Vec<Finding> {
        let mut out = Vec::new();
        let dists = ctx.gradle_home.join("wrapper").join("dists");
        let versions = read_dir_names(&dists);
        let newest_dist = versions
            .iter()
            .filter_map(|n| parse_dist_version(n).map(|v| (v, n)))
            .max();
        for name in &versions {
            let is_newest = newest_dist
                .as_ref()
                .is_some_and(|(v, _)| Some(*v) == parse_dist_version(name));
            if is_newest {
                continue;
            }
            // Only flag real `gradle-<version>-<dist>` dirs; anything else
            // (custom dists, markers) is left alone.
            if parse_dist_version(name).is_none() {
                continue;
            }
            if let Some(f) = gradle_finding(
                self.id(),
                format!("gradle wrapper dist ({name})"),
                &dists.join(name),
                "Older Gradle distribution; an active build may still use it.",
                ctx.include_managed_caches,
            ) {
                out.push(f);
            }
        }

        let caches = ctx.gradle_home.join("caches");
        let cache_versions: Vec<String> = read_dir_names(&caches)
            .into_iter()
            .filter(|n| parse_simple_version(n).is_some())
            .collect();
        let newest_cache = cache_versions
            .iter()
            .filter_map(|n| parse_simple_version(n).map(|v| (v, n)))
            .max();
        for name in &cache_versions {
            if newest_cache.as_ref().is_some_and(|(_, n)| *n == name) {
                // For the newest Gradle version, also surface its regenerable
                // `transforms` cache when `--include-caches` is enabled (often 10+ GiB).
                if ctx.include_managed_caches {
                    let transforms = caches.join(name).join("transforms");
                    if let Some(f) = gradle_finding(
                        self.id(),
                        format!("gradle transforms cache ({name})"),
                        &transforms,
                        "Gradle artifact transforms cache; regenerated automatically on next build.",
                        true,
                    ) {
                        out.push(f);
                    }
                }
                continue;
            }
            if let Some(f) = gradle_finding(
                self.id(),
                format!("gradle version cache ({name})"),
                &caches.join(name),
                "Older Gradle version cache; an active daemon may still use it.",
                ctx.include_managed_caches,
            ) {
                out.push(f);
            }
        }
        // Shared dependency cache may be in use and is expensive to restore.
        if let Some(f) = gradle_finding(
            self.id(),
            "gradle dependency cache (modules-2)".to_string(),
            &caches.join("modules-2"),
            "Shared dependency artifacts may be in use. Clearing forces a full re-download.",
            ctx.include_managed_caches,
        ) {
            out.push(f);
        }
        out
    }
}

fn gradle_finding(
    id: &'static str,
    label: String,
    path: &Path,
    detail: &str,
    include_managed_caches: bool,
) -> Option<Finding> {
    let mut finding = dir_finding(id, label, path, Safety::Caution, detail)?;
    let lock_state = if include_managed_caches {
        cache_in_use(path)
    } else {
        None
    };
    if include_managed_caches && lock_state == Some(false) {
        finding.detail = format!("{detail} (lock verified free; enabled via --include-caches)");
        return Some(finding);
    }
    let locked_note = match (include_managed_caches, lock_state) {
        (true, Some(true)) => "A Gradle daemon currently holds a lock here. ",
        (true, None) => "Could not verify Gradle lock state here. ",
        _ => "",
    };
    finding.action = CleanAction::Manual {
        instructions: format!(
            "{locked_note}Stop Gradle builds and daemons (`gradlew --stop`), verify no project needs this cache, then re-run with `--include-caches --only caution` or remove only {}.",
            path.display()
        ),
    };
    Some(finding)
}

/// Probe Gradle lock files (`*.lock`, `*.lck`) up to 2 levels deep inside `dir`.
/// Returns `Some(true)` if any lock is held (or sharing-violated), `Some(false)`
/// if all found locks are free (or none exist), and `None` if any directory or
/// entry cannot be safely inspected (fail-closed).
pub(crate) fn cache_in_use(dir: &Path) -> Option<bool> {
    if !dir.is_dir() || crate::scanner::is_link_or_reparse(dir) {
        return Some(false);
    }
    let mut queue = vec![(dir.to_path_buf(), 0usize)];
    while let Some((cur, depth)) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(&cur) else {
            return None;
        };
        for entry in entries {
            let Ok(entry) = entry else {
                return None;
            };
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                return None;
            };
            if ft.is_symlink() || crate::scanner::is_link_or_reparse(&path) {
                continue;
            }
            if ft.is_dir() {
                if depth < 2 {
                    // Skip massive content-only subdirs where Gradle never stores lock files.
                    let skip_content = entry.file_name().to_str().is_some_and(|n| {
                        n.eq_ignore_ascii_case("files-2.1") || n.eq_ignore_ascii_case("transformed")
                    });
                    if !skip_content {
                        queue.push((path, depth + 1));
                    }
                }
            } else if ft.is_file() {
                let is_lock = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| {
                        ext.eq_ignore_ascii_case("lock") || ext.eq_ignore_ascii_case("lck")
                    });
                if is_lock {
                    match std::fs::OpenOptions::new()
                        .read(true)
                        .write(true)
                        .open(&path)
                    {
                        Ok(file) => match file.try_lock_exclusive() {
                            Ok(true) => {
                                let _ = fs4::fs_std::FileExt::unlock(&file);
                            }
                            Ok(false) => return Some(true),
                            Err(_) => return Some(true),
                        },
                        // On Windows, a sharing violation when opening a lock
                        // file means another process holds it exclusively.
                        Err(_) => return Some(true),
                    }
                }
            }
        }
    }
    Some(false)
}

/// `gradle-8.13-all` -> (8, 13, 0). Accepts `-bin`/`-all` suffixes.
fn parse_dist_version(name: &str) -> Option<(u64, u64, u64)> {
    let rest = name.strip_prefix("gradle-")?;
    let version = rest
        .strip_suffix("-bin")
        .or_else(|| rest.strip_suffix("-all"))?;
    parse_simple_version(version)
}

fn parse_simple_version(s: &str) -> Option<(u64, u64, u64)> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let mut parts = s.split('.');
    let major: u64 = parts.next()?.parse().ok()?;
    let minor: u64 = parts.next().unwrap_or("0").parse().ok()?;
    let patch: u64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

fn read_dir_names(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        // Lossy, not loss-less filtering: unparseable names fail version
        // parsing below and are skipped — never silently corrupting the
        // "newest" calculation by vanishing.
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::{Ctx, Detector};
    use std::fs;

    fn write_sized(path: &std::path::Path, n: usize) {
        fs::write(path, vec![0u8; n]).unwrap();
    }

    #[test]
    fn keeps_newest_dist_only() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(tmp.path());
        for (dist, size) in [("gradle-8.11.1-all", 10), ("gradle-9.3.1-all", 20)] {
            let d = ctx.gradle_home.join("wrapper").join("dists").join(dist);
            fs::create_dir_all(&d).unwrap();
            write_sized(&d.join("f"), size);
        }
        // A non-gradle dir must never be flagged.
        let other = ctx
            .gradle_home
            .join("wrapper")
            .join("dists")
            .join("custom-distro");
        fs::create_dir_all(&other).unwrap();
        write_sized(&other.join("f"), 999);

        let findings = super::GradleDetector.scan(&ctx);
        assert_eq!(findings.len(), 1);
        assert!(findings[0].label.contains("8.11.1"));
        assert_eq!(findings[0].bytes, 10);
        assert!(matches!(
            findings[0].action,
            crate::model::CleanAction::Manual { .. }
        ));
    }

    #[test]
    fn version_parsing() {
        assert_eq!(
            super::parse_dist_version("gradle-8.13-all"),
            Some((8, 13, 0))
        );
        assert_eq!(
            super::parse_dist_version("gradle-9.1.0-bin"),
            Some((9, 1, 0))
        );
        assert_eq!(super::parse_dist_version("custom-distro"), None);
        assert_eq!(super::parse_simple_version("9.3"), Some((9, 3, 0)));
        assert_eq!(super::parse_simple_version("nope"), None);
    }

    #[test]
    fn include_managed_caches_unlocks_idle_gradle_caches_and_transforms() {
        let tmp = tempfile::tempdir().unwrap();
        let mut ctx = Ctx::for_tests(tmp.path());
        ctx.include_managed_caches = true;
        let old_cache = ctx.gradle_home.join("caches").join("8.11");
        let new_transforms = ctx
            .gradle_home
            .join("caches")
            .join("9.6.0")
            .join("transforms");
        fs::create_dir_all(&old_cache).unwrap();
        fs::create_dir_all(&new_transforms).unwrap();
        write_sized(&old_cache.join("a"), 100);
        write_sized(&new_transforms.join("b"), 250);

        let findings = super::GradleDetector.scan(&ctx);
        assert_eq!(findings.len(), 2);
        assert!(findings
            .iter()
            .all(|f| matches!(f.action, crate::model::CleanAction::RemovePath { .. })));
    }
}
