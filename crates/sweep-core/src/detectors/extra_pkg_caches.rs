//! Extra package-manager & IDE caches: Maven (~/.m2/repository),
//! Conda/Mamba pkgs (Manual: use `conda clean --all`), Scoop cache, and macOS Xcode DerivedData.

use super::{dir_finding, Ctx, Detector};
use crate::model::{CleanAction, Finding, Safety};

pub struct ExtraPkgCachesDetector;

impl Detector for ExtraPkgCachesDetector {
    fn id(&self) -> &'static str {
        "extra-pkg-caches"
    }
    fn label(&self) -> &'static str {
        "Maven, Conda, Scoop & Xcode caches"
    }

    fn scan(&self, ctx: &Ctx) -> Vec<Finding> {
        let mut out = Vec::new();

        // 1. Maven local repository (~/.m2/repository).
        let m2 = ctx.home.join(".m2").join("repository");
        if let Some(f) = dir_finding(
            self.id(),
            "Maven local repository (~/.m2)".to_string(),
            &m2,
            Safety::Caution,
            "Cached Maven JARs/POMs; re-downloaded on next `mvn` build.",
        ) {
            out.push(f);
        }

        // 2. Conda / Mamba pkgs caches (Manual: direct deletion can break softlinked envs
        // and overstates freed bytes for hardlinked packages).
        for (label, pkgs) in &ctx.conda_pkgs_dirs {
            if let Some(mut f) = dir_finding(
                self.id(),
                format!("Conda package cache ({label})"),
                pkgs,
                Safety::Caution,
                "Conda/Mamba package cache (may be linked by live environments); clean with conda/mamba.",
            ) {
                f.action = CleanAction::Manual {
                    instructions:
                        "Run `conda clean --all` (or `mamba clean --all`) to safely remove unlinked tarballs and caches."
                            .to_string(),
                };
                out.push(f);
            }
        }

        // 3. Scoop download cache (Windows only).
        if ctx.system_root.is_some() {
            if let Some(f) = dir_finding(
                self.id(),
                "Scoop download cache".to_string(),
                &ctx.scoop_cache,
                Safety::Safe,
                "Cached Scoop installer downloads; safe to remove (same as `scoop cache rm *`).",
            ) {
                out.push(f);
            }
        }

        // 4. macOS Xcode DerivedData.
        #[cfg(target_os = "macos")]
        {
            let derived = ctx
                .home
                .join("Library")
                .join("Developer")
                .join("Xcode")
                .join("DerivedData");
            if let Some(f) = dir_finding(
                self.id(),
                "Xcode DerivedData".to_string(),
                &derived,
                Safety::Safe,
                "Xcode build intermediates and indexes; rebuilt automatically.",
            ) {
                out.push(f);
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::{Ctx, Detector};
    use std::fs;

    #[test]
    fn flags_maven_scoop_and_manual_conda() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(tmp.path());
        let m2 = ctx.home.join(".m2/repository");
        let conda = ctx.home.join("miniconda3/pkgs");
        fs::create_dir_all(&m2).unwrap();
        fs::create_dir_all(&conda).unwrap();
        fs::create_dir_all(&ctx.scoop_cache).unwrap();
        fs::write(m2.join("a.jar"), vec![1u8; 1024]).unwrap();
        fs::write(conda.join("pkg.tar.bz2"), vec![2u8; 2048]).unwrap();
        fs::write(ctx.scoop_cache.join("tool.zip"), vec![3u8; 512]).unwrap();

        let findings = super::ExtraPkgCachesDetector.scan(&ctx);
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().any(|f| {
            f.label.contains("Conda")
                && matches!(f.action, crate::model::CleanAction::Manual { .. })
        }));
        assert!(findings.iter().any(|f| {
            f.label == "Scoop download cache"
                && f.safety == crate::model::Safety::Safe
                && matches!(f.action, crate::model::CleanAction::RemovePath { .. })
        }));
    }
}
