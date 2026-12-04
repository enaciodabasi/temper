//! `temper static` on the fixture projects (R12, R13, R15, R17, R18, R32, R33). Needs clang-tidy
//! and cppcheck, so it runs in the Docker image and skips elsewhere.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const PROJECTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/projects");

fn have_tools() -> bool {
    let ok = ["cmake", "clang-tidy", "cppcheck"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, clang-tidy and cppcheck");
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

fn temper(root: &Path, args: &[&str], summary: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(args)
        .env("GITHUB_STEP_SUMMARY", summary)
        .output()
        .expect("failed to start temper")
}

fn report(root: &Path) -> Value {
    let text = fs::read_to_string(root.join(".temper/out/static/report.json")).unwrap();
    serde_json::from_str(&text).unwrap()
}

// AC1 (R12), AC2 (R13), AC4 (R15, R17), AC6 (R32, R33): both analyzers run over every unit of
// buggy/ with a clang-family database, the known defects fail the gate, and SARIF, reports and
// the step summary are written.
#[test]
fn ac1_ac2_ac4_ac6_buggy_project_fails_the_gate() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    let summary = root.join("summary.md");
    let out = temper(root, &["static", "--jobs", "2"], &summary);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    let report = report(root);
    assert_eq!(
        report["tool_errors"].as_array().unwrap().len(),
        0,
        "{report:#}"
    );
    let rules: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{}:{}",
                f["tool"].as_str().unwrap(),
                f["rule_id"].as_str().unwrap()
            )
        })
        .collect();
    for want in [
        "clang-tidy:clang-analyzer-core.NullDereference",
        "clang-tidy:clang-analyzer-core.uninitialized.UndefReturn",
        "cppcheck:nullPointer",
        "cppcheck:uninitvar",
    ] {
        assert!(rules.iter().any(|r| r == want), "{want} not in {rules:?}");
    }

    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    for unit in ["null.cpp", "uninit.cpp"] {
        let runs = log
            .lines()
            .filter(|l| l.contains("cmd=clang-tidy") && l.contains(unit))
            .count();
        assert_eq!(runs, 1, "{unit}:\n{log}");
    }
    // AC3 (T7): gcc-analyzer is opt-in, so the default run never compiles with -fanalyzer.
    assert!(!log.contains("-fanalyzer"), "{log}");
    let build_db =
        fs::read_to_string(root.join(".temper/out/build/static/compile_commands.json")).unwrap();
    let clang_db =
        fs::read_to_string(root.join(".temper/out/static/compdb-clang/compile_commands.json"))
            .unwrap();
    assert!(build_db.contains("-fconcepts-diagnostics-depth=2"));
    assert!(!clang_db.contains("-fconcepts-diagnostics-depth"));

    let sarif: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/static/findings.sarif")).unwrap(),
    )
    .unwrap();
    assert_eq!(sarif["runs"].as_array().unwrap().len(), 2);
    assert!(root.join(".temper/out/static/report.md").is_file());
    assert!(
        fs::read_to_string(&summary)
            .unwrap()
            .contains("# temper static: fail")
    );
}

// AC5 (R18) and AC4 (R17): --update-baseline exits 0 although the gate fails, and the next run
// passes because every finding is baselined.
#[test]
fn ac5_ac4_update_baseline_then_pass() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    let summary = root.join("summary.md");
    let out = temper(root, &["static", "--update-baseline"], &summary);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let baseline = fs::read_to_string(root.join(".temper/baseline.json")).unwrap();
    assert!(
        baseline.contains("\"clang-tidy\"") && baseline.contains("\"cppcheck\""),
        "{baseline}"
    );

    let out = temper(root, &["static"], &summary);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report(root)["counts"]["new"], 0);
}

// AC4 (R17): a project without defects passes.
#[test]
fn ac4_clean_project_passes() {
    if !have_tools() {
        return;
    }
    let project = copy_project("clean");
    let out = temper(
        project.path(),
        &["static"],
        &project.path().join("summary.md"),
    );
    let report = report(project.path());
    assert_eq!(out.status.code(), Some(0), "{report:#}");
}

// AC3 (R19) and AC5 (R18): a clang-tidy failure on a unit is a tool error, exits 3 and leaves the
// baseline unwritten; an excluded unit is not analyzed at all.
#[test]
fn ac3_ac5_tool_error_exits_3_without_baseline() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    // `-*` enables no checks, so clang-tidy fails on every unit it analyzes.
    // Only null.cpp is left to analyze: the other units, including the sanitizer tests, are excluded.
    let config = "[static]\nclang_tidy_checks = \"-*\"\nexclude = [\"uninit.cpp\", \"helpers.cpp\", \"*_test.cpp\"]\n";
    fs::write(root.join("temper.toml"), config).unwrap();
    let out = temper(
        root,
        &["static", "--update-baseline"],
        &root.join("summary.md"),
    );
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!root.join(".temper/baseline.json").exists());
    let errors = report(root)["tool_errors"].clone();
    assert_eq!(errors.as_array().unwrap().len(), 1, "{errors:#}");
    assert_eq!(errors[0]["tool"], "clang-tidy");
    assert_eq!(errors[0]["path"], "null.cpp");
}

// T7 AC1 (R12) and AC2 (R13): when listed, gcc-analyzer compiles each unit once with -fanalyzer
// and reports GCC's analyzer warnings.
#[test]
fn t7_gcc_analyzer_runs_when_listed() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    let out = temper(
        root,
        &["static", "--tools", "gcc-analyzer"],
        &root.join("summary.md"),
    );
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let rules: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{}:{}:{}",
                f["tool"].as_str().unwrap(),
                f["path"].as_str().unwrap(),
                f["rule_id"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(
        rules,
        [
            "gcc-analyzer:null.cpp:analyzer-null-dereference",
            "gcc-analyzer:uninit.cpp:analyzer-use-of-uninitialized-value",
        ]
    );
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    for unit in ["null.cpp", "uninit.cpp"] {
        let runs = log
            .lines()
            .filter(|l| l.contains("-fanalyzer") && l.contains(unit))
            .count();
        assert_eq!(runs, 1, "{unit}:\n{log}");
    }
}

// T13 AC4: configuring static.tools = ["gcc-analyzer", "cppcheck"] runs both tools on a GCC
// project without invoking clang-tidy.
#[test]
fn t13_ac4_gcc_analyzer_and_cppcheck_without_clang_tidy() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    fs::write(
        root.join("temper.toml"),
        "[static]\ntools = [\"gcc-analyzer\", \"cppcheck\"]\n",
    )
    .unwrap();
    let out = temper(root, &["static"], &root.join("summary.md"));
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let tool_names: Vec<_> = report["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(tool_names, ["gcc-analyzer", "cppcheck"]);
    let finding_tools: Vec<_> = report["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["tool"].as_str().unwrap())
        .collect();
    assert!(finding_tools.contains(&"gcc-analyzer"), "{finding_tools:?}");
    assert!(finding_tools.contains(&"cppcheck"), "{finding_tools:?}");
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        !log.lines()
            .any(|l| l.contains("clang-tidy ") && l.contains("-p")),
        "clang-tidy should not be invoked:\n{log}"
    );
}

// T16 AC2, AC3 (R3, R12): static.cppcheck_exclude skips units for cppcheck only (not clang-tidy),
// and static.cppcheck_args forwards arguments verbatim to cppcheck.
#[test]
fn t16_ac2_ac3_cppcheck_exclude_and_args() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    fs::write(
        root.join("temper.toml"),
        "[static]\ncppcheck_exclude = [\"null.cpp\"]\ncppcheck_args = [\"--suppress=uninitvar\"]\n",
    )
    .unwrap();
    let out = temper(
        root,
        &["static", "--tools", "clang-tidy,cppcheck"],
        &root.join("summary.md"),
    );
    let report = report(root);
    assert_eq!(out.status.code(), Some(1), "{report:#}");
    let findings = report["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["tool"] == "clang-tidy" && f["path"] == "null.cpp"),
        "clang-tidy should still analyze null.cpp: {findings:#?}"
    );
    assert!(
        !findings
            .iter()
            .any(|f| f["tool"] == "cppcheck" && f["path"] == "null.cpp"),
        "cppcheck should skip null.cpp: {findings:#?}"
    );
    assert!(
        !findings
            .iter()
            .any(|f| f["tool"] == "cppcheck" && f["rule_id"] == "uninitvar"),
        "cppcheck_args should suppress uninitvar: {findings:#?}"
    );
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("cppcheck ") && l.contains("--suppress=uninitvar")),
        "expected --suppress=uninitvar in commands.log:\n{log}"
    );
}

fn git(root: &Path, args: &[&str]) {
    let out = Command::new("git")
        .current_dir(root)
        .args(args)
        .output()
        .expect("failed to start git");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_git_repo(root: &Path) {
    git(root, &["init", "-q"]);
    git(root, &["config", "user.name", "test"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-q", "-m", "initial"]);
}

#[test]
fn changed_since_analyzes_only_changed_tu_and_skips_clean_tree() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    init_git_repo(root);

    // Clean tree: nothing changed since HEAD -> exits 0 without running analyzers.
    let out = temper(
        root,
        &["static", "--changed-since", "HEAD"],
        &root.join("s1.md"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.contains("no project translation units changed since HEAD"),
        "{stderr}"
    );
    assert_eq!(report(root)["findings"].as_array().unwrap().len(), 0);

    // Modify only null.cpp -> only null.cpp is analyzed, uninit.cpp is skipped.
    let null_path = root.join("null.cpp");
    let orig = fs::read_to_string(&null_path).unwrap();
    fs::write(&null_path, format!("{orig}\n// touched\n")).unwrap();

    let out = temper(
        root,
        &["static", "--changed-since", "HEAD", "--jobs", "2"],
        &root.join("s2.md"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let rep = report(root);
    let findings = rep["findings"].as_array().unwrap();
    assert!(!findings.is_empty(), "{rep:#}");
    assert!(
        findings.iter().all(|f| f["path"] == "null.cpp"),
        "expected findings only in null.cpp: {findings:#?}"
    );
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("cmd=clang-tidy") && l.contains("null.cpp")),
        "{log}"
    );
    assert!(
        !log.lines()
            .any(|l| l.contains("cmd=clang-tidy") && l.contains("uninit.cpp")),
        "{log}"
    );
}

#[test]
fn changed_since_tracks_header_deps_via_ninja() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    fs::write(root.join("common.hpp"), "#pragma once\n").unwrap();
    let null_path = root.join("null.cpp");
    let orig = fs::read_to_string(&null_path).unwrap();
    fs::write(&null_path, format!("#include \"common.hpp\"\n{orig}")).unwrap();
    init_git_repo(root);

    // Touch only the header included by null.cpp (not uninit.cpp).
    fs::write(root.join("common.hpp"), "#pragma once\n// updated\n").unwrap();

    let out = temper(
        root,
        &["static", "--changed-since", "HEAD", "--jobs", "2"],
        &root.join("summary.md"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let rep = report(root);
    let findings = rep["findings"].as_array().unwrap();
    assert!(
        findings.iter().any(|f| f["path"] == "null.cpp"),
        "expected findings from null.cpp: {findings:#?}"
    );
    assert!(
        findings
            .iter()
            .all(|f| f["path"] == "null.cpp" || f["path"] == "common.hpp"),
        "expected findings only from null.cpp or common.hpp: {findings:#?}"
    );
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        log.contains("cmd=ninja") && log.contains("-t deps"),
        "{log}"
    );
    assert!(
        !log.lines()
            .any(|l| l.contains("cmd=clang-tidy") && l.contains("uninit.cpp")),
        "uninit.cpp should not be analyzed:\n{log}"
    );
}

#[test]
fn changed_since_invalid_ref_exits_3() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    init_git_repo(root);

    let out = temper(
        root,
        &["static", "--changed-since", "no-such-ref"],
        &root.join("summary.md"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("cannot resolve git ref"), "{stderr}");
}

#[test]
fn clang_format_checks_and_fixes_in_place() {
    if !have_tools() {
        return;
    }
    let project = copy_project("clean");
    let root = project.path();
    let clean_path = root.join("clean.cpp");
    let orig = fs::read_to_string(&clean_path).unwrap();
    fs::write(
        &clean_path,
        format!("{orig}\nint   add(int a,int b){{return a+b;}}\n"),
    )
    .unwrap();

    // Dry-run fails the gate with a clang-format finding.
    let out = temper(
        root,
        &["static", "--tools", "clang-format"],
        &root.join("s1.md"),
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    let rep = report(root);
    let findings = rep["findings"].as_array().unwrap();
    assert!(
        findings
            .iter()
            .any(|f| f["tool"] == "clang-format" && f["path"] == "clean.cpp"),
        "{findings:#?}"
    );

    // --fix formats in place and passes.
    let out = temper(
        root,
        &["static", "--tools", "clang-format", "--fix"],
        &root.join("s2.md"),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Subsequent dry-run passes with 0 findings.
    let out = temper(
        root,
        &["static", "--tools", "clang-format"],
        &root.join("s3.md"),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(report(root)["findings"].as_array().unwrap().len(), 0);
}

#[test]
fn clang_tidy_fix_passes_fix_flag() {
    if !have_tools() {
        return;
    }
    let project = copy_project("clean");
    let root = project.path();
    let out = temper(
        root,
        &["static", "--tools", "clang-tidy", "--fix"],
        &root.join("summary.md"),
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    assert!(
        log.lines()
            .any(|l| l.contains("cmd=clang-tidy") && l.contains("--fix")),
        "{log}"
    );
}

#[test]
fn clang_tidy_cache_hits_and_invalidates_on_header_change() {
    if !have_tools() {
        return;
    }
    let project = copy_project("buggy");
    let root = project.path();
    fs::write(root.join("common.hpp"), "#pragma once\n// v1\n").unwrap();
    let null_path = root.join("null.cpp");
    let orig = fs::read_to_string(&null_path).unwrap();
    fs::write(&null_path, format!("#include \"common.hpp\"\n{orig}")).unwrap();

    // Run 1: populates .temper/out/cache/clang-tidy/ and invokes clang-tidy.
    let out1 = temper(
        root,
        &["static", "--tools", "clang-tidy", "--jobs", "2"],
        &root.join("summary.md"),
    );
    assert_eq!(out1.status.code(), Some(1));
    let findings1 = report(root)["findings"].as_array().unwrap().len();
    assert!(findings1 >= 2);
    let cache_dir = root.join(".temper/out/cache/clang-tidy");
    assert!(
        fs::read_dir(&cache_dir).unwrap().count() >= 2,
        "expected cached TU entries in {}",
        cache_dir.display()
    );
    let log1 = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    let ct_runs_1 = log1
        .lines()
        .filter(|l| l.contains("cmd=clang-tidy") && !l.contains("--version"))
        .count();
    assert!(ct_runs_1 >= 2, "{log1}");

    // Run 2 (no changes): all TUs hit cache, 0 new clang-tidy runs, same findings!
    let out2 = temper(
        root,
        &["static", "--tools", "clang-tidy", "--jobs", "2"],
        &root.join("summary.md"),
    );
    assert_eq!(out2.status.code(), Some(1));
    assert_eq!(
        report(root)["findings"].as_array().unwrap().len(),
        findings1
    );
    let log2 = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    let ct_runs_2 = log2
        .lines()
        .filter(|l| l.contains("cmd=clang-tidy") && !l.contains("--version"))
        .count();
    assert_eq!(
        ct_runs_2, ct_runs_1,
        "expected 0 new clang-tidy runs:\n{log2}"
    );

    // Run 3 (modify header included only by null.cpp): only null.cpp re-runs!
    fs::write(root.join("common.hpp"), "#pragma once\n// v2\n").unwrap();
    let out3 = temper(
        root,
        &["static", "--tools", "clang-tidy", "--jobs", "2"],
        &root.join("summary.md"),
    );
    assert_eq!(out3.status.code(), Some(1));
    let log3 = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    let ct_runs_3 = log3
        .lines()
        .filter(|l| l.contains("cmd=clang-tidy") && !l.contains("--version"))
        .count();
    assert_eq!(
        ct_runs_3,
        ct_runs_2 + 1,
        "expected exactly 1 re-run for null.cpp:\n{log3}"
    );
}

#[test]
fn compiler_warnings_ratchets_with_baseline_across_incremental_runs() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(warn_demo LANGUAGES CXX)\n\
         add_executable(warn_demo warn.cpp)\n",
    )
    .unwrap();
    let initial_src = "\
#include <cstddef>
int foo(int a, std::size_t b) {
    int unused_var = 42;
    if (a < b) {
        return 1;
    }
    return 0;
}
int main() { return foo(1, 2); }
";
    fs::write(root.join("warn.cpp"), initial_src).unwrap();
    fs::write(
        root.join("temper.toml"),
        "[static]\n\
         tools = [\"compiler-warnings\"]\n\
         compiler_warning_flags = [\"-Wall\", \"-Wextra\"]\n",
    )
    .unwrap();

    // Run 1: captures -Wunused-variable and -Wsign-compare and fails the gate (exit 1).
    let summary = root.join("summary.md");
    let out1 = temper(root, &["static"], &summary);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert_eq!(out1.status.code(), Some(1), "{stderr1}");
    let rep1 = report(root);
    assert_eq!(rep1["tool_errors"].as_array().unwrap().len(), 0, "{rep1:#}");
    let rules1: Vec<_> = rep1["findings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| {
            format!(
                "{}:{}:{}",
                f["tool"].as_str().unwrap(),
                f["rule_id"].as_str().unwrap(),
                f["state"].as_str().unwrap(),
            )
        })
        .collect();
    for want in [
        "compiler-warnings:-Wunused-variable:new",
        "compiler-warnings:-Wsign-compare:new",
    ] {
        assert!(rules1.iter().any(|r| r == want), "{want} not in {rules1:?}");
    }

    // Run 2: --update-baseline writes .temper/baseline.json and exits 0.
    let out2 = temper(root, &["static", "--update-baseline"], &summary);
    assert_eq!(
        out2.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert!(root.join(".temper/baseline.json").is_file());

    // Run 3: incremental build with no changes still captures warnings, marks them baselined, exits 0.
    let out3 = temper(root, &["static"], &summary);
    assert_eq!(
        out3.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out3.stderr)
    );
    let rep3 = report(root);
    let findings3 = rep3["findings"].as_array().unwrap();
    assert!(findings3.len() >= 2, "{rep3:#}");
    assert!(
        findings3
            .iter()
            .all(|f| f["state"].as_str() == Some("baselined")),
        "{rep3:#}"
    );

    // Run 4: adding a new warning fails the gate with only the new warning marked "new".
    let updated_src = "\
#include <cstddef>
int foo(int a, std::size_t b) {
    int unused_var = 42;
    int newly_added = 7;
    if (a < b) {
        return 1;
    }
    return 0;
}
int main() { return foo(1, 2); }
";
    fs::write(root.join("warn.cpp"), updated_src).unwrap();
    let out4 = temper(root, &["static"], &summary);
    assert_eq!(
        out4.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out4.stderr)
    );
    let rep4 = report(root);
    let new_findings: Vec<_> = rep4["findings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|f| f["state"].as_str() == Some("new"))
        .collect();
    assert_eq!(new_findings.len(), 1, "{rep4:#}");
    assert_eq!(
        new_findings[0]["rule_id"].as_str(),
        Some("-Wunused-variable")
    );
    assert!(
        new_findings[0]["message"]
            .as_str()
            .unwrap_or_default()
            .contains("newly_added"),
        "{rep4:#}"
    );
}

#[test]
fn compiler_warnings_works_with_clang() {
    if !have_tools() || Command::new("clang++").arg("--version").output().is_err() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(clang_warn LANGUAGES CXX)\n\
         add_executable(clang_warn main.cpp)\n",
    )
    .unwrap();
    fs::write(
        root.join("main.cpp"),
        "int main() { int dead = 1; return 0; }\n",
    )
    .unwrap();
    fs::write(
        root.join("temper.toml"),
        "[project]\n\
         cmake_args = [\"-DCMAKE_CXX_COMPILER=clang++\"]\n\
         [static]\n\
         tools = [\"compiler-warnings\"]\n\
         compiler_warning_flags = [\"-Wall\"]\n",
    )
    .unwrap();

    let out = temper(root, &["static"], &root.join("summary.md"));
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rep = report(root);
    assert_eq!(rep["tool_errors"].as_array().unwrap().len(), 0, "{rep:#}");
    let tool_version = rep["tools"][0]["version"].as_str().unwrap_or_default();
    assert!(tool_version.contains("clang++"), "{rep:#}");
    assert!(
        rep["findings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|f| f["rule_id"].as_str() == Some("-Wunused-variable")),
        "{rep:#}"
    );
}

#[test]
fn github_annotations_emit_only_new_findings_and_respect_mode() {
    if !have_tools() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\n\
         project(ann_demo LANGUAGES CXX)\n\
         add_executable(ann_demo warn.cpp)\n",
    )
    .unwrap();
    fs::write(
        root.join("warn.cpp"),
        "int main() { int unused_x = 1; return 0; }\n",
    )
    .unwrap();
    fs::write(
        root.join("temper.toml"),
        "[static]\n\
         tools = [\"compiler-warnings\"]\n\
         compiler_warning_flags = [\"-Wall\"]\n",
    )
    .unwrap();

    // Explicit --annotations github emits inline ::warning on stdout.
    let out1 = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["--annotations", "github", "static"])
        .output()
        .unwrap();
    assert_eq!(out1.status.code(), Some(1));
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    assert!(
        stdout1.contains("::warning file=warn.cpp,line=1,")
            && stdout1.contains("title=compiler-warnings (-Wunused-variable)::"),
        "{stdout1}"
    );

    // --annotations none suppresses even when GITHUB_ACTIONS=true.
    let out2 = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["--annotations", "none", "static"])
        .env("GITHUB_ACTIONS", "true")
        .output()
        .unwrap();
    assert_eq!(out2.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&out2.stdout).contains("::warning"));

    // Auto mode detects GITHUB_ACTIONS=true.
    let out3 = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["static"])
        .env("GITHUB_ACTIONS", "true")
        .output()
        .unwrap();
    assert_eq!(out3.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out3.stdout).contains("::warning file=warn.cpp,line=1,"));

    // Baselined findings are never annotated.
    let upd = temper(
        root,
        &["static", "--update-baseline"],
        &root.join("summary.md"),
    );
    assert_eq!(upd.status.code(), Some(0));
    let out4 = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["--annotations", "github", "static"])
        .output()
        .unwrap();
    assert_eq!(out4.status.code(), Some(0));
    assert!(!String::from_utf8_lossy(&out4.stdout).contains("::warning"));
}
