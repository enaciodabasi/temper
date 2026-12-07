//! `temper bench` without `--base` on the `bench` fixture project (R25, R29, R30, R32, R33). The
//! project fetches Google Benchmark with FetchContent, so it runs in the Docker image and skips
//! elsewhere.

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::thread;
use std::time::{Duration, Instant};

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

fn git(root: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("failed to start git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn git_bench_project(config: &str) -> tempfile::TempDir {
    let project = bench_project(config);
    let root = project.path();
    git(root, &["init", "-b", "main"]);
    git(root, &["config", "user.email", "test@example.com"]);
    git(root, &["config", "user.name", "Test"]);
    git(root, &["add", "."]);
    git(root, &["commit", "-m", "base"]);
    project
}

fn worktree_count(root: &Path) -> usize {
    git(root, &["worktree", "list", "--porcelain"])
        .lines()
        .filter(|l| l.starts_with("worktree "))
        .count()
}

// AC1 (R2), AC2 (R26), AC3 (R27), AC4 (R28), AC5 (R31): comparing two commits builds both in
// worktrees, alternates rounds, detects a regression (exit 1), lists added/removed benchmarks
// without gating on them, and removes all worktrees before exit.
#[test]
fn ac1_ac2_ac3_ac4_ac5_compare_detects_regression_and_added_removed() {
    if !have_tools() {
        return;
    }
    let project = git_bench_project(
        "[bench]\nrepetitions = 4\nrounds = 3\nalpha = 0.05\nthreshold_pct = 5.0\n",
    );
    let root = project.path();

    // Second commit: make BM_Copy ~16x slower, remove BM_Sum/64, add BM_New.
    let updated = r#"#include <benchmark/benchmark.h>

#include <numeric>
#include <vector>

static void BM_Sum(benchmark::State& state) {
    std::vector<int> v(static_cast<std::size_t>(state.range(0)), 1);
    for (auto _ : state) {
        benchmark::DoNotOptimize(std::accumulate(v.begin(), v.end(), 0));
    }
}
BENCHMARK(BM_Sum)->Arg(4096);

static void BM_Copy(benchmark::State& state) {
    std::vector<int> v(4096, 1);
    for (auto _ : state) {
        std::vector<int> copy = v;
        benchmark::DoNotOptimize(copy.data());
    }
}
BENCHMARK(BM_Copy);

static void BM_New(benchmark::State& state) {
    std::vector<int> v(128, 1);
    for (auto _ : state) {
        benchmark::DoNotOptimize(v.size());
    }
}
BENCHMARK(BM_New);
"#;
    fs::write(root.join("sum_bench.cpp"), updated).unwrap();
    git(root, &["add", "sum_bench.cpp"]);
    git(
        root,
        &[
            "commit",
            "-m",
            "regress BM_Copy, remove BM_Sum/64, add BM_New",
        ],
    );

    let out = temper(root, &["bench", "--base", "HEAD~1", "--head", "HEAD"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");

    // AC1, AC2: worktrees removed and nothing written outside .temper/ (except summary.md).
    assert_eq!(worktree_count(root), 1);
    let status = git(root, &["status", "--porcelain"]);
    for line in status.lines() {
        let path = line.get(3..).unwrap_or(line);
        assert!(
            path.starts_with(".temper/") || path == "summary.md",
            "unexpected file in repo: {line}"
        );
    }

    // AC2: alternating order across 3 rounds (base, head, head, base, base, head).
    let log = fs::read_to_string(root.join(".temper/out/commands.log")).unwrap();
    let sides: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("--benchmark_format=json"))
        .map(|l| if l.contains("base") { "base" } else { "head" })
        .collect();
    assert_eq!(
        sides,
        ["base", "head", "head", "base", "base", "head"],
        "{log}"
    );

    // AC3, AC4, AC5: report holds comparison verdicts, exactly one regression, added & removed.
    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "fail", "{report:#}");
    assert_eq!(report["exit_code"], 1, "{report:#}");
    let rows = report["comparison"].as_array().unwrap();
    let find = |name: &str| {
        rows.iter()
            .find(|r| r["benchmark"] == name)
            .unwrap_or_else(|| panic!("missing {name} in {rows:?}"))
    };

    let regressions: Vec<_> = rows.iter().filter(|r| r["class"] == "regression").collect();
    assert_eq!(regressions.len(), 1, "{rows:#?}");
    let copy = find("BM_Copy");
    assert_eq!(copy["class"], "regression");
    assert!(copy["median_base"].as_f64().unwrap() > 0.0);
    assert!(copy["median_head"].as_f64().unwrap() > copy["median_base"].as_f64().unwrap());
    assert!(copy["delta_pct"].as_f64().unwrap() > 5.0);
    assert!(copy["p_value"].as_f64().unwrap() < 0.05);

    let removed = find("BM_Sum/64");
    assert_eq!(removed["class"], "removed");
    assert!(removed["median_base"].as_f64().unwrap() > 0.0);
    assert!(removed["median_head"].is_null());

    let added = find("BM_New");
    assert_eq!(added["class"], "added");
    assert!(added["median_base"].is_null());
    assert!(added["median_head"].as_f64().unwrap() > 0.0);

    let md = fs::read_to_string(root.join(".temper/out/bench/report.md")).unwrap();
    assert!(md.contains("## Benchmark comparison"), "{md}");
    assert!(md.contains("regression"), "{md}");
    assert!(md.contains("added"), "{md}");
    assert!(md.contains("removed"), "{md}");
}

// AC2 (R26), AC5 (R31): omitting --head uses the working tree, warns when dirty, and added
// benchmarks do not fail the gate.
#[test]
fn ac2_ac5_dirty_working_tree_warns_and_added_does_not_gate() {
    if !have_tools() {
        return;
    }
    let project = git_bench_project("[bench]\nrepetitions = 2\nrounds = 2\n");
    let root = project.path();

    // Dirty the working tree with an added benchmark only.
    let mut src = fs::read_to_string(root.join("sum_bench.cpp")).unwrap();
    src.push_str(
        "\nstatic void BM_Extra(benchmark::State& s) { for (auto _ : s) {} }\nBENCHMARK(BM_Extra);\n",
    );
    fs::write(root.join("sum_bench.cpp"), src).unwrap();

    let out = temper(root, &["bench", "--base", "HEAD", "--filter", "BM_Extra"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(
        stderr.to_lowercase().contains("uncommitted") || stderr.to_lowercase().contains("dirty"),
        "expected dirty working tree warning: {stderr}"
    );
    assert_eq!(worktree_count(root), 1);

    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "pass", "{report:#}");
    let rows = report["comparison"].as_array().unwrap();
    let extra = rows
        .iter()
        .find(|r| r["benchmark"] == "BM_Extra")
        .unwrap_or_else(|| panic!("missing BM_Extra in {rows:?}"));
    assert_eq!(extra["class"], "added");
}

// AC6: SIGINT removes all created worktrees and exits with code 130.
#[test]
fn ac6_sigint_cleans_up_worktrees_and_exits_130() {
    if !have_tools() {
        return;
    }
    let project = git_bench_project("[bench]\nrepetitions = 5\nrounds = 3\n");
    let root = project.path();

    let mut child = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["bench", "--base", "HEAD"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("failed to start temper");

    // Wait until temper creates a worktree under .temper/out/worktrees/.
    let wt_dir = root.join(".temper/out/worktrees");
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut created = false;
    while Instant::now() < deadline {
        if let Ok(mut entries) = fs::read_dir(&wt_dir) {
            if entries.next().is_some() {
                created = true;
                break;
            }
        }
        if child.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(created, "temper exited before creating a worktree");

    let pid = child.id().to_string();
    let kill = Command::new("kill").args(["-INT", &pid]).status().unwrap();
    assert!(kill.success(), "failed to send SIGINT");

    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(130), "{stderr}");
    assert_eq!(worktree_count(root), 1, "worktree left behind after SIGINT");
}

#[test]
fn remote_bench_stages_runs_and_cleans_up_over_ssh() {
    if !have_tools() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;

    let remote_root = tempfile::tempdir().unwrap();
    let config = format!(
        "[bench]\nrepetitions = 2\n\n[remotes.board]\nhost = \"dev@fake-board\"\nremote_dir = \"{}\"\n",
        remote_root.path().display()
    );
    let project = git_bench_project(&config);
    let root = project.path();

    // Fake ssh and scp on PATH that execute staged commands locally inside remote_root.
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
dest=\"${last#*:}\"
cp -r -p $srcs \"$dest\"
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
    let out = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["bench", "--remote", "board", "--filter", "BM_Sum/64"])
        .env("PATH", path_env)
        .output()
        .expect("failed to start temper");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");

    // Report records remote metadata and benchmark results.
    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "pass", "{report:#}");
    assert_eq!(report["environment"]["remote"], "board");
    assert_eq!(report["environment"]["remote_host"], "dev@fake-board");
    assert!(report["environment"]["remote_arch"].is_string());
    let rows = report["benchmarks"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["name"], "BM_Sum/64");

    // Staged run-* directory was cleaned up on drop.
    let leftover: Vec<_> = fs::read_dir(remote_root.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("run-"))
        .collect();
    assert!(
        leftover.is_empty(),
        "remote staging dir not cleaned up: {leftover:?}"
    );

    // Multi-target matrix: local + remote board in one run.
    let path_env = format!(
        "{}:{}",
        fake_bin.path().display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let out = Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(["bench", "--remote", "local,board", "--filter", "BM_Sum/64"])
        .env("PATH", path_env)
        .output()
        .expect("failed to start temper");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");

    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "pass", "{report:#}");
    let matrix = report["matrix"].as_array().unwrap();
    assert_eq!(matrix.len(), 2);
    assert_eq!(matrix[0]["target"], "local");
    assert_eq!(matrix[1]["target"], "board");
    assert!(
        root.join(".temper/out/remotes/local/bench/report.json")
            .is_file()
    );
    assert!(
        root.join(".temper/out/remotes/board/bench/report.json")
            .is_file()
    );

    let md = fs::read_to_string(root.join(".temper/out/bench/report.md")).unwrap();
    assert!(md.contains("## Target matrix"), "{md}");
    assert!(md.contains("## Cross-target comparison"), "{md}");
    assert!(md.contains(r"BM\_Sum/64"), "{md}");
}

#[test]
fn custom_harnesses_skip_build_and_external_repeat_end_to_end() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\nproject(custom_bench_test)\n",
    )
    .unwrap();

    // Custom JSON harness (stdout, internal repetitions via TEMPER_REPETITIONS + filter_args).
    fs::write(
        root.join("custom_bench.sh"),
        r#"#!/bin/sh
echo '{"version":"1.0","benchmarks":[{"name":"custom/parse","samples_ns":[100.0,110.0,105.0]}]}'
"#,
    )
    .unwrap();

    // Catch2 XML harness (file output via --out, external repetitions).
    fs::write(
        root.join("catch2_bench.sh"),
        r#"#!/bin/sh
out=""
while [ $# -gt 0 ]; do
  if [ "$1" = "--out" ]; then out="$2"; shift 2; else shift; fi
done
cat > "$out" <<'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<Catch2TestRun name="catch" catch2-version="3.7.1">
  <TestCase name="suite">
    <BenchmarkResults name="catch/sort" samples="10">
      <mean value="250.0"/>
    </BenchmarkResults>
  </TestCase>
</Catch2TestRun>
EOF
"#,
    )
    .unwrap();

    // nanobench JSON harness (stdout, internal measurements).
    fs::write(
        root.join("nano_bench.sh"),
        r#"#!/bin/sh
echo '{"results":[{"name":"nano/hash","batch":1,"measurements":[{"iterations":1000,"elapsed":0.0005},{"iterations":1000,"elapsed":0.0006}]}]}'
"#,
    )
    .unwrap();

    fs::write(
        root.join("temper.toml"),
        r#"
[bench]
skip_build = true
repetitions = 3

[[bench.target]]
name = "custom_suite"
command = ["/bin/sh", "custom_bench.sh"]
harness = "custom"
filter_args = ["--filter", "{filter}"]

[[bench.target]]
name = "catch2_suite"
command = ["/bin/sh", "catch2_bench.sh"]
harness = "catch2"

[[bench.target]]
name = "nano_suite"
command = ["/bin/sh", "nano_bench.sh"]
harness = "nanobench"
"#,
    )
    .unwrap();

    let out = temper(root, &["bench"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "stderr: {stderr}");

    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "pass", "{report:#}");
    let benches = report["benchmarks"].as_array().unwrap();
    assert_eq!(benches.len(), 3, "{report:#}");
    assert_eq!(benches[0]["name"], "catch/sort");
    assert_eq!(benches[0]["repetitions"], 3);
    assert_eq!(benches[1]["name"], "custom/parse");
    assert_eq!(benches[1]["repetitions"], 3);
    assert_eq!(benches[2]["name"], "nano/hash");
    assert_eq!(benches[2]["repetitions"], 2);
}

#[test]
fn remote_rejects_external_command_target() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\nproject(remote_reject_test)\n",
    )
    .unwrap();
    fs::write(
        root.join("temper.toml"),
        r#"
[remotes.board]
host = "pi@board"

[bench]
skip_build = true

[[bench.target]]
name = "ext_script"
command = ["/bin/sh", "bench.sh"]
harness = "custom"
"#,
    )
    .unwrap();

    let out = temper(root, &["bench", "--remote", "board"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains("external 'command'"), "stderr: {stderr}");
}

#[test]
fn custom_harness_compare_with_skip_build_detects_regression() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| {
        let out = Command::new("git")
            .current_dir(root)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    };

    git(&["init", "-b", "main"]);
    fs::write(
        root.join("CMakeLists.txt"),
        "cmake_minimum_required(VERSION 3.20)\nproject(custom_compare_test)\n",
    )
    .unwrap();
    fs::write(
        root.join("temper.toml"),
        r#"
[bench]
skip_build = true
repetitions = 5
rounds = 2

[[bench.target]]
name = "custom_suite"
command = ["/bin/sh", "bench.sh"]
harness = "custom"
"#,
    )
    .unwrap();
    // Base commit: fast (~100 ns)
    fs::write(
        root.join("bench.sh"),
        r#"#!/bin/sh
echo '[{"name":"op","samples_ns":[100,101,99,100,102]}]'
"#,
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "base"]);

    // Head commit: 2x slower (~200 ns)
    fs::write(
        root.join("bench.sh"),
        r#"#!/bin/sh
echo '[{"name":"op","samples_ns":[200,202,198,201,199]}]'
"#,
    )
    .unwrap();
    git(&["add", "bench.sh"]);
    git(&["commit", "-m", "head"]);

    let out = temper(root, &["bench", "--base", "HEAD~1"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "stderr: {stderr}");

    let text = fs::read_to_string(root.join(".temper/out/bench/report.json")).unwrap();
    let report: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(report["verdict"], "fail", "{report:#}");
    let cmp = report["comparison"].as_array().unwrap();
    assert_eq!(cmp.len(), 1);
    assert_eq!(cmp[0]["benchmark"], "op");
    assert_eq!(cmp[0]["class"], "regression");
}
