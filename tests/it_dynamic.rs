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
        "tsan test-failure CMakeLists.txt:0",
    ] {
        assert!(found.iter().any(|f| f == want), "{want} not in {found:#?}");
    }
    // GCC (-O1) attributes the data race in bump() to line 7, Clang to line 8.
    assert!(
        found
            .iter()
            .any(|f| f == "tsan tsan/data-race helpers.cpp:7"
                || f == "tsan tsan/data-race helpers.cpp:8"),
        "tsan/data-race in helpers.cpp not in {found:#?}"
    );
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

    // T13 AC1 (R10, R20): sanitizer builds do not force -DCMAKE_C_COMPILER or -DCMAKE_CXX_COMPILER.
    let commands = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        !commands.contains("-DCMAKE_C_COMPILER=") && !commands.contains("-DCMAKE_CXX_COMPILER="),
        "expected project default compiler without forced override:\n{commands}"
    );
    // T13 AC2 (R21, R22): report records the actual GCC compiler used in the Docker image.
    for tool in report["tools"].as_array().unwrap() {
        let ver = tool["version"].as_str().unwrap();
        assert!(
            ver.starts_with("gcc "),
            "expected gcc version for {}: {ver}",
            tool["name"]
        );
    }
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

/// A copy of `clean/` whose test also links a function it never calls.
fn partly_covered() -> tempfile::TempDir {
    let project = copy_project("clean");
    let root = project.path();
    let extra =
        "int magnitude(int x) {\n    if (x > 0) {\n        return x;\n    }\n    return -x;\n}\n";
    fs::write(root.join("extra.cpp"), extra).unwrap();
    let mut cmake = fs::read_to_string(root.join("CMakeLists.txt")).unwrap();
    cmake.push_str("target_sources(clean_test PRIVATE extra.cpp)\n");
    fs::write(root.join("CMakeLists.txt"), cmake).unwrap();
    project
}

// T14 AC2 (R10, R24): coverage uses the project's GCC compiler (Docker default) with --coverage
// and gcov, reports per-file and total line/function coverage, and enforces min_line_coverage.
#[test]
fn t9_ac1_ac3_coverage_is_reported_and_gated() {
    if !have_tools() {
        return;
    }
    let project = partly_covered();
    let root = project.path();
    fs::write(
        root.join("temper.toml"),
        "[dynamic]\nmin_line_coverage = 90\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "coverage"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let ver = report["tools"][0]["version"].as_str().unwrap();
    assert!(ver.starts_with("gcc "), "expected gcc coverage: {ver}");
    let commands = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        !commands.contains("-DCMAKE_C_COMPILER=") && !commands.contains("-DCMAKE_CXX_COMPILER="),
        "coverage should not force compiler:\n{commands}"
    );
    let coverage = &report["coverage"];
    assert!(
        coverage["lines"]["covered"].as_u64().unwrap() > 0,
        "{coverage:#}"
    );
    assert!(
        coverage["lines"]["covered"].as_u64().unwrap()
            < coverage["lines"]["count"].as_u64().unwrap(),
        "{coverage:#}"
    );
    assert_eq!(coverage["functions"]["covered"], 2, "{coverage:#}");
    let extra = coverage["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["path"] == "extra.cpp")
        .unwrap();
    assert_eq!(extra["lines"]["covered"].as_u64(), Some(0), "{extra:#}");
    assert!(extra["lines"]["count"].as_u64().unwrap() > 0, "{extra:#}");
    let md = fs::read_to_string(root.join(".temper/out/dynamic/report.md")).unwrap();
    assert!(
        md.contains("## Coverage") && md.contains("extra.cpp"),
        "{md}"
    );
    let lcov = fs::read_to_string(root.join(".temper/out/dynamic/lcov.info")).unwrap();
    assert!(
        lcov.contains("SF:clean.cpp\n")
            && lcov.contains("SF:extra.cpp\n")
            && lcov.contains("end_of_record\n"),
        "{lcov}"
    );

    fs::write(
        root.join("temper.toml"),
        "[dynamic]\nmin_line_coverage = 30\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "coverage"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// T14 AC4 (R24): when a project selects Clang via project.cmake_args, coverage uses llvm-cov and
// enforces dynamic.min_line_coverage.
#[test]
fn t14_ac4_clang_coverage_via_cmake_args() {
    if !have_tools() {
        return;
    }
    let project = partly_covered();
    let root = project.path();
    let clang_cfg = "[project]\ncmake_args = [\"-DCMAKE_C_COMPILER=clang\", \"-DCMAKE_CXX_COMPILER=clang++\"]\n";
    fs::write(
        root.join("temper.toml"),
        format!("{clang_cfg}[dynamic]\nmin_line_coverage = 90\n"),
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "coverage"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let ver = report["tools"][0]["version"].as_str().unwrap();
    assert!(ver.starts_with("clang "), "expected clang coverage: {ver}");
    let coverage = &report["coverage"];
    assert_eq!(coverage["lines"]["covered"], 5, "{coverage:#}");
    assert_eq!(coverage["lines"]["count"], 11, "{coverage:#}");
    assert_eq!(coverage["functions"]["covered"], 2, "{coverage:#}");
    let lcov = fs::read_to_string(root.join(".temper/out/dynamic/lcov.info")).unwrap();
    assert!(
        lcov.contains("SF:clean.cpp\n")
            && lcov.contains("SF:extra.cpp\n")
            && lcov.contains("end_of_record\n")
            && !lcov.contains("/usr/include/"),
        "{lcov}"
    );

    fs::write(
        root.join("temper.toml"),
        format!("{clang_cfg}[dynamic]\nmin_line_coverage = 40\n"),
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "coverage"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

// T13 AC3 (R20, R21): when a project selects Clang via project.cmake_args, temper builds with
// Clang, records Clang in report.json, passes on clean and gates on buggy.
#[test]
fn t13_ac3_clang_configured_via_cmake_args() {
    if !have_tools() {
        return;
    }
    let clang_cfg = "[project]\ncmake_args = [\"-DCMAKE_C_COMPILER=clang\", \"-DCMAKE_CXX_COMPILER=clang++\"]\n";

    let clean = copy_project("clean");
    fs::write(clean.path().join("temper.toml"), clang_cfg).unwrap();
    let out = temper(clean.path(), &["dynamic", "--profiles", "asan-ubsan,tsan"]);
    let clean_report = report(clean.path());
    assert_eq!(out.status.code(), Some(0), "{clean_report:#}");
    for tool in clean_report["tools"].as_array().unwrap() {
        let ver = tool["version"].as_str().unwrap();
        assert!(
            ver.starts_with("clang "),
            "expected clang version for {}: {ver}",
            tool["name"]
        );
    }

    let buggy = copy_project("buggy");
    fs::write(buggy.path().join("temper.toml"), clang_cfg).unwrap();
    let out = temper(buggy.path(), &["dynamic", "--profiles", "asan-ubsan"]);
    let buggy_report = report(buggy.path());
    assert_eq!(out.status.code(), Some(1), "{buggy_report:#}");
    let ver = buggy_report["tools"][0]["version"].as_str().unwrap();
    assert!(ver.starts_with("clang "), "expected clang version: {ver}");
}

// T15 AC1 (R3, R24): dynamic.exclude omits matching files from coverage files and totals.
#[test]
fn t15_ac1_dynamic_exclude_omits_files_from_coverage() {
    if !have_tools() {
        return;
    }
    let project = partly_covered();
    let root = project.path();
    fs::write(
        root.join("temper.toml"),
        "[dynamic]\nexclude = [\"extra.cpp\"]\nmin_line_coverage = 95\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "coverage"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(0), "{report:#}");
    let files = report["coverage"]["files"].as_array().unwrap();
    assert!(
        !files.iter().any(|f| f["path"] == "extra.cpp"),
        "{files:#?}"
    );
    assert_eq!(
        report["coverage"]["lines"]["percent"].as_f64(),
        Some(100.0),
        "{report:#}"
    );
}

// T15 AC2 (R3, R21): configured sanitizer suppression files suppress matching reports.
#[test]
fn t15_ac2_tsan_suppression_file_suppresses_race() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    fs::write(root.join("tsan.supp"), "race:bump\n").unwrap();
    fs::write(
        root.join("temper.toml"),
        "[dynamic]\nctest_args = [\"-R\", \"race\"]\ntsan_suppressions = \"tsan.supp\"\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "tsan"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(0), "{report:#}");
    assert_eq!(
        report["findings"].as_array().unwrap().len(),
        0,
        "{report:#}"
    );
}

// T15 AC3 (R3): a missing suppression file fails with exit 2 naming the file before CTest runs.
#[test]
fn t15_ac3_missing_suppression_file_exits_2() {
    if !have_tools() {
        return;
    }
    let project = copy_project("clean");
    let root = project.path();
    fs::write(
        root.join("temper.toml"),
        "[dynamic]\nlsan_suppressions = \"missing.supp\"\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "asan-ubsan"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(stderr.contains("missing.supp"), "{stderr}");
}

// T16 AC1 (R21, R22): when two CTest cases share one executable, a sanitizer report in one does
// not mask a plain non-zero exit in the other.
#[test]
fn t16_ac1_shared_binary_does_not_mask_plain_failure() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(shared CXX)\n\
         enable_testing()\n\
         add_executable(shared_test main.cpp)\n\
         add_test(NAME uaf_case COMMAND shared_test --uaf)\n\
         add_test(NAME plain_case COMMAND shared_test --plain)\n",
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        "#include <cstring>\n\
         int main(int argc, char** argv) {\n\
             if (argc > 1 && std::strcmp(argv[1], \"--uaf\") == 0) {\n\
                 int* p = new int[2]{1, 2};\n\
                 delete[] p;\n\
                 return p[0];\n\
             }\n\
             return 1;\n\
         }\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "asan-ubsan"]);
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["rule_id"] == "asan/heap-use-after-free"),
        "{findings:#?}"
    );
    assert!(
        findings.iter().any(|f| f["rule_id"] == "test-failure"
            && f["message"].as_str().unwrap().contains("plain_case")),
        "expected plain_case test-failure not masked by uaf_case: {findings:#?}"
    );
}

#[test]
fn msan_detects_uninitialized_read_on_clang_and_skips_on_gcc() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(msan_demo CXX)\n\
         enable_testing()\n\
         add_executable(uninit_test main.cpp)\n\
         add_test(NAME uninit_case COMMAND uninit_test)\n",
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        "int main() {\n\
             int* a = new int[4];\n\
             a[0] = 0;\n\
             int x = a[2];\n\
             delete[] a;\n\
             return x ? 1 : 0;\n\
         }\n",
    )
    .unwrap();

    // Default compiler in Docker is GCC -> msan skips cleanly with exit 0.
    let out = temper(root, &["dynamic", "--profiles", "msan"]);
    let rep = report(root);
    assert_eq!(out.status.code(), Some(0), "{rep:#}");
    assert!(
        rep["tools"][0]["version"]
            .as_str()
            .unwrap()
            .starts_with("skipped: needs Clang"),
        "{rep:#}"
    );

    // With Clang, MSan catches the uninitialized read and fails the gate.
    fs::write(
        root.join("temper.toml"),
        "[project]\ncmake_args = [\"-DCMAKE_C_COMPILER=clang\", \"-DCMAKE_CXX_COMPILER=clang++\"]\n",
    )
    .unwrap();
    let out = temper(root, &["dynamic", "--profiles", "msan"]);
    let rep = report(root);
    assert_eq!(out.status.code(), Some(1), "{rep:#}");
    let findings = rep["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["rule_id"] == "msan/use-of-uninitialized-value" && f["path"] == "main.cpp"),
        "{findings:#?}"
    );
}

#[test]
fn valgrind_passes_clean_and_catches_buggy_uaf() {
    if !have_tools() || Command::new("valgrind").arg("--version").output().is_err() {
        return;
    }
    let clean = copy_project("clean");
    let out = temper(clean.path(), &["dynamic", "--profiles", "valgrind"]);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let buggy = copy_project("buggy");
    fs::write(
        buggy.path().join("temper.toml"),
        "[dynamic]\nctest_args = [\"-R\", \"use_after_free\"]\n",
    )
    .unwrap();
    let out = temper(buggy.path(), &["dynamic", "--profiles", "valgrind"]);
    let rep = report(buggy.path());
    assert_eq!(out.status.code(), Some(1), "{rep:#}");
    let findings = rep["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| {
            f["tool"] == "valgrind"
                && f["rule_id"]
                    .as_str()
                    .unwrap()
                    .starts_with("valgrind/InvalidRead")
        }),
        "{findings:#?}"
    );
}

#[test]
fn remote_dynamic_runs_sanitizers_and_coverage_over_ssh() {
    if !have_tools() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let fake_bin = tempfile::tempdir().unwrap();
    let ssh_script = "#!/bin/sh
for arg in \"$@\"; do
  if [ \"$arg\" = \"-V\" ]; then
    echo 'OpenSSH_9.6p1' >&2
    exit 0
  fi
  if [ \"$arg\" = \"exit\" ]; then
    exit 0
  fi
done
for last; do :; done
exec /bin/sh -c \"$last\"
";
    let scp_script = "#!/bin/sh
found_dd=0
srcs=\"\"
last=\"\"
for arg in \"$@\"; do
  if [ \"$found_dd\" -eq 0 ]; then
    if [ \"$arg\" = \"--\" ]; then
      found_dd=1
    fi
    continue
  fi
  if [ -n \"$last\" ]; then
    srcs=\"$srcs $last\"
  fi
  last=\"$arg\"
done
# Strip host: prefix from either source (pull) or dest (push).
dest=\"${last#*:}\"
for s in $srcs; do
  cp -r -p \"${s#*:}\" \"$dest\"
done
";
    for (name, body) in [("ssh", ssh_script), ("scp", scp_script)] {
        let p = fake_bin.path().join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let path_env = format!(
        "{}:{}",
        fake_bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );

    // 1. Clean project: asan-ubsan + coverage passes and exports lcov.info.
    let remote_root = tempfile::tempdir().unwrap();
    let clean = copy_project("clean");
    fs::write(
        clean.path().join("temper.toml"),
        format!(
            "[remotes.board]\nhost = \"dev@fake-board\"\nremote_dir = \"{}\"\n",
            remote_root.path().display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(clean.path())
        .args([
            "dynamic",
            "--profiles",
            "asan-ubsan,coverage",
            "--remote",
            "board",
        ])
        .env("PATH", &path_env)
        .output()
        .expect("failed to start temper");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");
    let rep = report(clean.path());
    assert_eq!(rep["verdict"], "pass", "{rep:#}");
    assert_eq!(rep["environment"]["remote"], "board");
    assert_eq!(rep["environment"]["remote_host"], "dev@fake-board");
    assert!(
        rep["coverage"]["lines"]["covered"].as_u64().unwrap() > 0,
        "{rep:#}"
    );
    assert!(clean.path().join(".temper/out/dynamic/lcov.info").is_file());
    let leftover: Vec<_> = fs::read_dir(remote_root.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("run-"))
        .collect();
    assert!(
        leftover.is_empty(),
        "remote staging dir not cleaned up: {leftover:?}"
    );

    // 2. Buggy project: remote ASan/UBSan catches heap-use-after-free and fails gate.
    let buggy = copy_project("buggy");
    fs::write(
        buggy.path().join("temper.toml"),
        format!(
            "[remotes.board]\nhost = \"dev@fake-board\"\nremote_dir = \"{}\"\n",
            remote_root.path().display()
        ),
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(buggy.path())
        .args(["dynamic", "--profiles", "asan-ubsan", "--remote", "board"])
        .env("PATH", &path_env)
        .output()
        .expect("failed to start temper");
    let rep = report(buggy.path());
    assert_eq!(out.status.code(), Some(1), "{rep:#}");
    let findings = rep["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["rule_id"] == "asan/heap-use-after-free"),
        "{findings:#?}"
    );
}

fn git_cmd(root: &Path, args: &[&str]) {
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

fn run_diff_coverage_scenario(cmake_args: &str) {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    git_cmd(root, &["init", "-b", "main"]);
    fs::write(
        root.join("CMakeLists.txt"),
        r#"cmake_minimum_required(VERSION 3.20)
project(diffcov CXX)
enable_testing()
add_executable(unit_tests main.cpp math.cpp)
add_test(NAME unit_tests COMMAND unit_tests)
"#,
    )
    .unwrap();
    // Legacy file with lots of uncovered code (~25% overall coverage).
    fs::write(
        root.join("math.cpp"),
        r#"int legacy_uncovered(int x) {
    int a = x + 1;
    int b = a * 2;
    int c = b - 3;
    int d = c + 4;
    return d;
}
int base_ok(int x) { return x + 1; }
"#,
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        r#"int base_ok(int x);
int main() { return base_ok(1) == 2 ? 0 : 1; }
"#,
    )
    .unwrap();
    fs::write(
        root.join("temper.toml"),
        format!("{cmake_args}[dynamic]\nmin_diff_line_coverage = 80.0\n"),
    )
    .unwrap();
    git_cmd(root, &["add", "."]);
    git_cmd(root, &["commit", "-m", "legacy"]);

    // Add a new function without testing it: diff coverage is 0% -> gate fails (exit 1).
    fs::write(
        root.join("math.cpp"),
        r#"int legacy_uncovered(int x) {
    int a = x + 1;
    int b = a * 2;
    int c = b - 3;
    int d = c + 4;
    return d;
}
int base_ok(int x) { return x + 1; }
int new_feature(int x) {
    int y = x * 3;
    return y + 7;
}
"#,
    )
    .unwrap();
    let fail = temper(
        root,
        &[
            "dynamic",
            "--profiles",
            "coverage",
            "--changed-since",
            "HEAD",
        ],
    );
    let stderr = String::from_utf8_lossy(&fail.stderr);
    assert_eq!(fail.status.code(), Some(1), "stderr: {stderr}");
    let rep = report(root);
    assert_eq!(rep["verdict"], "fail");
    let diff = &rep["coverage"]["diff"];
    assert_eq!(diff["base_ref"], "HEAD");
    assert_eq!(diff["lines"]["covered"], 0);
    assert!(diff["lines"]["count"].as_u64().unwrap() >= 2, "{diff:#}");
    let md = fs::read_to_string(root.join(".temper/out/dynamic/report.md")).unwrap();
    assert!(md.contains("### Diff coverage (since HEAD)"), "{md}");

    // Now test new_feature(): diff coverage is 100%, so gate passes even though legacy is uncovered.
    fs::write(
        root.join("main.cpp"),
        r#"int base_ok(int x);
int new_feature(int x);
int main() { return (base_ok(1) == 2 && new_feature(2) == 13) ? 0 : 1; }
"#,
    )
    .unwrap();
    let pass = temper(
        root,
        &[
            "dynamic",
            "--profiles",
            "coverage",
            "--changed-since",
            "HEAD",
        ],
    );
    let stderr = String::from_utf8_lossy(&pass.stderr);
    assert_eq!(pass.status.code(), Some(0), "stderr: {stderr}");
    let rep = report(root);
    assert_eq!(rep["verdict"], "pass");
    assert_eq!(rep["coverage"]["diff"]["lines"]["percent"], 100.0);
    assert!(
        rep["coverage"]["lines"]["percent"].as_f64().unwrap() < 80.0,
        "overall coverage should still be low: {rep:#}"
    );
}

#[test]
fn diff_coverage_gates_newly_added_lines_gcc() {
    if !have_tools() {
        return;
    }
    run_diff_coverage_scenario("");
}

#[test]
fn diff_coverage_gates_newly_added_lines_clang() {
    if !have_tools() {
        return;
    }
    run_diff_coverage_scenario("[project]\ncmake_args = [\"-DCMAKE_CXX_COMPILER=clang++\"]\n");
}
