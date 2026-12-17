//! AI & coding-agent caches: HuggingFace Hub, PyTorch/Whisper, Codex old
//! standalone releases, and report-only Ollama / LM Studio / Codex images.
//!
//! Model hubs (HuggingFace, Torch, Whisper) are regenerable downloads (`Caution`
//! `RemovePath`). Managed model stores (Ollama, LM Studio) and user-generated
//! outputs (Codex generated images) are reported as `Manual` so sweep never
//! corrupts a model manifest or deletes images without explicit user review.

use super::{dir_finding, Ctx, Detector};
use crate::model::{CleanAction, Finding, Safety};
use std::path::Path;
use std::time::SystemTime;

pub struct AiCachesDetector;

impl Detector for AiCachesDetector {
    fn id(&self) -> &'static str {
        "ai-caches"
    }
    fn label(&self) -> &'static str {
        "AI / ML & coding-agent caches"
    }

    fn scan(&self, ctx: &Ctx) -> Vec<Finding> {
        let mut out = Vec::new();

        // 1. HuggingFace Hub cache (regenerable downloads).
        if let Some(f) = dir_finding(
            self.id(),
            "HuggingFace Hub cache".to_string(),
            &ctx.hf_hub_cache,
            Safety::Caution,
            "Cached HuggingFace models/datasets; re-downloaded automatically when needed.",
        ) {
            out.push(f);
        }

        // 2. PyTorch & Whisper caches.
        for (path, label, detail) in [
            (
                &ctx.torch_cache,
                "PyTorch model cache",
                "Cached PyTorch weights/hub models; re-downloaded on demand.",
            ),
            (
                &ctx.whisper_cache,
                "Whisper model cache",
                "Cached OpenAI Whisper model weights; re-downloaded on demand.",
            ),
        ] {
            if let Some(f) =
                dir_finding(self.id(), label.to_string(), path, Safety::Caution, detail)
            {
                out.push(f);
            }
        }

        // 3. Ollama models (report-only Manual: use `ollama rm`).
        if let Some(mut f) = dir_finding(
            self.id(),
            "Ollama model store".to_string(),
            &ctx.ollama_models,
            Safety::Caution,
            "Local Ollama model weights/blobs; remove unused models via `ollama rm <model>`.",
        ) {
            f.action = CleanAction::Manual {
                instructions: "Run `ollama list` and `ollama rm <model>` to remove unused local models safely.".to_string(),
            };
            out.push(f);
        }

        // 4. LM Studio models (report-only Manual).
        for lm_dir in [
            ctx.home.join(".lmstudio").join("models"),
            ctx.home.join(".cache").join("lm-studio").join("models"),
        ] {
            if let Some(mut f) = dir_finding(
                self.id(),
                "LM Studio model store".to_string(),
                &lm_dir,
                Safety::Caution,
                "Local LM Studio GGUF/MLX models; review before deleting.",
            ) {
                f.action = CleanAction::Manual {
                    instructions: format!(
                        "Remove unused models inside LM Studio or run `sweep rm {}` after reviewing.",
                        lm_dir.display()
                    ),
                };
                out.push(f);
            }
        }

        // 5. Codex old standalone releases (keep the most recently modified release).
        let codex_releases = ctx
            .home
            .join(".codex")
            .join("packages")
            .join("standalone")
            .join("releases");
        scan_old_releases(self.id(), &codex_releases, &mut out);

        // 6. Codex generated images (report-only Manual).
        let codex_images = ctx.home.join(".codex").join("generated_images");
        if let Some(mut f) = dir_finding(
            self.id(),
            "Codex generated images".to_string(),
            &codex_images,
            Safety::Caution,
            "Images generated in Codex sessions; review before deleting.",
        ) {
            f.action = CleanAction::Manual {
                instructions: format!(
                    "Review generated images in {} and remove old ones with `sweep rm` if no longer needed.",
                    codex_images.display()
                ),
            };
            out.push(f);
        }

        out
    }
}

/// Flag older release subdirectories under `releases_dir`, always preserving
/// the single most recently modified directory (the active release).
fn scan_old_releases(id: &'static str, releases_dir: &Path, out: &mut Vec<Finding>) {
    if !releases_dir.is_dir() || crate::scanner::is_link_or_reparse(releases_dir) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(releases_dir) else {
        return;
    };
    let mut dirs: Vec<(SystemTime, Vec<u64>, String, std::path::PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_dir() || crate::scanner::metadata_is_link_or_reparse(&meta) {
            continue;
        }
        // Skip empty directories so an aborted/empty folder never displaces a live release.
        let non_empty = std::fs::read_dir(&path)
            .ok()
            .and_then(|mut it| it.next())
            .is_some();
        if !non_empty {
            continue;
        }
        let mtime = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let name = entry.file_name().to_string_lossy().into_owned();
        let version_nums: Vec<u64> = name
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse().ok())
            .collect();
        dirs.push((mtime, version_nums, name, path));
    }
    if dirs.len() <= 1 {
        return;
    }
    // Sort newest first (mtime, then numeric version components, then name); keep index 0.
    dirs.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| b.1.cmp(&a.1))
            .then_with(|| b.2.cmp(&a.2))
    });
    for (_, _, name, path) in dirs.into_iter().skip(1) {
        if let Some(f) = dir_finding(
            id,
            format!("Codex old release ({name})"),
            &path,
            Safety::Caution,
            "Superseded Codex standalone release; newer release is kept.",
        ) {
            out.push(f);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Ctx, Detector};
    use std::fs;
    use std::time::{Duration, SystemTime};

    #[test]
    fn flags_hf_hub_and_keeps_newest_codex_release() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(tmp.path());

        let hf_hub = ctx.hf_hub_cache.clone();
        fs::create_dir_all(&hf_hub).unwrap();
        fs::write(hf_hub.join("model.bin"), vec![1u8; 4096]).unwrap();

        let rel_dir = ctx.home.join(".codex/packages/standalone/releases");
        let old_rel = rel_dir.join("0.1.0");
        let new_rel = rel_dir.join("0.2.0");
        fs::create_dir_all(&old_rel).unwrap();
        fs::create_dir_all(&new_rel).unwrap();
        fs::write(old_rel.join("codex.bin"), vec![2u8; 1024]).unwrap();
        fs::write(new_rel.join("codex.bin"), vec![3u8; 2048]).unwrap();
        let old_time = filetime::FileTime::from_system_time(
            SystemTime::now() - Duration::from_secs(3600 * 24),
        );
        filetime::set_file_mtime(&old_rel, old_time).unwrap();

        let ollama = ctx.ollama_models.join("blobs");
        fs::create_dir_all(&ollama).unwrap();
        fs::write(ollama.join("sha256-abc"), vec![4u8; 512]).unwrap();

        let findings = super::AiCachesDetector.scan(&ctx);
        assert!(findings.iter().any(|f| {
            f.label == "HuggingFace Hub cache"
                && f.bytes == 4096
                && matches!(f.action, crate::model::CleanAction::RemovePath { .. })
        }));
        assert!(findings.iter().any(|f| {
            f.label.contains("0.1.0")
                && f.bytes == 1024
                && matches!(f.action, crate::model::CleanAction::RemovePath { .. })
        }));
        assert!(!findings.iter().any(|f| f.label.contains("0.2.0")));
        assert!(findings.iter().any(|f| {
            f.label == "Ollama model store"
                && matches!(f.action, crate::model::CleanAction::Manual { .. })
        }));
    }
}
