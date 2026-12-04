//! GCC's static analyzer: compiles each unit with `-fanalyzer` and reads the SARIF log GCC writes
//! to stderr (R12, R13). Opt-in, because its C++ support is experimental.

use std::collections::BTreeMap;
use std::path::Path;

use serde_json::Value;

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::compdb::Unit;
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::{Compiler, Family, Tool};

/// The first GCC release that writes SARIF.
const MIN_GCC: u32 = 13;

pub struct GccAnalyzer;

impl Analyzer for GccAnalyzer {
    fn name(&self) -> &'static str {
        "gcc-analyzer"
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
                "skipped: needs GCC >= {MIN_GCC}, project compiler is {}",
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
                "temper: note: gcc-analyzer skipped {skipped_units} of {} unit(s) (needs GCC >= {MIN_GCC}; found {})",
                ctx.units.len(),
                unsupported.join(", ")
            );
        }

        // Each unit runs in its own compile directory, so relative paths in its command still work.
        let runs = parallel(&units, ctx.jobs, |unit| {
            let args = analyzer_args(&unit.args);
            ctx.runner
                .run(&Cmd::new(&args[0], &unit.directory).args(&args[1..]))
        });
        let mut output = Output::default();
        for (unit, run) in units.into_iter().zip(runs) {
            let run = run?;
            let log = serde_json::from_slice::<Value>(&run.stderr);
            let (findings, first_error) = log
                .as_ref()
                .map(|l| parse(l, &unit.directory))
                .unwrap_or_default();
            output.findings.extend(findings);
            let message = match (run.success(), first_error, &log) {
                (false, Some(error), _) => format!("compile failed: {error}"),
                (false, None, _) => failure(&run),
                (true, _, Err(e)) if !run.stderr.is_empty() => {
                    format!("unreadable SARIF output: {e}")
                }
                _ => continue,
            };
            let path = unit.file.strip_prefix(ctx.source).unwrap_or(&unit.file);
            output.errors.push(ToolError {
                tool: self.name().into(),
                path: path.to_string_lossy().into(),
                message,
            });
        }
        Ok(output)
    }
}

fn is_supported(compiler: Option<&Compiler>) -> bool {
    compiler.is_some_and(|c| {
        c.family == Family::Gcc && c.version.as_ref().is_some_and(|v| v.major() >= MIN_GCC)
    })
}

fn describe(program: &str, compiler: Option<&Compiler>) -> String {
    match compiler.map(|c| (c.family, c.version.as_ref())) {
        None => format!("{program} (not found)"),
        Some((family, Some(v))) => format!("{program} ({family:?} {v})"),
        Some((family, None)) => format!("{program} ({family:?}, unknown version)"),
    }
}

/// The unit's compile command for the analyzer (R13). Output and dependency files would
/// overwrite the build's own, `-Werror` would turn analyzer warnings into a failed compile, and
/// another diagnostics format would replace the SARIF log, so those flags are dropped. Response
/// files (`@file`) are passed through unexpanded.
pub fn analyzer_args(args: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-o" | "-MF" | "-MT" | "-MQ" => {
                iter.next();
            }
            // Preprocess-only or assembly modes would skip the analyzer.
            "-c" | "-MD" | "-MMD" | "-M" | "-MM" | "-MG" | "-E" | "-S" => {}
            a if [
                "-o",
                "-MF",
                "-MT",
                "-MQ",
                "-Werror",
                "-fdiagnostics-format=",
                // These write next to the compile, outside the output directory.
                "-save-temps",
                "-fdump-",
            ]
            .iter()
            .any(|p| a.starts_with(p)) => {}
            _ => out.push(arg.clone()),
        }
    }
    let extra = [
        "-c",
        "-o",
        "/dev/null",
        "-fanalyzer",
        "-fdiagnostics-format=sarif-stderr",
    ];
    out.extend(extra.map(String::from));
    out
}

/// The analyzer findings in one SARIF log, with relative paths resolved against `cwd`, and the
/// message of the first error. Other compiler warnings in the log are not analyzer findings.
pub fn parse(log: &Value, cwd: &Path) -> (Vec<RawFinding>, Option<String>) {
    let (mut findings, mut first_error) = (Vec::new(), None);
    let runs = log["runs"].as_array().into_iter().flatten();
    for result in runs.flat_map(|r| r["results"].as_array().into_iter().flatten()) {
        let message = result["message"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let level = result["level"].as_str().unwrap_or("warning");
        if level == "error" && first_error.is_none() {
            first_error = Some(message.clone());
        }
        let rule = result["ruleId"]
            .as_str()
            .and_then(|id| id.strip_prefix("-W"));
        let Some(rule) = rule.filter(|id| id.starts_with("analyzer-")) else {
            continue;
        };
        let location = &result["locations"][0]["physicalLocation"];
        let uri = location["artifactLocation"]["uri"]
            .as_str()
            .unwrap_or_default();
        let number =
            |key: &str| u32::try_from(location["region"][key].as_u64().unwrap_or(0)).unwrap_or(0);
        findings.push(RawFinding {
            tool: "gcc-analyzer".into(),
            rule_id: rule.into(),
            level: match level {
                "error" => Level::Error,
                "note" => Level::Note,
                _ => Level::Warning,
            },
            message,
            path: cwd.join(uri.strip_prefix("file://").unwrap_or(uri)),
            line: number("startLine"),
            column: number("startColumn"),
        });
    }
    (findings, first_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::StaticConfig;
    use crate::exec::{FakeRunner, Output as RunOutput};
    use serde_json::json;

    fn args(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    fn run_with(results: Vec<RunOutput>) -> (Output, FakeRunner) {
        let runner = FakeRunner::new(results.into_iter().map(Ok));
        let unit = Unit {
            file: "/p/a.cpp".into(),
            directory: "/p/build".into(),
            args: args("c++ -c ../a.cpp"),
        };
        let config = StaticConfig::default();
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
        (GccAnalyzer.run(&ctx).unwrap(), runner)
    }

    fn version(text: &str) -> RunOutput {
        RunOutput {
            status: Some(0),
            stdout: text.as_bytes().to_vec(),
            ..RunOutput::default()
        }
    }

    // R13: output, dependency, -Werror and diagnostics-format flags are replaced by the analyzer's.
    #[test]
    fn r13_rewrites_the_compile_command_for_the_analyzer() {
        let input = "c++ -std=gnu++23 -Werror -Werror=return-type -MD -MT a.o -MF a.o.d -MQa.o \
                     -fdiagnostics-format=json -o a.o -c ../a.cpp -oa.o -Wno-error=unused -M -MM -MG -E -S \
                     -save-temps=obj -fdump-tree-all";
        assert_eq!(
            analyzer_args(&args(input)),
            args(
                "c++ -std=gnu++23 ../a.cpp -Wno-error=unused -c -o /dev/null -fanalyzer -fdiagnostics-format=sarif-stderr"
            )
        );
    }

    // R12: analyzer results become findings; paths resolve against the compile directory.
    #[test]
    fn r12_parses_real_sarif() {
        let log: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/gcc-analyzer/null.sarif"))
                .unwrap();
        let (findings, error) = parse(&log, Path::new("/tmp/p/b"));
        let f = &findings[..];
        assert_eq!(f.len(), 1);
        assert_eq!(
            (f[0].rule_id.as_str(), f[0].level, f[0].line, f[0].column),
            ("analyzer-null-dereference", Level::Warning, 3, 13)
        );
        assert_eq!(
            (f[0].path.to_str().unwrap(), f[0].message.as_str()),
            ("/tmp/p/b/../null.cpp", "dereference of NULL 'p'")
        );
        assert_eq!(error, None);
    }

    // R12: plain compiler warnings are not analyzer findings; the first error is kept for R19.
    #[test]
    fn r12_ignores_other_warnings_and_keeps_the_first_error() {
        let result = |rule: Option<&str>, level: &str, text: &str| json!({"ruleId": rule, "level": level, "message": {"text": text}});
        let log = json!({"runs": [{"results": [
            result(Some("-Wunused-variable"), "warning", "unused"),
            result(None, "error", "expected ')'"),
            result(None, "error", "expected '}'"),
        ]}]});
        assert_eq!(
            parse(&log, Path::new("/p")),
            (vec![], Some("expected ')'".to_owned()))
        );
    }

    // When the project compiler is not GCC 13+, the analyzer is skipped with a reason, not run.
    #[test]
    fn skips_when_the_compiler_is_not_gcc() {
        let (out, runner) = run_with(vec![version("clang version 23.1.6\nTarget: x86_64\n")]);
        assert_eq!(
            out.skipped.as_deref(),
            Some("skipped: needs GCC >= 13, project compiler is c++ (Clang 23.1.6)")
        );
        assert!(out.findings.is_empty() && out.errors.is_empty());
        assert_eq!(runner.calls().len(), 1);
    }

    // Mixed-compiler projects analyze only GCC 13+ units without marking the whole analyzer skipped.
    #[test]
    fn analyzes_only_gcc_units_in_mixed_compiler_project() {
        let gcc = version("g++ (GCC) 15.2.0\nCopyright (C) 2025 Free Software Foundation, Inc.\n");
        let clang = version("clang version 23.1.6\nTarget: x86_64\n");
        let ok = RunOutput {
            status: Some(0),
            stderr: b"{\"runs\":[{\"results\":[]}]}".to_vec(),
            ..RunOutput::default()
        };
        let runner = FakeRunner::new([Ok(gcc), Ok(clang), Ok(ok)]);
        let units = [
            Unit {
                file: "/p/a.cpp".into(),
                directory: "/p/build".into(),
                args: args("g++ -c ../a.cpp"),
            },
            Unit {
                file: "/p/b.cpp".into(),
                directory: "/p/build".into(),
                args: args("clang++ -c ../b.cpp"),
            },
        ];
        let config = StaticConfig::default();
        let ctx = Ctx {
            runner: &runner,
            source: Path::new("/p"),
            out: Path::new("/p/out"),
            db_dir: Path::new("/p/out/db"),
            build_dir: None,
            clang_tidy_version: None,
            units: &units,
            jobs: 1,
            config: &config,
            fix: false,
        };
        let out = GccAnalyzer.run(&ctx).unwrap();
        assert_eq!(out.skipped, None);
        assert!(out.errors.is_empty());
        // 2 compiler version probes + 1 analyzer run (for g++ unit only).
        assert_eq!(runner.calls().len(), 3);
        assert_eq!(runner.calls()[2].program, "g++");
    }

    // R19: a successful compile whose stderr is not a SARIF log is a tool error.
    #[test]
    fn r19_unreadable_sarif_is_a_tool_error() {
        let gcc = version("c++ (GCC) 15.2.0\nCopyright (C) 2025 Free Software Foundation, Inc.\n");
        let garbled = RunOutput {
            status: Some(0),
            stderr: b"cc1plus: note: not json".to_vec(),
            ..RunOutput::default()
        };
        let (out, _) = run_with(vec![gcc, garbled]);
        assert_eq!(out.errors.len(), 1);
        assert!(
            out.errors[0]
                .message
                .starts_with("unreadable SARIF output: "),
            "{:?}",
            out.errors
        );
    }

    // R19: a failed compile is a tool error that names the first compiler error.
    #[test]
    fn r19_failed_compile_is_a_tool_error() {
        let gcc = version("c++ (GCC) 15.2.0\nCopyright (C) 2025 Free Software Foundation, Inc.\n");
        let log = json!({"runs": [{"results": [{"level": "error", "message": {"text": "expected ')'"}}]}]});
        let failed = RunOutput {
            status: Some(1),
            stderr: log.to_string().into_bytes(),
            ..RunOutput::default()
        };
        let (out, runner) = run_with(vec![gcc, failed]);
        assert_eq!(
            out.errors,
            [ToolError {
                tool: "gcc-analyzer".into(),
                path: "a.cpp".into(),
                message: "compile failed: expected ')'".into()
            }]
        );
        let call = &runner.calls()[1];
        assert_eq!(
            (call.program.as_str(), call.cwd.to_str().unwrap()),
            ("c++", "/p/build")
        );
        assert!(call.args.contains(&"-fanalyzer".to_owned()));
    }
}
