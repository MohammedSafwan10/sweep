//! Creative, emulator, and virtualization bloat:
//! - Adobe Media Cache (`Safe`)
//! - Android AVD Emulators (`Caution` / `Manual`, often 8-20 GB each)
//! - WSL2 distro virtual disks `ext4.vhdx` (`Caution` / `Manual`, often 10-50 GB)

use super::{dir_finding, Ctx, Detector};
use crate::model::{CleanAction, Finding, Safety};

pub struct CreativeCachesDetector;

impl Detector for CreativeCachesDetector {
    fn id(&self) -> &'static str {
        "creative-caches"
    }
    fn label(&self) -> &'static str {
        "Creative caches, Android AVDs & WSL2 disks"
    }

    fn scan(&self, ctx: &Ctx) -> Vec<Finding> {
        let mut out = Vec::new();

        // 1. Adobe Media Cache (Roaming/Application Support -> Adobe/Common/Media Cache*).
        let adobe_common = ctx.roaming_app_data.join("Adobe").join("Common");
        for (sub, label) in [
            ("Media Cache", "Adobe Media Cache"),
            ("Media Cache Files", "Adobe Media Cache Files"),
        ] {
            let path = adobe_common.join(sub);
            if let Some(f) = dir_finding(
                self.id(),
                label.to_string(),
                &path,
                Safety::Safe,
                "Adobe Premiere / After Effects media cache; regenerated automatically on open.",
            ) {
                out.push(f);
            }
        }

        // 2. Android Virtual Devices ($ANDROID_AVD_HOME or ~/.android/avd) — Manual review.
        if let Some(mut f) = dir_finding(
            self.id(),
            "Android AVD emulators".to_string(),
            &ctx.android_avd_home,
            Safety::Caution,
            "Android emulator disk images (often 8-20 GB each); remove unused AVDs in Android Studio Device Manager.",
        ) {
            f.action = CleanAction::Manual {
                instructions: "Open Android Studio → Device Manager (or run `avdmanager delete avd -n <name>`) to remove unused emulators.".to_string(),
            };
            out.push(f);
        }

        // 3. WSL2 distro virtual disks (%LOCALAPPDATA%\Packages\*\LocalState\ext4.vhdx) — Windows only.
        if ctx.system_root.is_some() {
            let packages = ctx.local_app_data.join("Packages");
            if !crate::scanner::is_link_or_reparse(&packages) {
                if let Ok(entries) = std::fs::read_dir(&packages) {
                    for entry in entries.flatten() {
                        let path = entry.path();
                        if crate::scanner::is_link_or_reparse(&path) {
                            continue;
                        }
                        let local_state = path.join("LocalState");
                        if crate::scanner::is_link_or_reparse(&local_state) {
                            continue;
                        }
                        let vhdx = local_state.join("ext4.vhdx");
                        if let Ok(meta) = std::fs::symlink_metadata(&vhdx) {
                            if meta.is_file()
                                && !crate::scanner::metadata_is_link_or_reparse(&meta)
                                && meta.len() > 0
                            {
                                let pkg = entry.file_name().to_string_lossy().into_owned();
                                out.push(Finding {
                                    detector_id: self.id().to_string(),
                                    label: format!("WSL2 virtual disk ({pkg})"),
                                    bytes: meta.len(),
                                    safety: Safety::Caution,
                                    detail: format!(
                                        "WSL2 Linux distro virtual disk at {}.",
                                        vhdx.display()
                                    ),
                                    action: CleanAction::Manual {
                                        instructions: "Run `wsl --shutdown`, then compact with `Optimize-VHD` or `diskpart` (`compact vdisk`), or unregister unused distros via `wsl --unregister <distro>`.".to_string(),
                                    },
                                });
                            }
                        }
                    }
                }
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
    fn flags_adobe_avd_and_wsl_vhdx() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx::for_tests(tmp.path());
        let adobe = ctx.roaming_app_data.join("Adobe/Common/Media Cache");
        fs::create_dir_all(&adobe).unwrap();
        fs::write(adobe.join("clip.pek"), vec![1u8; 1024]).unwrap();

        fs::create_dir_all(&ctx.android_avd_home).unwrap();
        fs::write(ctx.android_avd_home.join("Pixel.img"), vec![2u8; 4096]).unwrap();

        let wsl = ctx
            .local_app_data
            .join("Packages/Canonical.Ubuntu/LocalState");
        fs::create_dir_all(&wsl).unwrap();
        fs::write(wsl.join("ext4.vhdx"), vec![3u8; 8192]).unwrap();

        let findings = super::CreativeCachesDetector.scan(&ctx);
        assert_eq!(findings.len(), 3);
        assert!(findings.iter().any(|f| {
            f.label == "Adobe Media Cache"
                && matches!(f.action, crate::model::CleanAction::RemovePath { .. })
        }));
        assert!(findings.iter().any(|f| {
            f.label == "Android AVD emulators"
                && matches!(f.action, crate::model::CleanAction::Manual { .. })
        }));
        assert!(findings.iter().any(|f| {
            f.label.contains("WSL2 virtual disk")
                && matches!(f.action, crate::model::CleanAction::Manual { .. })
        }));
    }
}
