//! End-to-end integration tests for `temper build-time` (`.ninja_log`, Clang `-ftime-trace`,
//! absolute gates, and `--base` comparison via detached git worktrees).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

fn have_tools(tools: &[&str]) -> bool {
    let ok = tools
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs {tools:?}");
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

fn write_project(root: &Path, main_body: &str) {
    fs::write(
        root.join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.20)
project(bt_demo CXX)
set(CMAKE_CXX_STANDARD 17)
add_executable(app main.cpp helper.cpp)
"#,
    )
    .unwrap();
    fs::write(
        root.join("heavy.hpp"),
        r#"#pragma once
#include <vector>
#include <algorithm>

template <typename T>
struct Box {
    std::vector<T> items;
    T sum() const {
        T acc{};
        for (const auto& x : items) acc += x;
        return acc;
    }
};
"#,
    )
    .unwrap();
    fs::write(
        root.join("helper.cpp"),
        r#"#include "heavy.hpp"
int helper_sum() {
    Box<int> b{{1, 2, 3, 4}};
    return b.sum();
}
"#,
    )
    .unwrap();
    fs::write(root.join("main.cpp"), main_body).unwrap();
}

#[test]
fn head_without_base_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("CMakeLists.txt"), "project(x)\n").unwrap();
    let out = temper(dir.path(), &["build-time", "--head", "HEAD"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--head requires --base"));
}

#[test]
fn clang_time_trace_reports_slowest_units_headers_and_templates() {
    if !have_tools(&["cmake", "ninja", "clang++"]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_project(
        dir.path(),
        r#"#include "heavy.hpp"
#include <cstdio>
int helper_sum();
int main() {
    Box<double> b{{1.0, 2.0, 3.0}};
    std::printf("%d %.1f\n", helper_sum(), b.sum());
    return 0;
}
"#,
    );
    fs::write(
        dir.path().join("temper.toml"),
        "[project]\ncmake_args = [\"-DCMAKE_CXX_COMPILER=clang++\"]\n",
    )
    .unwrap();

    let out = temper(dir.path(), &["build-time", "--top", "5"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/build-time/report.json")).unwrap(),
    )
    .unwrap();
    let bt = &report_json["build_time"];
    assert_eq!(bt["has_time_trace"], true);
    assert_eq!(bt["unit_count"], 2);
    let units = bt["slowest_units"].as_array().unwrap();
    assert_eq!(units.len(), 2);
    assert!(units.iter().any(|u| u["source"] == "main.cpp"));
    assert!(units.iter().any(|u| u["source"] == "helper.cpp"));

    let headers = bt["heaviest_headers"].as_array().unwrap();
    assert!(!headers.is_empty(), "expected headers from -ftime-trace");
    assert!(
        headers
            .iter()
            .any(|h| h["header"].as_str().unwrap_or("").ends_with("heavy.hpp")),
        "expected heavy.hpp in headers: {headers:?}"
    );
    let templates = bt["heaviest_templates"].as_array().unwrap();
    assert!(
        !templates.is_empty(),
        "expected template instantiations from -ftime-trace"
    );

    let md = fs::read_to_string(dir.path().join(".temper/out/build-time/report.md")).unwrap();
    assert!(md.contains("## Build-Time Profile"));
    assert!(md.contains("### Slowest Translation Units"));
    assert!(md.contains("### Heaviest Headers (-ftime-trace)"));
    assert!(md.contains("### Heaviest Template Instantiations (-ftime-trace)"));
}

#[test]
fn gcc_ninja_log_reports_slowest_units_without_time_trace() {
    if !have_tools(&["cmake", "ninja", "g++"]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_project(
        dir.path(),
        r#"#include "heavy.hpp"
int helper_sum();
int main() { return helper_sum() == 10 ? 0 : 1; }
"#,
    );
    fs::write(
        dir.path().join("temper.toml"),
        "[project]\ncmake_args = [\"-DCMAKE_CXX_COMPILER=g++\"]\n",
    )
    .unwrap();

    let out = temper(dir.path(), &["build-time"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/build-time/report.json")).unwrap(),
    )
    .unwrap();
    let bt = &report_json["build_time"];
    assert_eq!(bt["has_time_trace"], false);
    assert_eq!(bt["unit_count"], 2);
    let units = bt["slowest_units"].as_array().unwrap();
    assert_eq!(units.len(), 2);

    let md = fs::read_to_string(dir.path().join(".temper/out/build-time/report.md")).unwrap();
    assert!(md.contains("Header and template breakdowns require Clang"));
}

#[test]
fn head_only_max_total_ms_gate_fails() {
    if !have_tools(&["cmake", "ninja", "c++"]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    write_project(
        dir.path(),
        r#"#include "heavy.hpp"
#include <iostream>
int helper_sum();
int main() { std::cout << helper_sum() << '\n'; return 0; }
"#,
    );
    fs::write(
        dir.path().join("temper.toml"),
        "[build_time]\nmax_total_ms = 1\n",
    )
    .unwrap();

    let out = temper(dir.path(), &["build-time"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/build-time/report.json")).unwrap(),
    )
    .unwrap();
    let reasons = report_json["build_time"]["gate_reasons"]
        .as_array()
        .unwrap();
    assert!(!reasons.is_empty());
}

#[test]
fn base_comparison_gates_regression_and_cleans_worktrees() {
    if !have_tools(&["cmake", "ninja", "c++", "git"]) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.20)
project(bt_cmp CXX)
set(CMAKE_CXX_STANDARD 17)
add_executable(app main.cpp)
"#,
    )
    .unwrap();
    fs::write(dir.path().join("main.cpp"), "int main() { return 0; }\n").unwrap();
    fs::write(
        dir.path().join("temper.toml"),
        "[build_time]\nmax_delta_pct = 5.0\nmax_delta_ms = 20\n",
    )
    .unwrap();

    git(dir.path(), &["init", "-q"]);
    git(dir.path(), &["add", "."]);
    git(dir.path(), &["commit", "-q", "-m", "base"]);

    // Pull in heavy standard library headers (<regex>, <iostream>, <map>, <algorithm>) to cause a
    // large, unmistakable compile-time increase relative to an empty `main()`.
    fs::write(
        dir.path().join("main.cpp"),
        r#"#include <algorithm>
#include <iostream>
#include <map>
#include <regex>
#include <string>
#include <vector>

int main() {
    std::regex re("[a-z]+");
    std::map<std::string, std::vector<int>> m;
    m["abc"] = {3, 1, 2};
    std::sort(m["abc"].begin(), m["abc"].end());
    std::cout << std::regex_match(std::string("abc"), re) << '\n';
    return 0;
}
"#,
    )
    .unwrap();

    let out = temper(dir.path(), &["build-time", "--base", "HEAD"]);
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let report_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/build-time/report.json")).unwrap(),
    )
    .unwrap();
    let cmp = &report_json["build_time_comparison"];
    assert_eq!(cmp["class"], "regression");
    assert!(cmp["delta_ms"].as_i64().unwrap() > 20);
    let regs = cmp["top_regressions"].as_array().unwrap();
    assert!(regs.iter().any(|u| u["source"] == "main.cpp"));

    let md = fs::read_to_string(dir.path().join(".temper/out/build-time/report.md")).unwrap();
    assert!(md.contains("## Build-Time Comparison"));
    assert!(md.contains("### Slowest Regressing Translation Units"));

    // Detached worktree must be cleaned up.
    let wt = Command::new("git")
        .current_dir(dir.path())
        .args(["worktree", "list", "--porcelain"])
        .output()
        .unwrap();
    let wt_count = String::from_utf8_lossy(&wt.stdout)
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count();
    assert_eq!(wt_count, 1, "worktree left behind");
}
