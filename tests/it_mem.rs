//! Integration tests for `temper mem` (Valgrind DHAT heap memory & allocation profiling,
//! head-only caps, and `--base` regression gating).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn have_tools() -> bool {
    let ok = ["cmake", "ctest", "valgrind", "git"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, ctest, valgrind, and git");
    }
    ok
}

fn temper(root: &Path, args: &[&str], summary: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GITHUB_STEP_SUMMARY", summary)
        .output()
        .expect("failed to start temper")
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("failed to start git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_mem_project(root: &Path, vec_len: usize) {
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(mem_demo LANGUAGES CXX)\n\
         enable_testing()\n\
         add_executable(alloc_test main.cpp)\n\
         add_test(NAME alloc_test COMMAND alloc_test)\n",
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        format!(
            "#include <vector>\n\
             int main() {{\n\
                 std::vector<int> v({vec_len}, 42);\n\
                 volatile int sink = v[0];\n\
                 return sink == 42 ? 0 : 1;\n\
             }}\n"
        ),
    )
    .unwrap();
}

#[test]
fn head_without_base_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_mem_project(root, 100);
    let out = temper(root, &["mem", "--head", "HEAD"], &root.join("summary.md"));
    assert_eq!(out.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--head requires --base"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn head_only_measures_heap_and_top_sites() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_mem_project(root, 50_000);

    let summary = root.join("summary.md");
    let out = temper(root, &["mem"], &summary);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let report: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/mem/report.json")).unwrap(),
    )
    .unwrap();
    let tests = report["mem"]["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 1, "{report:#}");
    assert_eq!(tests[0]["name"].as_str(), Some("alloc_test"));
    assert!(
        tests[0]["peak_bytes"].as_u64().unwrap() >= 200_000,
        "{report:#}"
    );
    assert!(
        tests[0]["total_blocks"].as_u64().unwrap() >= 1,
        "{report:#}"
    );
    assert!(
        !tests[0]["top_sites"].as_array().unwrap().is_empty(),
        "{report:#}"
    );

    let md = fs::read_to_string(root.join(".temper/out/mem/report.md")).unwrap();
    assert!(md.contains("# temper mem: pass"), "{md}");
    assert!(md.contains("## Memory Profile"), "{md}");
    assert!(
        fs::read_to_string(&summary)
            .unwrap()
            .contains("# temper mem: pass")
    );
}

#[test]
fn head_only_max_peak_bytes_gate_and_filter() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(mem_filter LANGUAGES CXX)\n\
         enable_testing()\n\
         add_executable(alloc_big big.cpp)\n\
         add_executable(alloc_small small.cpp)\n\
         add_test(NAME alloc_big COMMAND alloc_big)\n\
         add_test(NAME alloc_small COMMAND alloc_small)\n",
    )
    .unwrap();
    fs::write(
        root.join("big.cpp"),
        "#include <vector>\nint main() { std::vector<int> v(50000, 1); return v[0] == 1 ? 0 : 1; }\n",
    )
    .unwrap();
    fs::write(root.join("small.cpp"), "int main() { return 0; }\n").unwrap();
    fs::write(root.join("temper.toml"), "[mem]\nmax_peak_bytes = 100000\n").unwrap();

    let summary = root.join("summary.md");
    let out = temper(
        root,
        &["--annotations", "github", "mem", "--filter", "alloc_big"],
        &summary,
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        stdout.contains("::error title=temper mem::alloc_big: peak heap"),
        "{stdout}"
    );
    let report: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/mem/report.json")).unwrap(),
    )
    .unwrap();
    let tests = report["mem"]["tests"].as_array().unwrap();
    assert_eq!(tests.len(), 1, "{report:#}");
    assert_eq!(tests[0]["name"].as_str(), Some("alloc_big"));
    assert!(
        !report["mem"]["gate_reasons"].as_array().unwrap().is_empty(),
        "{report:#}"
    );
}

#[test]
fn base_comparison_detects_heap_regression_and_cleans_worktrees() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    write_mem_project(root, 10_000);
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    // Unchanged vs HEAD -> pass.
    let summary = root.join("summary.md");
    let out_pass = temper(root, &["mem", "--base", "HEAD"], &summary);
    assert_eq!(
        out_pass.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out_pass.stderr)
    );
    let rep_pass: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/mem/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(
        rep_pass["mem_comparison"]["deltas"][0]["status"].as_str(),
        Some("pass"),
        "{rep_pass:#}"
    );

    // Grow allocation 20x in working tree -> regression (exit 1).
    write_mem_project(root, 200_000);
    let out_fail = temper(root, &["mem", "--base", "HEAD"], &summary);
    assert_eq!(
        out_fail.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out_fail.stderr)
    );
    let rep_fail: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/mem/report.json")).unwrap(),
    )
    .unwrap();
    let delta = &rep_fail["mem_comparison"]["deltas"][0];
    assert_eq!(delta["status"].as_str(), Some("regression"), "{rep_fail:#}");
    assert!(
        delta["peak_delta_bytes"].as_i64().unwrap() > 500_000,
        "{rep_fail:#}"
    );

    let md = fs::read_to_string(root.join(".temper/out/mem/report.md")).unwrap();
    assert!(md.contains("## Memory Comparison"), "{md}");
    assert!(md.contains("regression"), "{md}");

    // Detached worktrees must be cleaned up.
    let wt_list = Command::new("git")
        .current_dir(root)
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let wt_count = String::from_utf8_lossy(&wt_list.stdout)
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count();
    assert_eq!(wt_count, 1, "worktree leak");
}
