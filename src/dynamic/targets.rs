//! Non-CTest test runner support (GoogleTest and Catch2) via `[[dynamic.target]]`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::analyzers::failure;
use crate::bench::discover;
use crate::config::{DynamicConfig, DynamicTargetConfig, TestRunner};
use crate::dynamic::ctest::{self, FailedTest};
use crate::dynamic::valgrind::TestCase;
use crate::error::{Error, Result};
use crate::exec::{self, Cmd, Runner};

/// Resolves configured `[[dynamic.target]]` entries to built CMake executables as [`TestCase`]s
/// (used by Valgrind, remote dynamic runs, and `temper mem`).
pub fn resolve_test_cases(build: &Path, targets: &[DynamicTargetConfig]) -> Result<Vec<TestCase>> {
    let cmake_names: Vec<String> = targets
        .iter()
        .map(|t| t.cmake_target_name().to_owned())
        .collect();
    let paths = discover::resolve_executables(build, &cmake_names, "[[dynamic.target]]")?;
    let cases = targets
        .iter()
        .zip(paths)
        .map(|(t, exe)| {
            let mut command = Vec::with_capacity(1 + t.args.len());
            command.push(exe.to_string_lossy().into_owned());
            command.extend(t.args.iter().cloned());
            TestCase {
                name: t.name.clone(),
                command,
                cwd: build.to_path_buf(),
                env: t.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            }
        })
        .collect();
    Ok(cases)
}

/// JUnit XML output flags for one test runner.
pub fn junit_args(runner: TestRunner, junit_path: &Path) -> Vec<String> {
    let path = junit_path.to_string_lossy();
    match runner {
        TestRunner::Gtest => vec![format!("--gtest_output=xml:{path}")],
        TestRunner::Catch2 => vec![
            "--reporter".into(),
            "junit".into(),
            "--out".into(),
            path.into_owned(),
        ],
    }
}

/// Builds the command for one non-CTest target under local sanitizers or coverage.
#[allow(clippy::too_many_arguments)]
pub fn build_command(
    exe: &Path,
    target: &DynamicTargetConfig,
    build: &Path,
    log_dir: &Path,
    suppressions: &BTreeMap<&'static str, PathBuf>,
    timeout: Duration,
    with_sanitizers: bool,
    profraw_dir: Option<&Path>,
) -> (Cmd, PathBuf) {
    let junit = log_dir.join(format!("{}.junit.xml", target.name));
    let cwd = if build.is_dir() { build } else { log_dir };
    let mut cmd = Cmd::new(exe.to_string_lossy(), cwd)
        .args(junit_args(target.runner, &junit))
        .args(&target.args)
        .timeout(timeout);
    if with_sanitizers {
        let supp_strs: BTreeMap<&'static str, String> = suppressions
            .iter()
            .map(|(&k, p)| (k, p.to_string_lossy().into_owned()))
            .collect();
        for (k, v) in ctest::sanitizer_env(&log_dir.to_string_lossy(), &supp_strs) {
            cmd = cmd.env(k, v);
        }
    }
    if let Some(profiles) = profraw_dir {
        cmd = cmd.env(
            "LLVM_PROFILE_FILE",
            profiles.join("%p-%m.profraw").to_string_lossy(),
        );
    }
    for (k, v) in &target.env {
        cmd = cmd.env(k, v);
    }
    (cmd, junit)
}

/// Runs all configured `[[dynamic.target]]` binaries locally under sanitizers or coverage,
/// collecting failed tests (from JUnit XML or crash fallback) and executable mappings.
#[allow(clippy::too_many_arguments)]
pub fn run_local(
    runner: &dyn Runner,
    build: &Path,
    log_dir: &Path,
    cfg: &DynamicConfig,
    suppressions: &BTreeMap<&'static str, PathBuf>,
    with_sanitizers: bool,
    profraw_dir: Option<&Path>,
) -> Result<(Vec<FailedTest>, BTreeMap<String, PathBuf>)> {
    let cmake_names: Vec<String> = cfg
        .target
        .iter()
        .map(|t| t.cmake_target_name().to_owned())
        .collect();
    let paths = discover::resolve_executables(build, &cmake_names, "[[dynamic.target]]")?;
    let timeout = Duration::from_secs(u64::from(cfg.test_timeout_s.get()));

    if let Some(profiles) = profraw_dir {
        fs::create_dir_all(profiles).map_err(|e| Error::io(profiles, e))?;
    }

    let mut failed = Vec::new();
    let mut executables = BTreeMap::new();
    for (target, exe) in cfg.target.iter().zip(paths) {
        if let Some(err) = exec::interrupted_error() {
            return Err(err);
        }
        executables.insert(target.name.clone(), exe.clone());
        let (cmd, junit) = build_command(
            &exe,
            target,
            build,
            log_dir,
            suppressions,
            timeout,
            with_sanitizers,
            profraw_dir,
        );
        let run = runner.run(&cmd)?;
        if run.success() {
            continue;
        }
        let combined = format!(
            "{}{}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );
        let parsed_junit = fs::read_to_string(&junit)
            .ok()
            .and_then(|text| ctest::failed_tests(&text).ok());
        match parsed_junit {
            Some(tests) if !tests.is_empty() => {
                for mut t in tests {
                    if t.output.is_empty() {
                        t.output = combined.clone();
                    }
                    executables.insert(t.name.clone(), exe.clone());
                    failed.push(t);
                }
            }
            _ => {
                failed.push(FailedTest {
                    name: target.name.clone(),
                    message: failure(&run),
                    output: combined,
                });
            }
        }
    }
    Ok((failed, executables))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn junit_args_for_gtest_and_catch2() {
        assert_eq!(
            junit_args(TestRunner::Gtest, Path::new("/logs/g.junit.xml")),
            ["--gtest_output=xml:/logs/g.junit.xml"]
        );
        assert_eq!(
            junit_args(TestRunner::Catch2, Path::new("/logs/c.junit.xml")),
            ["--reporter", "junit", "--out", "/logs/c.junit.xml"]
        );
    }

    #[test]
    fn build_command_injects_junit_sanitizers_profraw_and_env() {
        let mut env = BTreeMap::new();
        env.insert("CUSTOM_VAR".into(), "1".into());
        let target = DynamicTargetConfig {
            name: "unit_tests".into(),
            target: None,
            runner: TestRunner::Gtest,
            args: vec!["--gtest_filter=Math.*".into()],
            env,
        };
        let (cmd, junit) = build_command(
            Path::new("/build/unit_tests"),
            &target,
            Path::new("/build"),
            Path::new("/logs"),
            &BTreeMap::new(),
            Duration::from_secs(60),
            true,
            Some(Path::new("/logs/profraw")),
        );
        assert_eq!(junit, PathBuf::from("/logs/unit_tests.junit.xml"));
        assert_eq!(cmd.program, "/build/unit_tests");
        assert_eq!(
            cmd.args,
            [
                "--gtest_output=xml:/logs/unit_tests.junit.xml",
                "--gtest_filter=Math.*"
            ]
        );
        assert!(cmd.env.iter().any(|(k, _)| k == "ASAN_OPTIONS"));
        assert!(cmd.env.iter().any(|(k, _)| k == "LLVM_PROFILE_FILE"));
        assert!(cmd.env.iter().any(|(k, v)| k == "CUSTOM_VAR" && v == "1"));
    }
}
