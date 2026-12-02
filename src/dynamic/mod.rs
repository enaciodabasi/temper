//! Dynamic analysis: builds each profile, runs its CTest suite, and turns sanitizer reports and
//! failed tests into findings (R20, R21, R22, R23).

pub mod ctest;
pub mod sanitizer_log;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use sanitizer_log::{Frame, Report};

use crate::analyzers::failure;
use crate::build::{self, Profile};
use crate::config::{Config, DynamicProfile, Level};
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};
use crate::findings::{RawFinding, ToolError};
use crate::project::Project;
use crate::toolchain::Probes;

/// What every profile run gets.
pub struct Ctx<'a> {
    pub runner: &'a dyn Runner,
    pub project: &'a Project,
    pub config: &'a Config,
    pub probes: &'a Probes,
    /// Canonical source root.
    pub source: &'a Path,
    /// Canonical output directory.
    pub out: &'a Path,
    pub jobs: usize,
}

/// What one profile run found.
#[derive(Debug, Default, PartialEq)]
pub struct Output {
    /// Findings located inside the project.
    pub findings: Vec<RawFinding>,
    /// Reports with no frame inside the project, at their top frame (absolute path, if any).
    pub external: Vec<RawFinding>,
    pub errors: Vec<ToolError>,
}

pub fn build_profile(profile: DynamicProfile) -> Profile {
    match profile {
        DynamicProfile::AsanUbsan => Profile::AsanUbsan,
        DynamicProfile::Tsan => Profile::Tsan,
        DynamicProfile::Coverage => Profile::Coverage,
    }
}

/// Builds `profile`, runs its tests, and collects its findings (R20). No tests is exit 3 (R23).
pub fn run(ctx: &Ctx, profile: DynamicProfile) -> Result<Output> {
    let build_ctx = build::Ctx {
        runner: ctx.runner,
        project: ctx.project,
        config: &ctx.config.project,
        probes: ctx.probes,
        out: ctx.out,
        jobs: ctx.jobs,
    };
    let name = build_profile(profile).name();
    let build = build::prepare(&build_ctx, build_profile(profile))?;
    let log_dir = ctx.out.join("logs").join(name);
    clear_logs(&log_dir)?;

    let sanitize = profile != DynamicProfile::Coverage;
    let cmd = ctest::command(&build, &log_dir, &ctx.config.dynamic, ctx.jobs, sanitize);
    let run = ctx.runner.run(&cmd)?;
    let text = String::from_utf8_lossy(&run.stdout) + String::from_utf8_lossy(&run.stderr);
    if !run.success() && ctest::no_tests(&text) {
        return Err(Error::Environment(format!(
            "CTest found no tests in {} for the {name} profile; temper dynamic needs tests added with add_test()",
            build.display()
        )));
    }

    let reports = read_reports(&log_dir)?;
    let (mut failed, mut error) = (Vec::new(), None);
    if !run.success() {
        let junit = log_dir.join(ctest::JUNIT);
        match fs::read_to_string(&junit)
            .map_err(|e| e.to_string())
            .and_then(|t| ctest::failed_tests(&t).map_err(|e| e.to_string()))
        {
            Ok(tests) if !tests.is_empty() || !reports.is_empty() => failed = tests,
            Ok(_) => {
                error = Some(format!(
                    "CTest failed without a failed test: {}",
                    failure(&run)
                ))
            }
            Err(e) => error = Some(format!("{}: {e}; {}", junit.display(), failure(&run))),
        }
    }
    let executables = if failed.is_empty() {
        BTreeMap::new()
    } else {
        let show = Cmd::new("ctest", &log_dir).args([
            "--test-dir".into(),
            build.to_string_lossy().into_owned(),
            "--show-only=json-v1".into(),
        ]);
        ctest::executables(&String::from_utf8_lossy(&ctx.runner.run(&show)?.stdout))
    };
    let mut output = classify(name, &reports, &failed, &executables, ctx.source, ctx.out);
    let tool_error = |message| ToolError {
        tool: name.into(),
        path: String::new(),
        message,
    };
    output.errors.extend(error.map(tool_error));
    Ok(output)
}

/// Deletes the reports and JUnit file of an earlier run, so they do not count again.
fn clear_logs(dir: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ctest::JUNIT || ctest::LOG_PREFIXES.iter().any(|p| name.starts_with(p)) {
            fs::remove_file(entry.path()).map_err(|e| Error::io(entry.path(), e))?;
        }
    }
    Ok(())
}

/// The reports in `dir`, each with the executable named in its file name
/// (`<prefix>.<executable>.<pid>`), in file name order.
fn read_reports(dir: &Path) -> Result<Vec<(String, Report)>> {
    let mut files: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .map_err(|e| Error::io(dir, e))?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let rest = ctest::LOG_PREFIXES
                .iter()
                .find_map(|p| name.strip_prefix(p))?;
            Some((
                rest.rsplit_once('.')
                    .map_or(rest, |(exe, _)| exe)
                    .to_owned(),
                e.path(),
            ))
        })
        .collect();
    files.sort_by(|a, b| a.1.cmp(&b.1));
    let mut reports = Vec::new();
    for (exe, path) in files {
        let bytes = fs::read(&path).map_err(|e| Error::io(&path, e))?;
        reports.extend(
            sanitizer_log::parse(&String::from_utf8_lossy(&bytes))
                .into_iter()
                .map(|r| (exe.clone(), r)),
        );
    }
    Ok(reports)
}

/// One finding per sanitizer report, and a `test-failure` finding, at the project's
/// `CMakeLists.txt`, for each failed test whose executable left no report (R21, R22). Reports
/// are matched by executable, so when several tests share one, a report from one of them also
/// covers the others' failures.
pub fn classify(
    profile: &str,
    reports: &[(String, Report)],
    failed: &[(String, String)],
    executables: &BTreeMap<String, String>,
    source: &Path,
    out: &Path,
) -> Output {
    let finding = |rule_id: &str, message: String, at: Option<&Frame>| RawFinding {
        tool: profile.into(),
        rule_id: rule_id.into(),
        level: Level::Error,
        message,
        path: at.map(|f| f.path.clone()).unwrap_or_default(),
        line: at.map_or(0, |f| f.line),
        column: at.map_or(0, |f| f.column),
    };
    let mut output = Output::default();
    for (_, report) in reports {
        match report.location(source, out) {
            Some((frame, false)) => output.findings.push(finding(
                &report.rule_id,
                report.message.clone(),
                Some(frame),
            )),
            located => {
                let message = format!("{} (location: external)", report.message);
                output
                    .external
                    .push(finding(&report.rule_id, message, located.map(|(f, _)| f)));
            }
        }
    }
    let cmakelists = Frame {
        path: source.join("CMakeLists.txt"),
        line: 0,
        column: 0,
    };
    for (test, why) in failed {
        let reported = executables
            .get(test)
            .is_some_and(|exe| reports.iter().any(|(e, _)| e == exe));
        if !reported {
            output.findings.push(finding(
                "test-failure",
                format!("test {test} failed: {why}"),
                Some(&cmakelists),
            ));
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    fn report(rule: &str, path: &str) -> Report {
        Report {
            rule_id: rule.into(),
            message: "m".into(),
            frames: vec![Frame {
                path: path.into(),
                line: 3,
                column: 5,
            }],
        }
    }

    // R21, R22: reports become findings; only a failed test whose executable left no report is a
    // test-failure; a report outside the project is external.
    #[test]
    fn r21_r22_classifies_reports_and_failed_tests() {
        let reports = [
            (
                "uaf_test".to_owned(),
                report("asan/heap-use-after-free", "/p/uaf.cpp"),
            ),
            (
                "ext_test".to_owned(),
                report("asan/stack-overflow", "/usr/include/x.h"),
            ),
        ];
        let failed = [
            ("uaf".to_owned(), "Failed".to_owned()),
            ("plain".to_owned(), "Timeout".to_owned()),
        ];
        let exes = BTreeMap::from([
            ("uaf".to_owned(), "uaf_test".to_owned()),
            ("plain".to_owned(), "cmake".to_owned()),
        ]);
        let out = classify(
            "asan-ubsan",
            &reports,
            &failed,
            &exes,
            Path::new("/p"),
            Path::new("/p/.temper/out"),
        );
        let got: Vec<_> = out
            .findings
            .iter()
            .map(|f| {
                (
                    f.rule_id.as_str(),
                    f.path.to_str().unwrap(),
                    f.line,
                    f.message.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("asan/heap-use-after-free", "/p/uaf.cpp", 3, "m"),
                (
                    "test-failure",
                    "/p/CMakeLists.txt",
                    0,
                    "test plain failed: Timeout"
                )
            ]
        );
        assert_eq!(out.external.len(), 1);
        assert_eq!(
            (
                out.external[0].path.to_str().unwrap(),
                out.external[0].message.as_str()
            ),
            ("/usr/include/x.h", "m (location: external)")
        );
        assert!(
            out.findings
                .iter()
                .chain(&out.external)
                .all(|f| f.tool == "asan-ubsan" && f.level == Level::Error)
        );
    }
}
