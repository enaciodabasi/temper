//! clang-format: checks formatting with `--dry-run --Werror`, or formats in place with `-i`
//! when `--fix` is enabled.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

static VIOLATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(\d+): (warning|error): (.*?)(?: \[-Wclang-format-violations\])?$")
        .expect("valid regex")
});

pub struct ClangFormat;

impl Analyzer for ClangFormat {
    fn name(&self) -> &'static str {
        "clang-format"
    }

    fn tool(&self) -> Tool {
        Tool::ClangFormat
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let files: Vec<&Path> = ctx
            .units
            .iter()
            .map(|u| u.file.as_path())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let runs = parallel(&files, ctx.jobs, |&file| {
            let mut cmd = Cmd::new("clang-format", ctx.source);
            if ctx.fix {
                cmd = cmd.arg("-i");
            } else {
                cmd = cmd.args(["--dry-run", "--Werror"]);
            }
            cmd = cmd.arg(file.to_string_lossy());
            ctx.runner.run(&cmd)
        });

        let mut output = Output::default();
        for (file, run) in files.iter().zip(runs) {
            let run = run?;
            if ctx.fix {
                if !run.success() {
                    output.errors.push(ToolError {
                        tool: self.name().into(),
                        path: file.to_string_lossy().into_owned(),
                        message: failure(&run),
                    });
                }
                continue;
            }
            let findings = parse(&String::from_utf8_lossy(&run.stderr));
            if !run.success() && findings.is_empty() {
                output.errors.push(ToolError {
                    tool: self.name().into(),
                    path: file.to_string_lossy().into_owned(),
                    message: failure(&run),
                });
            }
            output.findings.extend(findings);
        }
        Ok(output)
    }
}

/// Parses `clang-format --dry-run --Werror` diagnostics from stderr.
pub(crate) fn parse(stderr: &str) -> Vec<RawFinding> {
    let mut findings = Vec::new();
    for line in stderr.lines() {
        let Some(caps) = VIOLATION.captures(line) else {
            continue;
        };
        if !line.contains("-Wclang-format-violations") {
            continue;
        }
        let Ok(line_no) = caps[2].parse::<u32>() else {
            continue;
        };
        let Ok(col_no) = caps[3].parse::<u32>() else {
            continue;
        };
        findings.push(RawFinding {
            tool: "clang-format".into(),
            rule_id: "clang-format".into(),
            level: Level::Warning,
            message: caps[5].trim().to_owned(),
            path: PathBuf::from(&caps[1]),
            line: line_no,
            column: col_no,
        });
    }
    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compdb::Unit;
    use crate::config::StaticConfig;
    use crate::exec::{self, FakeRunner};

    #[test]
    fn parses_dry_run_violations() {
        let stderr = "\
/src/a.cpp:4:10: error: code should be clang-formatted [-Wclang-format-violations]
    int x=1;
         ^
/src/a.cpp:8:1: warning: code should be clang-formatted [-Wclang-format-violations]
";
        let findings = parse(stderr);
        assert_eq!(findings.len(), 2);
        assert_eq!(findings[0].tool, "clang-format");
        assert_eq!(findings[0].rule_id, "clang-format");
        assert_eq!(findings[0].level, Level::Warning);
        assert_eq!(findings[0].path, PathBuf::from("/src/a.cpp"));
        assert_eq!((findings[0].line, findings[0].column), (4, 10));
        assert_eq!(findings[1].line, 8);
    }

    #[test]
    fn fix_mode_invokes_in_place() {
        let runner = FakeRunner::new([Ok(exec::Output {
            status: Some(0),
            ..exec::Output::default()
        })]);
        let units = [Unit {
            file: PathBuf::from("/src/a.cpp"),
            directory: PathBuf::from("/src/build"),
            args: vec!["c++".into(), "-c".into(), "/src/a.cpp".into()],
        }];
        let cfg = StaticConfig::default();
        let ctx = Ctx {
            runner: &runner,
            source: Path::new("/src"),
            out: Path::new("/out"),
            db_dir: Path::new("/out/db"),
            build_dir: None,
            clang_tidy_version: None,
            units: &units,
            jobs: 1,
            config: &cfg,
            fix: true,
        };
        let out = ClangFormat.run(&ctx).unwrap();
        assert!(out.findings.is_empty());
        assert!(out.errors.is_empty());
        assert_eq!(runner.calls()[0].args, ["-i", "/src/a.cpp"]);
    }
}
