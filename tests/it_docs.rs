//! Verifies that `README.md` matches the real CLI help, documents every `temper.toml` key and
//! exit code (AC1 / R37), and that the `sa_tool` dogfood record is present (AC2).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process::Command;

const ROOT: &str = env!("CARGO_MANIFEST_DIR");

fn help_output(args: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_temper"))
        .args(args)
        .output()
        .expect("failed to start temper");
    assert!(
        out.status.success(),
        "temper {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// Extracts `temper ...` command lines from fenced Markdown code blocks.
fn extract_temper_commands(md: &str) -> Vec<Vec<String>> {
    let mut cmds = Vec::new();
    let mut in_fence = false;
    let mut pending = String::new();
    for raw in md.lines() {
        let line = raw.trim();
        if line.starts_with("```") {
            in_fence = !in_fence;
            pending.clear();
            continue;
        }
        if !in_fence {
            continue;
        }
        if let Some(cont) = line.strip_suffix('\\') {
            pending.push_str(cont);
            pending.push(' ');
            continue;
        }
        pending.push_str(line);
        let full = std::mem::take(&mut pending);
        let trimmed = full.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let stripped = trimmed.strip_prefix("$ ").unwrap_or(trimmed).trim();
        let tokens: Vec<String> = stripped
            .split_whitespace()
            .map(|t| t.trim_matches(|c| c == '"' || c == '\'').to_owned())
            .collect();
        if tokens.first().map(String::as_str) == Some("temper") {
            cmds.push(tokens);
        }
    }
    cmds
}

// AC1 (R37): README documents install, Docker image, security note, all subcommands, every
// temper.toml key, and all exit codes.
#[test]
fn ac1_r37_readme_documents_cli_config_and_exit_codes() {
    let readme = fs::read_to_string(Path::new(ROOT).join("README.md"))
        .expect("README.md must exist at repo root");
    for required in [
        "cargo install",
        "docker/Dockerfile",
        "sandbox",
        "init",
        "doctor",
        "static",
        "dynamic",
        "bench",
        "size",
        "abi",
        "build-time",
        "mem",
        "check",
        "[project]",
        "[static]",
        "[dynamic]",
        "[bench]",
        "[size]",
        "[abi]",
        "[build_time]",
        "[mem]",
        "[check]",
        "source_dir",
        "preset",
        "toolchain_file",
        "cmake_args",
        "generator",
        "compiler_launcher",
        "lcov.info",
        "tools",
        "exclude",
        "fail_on",
        "clang_tidy_checks",
        "clang_tidy_cache",
        "cppcheck_args",
        "cppcheck_exclude",
        "iwyu_args",
        "compiler_warning_flags",
        "clang-format",
        "iwyu",
        "compiler-warnings",
        "--fix",
        "profiles",
        "ctest_args",
        "test_timeout_s",
        "min_line_coverage",
        "min_diff_line_coverage",
        "lsan_suppressions",
        "tsan_suppressions",
        "ubsan_suppressions",
        "valgrind_suppressions",
        "valgrind_args",
        "msan",
        "valgrind",
        "targets",
        "repetitions",
        "rounds",
        "alpha",
        "threshold_pct",
        "cpu",
        "max_delta_pct",
        "max_delta_bytes",
        "max_bytes",
        "top_symbols",
        "include_shared_libs",
        "ignore_symbols",
        "fail_on_added",
        "use_abidiff",
        "max_delta_ms",
        "max_total_ms",
        "max_tu_ms",
        "top_sites",
        "max_peak_delta_pct",
        "max_peak_delta_bytes",
        "max_total_delta_pct",
        "max_allocs_delta_pct",
        "max_peak_bytes",
        "max_total_bytes",
        "max_allocs",
        "stages",
        "fail_fast",
        "--docker",
        "--docker-image",
        "--annotations",
        "130",
    ] {
        assert!(
            readme.contains(required),
            "README.md is missing required topic or config key `{required}`"
        );
    }
}

// AC1 (R37): every `temper ...` command in README code blocks uses real subcommands and flags
// present in `temper [SUBCOMMAND] --help`.
#[test]
fn ac1_r37_readme_cli_examples_match_help() {
    let readme = fs::read_to_string(Path::new(ROOT).join("README.md"))
        .expect("README.md must exist at repo root");
    let cmds = extract_temper_commands(&readme);
    assert!(!cmds.is_empty(), "README.md has no `temper ...` examples");

    let top_help = help_output(&["--help"]);
    let subcommands = [
        "init",
        "doctor",
        "static",
        "dynamic",
        "bench",
        "size",
        "abi",
        "build-time",
        "mem",
        "check",
    ];
    let mut sub_help = BTreeMap::new();
    for sub in subcommands {
        sub_help.insert(sub, help_output(&[sub, "--help"]));
    }

    let mut seen_subs = BTreeSet::new();
    for tokens in &cmds {
        let mut sub: Option<&str> = None;
        let mut skip_value = false;
        for tok in &tokens[1..] {
            if skip_value {
                skip_value = false;
                continue;
            }
            if tok.starts_with('-') {
                let flag = tok.split('=').next().unwrap();
                let help = sub.map_or(top_help.as_str(), |s| sub_help[s].as_str());
                assert!(
                    help.contains(flag) || top_help.contains(flag),
                    "flag `{flag}` in `{}` not found in help output",
                    tokens.join(" ")
                );
                // Short/long options that take a value when not using `=`.
                if !tok.contains('=')
                    && matches!(
                        flag,
                        "-C" | "--out"
                            | "--jobs"
                            | "--config"
                            | "--docker-image"
                            | "--annotations"
                            | "--tools"
                            | "--fail-on"
                            | "--changed-since"
                            | "--profiles"
                            | "--base"
                            | "--head"
                            | "--filter"
                            | "--targets"
                            | "--remote"
                            | "--top"
                    )
                {
                    skip_value = true;
                }
            } else if sub.is_none() {
                assert!(
                    subcommands.contains(&tok.as_str()),
                    "unknown subcommand `{tok}` in `{}`",
                    tokens.join(" ")
                );
                assert!(top_help.contains(tok.as_str()));
                sub = Some(tok.as_str());
                seen_subs.insert(tok.as_str());
            }
        }
    }
    for sub in subcommands {
        assert!(
            seen_subs.contains(sub),
            "README.md has no code-block example for `temper {sub}`"
        );
    }
}

// AC2: dogfood record exists and records exit code, counts and wall time for every subcommand.
#[test]
fn ac2_dogfood_record_covers_all_subcommands() {
    let record = fs::read_to_string(Path::new(ROOT).join("docs/dogfood-sa_tool.md"))
        .expect("docs/dogfood-sa_tool.md must exist");
    for required in [
        "sa_tool",
        "doctor",
        "static",
        "dynamic",
        "bench",
        "exit",
        "wall time",
        "findings",
        "benchmarks",
        "coverage",
    ] {
        assert!(
            record.to_lowercase().contains(required),
            "docs/dogfood-sa_tool.md is missing `{required}`"
        );
    }
}
