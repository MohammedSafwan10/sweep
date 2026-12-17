//! System & GPU shader caches: Windows CrashDumps, NVIDIA DXCache/GLCache,
//! and report-only Windows Delivery Optimization Cache.

use super::{dir_finding, Ctx, Detector};
use crate::model::{CleanAction, Finding, Safety};

const DO_MIN_BYTES: u64 = 50 * 1024 * 1024;

pub struct SystemCachesDetector;

impl Detector for SystemCachesDetector {
    fn id(&self) -> &'static str {
        "system-caches"
    }
    fn label(&self) -> &'static str {
        "System crash dumps & GPU shader caches"
    }

    fn scan(&self, ctx: &Ctx) -> Vec<Finding> {
        let mut out = Vec::new();
        let Some(sys_root) = &ctx.system_root else {
            return out;
        };

        // 1. User CrashDumps (%LOCALAPPDATA%\CrashDumps).
        let crash_dumps = ctx.local_app_data.join("CrashDumps");
        if let Some(f) = dir_finding(
            self.id(),
            "Windows CrashDumps".to_string(),
            &crash_dumps,
            Safety::Safe,
            "Application crash dump files (.dmp); safe to delete unless actively debugging a crash.",
        ) {
            out.push(f);
        }

        // 2. NVIDIA DirectX & OpenGL shader caches (Caution: may be locked by active GPU apps
        // and clearing forces shader recompilation in games).
        for (sub, label) in [
            ("DXCache", "NVIDIA DirectX shader cache"),
            ("GLCache", "NVIDIA OpenGL shader cache"),
        ] {
            let path = ctx.local_app_data.join("NVIDIA").join(sub);
            if let Some(f) = dir_finding(
                self.id(),
                label.to_string(),
                &path,
                Safety::Caution,
                "Compiled GPU shaders (may be locked while GPU apps run); rebuilt automatically when needed.",
            ) {
                out.push(f);
            }
        }

        // 3. Windows Delivery Optimization cache (report-only Manual; owned by NetworkService).
        let do_cache = sys_root
            .join("ServiceProfiles")
            .join("NetworkService")
            .join("AppData")
            .join("Local")
            .join("Microsoft")
            .join("Windows")
            .join("DeliveryOptimization")
            .join("Cache");
        if let Some(mut f) = dir_finding(
            self.id(),
            "Windows Delivery Optimization cache".to_string(),
            &do_cache,
            Safety::Caution,
            "Windows Update peer-to-peer delivery cache.",
        ) {
            if f.bytes >= DO_MIN_BYTES {
                f.action = CleanAction::Manual {
                    instructions: "Clear via Windows Settings → System → Storage → Temporary files → Delivery Optimization Files (or `Delete-DeliveryOptimizationCache` in Admin PowerShell).".to_string(),
                };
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
    fn flags_crash_dumps_and_nvidia_cache_on_windows_ctx() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(tmp.path());
        let dumps = ctx.local_app_data.join("CrashDumps");
        let dx = ctx.local_app_data.join("NVIDIA/DXCache");
        fs::create_dir_all(&dumps).unwrap();
        fs::create_dir_all(&dx).unwrap();
        fs::write(dumps.join("app.dmp"), vec![1u8; 2048]).unwrap();
        fs::write(dx.join("shader.bin"), vec![2u8; 4096]).unwrap();

        let findings = super::SystemCachesDetector.scan(&ctx);
        assert_eq!(findings.len(), 2);
        assert!(findings
            .iter()
            .any(|f| f.label == "Windows CrashDumps" && f.safety == crate::model::Safety::Safe));
        assert!(findings.iter().any(|f| {
            f.label == "NVIDIA DirectX shader cache" && f.safety == crate::model::Safety::Caution
        }));
    }
}
