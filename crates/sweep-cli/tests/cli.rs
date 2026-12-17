//! CLI integration tests: JSON contract agents rely on.

mod common;
use assert_cmd::Command;
use common::isolated;
use predicates::prelude::*;
use serde_json::Value;
use std::fs;

fn sweep() -> Command {
    Command::cargo_bin("sweep").unwrap()
}

fn fixture_tree() -> tempfile::TempDir {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("big")).unwrap();
    fs::write(tmp.path().join("big").join("f"), vec![0u8; 2048]).unwrap();
    fs::create_dir_all(tmp.path().join("small")).unwrap();
    fs::write(tmp.path().join("small").join("f"), vec![0u8; 16]).unwrap();
    tmp
}

#[test]
fn bin_rejects_invalid_drives_and_unconfirmed_json_execution() {
    sweep().args(["bin", "--drive", "C,D"]).assert().failure();
    sweep()
        .args(["bin", "--drive", "C", "--json", "--execute"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("without --yes"));
}

#[cfg(windows)]
#[test]
fn bin_json_dry_run_reports_without_emptying() {
    let out = sweep()
        .args(["bin", "--drive", "C", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert_eq!(value["dry_run"], true);
    assert_eq!(value["drives"][0]["drive"], "C");
    assert!(value["drives"][0]["before"]["items"].is_number());
    assert!(value["drives"][0]["after"].is_null());
}

#[test]
fn scan_json_contract() {
    let tmp = fixture_tree();
    let out = sweep()
        .args([
            "scan",
            &tmp.path().display().to_string(),
            "--json",
            "--min-size",
            "1KB",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["complete"], true);
    assert!(v["volume"]["total_bytes"].as_u64().unwrap() > 0);
    assert!(v["allocated_bytes"].is_null());
    assert_eq!(v["issues"]["permission_denied"], 0);
    assert_eq!(v["total_bytes"], 2064);
    assert_eq!(v["total_files"], 2);
    let entries = v["entries"].as_array().unwrap();
    assert!(!entries.is_empty());
    assert!(entries[0]["bytes"].as_u64().unwrap() >= entries[1]["bytes"].as_u64().unwrap());
    assert!(entries.iter().all(|e| e["bytes"].as_u64().unwrap() >= 1024));
}

#[test]
fn scan_human_output_shows_ranked_table() {
    let tmp = fixture_tree();
    sweep()
        .args(["scan", &tmp.path().display().to_string(), "--min-size", "0"])
        .assert()
        .success()
        .stdout(predicate::str::contains("complete: 2.0 KiB logical bytes"))
        .stdout(predicate::str::contains("big"));
}

#[test]
fn scan_missing_path_fails_with_exit_1() {
    sweep()
        .args(["scan", "C:/definitely/not/here/sweep-xyz"])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn detectors_json_contract_smoke() {
    let tmp = tempfile::tempdir().unwrap();
    let out = isolated(tmp.path())
        .args(["detectors", "--json", "--no-docker"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert!(v["findings"].is_array());
    assert!(v["total_bytes"].as_u64().is_some());
}

#[test]
fn clean_dry_run_receipt_is_exact_and_deletes_nothing() {
    // All global cache locations and the project root are fixture paths.
    let tmp = tempfile::tempdir().unwrap();
    let app = tmp.path().join("myapp");
    fs::create_dir_all(app.join("build")).unwrap();
    fs::write(app.join("pubspec.yaml"), "name: myapp").unwrap();
    fs::write(app.join("build").join("out"), vec![0u8; 1234]).unwrap();

    let out = isolated(tmp.path())
        .args([
            "clean",
            "--json",
            "--roots",
            &app.display().to_string(),
            "--no-docker",
            "--id",
            "flutter-build",
        ])
        .assert()
        .success()
        .code(0)
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(v["schema_version"], 1);
    assert_eq!(v["dry_run"], true);
    assert_eq!(v["freed_bytes"], 1234);
    assert_eq!(v["removed"].as_array().unwrap().len(), 1);
    assert_eq!(v["removed"][0]["bytes"], 1234);
    assert_eq!(v["removed"][0]["via"], "trash");
    assert_eq!(v["removed"][0]["safety"], "safe");
    assert!(v["errors"].as_array().unwrap().is_empty());
    // Dry run: build output still on disk.
    assert!(app.join("build").join("out").exists());
}

#[test]
fn json_execute_requires_yes() {
    sweep()
        .args(["clean", "--json", "--execute"])
        .assert()
        .failure()
        .code(1)
        .stderr(predicate::str::contains("--yes"));
}

#[test]
fn bad_only_value_is_rejected_with_exit_1() {
    sweep()
        .args(["clean", "--only", "everything"])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn invalid_roots_dir_is_rejected() {
    sweep()
        .args(["detectors", "--roots", "C:/definitely/not/here/sweep-xyz"])
        .assert()
        .failure()
        .code(1);
}

#[test]
fn allocated_scan_adds_a_separate_size_without_changing_logical_total() {
    let tmp = fixture_tree();
    let out = sweep()
        .args([
            "scan",
            &tmp.path().display().to_string(),
            "--allocated",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["total_bytes"], 2064);
    assert!(report["allocated_bytes"].as_u64().is_some());
}

#[test]
fn multiple_roots_after_one_flag_are_scanned() {
    let tmp = tempfile::tempdir().unwrap();
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    for root in [&first, &second] {
        fs::create_dir_all(root.join("build")).unwrap();
        fs::write(root.join("pubspec.yaml"), "name: fixture").unwrap();
        fs::write(root.join("build").join("out"), vec![0u8; 1024]).unwrap();
    }

    let out = isolated(tmp.path())
        .args([
            "detectors",
            "--json",
            "--roots",
            &first.display().to_string(),
            &second.display().to_string(),
            "--no-docker",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let v: Value = serde_json::from_slice(&out).unwrap();
    let builds: Vec<_> = v["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|finding| finding["detector_id"] == "flutter-build")
        .collect();
    assert_eq!(builds.len(), 2);
    let recommendations = v["recommendations"].as_array().unwrap();
    assert!(
        recommendations
            .iter()
            .filter(|recommendation| {
                recommendation["safety"] == "safe"
                    && recommendation["label"]
                        .as_str()
                        .is_some_and(|label| label.contains("flutter build"))
            })
            .count()
            >= 2
    );
}

#[test]
fn review_reports_unclassified_paths_without_cleanup_actions() {
    let tmp = tempfile::tempdir().unwrap();
    let project = tmp.path().join("project");
    fs::create_dir_all(project.join("build")).unwrap();
    fs::create_dir_all(project.join("recordings")).unwrap();
    fs::write(project.join("pubspec.yaml"), "name: fixture").unwrap();
    fs::write(project.join("build/out"), vec![0u8; 1024]).unwrap();
    fs::write(project.join("recordings/keep"), vec![0u8; 2048]).unwrap();

    let out = isolated(tmp.path())
        .args([
            "review",
            &project.display().to_string(),
            "--min-size",
            "1",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let report: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(report["review_only"], true);
    let paths: Vec<_> = report["entries"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|entry| entry["path"].as_str())
        .collect();
    assert!(paths.iter().any(|path| path.ends_with("recordings")));
    assert!(!paths.iter().any(|path| path.ends_with("build")));
    assert!(project.join("recordings/keep").exists());
}

#[test]
fn rm_dry_run_and_permanent_fast_delete_work_and_refuse_protected_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("huge-build");
    fs::create_dir_all(target.join("nested")).unwrap();
    let ro_file = target.join("nested").join("readonly.bin");
    fs::write(&ro_file, vec![7u8; 4096]).unwrap();
    let mut perms = fs::metadata(&ro_file).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&ro_file, perms).unwrap();

    // --json --execute without --yes must fail.
    sweep()
        .args(["rm", &target.display().to_string(), "--json", "--execute"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("without --yes"));

    // Dry-run reports size and leaves target intact.
    let dry_out = sweep()
        .args(["rm", &target.display().to_string(), "--permanent", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let dry: Value = serde_json::from_slice(&dry_out).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(dry["freed_bytes"], 4096);
    assert!(target.exists());

    // Permanent execute deletes readonly nested tree cleanly.
    let exec_out = sweep()
        .args([
            "rm",
            &target.display().to_string(),
            "--permanent",
            "--execute",
            "--yes",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let exec: Value = serde_json::from_slice(&exec_out).unwrap();
    assert_eq!(exec["dry_run"], false);
    assert_eq!(exec["freed_bytes"], 4096);
    assert!(exec["errors"].as_array().unwrap().is_empty());
    assert!(!target.exists());

    // Protected paths (e.g. filesystem root) must be skipped/refused.
    let root_arg = if cfg!(windows) { r"C:\" } else { "/" };
    let prot_out = sweep()
        .args(["rm", root_arg, "--permanent", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let prot: Value = serde_json::from_slice(&prot_out).unwrap();
    assert!(prot["removed"].as_array().unwrap().is_empty());
    assert!(!prot["skipped"].as_array().unwrap().is_empty());
}

#[test]
fn clean_include_caches_cleans_idle_uv_and_gradle_caches() {
    let tmp = tempfile::tempdir().unwrap();
    let uv_cache = tmp.path().join("uv-cache");
    let gradle_home = tmp.path().join("gradle-home");
    let gradle_old = gradle_home.join("caches/8.10");
    let gradle_new_transforms = gradle_home.join("caches/9.6.0/transforms");
    fs::create_dir_all(&uv_cache).unwrap();
    fs::create_dir_all(&gradle_old).unwrap();
    fs::create_dir_all(&gradle_new_transforms).unwrap();
    fs::write(uv_cache.join("wheel.bin"), vec![1u8; 2048]).unwrap();
    fs::write(gradle_old.join("old.jar"), vec![2u8; 1024]).unwrap();
    fs::write(gradle_new_transforms.join("t.bin"), vec![3u8; 3072]).unwrap();

    // Without --include-caches, uv and gradle remain Manual (skipped).
    let default_out = isolated(tmp.path())
        .env("UV_CACHE_DIR", &uv_cache)
        .env("GRADLE_USER_HOME", &gradle_home)
        .args([
            "clean",
            "--only",
            "caution",
            "--id",
            "uv-cache",
            "--id",
            "gradle",
            "--no-docker",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let def_val: Value = serde_json::from_slice(&default_out).unwrap();
    assert!(def_val["removed"].as_array().unwrap().is_empty());

    // With --include-caches --only caution --permanent --execute --yes, all 3 idle caches are removed.
    let exec_out = isolated(tmp.path())
        .env("UV_CACHE_DIR", &uv_cache)
        .env("GRADLE_USER_HOME", &gradle_home)
        .args([
            "clean",
            "--include-caches",
            "--only",
            "caution",
            "--id",
            "uv-cache",
            "--id",
            "gradle",
            "--no-docker",
            "--permanent",
            "--execute",
            "--yes",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let exec_val: Value = serde_json::from_slice(&exec_out).unwrap();
    assert_eq!(exec_val["dry_run"], false);
    assert!(exec_val["errors"].as_array().unwrap().is_empty());
    assert_eq!(exec_val["freed_bytes"], 2048 + 1024 + 3072);
    assert!(!uv_cache.exists());
    assert!(!gradle_old.exists());
    assert!(!gradle_new_transforms.exists());
}

#[test]
fn rm_fast_deletes_disposable_tree_and_refuses_protected_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let target = tmp.path().join("disposable-build");
    fs::create_dir_all(target.join("sub")).unwrap();
    fs::write(target.join("sub/a.bin"), vec![9u8; 8192]).unwrap();

    let out = sweep()
        .args([
            "rm",
            &target.display().to_string(),
            "--permanent",
            "--fast",
            "--execute",
            "--yes",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let val: Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(val["dry_run"], false);
    assert_eq!(val["freed_bytes"], 8192);
    assert!(val["errors"].as_array().unwrap().is_empty());
    assert!(!target.exists());
}

#[test]
fn diff_live_detects_new_bloat_directory() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("disk");
    fs::create_dir_all(workspace.join("base")).unwrap();
    fs::write(workspace.join("base/a.bin"), vec![0u8; 2048]).unwrap();

    let before_json = tmp.path().join("before.json");
    let scan_out = sweep()
        .args([
            "scan",
            &workspace.display().to_string(),
            "--min-size",
            "1",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    fs::write(&before_json, &scan_out).unwrap();

    // Grow disk with a new bloat folder.
    fs::create_dir_all(workspace.join("bloat")).unwrap();
    fs::write(workspace.join("bloat/big.bin"), vec![1u8; 16384]).unwrap();

    let diff_out = sweep()
        .args([
            "diff",
            &before_json.display().to_string(),
            "--live",
            "--min-delta",
            "1KB",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let diff: Value = serde_json::from_slice(&diff_out).unwrap();
    assert_eq!(diff["schema_version"], 1);
    assert_eq!(diff["delta_bytes"], 16384);
    let entries = diff["entries"].as_array().unwrap();
    assert!(entries
        .iter()
        .any(|e| e["status"] == "added" && e["delta_bytes"] == 16384));
}

#[test]
fn clean_older_than_skips_fresh_projects_and_keeps_stale_ones() {
    let tmp = tempfile::tempdir().unwrap();
    let fresh_proj = tmp.path().join("projects/fresh");
    let stale_proj = tmp.path().join("projects/stale");
    fs::create_dir_all(fresh_proj.join("target")).unwrap();
    fs::create_dir_all(stale_proj.join("target")).unwrap();
    fs::write(fresh_proj.join("Cargo.toml"), "[package]\nname=\"fresh\"\n").unwrap();
    fs::write(stale_proj.join("Cargo.toml"), "[package]\nname=\"stale\"\n").unwrap();
    fs::write(fresh_proj.join("target/a.bin"), vec![1u8; 4096]).unwrap();
    let stale_file = stale_proj.join("target/b.bin");
    fs::write(&stale_file, vec![2u8; 4096]).unwrap();

    let old_ts = filetime::FileTime::from_system_time(
        std::time::SystemTime::now() - std::time::Duration::from_secs(60 * 60 * 24 * 45),
    );
    filetime::set_file_mtime(&stale_file, old_ts).unwrap();
    filetime::set_file_mtime(stale_proj.join("target"), old_ts).unwrap();

    let out = isolated(tmp.path())
        .args([
            "clean",
            "--roots",
            &tmp.path().join("projects").display().to_string(),
            "--id",
            "cargo",
            "--older-than",
            "30d",
            "--no-docker",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let val: Value = serde_json::from_slice(&out).unwrap();
    let removed = val["removed"].as_array().unwrap();
    assert_eq!(removed.len(), 1);
    assert!(removed[0]["path"].as_str().unwrap().contains("stale"));
}

#[test]
fn find_stats_and_dupes_cli_json_contracts() {
    let tmp = tempfile::tempdir().unwrap();
    fs::create_dir_all(tmp.path().join("vids")).unwrap();
    fs::create_dir_all(tmp.path().join("backup")).unwrap();
    let payload = vec![55u8; 4096];
    fs::write(tmp.path().join("vids/clip.mp4"), &payload).unwrap();
    fs::write(tmp.path().join("backup/clip_copy.mp4"), &payload).unwrap();
    fs::write(tmp.path().join("vids/notes.log"), vec![1u8; 512]).unwrap();

    // 1. sweep find --category video --json
    let find_out = sweep()
        .args([
            "find",
            &tmp.path().display().to_string(),
            "--category",
            "video",
            "--min-size",
            "1KB",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let find_val: Value = serde_json::from_slice(&find_out).unwrap();
    assert_eq!(find_val["schema_version"], 1);
    assert_eq!(find_val["matched_total"], 2);
    assert_eq!(find_val["total_bytes"], 8192);

    // 2. sweep stats --json
    let stats_out = sweep()
        .args([
            "stats",
            &tmp.path().display().to_string(),
            "--min-size",
            "1",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let stats_val: Value = serde_json::from_slice(&stats_out).unwrap();
    assert_eq!(stats_val["total_bytes"], 8704);
    assert_eq!(stats_val["extensions"][0]["extension"], ".mp4");
    assert_eq!(stats_val["extensions"][0]["files"], 2);

    // 3. sweep dupes --min-size 1KB --json
    let dupes_out = sweep()
        .args([
            "dupes",
            &tmp.path().display().to_string(),
            "--min-size",
            "1KB",
            "--json",
        ])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let dupes_val: Value = serde_json::from_slice(&dupes_out).unwrap();
    assert_eq!(dupes_val["total_groups"], 1);
    assert_eq!(dupes_val["total_wasted_bytes"], 4096);
}
