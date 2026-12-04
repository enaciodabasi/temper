//! End-to-end integration tests for `temper size` (head-only measurement, `max_bytes` gate,
//! `--targets` filtering, and `--base` regression gating via detached git worktrees).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn have_tools() -> bool {
    let has_size = ["llvm-size", "size"]
        .iter()
        .any(|p| Command::new(p).arg("--version").output().is_ok());
    let ok = has_size
        && ["cmake", "c++", "git"]
            .iter()
            .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, c++, git, and size/llvm-size");
    }
    ok
}

fn temper(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GITHUB_STEP_SUMMARY", root.join("summary.md"))
        .output()
        .expect("failed to start temper")
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("failed to run git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_sample_project(root: &Path, extra_cpp: &str) {
    fs::write(
        root.join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.20)
project(size_demo CXX)
set(CMAKE_CXX_STANDARD 17)
add_library(core SHARED core.cpp)
add_executable(app main.cpp)
target_link_libraries(app PRIVATE core)
"#,
    )
    .unwrap();
    fs::write(
        root.join("core.cpp"),
        r#"int core_add(int a, int b) { return a + b; }
"#,
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        format!(
            r#"#include <cstdio>
int core_add(int a, int b);
{extra_cpp}
int main() {{
    std::printf("%d\n", core_add(1, 2));
    return 0;
}}
"#
        ),
    )
    .unwrap();
}

#[test]
fn head_only_measures_executable_and_shared_library() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path(), "");

    let out = temper(dir.path(), &["size"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let report_json = fs::read_to_string(dir.path().join(".temper/out/size/report.json")).unwrap();
    let v: Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(v["command"], "size");
    assert_eq!(v["verdict"], "pass");
    let sizes = v["sizes"].as_array().unwrap();
    assert_eq!(sizes.len(), 2, "{sizes:?}");
    let names: Vec<&str> = sizes
        .iter()
        .map(|s| s["target"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["app", "core"]);
    assert_eq!(sizes[0]["kind"], "executable");
    assert_eq!(sizes[1]["kind"], "shared-library");
    assert!(sizes[0]["sections"]["text"].as_u64().unwrap() > 0);
    assert!(sizes[0]["sections"]["total"].as_u64().unwrap() > 0);
    assert!(sizes[0]["file_bytes"].as_u64().unwrap() > 0);
    assert!(sizes[0]["stripped_bytes"].as_u64().unwrap() > 0);

    let md = fs::read_to_string(dir.path().join(".temper/out/size/report.md")).unwrap();
    assert!(md.contains("## Binary sizes"), "{md}");
    assert!(md.contains("| app |"), "{md}");
    assert!(md.contains("| core |"), "{md}");
    let summary = fs::read_to_string(dir.path().join("summary.md")).unwrap();
    assert!(summary.contains("# temper size: pass"), "{summary}");
}

#[test]
fn head_only_max_bytes_gate_and_target_filter() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_sample_project(dir.path(), "");
    fs::write(dir.path().join("temper.toml"), "[size]\nmax_bytes = 1\n").unwrap();

    let out = temper(dir.path(), &["size", "--targets", "app"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    let report_json = fs::read_to_string(dir.path().join(".temper/out/size/report.json")).unwrap();
    let v: Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(v["verdict"], "fail");
    assert_eq!(v["sizes"].as_array().unwrap().len(), 1);
    assert_eq!(v["sizes"][0]["target"], "app");

    // Unknown target exits 2.
    let bad = temper(dir.path(), &["size", "--targets", "does_not_exist"]);
    assert_eq!(bad.status.code(), Some(2));
}

#[test]
fn base_comparison_detects_template_bloat_regression_and_cleans_worktrees() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    write_sample_project(root, "");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    // Add a large template instantiation + rodata payload to trigger >5% regression.
    let bloat = r#"
template <int N>
__attribute__((noinline)) int bloat_template(int x) {
    static const int table[1024] = { N, N + 1, N + 2, N + 3 };
    return table[x & 1023] + bloat_template<N - 1>(x + 1);
}
template <>
__attribute__((noinline)) int bloat_template<0>(int x) {
    return x;
}
volatile int sink = 0;
__attribute__((constructor)) void trigger_bloat() {
    sink = bloat_template<8>(1);
}
"#;
    write_sample_project(root, bloat);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "add template bloat"]);

    let out = temper(root, &["size", "--base", "HEAD~1", "--targets", "app"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    let report_json = fs::read_to_string(root.join(".temper/out/size/report.json")).unwrap();
    let v: Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(v["verdict"], "fail");
    let cmp = v["size_comparison"].as_array().unwrap();
    assert_eq!(cmp.len(), 1);
    assert_eq!(cmp[0]["target"], "app");
    assert_eq!(cmp[0]["class"], "regression");
    assert!(cmp[0]["delta_total"].as_i64().unwrap() > 0);
    assert!(cmp[0]["delta_pct"].as_f64().unwrap() > 5.0);
    let sym_deltas = cmp[0]["top_symbol_deltas"].as_array().unwrap();
    assert!(
        sym_deltas.iter().any(|s| s["is_template"] == true),
        "expected template symbol in deltas: {sym_deltas:?}"
    );

    let md = fs::read_to_string(root.join(".temper/out/size/report.md")).unwrap();
    assert!(md.contains("## Size comparison"), "{md}");
    assert!(md.contains("Top symbol deltas: app"), "{md}");

    // Detached worktree must be cleaned up.
    let wt_dir = root.join(".temper/out/worktrees");
    if wt_dir.exists() {
        assert_eq!(fs::read_dir(&wt_dir).unwrap().count(), 0);
    }
}

#[test]
fn base_comparison_passes_when_unchanged() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git(root, &["init", "-b", "main"]);
    write_sample_project(root, "");
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "initial"]);

    let out = temper(
        root,
        &[
            "size",
            "--base",
            "HEAD",
            "--head",
            "HEAD",
            "--targets",
            "app",
        ],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let report_json = fs::read_to_string(root.join(".temper/out/size/report.json")).unwrap();
    let v: Value = serde_json::from_str(&report_json).unwrap();
    assert_eq!(v["verdict"], "pass");
    assert_eq!(v["size_comparison"][0]["delta_total"], 0);
    assert_eq!(v["size_comparison"][0]["class"], "pass");
}

#[test]
fn head_without_base_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("CMakeLists.txt"), "project(p CXX)\n").unwrap();
    let out = temper(dir.path(), &["size", "--head", "HEAD"]);
    assert_eq!(out.status.code(), Some(2));
}
