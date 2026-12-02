//! `temper dynamic` on the fixture projects (R15, R20, R21, R22, R23, R32, R33). Needs CMake,
//! CTest and a sanitizer-capable clang, so it runs in the Docker image and skips elsewhere.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const PROJECTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/projects");

fn have_tools() -> bool {
    let ok = ["cmake", "ctest", "clang++"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, ctest and clang++");
    }
    ok
}

/// A copy of a fixture project, so `.temper/` lands in a temp dir.
fn copy_project(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(Path::new(PROJECTS).join(name)).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
    }
    dir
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

fn report(root: &Path) -> Value {
    let text = fs::read_to_string(root.join(".temper/out/dynamic/report.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

// AC1 (R20), AC2 (R21), AC3 (R22), AC5 (R15, R32, R33): both sanitizer profiles build and run
// the tests; each sanitizer report becomes a finding at its first project frame, the failing
// test without a report becomes a test-failure finding, and the gate fails.
#[test]
fn ac1_ac2_ac3_ac5_buggy_project_fails_the_gate() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    let out = temper(root, &["dynamic"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    assert_eq!(
        report["tool_errors"].as_array().unwrap().len(),
        0,
        "{report:#}"
    );

    let found: Vec<String> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{} {} {}:{}",
                f["tool"].as_str().unwrap(),
                f["rule_id"].as_str().unwrap(),
                f["path"].as_str().unwrap(),
                f["line"]
            )
        })
        .collect();
    for want in [
        "asan-ubsan asan/heap-use-after-free use_after_free_test.cpp:7",
        "asan-ubsan ubsan/signed-integer-overflow helpers.cpp:4",
        "asan-ubsan test-failure CMakeLists.txt:0",
        "tsan tsan/data-race helpers.cpp:8",
        "tsan test-failure CMakeLists.txt:0",
    ] {
        assert!(found.iter().any(|f| f == want), "{want} not in {found:#?}");
    }
    // Tests with a sanitizer report are not also reported as plain test failures.
    assert_eq!(
        found.iter().filter(|f| f.contains("test-failure")).count(),
        2,
        "{found:#?}"
    );
    let failure = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["rule_id"] == "test-failure")
        .unwrap();
    assert!(
        failure["message"]
            .as_str()
            .unwrap()
            .contains("plain_failure"),
        "{failure:#}"
    );

    let logs: Vec<_> = fs::read_dir(root.join(".temper/out/logs/asan-ubsan"))
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        logs.iter().any(|n| n.contains("use_after_free_test")),
        "{logs:?}"
    );

    let sarif: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/dynamic/findings.sarif")).unwrap(),
    )
    .unwrap();
    assert_eq!(sarif["runs"].as_array().unwrap().len(), 2);
    assert!(root.join(".temper/out/dynamic/report.md").is_file());
    assert!(
        fs::read_to_string(root.join("summary.md"))
            .unwrap()
            .contains("# temper dynamic: fail")
    );
}

// AC1 (R20): a project whose tests pass under both sanitizers passes.
#[test]
fn ac1_clean_project_passes() {
    if !have_tools() {
        return;
    }
    let project = copy_project("clean");
    let out = temper(project.path(), &["dynamic"]);
    let report = report(project.path());
    assert_eq!(out.status.code(), Some(0), "{report:#}");
    assert_eq!(
        report["findings"].as_array().unwrap().len(),
        0,
        "{report:#}"
    );
}

// AC4 (R23): CTest finding no tests exits 3 and says so.
#[test]
fn ac4_no_tests_exits_3() {
    if !have_tools() {
        return;
    }
    let project = copy_project("no_tests");
    let out = temper(project.path(), &["dynamic", "--profiles", "asan-ubsan"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("no tests"), "{stderr}");
}
