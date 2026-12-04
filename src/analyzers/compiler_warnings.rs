//! Compiler warning ratcheting: compiles each project translation unit with its own GCC/Clang
//! driver (`-c -o /dev/null`) and captures compiler warnings into temper's finding and baseline
//! pipeline (R12, R13, R16, R17, R18).

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::compdb::Unit;
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::{Compiler, Family, Tool};

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+)(?::(\d+))?: (warning|error|fatal error|note): (.*)$")
        .expect("valid regex")
});

pub struct CompilerWarnings;

impl Analyzer for CompilerWarnings {
    fn name(&self) -> &'static str {
        "compiler-warnings"
    }

    fn tool(&self) -> Tool {
        Tool::Gxx
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let mut compilers = BTreeMap::new();
        for program in ctx.units.iter().filter_map(|u| u.args.first()) {
            if !compilers.contains_key(program) {
                compilers.insert(
                    program.clone(),
                    Compiler::probe(ctx.runner, ctx.source, program)?,
                );
            }
        }
        let supported = |u: &&Unit| {
            u.args
                .first()
                .and_then(|p| compilers.get(p))
                .is_some_and(|c| is_supported(c.as_ref()))
        };
        let units: Vec<&Unit> = ctx.units.iter().filter(supported).collect();
        if units.is_empty() {
            let found: Vec<_> = compilers
                .iter()
                .map(|(p, c)| describe(p, c.as_ref()))
                .collect();
            let reason = format!(
                "skipped: needs GCC or Clang, project compiler is {}",
                found.join(", ")
            );
            return Ok(Output {
                skipped: Some(reason),
                ..Output::default()
            });
        }
        let skipped_units = ctx.units.len() - units.len();
        if skipped_units > 0 {
            let unsupported: Vec<_> = compilers
                .iter()
                .filter(|(_, c)| !is_supported(c.as_ref()))
                .map(|(p, c)| describe(p, c.as_ref()))
                .collect();
            eprintln!(
                "temper: note: compiler-warnings skipped {skipped_units} of {} unit(s) \
                 (needs GCC or Clang; found {})",
                ctx.units.len(),
                unsupported.join(", ")
            );
        }

        let version = format_versions(&compilers);
        let extra_flags = &ctx.config.compiler_warning_flags;
        let runs = parallel(&units, ctx.jobs, |unit| {
            let args = warning_args(&unit.args, extra_flags);
            ctx.runner
                .run(&Cmd::new(&args[0], &unit.directory).args(&args[1..]))
        });

        let mut output = Output {
            version: Some(version),
            ..Output::default()
        };
        for (unit, run) in units.into_iter().zip(runs) {
            let run = run?;
            let stderr = String::from_utf8_lossy(&run.stderr);
            let (findings, first_error) = parse(&stderr, &unit.directory);
            output.findings.extend(findings);
            if !run.success() {
                let message = match first_error {
                    Some(err) => format!("compile failed: {err}"),
                    None => failure(&run),
                };
                let path = unit.file.strip_prefix(ctx.source).unwrap_or(&unit.file);
                output.errors.push(ToolError {
                    tool: self.name().into(),
                    path: path.to_string_lossy().into(),
                    message,
                });
            }
        }
        Ok(output)
    }
}

fn is_supported(compiler: Option<&Compiler>) -> bool {
    compiler.is_some_and(|c| matches!(c.family, Family::Gcc | Family::Clang))
}

fn describe(program: &str, compiler: Option<&Compiler>) -> String {
    match compiler.map(|c| (c.family, c.version.as_ref())) {
        None => format!("{program} (not found)"),
        Some((family, Some(v))) => format!("{program} ({family:?} {v})"),
        Some((family, None)) => format!("{program} ({family:?}, unknown version)"),
    }
}

fn format_versions(compilers: &BTreeMap<String, Option<Compiler>>) -> String {
    let mut parts = Vec::new();
    for (program, compiler) in compilers {
        if let Some(c) = compiler {
            if !matches!(c.family, Family::Gcc | Family::Clang) {
                continue;
            }
            let name = Path::new(program)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(program);
            let label = match &c.version {
                Some(v) => format!("{name} {v}"),
                None => name.to_owned(),
            };
            if !parts.contains(&label) {
                parts.push(label);
            }
        }
    }
    if parts.is_empty() {
        "unknown".to_owned()
    } else {
        parts.join(", ")
    }
}

/// Rewrites a unit's compile command for warning capture: drops output/depfile/temp/color/`-Werror`
/// flags so nothing is written outside `.temper/` and warnings do not abort compilation, emits
/// plain-text diagnostics with option names, and appends `extra_flags`.
pub fn warning_args(args: &[String], extra_flags: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "-MF" | "-MT" | "-MQ" => {
                iter.next();
            }
            "-c"
            | "-MD"
            | "-MMD"
            | "-M"
            | "-MM"
            | "-MG"
            | "-E"
            | "-S"
            | "-Werror"
            | "-fcolor-diagnostics"
            | "-fno-color-diagnostics"
            | "-fno-diagnostics-show-option"
            | "-fno-show-column" => {}
            a if [
                "-o",
                "-MF",
                "-MT",
                "-MQ",
                "-Werror=",
                "-save-temps",
                "-fdump-",
                "-fdiagnostics-color",
                "-fdiagnostics-format=",
            ]
            .iter()
            .any(|p| a.starts_with(p)) => {}
            _ => out.push(arg.clone()),
        }
    }
    out.extend(
        [
            "-c",
            "-o",
            "/dev/null",
            "-fdiagnostics-color=never",
            "-fdiagnostics-show-option",
        ]
        .map(String::from),
    );
    out.extend(extra_flags.iter().cloned());
    out
}

/// Parses GCC/Clang stderr diagnostics into `RawFinding`s, resolving relative paths against `cwd`,
/// and returns the first error message if compilation failed. `note:` lines are ignored.
pub fn parse(stderr: &str, cwd: &Path) -> (Vec<RawFinding>, Option<String>) {
    let (mut findings, mut first_error) = (Vec::new(), None);
    for line in stderr.lines() {
        let Some(c) = DIAGNOSTIC.captures(line) else {
            continue;
        };
        let severity = &c[4];
        let raw_msg = &c[5];
        match severity {
            "note" => continue,
            "error" | "fatal error" => {
                if first_error.is_none() {
                    first_error = Some(raw_msg.trim().to_owned());
                }
                continue;
            }
            _ => {}
        }
        let (message, rule_id) = extract_rule(raw_msg);
        findings.push(RawFinding {
            tool: "compiler-warnings".into(),
            rule_id,
            level: Level::Warning,
            message,
            path: cwd.join(&c[1]),
            line: c[2].parse().unwrap_or(0),
            column: c.get(3).and_then(|m| m.as_str().parse().ok()).unwrap_or(0),
        });
    }
    (findings, first_error)
}

fn extract_rule(raw_msg: &str) -> (String, String) {
    let trimmed = raw_msg.trim();
    if let Some(stripped) = trimmed.strip_suffix(']') {
        if let Some(idx) = stripped.rfind(" [-W") {
            let tag = &stripped[idx + 2..];
            if !tag.contains(char::is_whitespace) {
                let message = stripped[..idx].trim_end().to_owned();
                return (message, normalize_rule(tag));
            }
        }
    }
    (trimmed.to_owned(), "compiler-warning".to_owned())
}

fn normalize_rule(tag: &str) -> String {
    if tag.contains(',') {
        if let Some(flag) = tag
            .split(',')
            .find(|p| p.starts_with("-W") && *p != "-Werror")
        {
            return flag.to_owned();
        }
    }
    if let Some(rest) = tag.strip_prefix("-Werror=") {
        return format!("-W{rest}");
    }
    tag.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StaticConfig;
    use crate::exec::{FakeRunner, Output as RunOutput};

    fn args(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    fn ok_out(stdout: &str, stderr: &str) -> RunOutput {
        RunOutput {
            status: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
            ..RunOutput::default()
        }
    }

    fn run_with(results: Vec<RunOutput>, extra: Vec<String>) -> (Output, FakeRunner) {
        let runner = FakeRunner::new(results.into_iter().map(Ok));
        let unit = Unit {
            file: "/p/src/a.cpp".into(),
            directory: "/p/build".into(),
            args: args("c++ -O2 -Werror -c ../src/a.cpp -o a.cpp.o"),
        };
        let config = StaticConfig {
            compiler_warning_flags: extra,
            ..StaticConfig::default()
        };
        let ctx = Ctx {
            runner: &runner,
            source: Path::new("/p"),
            out: Path::new("/p/out"),
            db_dir: Path::new("/p/out/db"),
            build_dir: None,
            clang_tidy_version: None,
            units: &[unit],
            jobs: 1,
            config: &config,
            fix: false,
        };
        (CompilerWarnings.run(&ctx).unwrap(), runner)
    }

    #[test]
    fn warning_args_strips_outputs_werror_and_color_and_appends_extra() {
        let input = args(
            "g++ -O2 -Wall -Werror -Werror=return-type -fdiagnostics-color=always \
             -fdiagnostics-format=json -MD -MT a.o -MF a.d -save-temps -fdump-tree-all \
             -c ../a.cpp -o a.o",
        );
        let extra = args("-Wextra -Wpedantic");
        assert_eq!(
            warning_args(&input, &extra),
            args(
                "g++ -O2 -Wall ../a.cpp -c -o /dev/null \
                 -fdiagnostics-color=never -fdiagnostics-show-option -Wextra -Wpedantic"
            )
        );
    }

    #[test]
    fn parse_handles_gcc_and_clang_warnings_notes_and_errors() {
        let stderr = "\
In file included from ../src/a.cpp:1:
../src/a.cpp:12:9: warning: unused variable 'x' [-Wunused-variable]
   12 |     int x = 0;
      |         ^
/p/src/b.hpp:4: warning: comparison of integer expressions [-Wsign-compare]
/p/src/b.hpp:2:5: note: declared here
../src/a.cpp:20:5: warning: array index [0] out of bounds
../src/a.cpp:25:1: warning: control reaches end of non-void function [-Werror,-Wreturn-type]
../src/a.cpp:30:1: error: 'nope' was not declared in this scope
";
        let (findings, err) = parse(stderr, Path::new("/p/build"));
        assert_eq!(
            err.as_deref(),
            Some("'nope' was not declared in this scope")
        );
        assert_eq!(findings.len(), 4);

        assert_eq!(findings[0].tool, "compiler-warnings");
        assert_eq!(findings[0].rule_id, "-Wunused-variable");
        assert_eq!(findings[0].level, Level::Warning);
        assert_eq!(findings[0].message, "unused variable 'x'");
        assert_eq!(findings[0].path, Path::new("/p/build/../src/a.cpp"));
        assert_eq!(findings[0].line, 12);
        assert_eq!(findings[0].column, 9);

        assert_eq!(findings[1].rule_id, "-Wsign-compare");
        assert_eq!(findings[1].path, Path::new("/p/src/b.hpp"));
        assert_eq!(findings[1].line, 4);
        assert_eq!(findings[1].column, 0);

        // Trailing `[0]` is not a `-W...` flag, so it stays in the message.
        assert_eq!(findings[2].rule_id, "compiler-warning");
        assert_eq!(findings[2].message, "array index [0] out of bounds");

        assert_eq!(findings[3].rule_id, "-Wreturn-type");
        assert_eq!(
            findings[3].message,
            "control reaches end of non-void function"
        );
    }

    #[test]
    fn run_captures_warnings_and_reports_compiler_version() {
        let (out, runner) = run_with(
            vec![
                ok_out(
                    "g++ (Ubuntu 15.2.0) 15.2.0\nCopyright (C) 2025 Free Software Foundation, Inc.\n",
                    "",
                ),
                ok_out(
                    "",
                    "../src/a.cpp:5:9: warning: unused variable 'v' [-Wunused-variable]\n",
                ),
            ],
            vec!["-Wall".into(), "-Wextra".into()],
        );
        assert!(out.skipped.is_none());
        assert!(out.errors.is_empty());
        assert_eq!(out.version.as_deref(), Some("c++ 15.2.0"));
        assert_eq!(out.findings.len(), 1);
        assert_eq!(out.findings[0].rule_id, "-Wunused-variable");

        let ran = runner.calls();
        assert_eq!(ran.len(), 2);
        assert!(ran[1].args.contains(&"-Wall".to_owned()));
        assert!(ran[1].args.contains(&"-Wextra".to_owned()));
        assert!(!ran[1].args.contains(&"-Werror".to_owned()));
    }

    #[test]
    fn run_records_tool_error_on_compile_failure() {
        let (out, _) = run_with(
            vec![
                ok_out("Ubuntu clang version 23.1.6\n", ""),
                RunOutput {
                    status: Some(1),
                    stderr: b"../src/a.cpp:3:5: error: use of undeclared identifier 'foo'\n"
                        .to_vec(),
                    ..RunOutput::default()
                },
            ],
            Vec::new(),
        );
        assert_eq!(out.errors.len(), 1);
        assert_eq!(out.errors[0].tool, "compiler-warnings");
        assert_eq!(out.errors[0].path, "src/a.cpp");
        assert!(
            out.errors[0]
                .message
                .contains("use of undeclared identifier 'foo'"),
            "{}",
            out.errors[0].message
        );
    }

    #[test]
    fn run_skips_when_compiler_is_unknown() {
        let (out, runner) = run_with(vec![ok_out("exotic-cc 1.0\n", "")], Vec::new());
        assert!(out.findings.is_empty());
        assert!(out.errors.is_empty());
        assert!(
            out.skipped
                .as_deref()
                .is_some_and(|s| s.contains("needs GCC or Clang")),
            "{:?}",
            out.skipped
        );
        assert_eq!(runner.calls().len(), 1);
    }
}
