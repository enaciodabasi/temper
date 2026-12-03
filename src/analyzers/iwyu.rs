//! include-what-you-use (IWYU): runs per translation unit using the clang-safe compile command
//! and parses add/remove include suggestions into findings.

use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::compdb;
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

static REMOVE_LINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"//\s*lines?\s+(\d+)").expect("valid regex"));

pub struct Iwyu;

impl Analyzer for Iwyu {
    fn name(&self) -> &'static str {
        "iwyu"
    }

    fn tool(&self) -> Tool {
        Tool::Iwyu
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let clang_units = compdb::for_clang(ctx.units);
        let runs = parallel(&clang_units, ctx.jobs, |unit| {
            let mut args = iwyu_args(&unit.args);
            args.extend(ctx.config.iwyu_args.iter().cloned());
            let cmd = Cmd::new("include-what-you-use", &unit.directory).args(args);
            ctx.runner.run(&cmd)
        });

        let mut output = Output::default();
        for (unit, run) in clang_units.iter().zip(runs) {
            let run = run?;
            let stderr = String::from_utf8_lossy(&run.stderr);
            let parsed = parse(&stderr);
            if !parsed.recognized && !run.success() {
                output.errors.push(ToolError {
                    tool: self.name().into(),
                    path: unit.file.to_string_lossy().into_owned(),
                    message: failure(&run),
                });
            }
            output.findings.extend(parsed.findings);
        }
        Ok(output)
    }
}

/// Drops the compiler driver (`args[0]`) and build-output flags (`-o`, depfile flags) so IWYU
/// receives clean frontend arguments.
fn iwyu_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "-MF" | "-MT" | "-MQ" => {
                let _ = iter.next();
            }
            "-MD" | "-MMD" | "-MP" => {}
            _ if arg.starts_with("-o") && arg.len() > 2 => {}
            _ => out.push(arg.clone()),
        }
    }
    out
}

pub(crate) struct Parsed {
    pub findings: Vec<RawFinding>,
    /// True when IWYU emitted a recognized status or suggestion block (IWYU exits non-zero even on
    /// valid suggestion output).
    pub recognized: bool,
}

#[derive(Clone, Copy)]
enum Section {
    Add,
    Remove,
}

/// Parses `include-what-you-use` stderr output into `iwyu-add` and `iwyu-remove` findings.
pub(crate) fn parse(stderr: &str) -> Parsed {
    let mut findings = Vec::new();
    let mut recognized = false;
    let mut section: Option<(PathBuf, Section)> = None;

    for raw in stderr.lines() {
        let line = raw.trim();
        if line.is_empty() || line == "---" || line.starts_with("The full include-list for ") {
            if line.starts_with("The full include-list for ") {
                recognized = true;
            }
            section = None;
            continue;
        }
        if line.starts_with('(') && line.ends_with("has correct #includes/fwd-decls)") {
            recognized = true;
            section = None;
            continue;
        }
        if let Some(path) = line.strip_suffix(" should add these lines:") {
            recognized = true;
            section = Some((PathBuf::from(path), Section::Add));
            continue;
        }
        if let Some(path) = line.strip_suffix(" should remove these lines:") {
            recognized = true;
            section = Some((PathBuf::from(path), Section::Remove));
            continue;
        }
        let Some((path, kind)) = &section else {
            continue;
        };
        match kind {
            Section::Add => {
                findings.push(RawFinding {
                    tool: "iwyu".into(),
                    rule_id: "iwyu-add".into(),
                    level: Level::Warning,
                    message: format!("should add: {line}"),
                    path: path.clone(),
                    line: 1,
                    column: 1,
                });
            }
            Section::Remove => {
                let stripped = line.strip_prefix("- ").unwrap_or(line).trim();
                let line_no = REMOVE_LINE
                    .captures(stripped)
                    .and_then(|c| c[1].parse::<u32>().ok())
                    .unwrap_or(1);
                findings.push(RawFinding {
                    tool: "iwyu".into(),
                    rule_id: "iwyu-remove".into(),
                    level: Level::Warning,
                    message: format!("should remove: {stripped}"),
                    path: path.clone(),
                    line: line_no,
                    column: 1,
                });
            }
        }
    }

    Parsed {
        findings,
        recognized,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_add_and_remove_suggestions() {
        let stderr = "\
/src/a.cpp should add these lines:
#include <vector>  // for vector
class Foo;

/src/a.cpp should remove these lines:
- #include <map>  // lines 3-3

The full include-list for /src/a.cpp:
#include <vector>  // for vector
---
";
        let parsed = parse(stderr);
        assert!(parsed.recognized);
        assert_eq!(parsed.findings.len(), 3);
        assert_eq!(parsed.findings[0].rule_id, "iwyu-add");
        assert_eq!(parsed.findings[0].path, PathBuf::from("/src/a.cpp"));
        assert!(parsed.findings[0].message.contains("#include <vector>"));
        assert_eq!(parsed.findings[2].rule_id, "iwyu-remove");
        assert_eq!(parsed.findings[2].line, 3);
        assert!(parsed.findings[2].message.contains("#include <map>"));
    }

    #[test]
    fn recognizes_clean_output_and_flags_errors() {
        let clean = "(/src/clean.cpp has correct #includes/fwd-decls)\n";
        let parsed = parse(clean);
        assert!(parsed.recognized);
        assert!(parsed.findings.is_empty());

        let broken = "/src/bad.cpp:1:10: fatal error: 'missing.hpp' file not found\n";
        let err = parse(broken);
        assert!(!err.recognized);
        assert!(err.findings.is_empty());
    }

    #[test]
    fn strips_driver_and_output_flags() {
        let args: Vec<String> = [
            "c++",
            "-I/src",
            "-MD",
            "-MT",
            "a.o",
            "-MF",
            "a.o.d",
            "-o",
            "a.o",
            "-c",
            "/src/a.cpp",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(iwyu_args(&args), ["-I/src", "-c", "/src/a.cpp"]);
    }
}
