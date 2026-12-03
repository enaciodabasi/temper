//! clang-tidy: one process per translation unit, text output parsed into findings (R12, R19).

use std::sync::LazyLock;

use regex::Regex;

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

/// Checks used when the project has no `.clang-tidy` and `static.clang_tidy_checks` is unset.
pub const DEFAULT_CHECKS: &str = "-*,bugprone-*,clang-analyzer-*,cert-*,concurrency-*,performance-*,\
portability-*,-bugprone-easily-swappable-parameters";

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(\d+): (warning|error|note): (.*?)(?: \[([^\]\s]+)\])?$")
        .expect("valid regex")
});

pub struct ClangTidy;

impl Analyzer for ClangTidy {
    fn name(&self) -> &'static str {
        "clang-tidy"
    }

    fn tool(&self) -> Tool {
        Tool::ClangTidy
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let header_filter = format!(
            "--header-filter=^{}/",
            regex::escape(&ctx.source.to_string_lossy())
        );
        let checks = match (
            &ctx.config.clang_tidy_checks,
            ctx.source.join(".clang-tidy").is_file(),
        ) {
            (Some(checks), _) => Some(checks.as_str()),
            (None, true) => None,
            (None, false) => Some(DEFAULT_CHECKS),
        };
        // Serialize --fix runs so parallel TUs do not race when editing shared headers.
        let jobs = if ctx.fix { 1 } else { ctx.jobs };
        let runs = parallel(ctx.units, jobs, |unit| {
            let mut cmd = Cmd::new("clang-tidy", ctx.source).args([
                "-p".to_owned(),
                ctx.db_dir.to_string_lossy().into_owned(),
                unit.file.to_string_lossy().into_owned(),
                "--quiet".to_owned(),
                header_filter.clone(),
                // A project's WarningsAsErrors would make findings look like tool failures (R19).
                "--warnings-as-errors=-*".to_owned(),
            ]);
            if ctx.fix {
                cmd = cmd.arg("--fix");
            }
            if let Some(checks) = checks {
                cmd = cmd.arg(format!("--checks={checks}"));
            }
            ctx.runner.run(&cmd)
        });
        let mut output = Output::default();
        for (unit, run) in ctx.units.iter().zip(runs) {
            let run = run?;
            output
                .findings
                .extend(parse(&String::from_utf8_lossy(&run.stdout)));
            if !run.success() {
                let message = failure(&run);
                output.errors.push(ToolError {
                    tool: self.name().into(),
                    path: unit
                        .file
                        .strip_prefix(ctx.source)
                        .unwrap_or(&unit.file)
                        .to_string_lossy()
                        .into(),
                    message,
                });
            }
        }
        Ok(output)
    }
}

/// Findings from clang-tidy's output. `note:` lines explain the finding before them and are
/// not findings themselves.
pub fn parse(text: &str) -> Vec<RawFinding> {
    text.lines()
        .filter_map(|line| DIAGNOSTIC.captures(line))
        .filter(|c| &c[4] != "note")
        .map(|c| RawFinding {
            tool: "clang-tidy".into(),
            rule_id: c.get(6).map_or("clang-tidy", |m| m.as_str()).into(),
            level: if &c[4] == "error" {
                Level::Error
            } else {
                Level::Warning
            },
            message: c[5].into(),
            path: c[1].into(),
            line: c[2].parse().unwrap_or(0),
            column: c[3].parse().unwrap_or(0),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::compdb::Unit;
    use crate::config::StaticConfig;
    use crate::exec::{FakeRunner, Output as RunOutput};

    const FIXTURE: &str = include_str!("../../tests/fixtures/clang-tidy/buggy.txt");

    // R12: warnings become findings with their check name; notes and path-less errors do not.
    #[test]
    fn r12_parses_real_output() {
        let findings = parse(FIXTURE);
        let got: Vec<_> = findings
            .iter()
            .map(|f| {
                (
                    f.rule_id.as_str(),
                    f.path.to_str().unwrap(),
                    f.line,
                    f.column,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    "clang-analyzer-core.NullDereference",
                    "/tmp/p/null.cpp",
                    3,
                    12
                ),
                (
                    "clang-analyzer-core.uninitialized.UndefReturn",
                    "/tmp/p/uninit.cpp",
                    3,
                    5
                ),
            ]
        );
        assert_eq!(
            findings[0].message,
            "Dereference of null pointer (loaded from variable 'p')"
        );
    }

    // R19: a unit whose run crashes becomes a tool error; the other units are still analyzed.
    #[test]
    fn r19_crash_on_one_unit_is_a_tool_error() {
        let crashed = RunOutput {
            status: None,
            stderr: b"Stack dump:\n".to_vec(),
            ..RunOutput::default()
        };
        let ok = RunOutput {
            status: Some(0),
            stdout: FIXTURE.as_bytes().to_vec(),
            ..RunOutput::default()
        };
        let runner = FakeRunner::new([Ok(crashed), Ok(ok)]);
        let unit = |f: &str| Unit {
            file: Path::new("/tmp/p").join(f),
            directory: "/tmp/p".into(),
            args: vec![],
        };
        let units = [unit("a.cpp"), unit("b.cpp")];
        let config = StaticConfig::default();
        let ctx = Ctx {
            runner: &runner,
            source: Path::new("/tmp/p"),
            out: Path::new("/tmp/out"),
            db_dir: Path::new("/tmp/db"),
            units: &units,
            jobs: 1,
            config: &config,
            fix: false,
        };
        let out = ClangTidy.run(&ctx).unwrap();
        assert_eq!(out.errors.len(), 1);
        assert_eq!(
            (out.errors[0].path.as_str(), out.errors[0].message.as_str()),
            ("a.cpp", "killed by a signal: Stack dump:")
        );
        assert_eq!(out.findings.len(), 2);
        assert_eq!(runner.calls().len(), 2);
        assert!(
            runner.calls()[0]
                .args
                .contains(&format!("--checks={DEFAULT_CHECKS}"))
        );
        assert!(
            runner.calls()[1]
                .args
                .contains(&"--warnings-as-errors=-*".to_owned())
        );
    }
}
