//! `temper bench` without `--base` on the `bench` fixture project (R25, R29, R30, R32, R33). The
//! project fetches Google Benchmark with FetchContent, so it runs in the Docker image and skips
//! elsewhere.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

use serde_json::Value;

const PROJECTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/projects");

fn have_tools() -> bool {
    let ok = ["cmake", "ninja", "c++", "taskset"]
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs cmake, ninja, c++ and taskset");
    }
    ok
}

/// A copy of the fixture project with `config` as its temper.toml, so `.temper/` lands in a temp
/// dir.
fn bench_project(config: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for entry in fs::read_dir(Path::new(PROJECTS).join("bench")).unwrap() {
        let entry = entry.unwrap();
        fs::copy(entry.path(), dir.path().join(entry.file_name())).unwrap();
    }
    fs::write(dir.path().join("temper.toml"), config).unwrap();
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

// AC1 (R25), AC2 (R29), AC3 (R30), AC4 (R32, R33): discovery finds the executable that links
// Google Benchmark and skips the one that does not; each run is pinned, filtered and repeated;
// the report holds the median and CV per benchmark and the noise probe, with no gate.
#[test]
fn ac1_ac2_ac3_ac4_head_only_run_reports_benchmarks() {
    if !have_tools() {
        return;
    }
    let project = bench_project("[bench]\nrepetitions = 3\ncpu = 0\n");
    let root = project.path();
    let out = temper(root, &["bench", "--filter", "BM_Sum"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");

    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "pass", "{report:#}");
    let names: Vec<_> = report["benchmarks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["BM_Sum/4096", "BM_Sum/64"], "{report:#}");
    for b in report["benchmarks"].as_array().unwrap() {
        assert_eq!(b["executable"], "sum_bench");
        assert_eq!(b["repetitions"], 3);
        assert!(b["median_ns"].as_f64().unwrap() > 0.0, "{b}");
        assert!(b["cv"].as_f64().unwrap() >= 0.0, "{b}");
    }
    for key in ["cpu_governor", "cpu_boost", "load_average", "cpu_pinning"] {
        assert!(report["environment"][key].is_string(), "{key}: {report:#}");
    }
    assert_eq!(report["environment"]["cpu_pinning"], "cpu 0");

    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    let runs: Vec<_> = log
        .lines()
        .filter(|l| l.contains("--benchmark_format=json"))
        .collect();
    assert_eq!(runs.len(), 1, "{log}");
    for want in [
        "cmd=taskset",
        "-c 0",
        "sum_bench",
        "--benchmark_repetitions=3",
        "--benchmark_filter=BM_Sum",
    ] {
        assert!(runs[0].contains(want), "{want}: {}", runs[0]);
    }
    assert!(!log.lines().any(|l| l.contains("/tool ")), "{log}");
    assert!(
        fs::read_to_string(root.join(".temper/out/bench/report.md"))
            .unwrap()
            .contains("## Benchmarks")
    );
    assert!(
        fs::read_to_string(root.join("summary.md"))
            .unwrap()
            .contains("# temper bench: pass")
    );
}

// AC1 (R25): bench.targets replaces discovery; an executable that exits non-zero is an error
// that names it (exit 3).
#[test]
fn ac1_configured_target_runs_and_its_failure_exits_3() {
    if !have_tools() {
        return;
    }
    let project = bench_project("[bench]\ntargets = [\"tool\"]\nrepetitions = 2\n");
    let out = temper(project.path(), &["bench"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{stderr}");
    assert!(stderr.contains("tool"), "{stderr}");
    let log = fs::read_to_string(project.path().join(".temper/out/commands.log")).unwrap();
    assert!(!log.contains("sum_bench --benchmark"), "{log}");
}
