//! Black-box tests of the `temper` binary (R1, R2, R3, R4, R34).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn temper(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_temper"))
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("failed to start temper")
}

fn entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .expect("read_dir")
        .map(|e| {
            e.expect("dir entry")
                .file_name()
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    names.sort();
    names
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// A temp dir holding a CMakeLists.txt, which every subcommand requires (R8), with one passing
/// test, since `dynamic` exits 3 without tests (R23).
fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let cmake = "cmake_minimum_required(VERSION 3.20)\nproject(x)\nenable_testing()\nadd_test(NAME ok COMMAND ${CMAKE_COMMAND} -E true)\n";
    fs::write(dir.path().join("CMakeLists.txt"), cmake).unwrap();
    dir
}

// AC1 (R1): one binary with the four subcommands; anything else is a usage error.
#[test]
fn ac1_r1_four_subcommands_exist() {
    for cmd in ["doctor", "static", "dynamic", "bench"] {
        let dir = project();
        let out = temper(dir.path(), &[cmd]);
        assert_eq!(out.status.code(), Some(0), "{cmd}: {}", stderr(&out));
    }
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(temper(dir.path(), &["frobnicate"]).status.code(), Some(2));
}

// AC2 (R2) and AC7 (R34): default output dir is `.temper/out/` with a `*` .gitignore,
// and nothing else is written into the project.
#[test]
fn ac2_ac7_r2_r34_default_out_dir_only_under_dot_temper() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("CMakeLists.txt"), "project(x)\n").unwrap();
    let out = temper(dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(entries(dir.path()), [".temper", "CMakeLists.txt"]);
    let gitignore = dir.path().join(".temper/out/.gitignore");
    assert_eq!(fs::read_to_string(gitignore).unwrap().trim(), "*");
}

// AC2 (R2) and AC7 (R34): `--out` moves the output dir and leaves the project untouched.
#[test]
fn ac2_ac7_r2_r34_out_flag_overrides_output_dir() {
    let dir = project();
    let elsewhere = tempfile::tempdir().unwrap();
    let target = elsewhere.path().join("results");
    let out = temper(dir.path(), &["static", "--out", target.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(entries(dir.path()), ["CMakeLists.txt"]);
    assert_eq!(
        fs::read_to_string(target.join(".gitignore"))
            .unwrap()
            .trim(),
        "*"
    );
}

// AC7 (R34): a relative `--out` resolves against `-C DIR`.
#[test]
fn ac7_r34_relative_out_resolves_against_root() {
    let dir = project();
    let out = temper(dir.path(), &["bench", "--out", "results"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(dir.path().join("results/.gitignore").is_file());
}

// AC3 (R3): a valid temper.toml with every documented key loads.
#[test]
fn ac3_r3_valid_config_with_every_key_loads() {
    let dir = tempfile::tempdir().unwrap();
    let toml = r#"
[project]
source_dir = "src"
preset = "dev"
toolchain_file = "vcpkg.cmake"
cmake_args = ["-DFOO=ON"]
generator = "Ninja"
compiler_launcher = "auto"

[static]
tools = ["clang-tidy", "cppcheck", "gcc-analyzer"]
exclude = ["third_party/**"]
fail_on = "error"
clang_tidy_checks = "-*,bugprone-*"

[dynamic]
profiles = ["asan-ubsan", "tsan", "coverage"]
ctest_args = ["-L", "unit"]
test_timeout_s = 60
min_line_coverage = 80.0

[bench]
targets = ["bench_main"]
repetitions = 5
rounds = 2
alpha = 0.01
threshold_pct = 3.5
cpu = 2
"#;
    fs::write(dir.path().join("temper.toml"), toml).unwrap();
    fs::create_dir(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/CMakeLists.txt"), "project(x)\n").unwrap();
    let out = temper(dir.path(), &["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
}

// AC3 (R3) and AC4 (R4): unknown keys and invalid values exit 2, naming the key and its line.
#[test]
fn ac3_ac4_r3_r4_bad_config_exits_2_with_key_and_line() {
    let cases = [
        ("[bench]\nrounds = 2\nnope = 1\n", "temper.toml:3:", "nope"),
        (
            "[static]\n\nfail_on = \"loud\"\n",
            "temper.toml:3:",
            "fail_on",
        ),
        (
            "[bench]\nrepetitions = \"many\"\n",
            "temper.toml:2:",
            "repetitions",
        ),
        ("[bench]\nalpha = 1.5\n", "temper.toml:2:", "alpha"),
        (
            "[unknown_table]\nx = 1\n",
            "temper.toml:1:",
            "unknown_table",
        ),
    ];
    for (toml, line, key) in cases {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("temper.toml"), toml).unwrap();
        let out = temper(dir.path(), &["static"]);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{toml:?}: {err}");
        assert!(err.contains(line) && err.contains(key), "{toml:?}: {err}");
    }
}

// AC3 (R3): `--config FILE` replaces the default path; a missing explicit file is an error.
#[test]
fn ac3_r3_config_flag_selects_file() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("other.toml");
    fs::write(&cfg, "[dynamic]\nbogus = true\n").unwrap();
    let out = temper(dir.path(), &["--config", cfg.to_str().unwrap(), "dynamic"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("other.toml:2:"), "{}", stderr(&out));

    // A relative path resolves against -C DIR, not the current directory.
    let out = temper(dir.path(), &["--config", "other.toml", "dynamic"]);
    assert!(stderr(&out).contains("other.toml:2:"), "{}", stderr(&out));

    let missing = dir.path().join("missing.toml");
    let out = temper(
        dir.path(),
        &["--config", missing.to_str().unwrap(), "dynamic"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
}

// AC4 (R4): usage errors exit 2, environment errors exit 3.
#[test]
fn ac4_r4_usage_and_environment_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        temper(dir.path(), &["bench", "--no-such-flag"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        temper(&dir.path().join("absent"), &["doctor"])
            .status
            .code(),
        Some(2)
    );

    // The output dir cannot be created below a regular file.
    fs::write(dir.path().join("CMakeLists.txt"), "project(x)\n").unwrap();
    let file = dir.path().join("file");
    fs::write(&file, "").unwrap();
    let blocked = file.join("out");
    let out = temper(dir.path(), &["doctor", "--out", blocked.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
}

#[test]
fn static_changed_since_rejects_update_baseline() {
    let dir = project();
    let out = temper(
        dir.path(),
        &["static", "--changed-since", "HEAD", "--update-baseline"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("--changed-since cannot be combined with --update-baseline"),
        "{}",
        stderr(&out)
    );
}
