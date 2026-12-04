//! Black-box tests for `temper init` and `temper check`.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const PROJECTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/projects");

fn have_tools() -> bool {
    let ok = ["cmake", "ctest", "clang-tidy", "cppcheck"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, ctest, clang-tidy and cppcheck");
    }
    ok
}

fn copy_project(name: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(Path::new(PROJECTS).join(name)).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
    }
    dir
}

fn temper(root: &Path, args: &[&str], summary: Option<&Path>) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_temper"));
    cmd.arg("-C").arg(root).args(args);
    if let Some(path) = summary {
        cmd.env("GITHUB_STEP_SUMMARY", path);
    }
    cmd.output().expect("failed to start temper")
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn init_requires_cmakelists() {
    let dir = tempfile::tempdir().unwrap();
    let out = temper(dir.path(), &["init"], None);
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

#[test]
fn init_scaffolds_valid_config_and_ci_and_refuses_overwrite() {
    let dir = copy_project("clean");
    fs::create_dir(dir.path().join("third_party")).unwrap();

    let out = temper(dir.path(), &["init", "--ci"], None);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    let toml_path = dir.path().join("temper.toml");
    let ci_path = dir.path().join(".github/workflows/temper.yml");
    assert!(toml_path.is_file());
    assert!(ci_path.is_file());

    let toml_text = fs::read_to_string(&toml_path).unwrap();
    assert!(toml_text.contains("third_party/**"));
    // Generated config must load cleanly via temper's own strict parser.
    temper::config::load(dir.path(), None).unwrap();

    // Second run without --force exits 2.
    let again = temper(dir.path(), &["init"], None);
    assert_eq!(again.status.code(), Some(2), "{}", stderr(&again));

    // --force overwrites cleanly even if temper.toml is currently invalid.
    fs::write(&toml_path, "not valid toml = [[[").unwrap();
    let forced = temper(dir.path(), &["init", "--force"], None);
    assert_eq!(forced.status.code(), Some(0), "{}", stderr(&forced));
    temper::config::load(dir.path(), None).unwrap();
}

#[test]
fn check_validates_stage_and_bench_flags() {
    let dir = copy_project("clean");

    let none = temper(
        dir.path(),
        &["check", "--skip-static", "--skip-dynamic"],
        None,
    );
    assert_eq!(none.status.code(), Some(2), "{}", stderr(&none));

    let head = temper(dir.path(), &["check", "--head", "HEAD"], None);
    assert_eq!(head.status.code(), Some(2), "{}", stderr(&head));
}

#[test]
fn check_passes_on_clean_project_and_writes_unified_report() {
    if !have_tools() {
        return;
    }
    let dir = copy_project("clean");
    let summary = dir.path().join("step_summary.md");

    let out = temper(
        dir.path(),
        &["check", "--profiles", "asan-ubsan"],
        Some(&summary),
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));

    assert!(dir.path().join(".temper/out/static/report.json").is_file());
    assert!(dir.path().join(".temper/out/dynamic/report.json").is_file());
    let check_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/check/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(check_json["command"], "check");
    assert_eq!(check_json["verdict"], "pass");
    assert_eq!(check_json["exit_code"], 0);
    let stages = check_json["stages"].as_array().unwrap();
    assert_eq!(stages.len(), 2);
    assert_eq!(stages[0]["name"], "static");
    assert_eq!(stages[0]["status"], "pass");
    assert_eq!(stages[1]["name"], "dynamic");
    assert_eq!(stages[1]["status"], "pass");

    let md = fs::read_to_string(dir.path().join(".temper/out/check/report.md")).unwrap();
    assert!(md.contains("# temper check: pass"));
    let step = fs::read_to_string(&summary).unwrap();
    assert!(step.contains("# temper check: pass"));
}

#[test]
fn check_fail_fast_stops_after_failing_static_stage() {
    if !have_tools() {
        return;
    }
    let dir = copy_project("buggy");

    let out = temper(
        dir.path(),
        &["check", "--fail-fast", "--profiles", "asan-ubsan"],
        None,
    );
    assert_eq!(out.status.code(), Some(1), "{}", stderr(&out));

    let check_json: Value = serde_json::from_str(
        &fs::read_to_string(dir.path().join(".temper/out/check/report.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(check_json["verdict"], "fail");
    assert_eq!(check_json["exit_code"], 1);
    let stages = check_json["stages"].as_array().unwrap();
    assert_eq!(stages[0]["name"], "static");
    assert_eq!(stages[0]["status"], "fail");
    assert_eq!(stages[1]["name"], "dynamic");
    assert_eq!(stages[1]["status"], "skipped");
    assert!(!dir.path().join(".temper/out/dynamic/report.json").exists());
}

#[test]
fn check_runs_size_abi_and_build_time_via_flags_and_config() {
    if !have_tools() {
        return;
    }
    let dir = copy_project("clean");
    let root = dir.path();

    // 1. CLI flags --size --abi --build-time with --skip-static --skip-dynamic.
    let out = temper(
        root,
        &[
            "check",
            "--skip-static",
            "--skip-dynamic",
            "--size",
            "--abi",
            "--build-time",
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(root.join(".temper/out/size/report.json").is_file());
    assert!(root.join(".temper/out/abi/report.json").is_file());
    assert!(root.join(".temper/out/build-time/report.json").is_file());

    let check_json: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/check/report.json")).unwrap(),
    )
    .unwrap();
    let stage_names: Vec<_> = check_json["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| {
            (
                s["name"].as_str().unwrap().to_owned(),
                s["status"].as_str().unwrap().to_owned(),
            )
        })
        .collect();
    assert_eq!(
        stage_names,
        vec![
            ("size".to_owned(), "pass".to_owned()),
            ("abi".to_owned(), "pass".to_owned()),
            ("build-time".to_owned(), "pass".to_owned()),
        ]
    );

    // 2. [check] config in temper.toml with stages + fail_fast when size gate fails.
    fs::write(
        root.join("temper.toml"),
        "[check]\n\
         stages = [\"size\", \"build-time\"]\n\
         fail_fast = true\n\
         [size]\n\
         max_bytes = 1\n",
    )
    .unwrap();
    let out2 = temper(root, &["check"], None);
    assert_eq!(out2.status.code(), Some(1), "{}", stderr(&out2));
    let check_json2: Value = serde_json::from_str(
        &fs::read_to_string(root.join(".temper/out/check/report.json")).unwrap(),
    )
    .unwrap();
    let stages2 = check_json2["stages"].as_array().unwrap();
    assert_eq!(stages2.len(), 2, "{check_json2:#}");
    assert_eq!(stages2[0]["name"], "size");
    assert_eq!(stages2[0]["status"], "fail");
    assert_eq!(stages2[1]["name"], "build-time");
    assert_eq!(stages2[1]["status"], "skipped");
}
