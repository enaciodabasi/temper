//! Dynamic analysis: builds each profile, runs its CTest suite, and turns sanitizer reports and
//! failed tests into findings (R20, R21, R22, R23).

pub mod coverage;
pub mod ctest;
pub mod remote;
pub mod sanitizer_log;
pub mod targets;
pub mod valgrind;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use ctest::FailedTest;
use sanitizer_log::{Frame, Report};

use crate::analyzers::failure;
use crate::bench::discover;
use crate::build::{self, Profile};
use crate::compdb;
use crate::config::{Config, DynamicProfile, Level, ProjectConfig, RemoteConfig};
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};
use crate::findings::{RawFinding, Scope, ToolError};
use crate::project::Project;
use crate::remote::SshSession;
use crate::toolchain::{Compiler, Family, Probes, Status, Tool};

/// What every profile run gets.
pub struct Ctx<'a> {
    pub runner: &'a dyn Runner,
    pub project: &'a Project,
    pub project_cfg: &'a ProjectConfig,
    pub config: &'a Config,
    pub probes: &'a Probes,
    /// Canonical source root.
    pub source: &'a Path,
    /// Canonical output directory (for reports and scope exclusion).
    pub out: &'a Path,
    /// Build/log root (`out` locally, or `out/remotes/<name>` for remote runs).
    pub build_out: &'a Path,
    pub jobs: usize,
}

/// Active SSH board target for remote dynamic execution.
pub struct RemoteTarget<'a, 'b> {
    pub name: &'a str,
    pub config: &'a RemoteConfig,
    pub session: &'b mut SshSession<'a>,
}

/// What one profile run found.
#[derive(Debug, Default, PartialEq)]
pub struct Output {
    /// Findings located inside the project.
    pub findings: Vec<RawFinding>,
    /// Reports with no frame inside the project, at their top frame (absolute path, if any).
    pub external: Vec<RawFinding>,
    pub errors: Vec<ToolError>,
    /// Project coverage, from the `coverage` profile (R24).
    pub coverage: Option<coverage::Coverage>,
    /// Compiler actually used to build the profile, e.g. `gcc 15.2.0` or `clang 23.1.6`.
    pub compiler: Option<String>,
    /// Why the profile did not run, shown in place of its compiler version in the report.
    pub skipped: Option<String>,
}

pub fn build_profile(profile: DynamicProfile) -> Profile {
    match profile {
        DynamicProfile::AsanUbsan => Profile::AsanUbsan,
        DynamicProfile::Tsan => Profile::Tsan,
        DynamicProfile::Msan => Profile::Msan,
        DynamicProfile::Valgrind => Profile::Valgrind,
        DynamicProfile::Coverage => Profile::Coverage,
    }
}

/// Builds `profile`, runs its tests, and collects its findings (R20). No tests is exit 3 (R23).
pub fn run(
    ctx: &Ctx,
    profile: DynamicProfile,
    remote: Option<&mut RemoteTarget<'_, '_>>,
) -> Result<Output> {
    let build_ctx = build::Ctx {
        runner: ctx.runner,
        project: ctx.project,
        config: ctx.project_cfg,
        probes: ctx.probes,
        out: ctx.build_out,
        jobs: ctx.jobs,
    };
    let name = build_profile(profile).name();
    let log_dir = ctx.build_out.join("logs").join(name);
    let with_coverage = profile == DynamicProfile::Coverage;
    let suppressions = ctest::resolve_suppressions(&ctx.project.root, &ctx.config.dynamic)?;
    let valgrind_supp = if profile == DynamicProfile::Valgrind {
        valgrind::resolve_suppression(&ctx.project.root, &ctx.config.dynamic)?
    } else {
        None
    };
    if remote.is_some() || !ctx.config.dynamic.target.is_empty() {
        discover::write_query(&ctx.build_out.join("build").join(name))?;
    }
    let build = build::prepare(&build_ctx, build_profile(profile))?;
    let detected = detect_compiler(ctx.runner, &ctx.project.root, &build, &log_dir)?;
    let family = detected.as_ref().map(|(f, _)| *f);
    if profile == DynamicProfile::Msan {
        if let Some((f, label)) = &detected {
            if *f != Family::Clang {
                return Ok(Output {
                    skipped: Some(format!("skipped: needs Clang, project compiler is {label}")),
                    ..Output::default()
                });
            }
        } else {
            // Fake cmake in it_doctor produces no compile database or cache.
            return Ok(Output::default());
        }
    }
    if profile == DynamicProfile::Valgrind && remote.is_none() {
        let mut output = valgrind::run(
            ctx.runner,
            &build,
            &log_dir,
            ctx.source,
            ctx.out,
            &ctx.config.dynamic,
            valgrind_supp.as_deref(),
        )?;
        output.compiler = detected.map(|(_, label)| label);
        return Ok(output);
    }
    if with_coverage {
        if let Some((Family::Unknown, label)) = &detected {
            return Ok(Output {
                skipped: Some(format!(
                    "skipped: needs GCC or Clang, project compiler is {label}"
                )),
                ..Output::default()
            });
        }
        check_coverage_tools(ctx.probes, family)?;
    }
    clear_logs(&log_dir)?;
    if with_coverage && family == Some(Family::Gcc) {
        coverage::clear_gcda(&build)?;
    }

    let profiles = log_dir.join("profraw");
    let (mut reports, failed, executables, error) = if let Some(rt) = remote {
        let Some(outcome) = remote::run_profile(
            ctx.runner,
            rt.session,
            rt.name,
            rt.config,
            &ctx.project.root,
            &build,
            &log_dir,
            profile,
            family,
            &ctx.config.dynamic,
            &suppressions,
            valgrind_supp.as_deref(),
        )?
        else {
            return Ok(Output {
                compiler: detected.map(|(_, label)| label),
                ..Output::default()
            });
        };
        let reps = if profile == DynamicProfile::Valgrind {
            outcome.xml_reports
        } else {
            let mut reps = read_reports(&log_dir)?;
            reps.extend(outcome.xml_reports);
            reps
        };
        (reps, outcome.failed, outcome.executables, None)
    } else if !ctx.config.dynamic.target.is_empty() {
        let profraw =
            (with_coverage && family == Some(Family::Clang)).then_some(profiles.as_path());
        let (failed, executables) = targets::run_local(
            ctx.runner,
            &build,
            &log_dir,
            &ctx.config.dynamic,
            &suppressions,
            !with_coverage,
            profraw,
        )?;
        let reports = read_reports(&log_dir)?;
        (reports, failed, executables, None)
    } else {
        let mut cmd = ctest::command(
            &build,
            &log_dir,
            &ctx.config.dynamic,
            &suppressions,
            ctx.jobs,
            !with_coverage,
        );
        if with_coverage && family == Some(Family::Clang) {
            fs::create_dir_all(&profiles).map_err(|e| Error::io(&profiles, e))?;
            cmd = cmd.env(
                "LLVM_PROFILE_FILE",
                profiles.join("%p-%m.profraw").to_string_lossy(),
            );
        }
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
                .and_then(|text| ctest::failed_tests(&text).map_err(|e| e.to_string()))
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
        let executables = if failed.is_empty() && !with_coverage {
            BTreeMap::new()
        } else {
            let show = Cmd::new("ctest", &log_dir).args([
                "--test-dir".into(),
                build.to_string_lossy().into_owned(),
                "--show-only=json-v1".into(),
            ]);
            ctest::executables(&String::from_utf8_lossy(&ctx.runner.run(&show)?.stdout))
        };
        (reports, failed, executables, error)
    };
    // GCC's libubsan writes to stderr (captured in JUnit <system-out>) rather than log_path.
    let reported_exes: BTreeSet<String> = reports.iter().map(|(e, _)| e.clone()).collect();
    let mut inline_covered = BTreeSet::new();
    for test in &failed {
        let parsed = sanitizer_log::parse(&test.output);
        if parsed.is_empty() {
            continue;
        }
        inline_covered.insert(test.name.clone());
        let exe = executables
            .get(&test.name)
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| test.name.clone());
        if reported_exes.contains(&exe) {
            continue;
        }
        for report in parsed {
            reports.push((exe.clone(), report));
        }
    }
    let mut output = classify(
        name,
        &reports,
        &failed,
        &inline_covered,
        &executables,
        ctx.source,
        ctx.out,
    );
    output.compiler = detected.map(|(_, label)| label);
    let tool_error = |message| ToolError {
        tool: name.into(),
        path: String::new(),
        message,
    };
    output.errors.extend(error.map(tool_error));
    if with_coverage {
        let scope = Scope::new(ctx.source, &[ctx.out], &ctx.config.dynamic.exclude)?;
        let collected = match family {
            Some(Family::Gcc) => coverage::collect_gcov(ctx.runner, &build, &log_dir, &scope)?,
            Some(Family::Clang) => {
                // Only instrumented executables from the build count, not commands such as `cmake -E`.
                let mut binaries: Vec<PathBuf> = executables
                    .into_values()
                    .filter(|p| p.starts_with(&build))
                    .collect();
                binaries.sort();
                binaries.dedup();
                coverage::collect(ctx.runner, &profiles, &binaries, &scope)?
            }
            // Fake cmake in it_doctor produces no compile database or cache.
            None => return Ok(output),
            Some(Family::Unknown) => unreachable!("Family::Unknown returns early above"),
        };
        match collected {
            Ok(coverage) => output.coverage = Some(coverage),
            Err(message) => output.errors.push(tool_error(message)),
        }
    }
    Ok(output)
}

fn check_coverage_tools(probes: &Probes, family: Option<Family>) -> Result<()> {
    let found = |t| matches!(probes.status(t), Status::Found(_));
    match family {
        Some(Family::Gcc) if !found(Tool::Gcov) => Err(Error::Environment(
            "gcov not found (needed by: dynamic coverage with GCC). Install GCC >= 13 or use the temper Docker image (docker/Dockerfile).".into(),
        )),
        Some(Family::Clang) if !(found(Tool::LlvmProfdata) && found(Tool::LlvmCov)) => {
            Err(Error::Environment(
                "llvm-profdata and llvm-cov not found (needed by: dynamic coverage with Clang). Install LLVM >= 17 or use the temper Docker image (docker/Dockerfile).".into(),
            ))
        }
        _ => Ok(()),
    }
}

/// Identifies the compiler family and display label that built `build` (from
/// `compile_commands.json`, falling back to the CMake compiler id in `build.log`).
fn detect_compiler(
    runner: &dyn Runner,
    cwd: &Path,
    build: &Path,
    log_dir: &Path,
) -> Result<Option<(Family, String)>> {
    let units = compdb::load(&build.join("compile_commands.json"))?;
    if let Some(program) = units.iter().find_map(|u| u.args.first()) {
        if let Some(c) = Compiler::probe(runner, cwd, program)? {
            let name = match c.family {
                Family::Gcc => "gcc",
                Family::Clang => "clang",
                Family::Unknown => c.program.as_str(),
            };
            let label = match c.version {
                Some(v) => format!("{name} {v}"),
                None => name.to_owned(),
            };
            return Ok(Some((c.family, label)));
        }
    }
    let log = fs::read(log_dir.join("build.log")).unwrap_or_default();
    Ok(
        coverage::compiler_id(&String::from_utf8_lossy(&log)).map(|id| {
            if let Some(v) = id.strip_prefix("GNU ") {
                (Family::Gcc, format!("gcc {v}"))
            } else if let Some(v) = id.strip_prefix("Clang ") {
                (Family::Clang, format!("clang {v}"))
            } else {
                (Family::Unknown, id)
            }
        }),
    )
}

/// Deletes the reports, JUnit file and coverage profiles of an earlier run, so they do not count
/// again.
fn clear_logs(dir: &Path) -> Result<()> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "profraw" {
            fs::remove_dir_all(entry.path()).map_err(|e| Error::io(entry.path(), e))?;
        } else if name == ctest::JUNIT
            || name.ends_with(".junit.xml")
            || ctest::LOG_PREFIXES.iter().any(|p| name.starts_with(p))
        {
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
/// `CMakeLists.txt`, for each failed test not accounted for by a sanitizer report (R21, R22).
/// When multiple failed tests share one executable, only tests that produced inline sanitizer
/// output or terminated with a sanitizer crash/abort are treated as covered by the executable's
/// sanitizer log, so plain assertion failures in sibling tests are not masked.
pub fn classify(
    profile: &str,
    reports: &[(String, Report)],
    failed: &[FailedTest],
    inline_covered: &BTreeSet<String>,
    executables: &BTreeMap<String, PathBuf>,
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
    let mut failed_by_exe: BTreeMap<&str, usize> = BTreeMap::new();
    for test in failed {
        if let Some(exe) = executables
            .get(&test.name)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            *failed_by_exe.entry(exe).or_insert(0) += 1;
        }
    }
    for test in failed {
        let exe = executables
            .get(&test.name)
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str());
        let exe_has_report = exe.is_some_and(|e| reports.iter().any(|(r, _)| r == e));
        let shared = exe.is_some_and(|e| failed_by_exe.get(e).copied().unwrap_or(0) > 1);
        let covered = inline_covered.contains(&test.name)
            || (exe_has_report && (!shared || looks_like_sanitizer_failure(test)));
        if !covered {
            output.findings.push(finding(
                "test-failure",
                format!("test {} failed: {}", test.name, test.message),
                Some(&cmakelists),
            ));
        }
    }
    output
}

fn looks_like_sanitizer_failure(test: &FailedTest) -> bool {
    let msg = test.message.to_ascii_lowercase();
    msg.contains("aborted")
        || msg.contains("sigabrt")
        || msg.contains("segfault")
        || msg.contains("exception")
        || test.output.contains("Sanitizer:")
        || test.output.contains("runtime error:")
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
            FailedTest {
                name: "uaf".into(),
                message: "Failed".into(),
                output: String::new(),
            },
            FailedTest {
                name: "plain".into(),
                message: "Timeout".into(),
                output: String::new(),
            },
        ];
        let exes = BTreeMap::from([
            ("uaf".to_owned(), PathBuf::from("/p/build/uaf_test")),
            ("plain".to_owned(), PathBuf::from("/usr/bin/cmake")),
        ]);
        let out = classify(
            "asan-ubsan",
            &reports,
            &failed,
            &BTreeSet::new(),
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

    // T14 AC5: unsupported compilers skip the coverage profile cleanly instead of failing.
    #[test]
    fn t14_ac5_skips_coverage_for_unsupported_compiler() {
        use crate::exec::{FakeRunner, Output as CmdOutput};
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let out = dir.path().join("out");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(out.join("logs/coverage")).unwrap();
        fs::write(src.join("CMakeLists.txt"), "project(p CXX)\n").unwrap();
        let project = Project::find(&src, &crate::config::ProjectConfig::default()).unwrap();
        let config = Config::default();
        let probes = Probes::run(&FakeRunner::new([]), &src, []).unwrap();
        let runner = FakeRunner::new([Ok(CmdOutput {
            status: Some(0),
            stdout: b"-- The CXX compiler identification is IntelLLVM 2025.0\n".to_vec(),
            ..CmdOutput::default()
        })]);
        let ctx = Ctx {
            runner: &runner,
            project: &project,
            project_cfg: &config.project,
            config: &config,
            probes: &probes,
            source: &src,
            out: &out,
            build_out: &out,
            jobs: 1,
        };
        let res = run(&ctx, DynamicProfile::Coverage, None).unwrap();
        assert_eq!(
            res.skipped.as_deref(),
            Some("skipped: needs GCC or Clang, project compiler is IntelLLVM 2025.0")
        );
        assert!(res.coverage.is_none());
    }
}
