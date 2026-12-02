//! cppcheck: one run over the project compile database, XML results parsed into findings
//! (R12, R19).

use std::fs;

use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};

use super::{Analyzer, Ctx, Output, failure};
use crate::config::Level;
use crate::error::{Error, Result};
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

/// Result ids that mean cppcheck could not analyze a file, rather than a defect in it.
const FAILURE_IDS: &[&str] = &[
    "syntaxError",
    "internalAstError",
    "internalError",
    "cppcheckError",
];

pub struct Cppcheck;

impl Analyzer for Cppcheck {
    fn name(&self) -> &'static str {
        "cppcheck"
    }

    fn tool(&self) -> Tool {
        Tool::Cppcheck
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let cache = ctx.out.join("cache/cppcheck");
        fs::create_dir_all(&cache).map_err(|e| Error::io(&cache, e))?;
        let cmd = Cmd::new("cppcheck", ctx.source).args([
            format!(
                "--project={}",
                ctx.db_dir.join("compile_commands.json").display()
            ),
            "--xml".into(),
            "--xml-version=2".into(),
            "--enable=warning,style,performance,portability".into(),
            "--inline-suppr".into(),
            format!("-j{}", ctx.jobs),
            format!("--cppcheck-build-dir={}", cache.display()),
            "--quiet".into(),
        ]);
        let run = ctx.runner.run(&cmd)?;
        let mut output = parse(&String::from_utf8_lossy(&run.stderr)).unwrap_or_else(|e| Output {
            errors: vec![tool_error(
                String::new(),
                format!("unreadable XML output: {e}"),
            )],
            ..Output::default()
        });
        if !run.success() {
            output.errors.push(tool_error(String::new(), failure(&run)));
        }
        Ok(output)
    }
}

fn tool_error(path: String, message: String) -> ToolError {
    ToolError {
        tool: "cppcheck".into(),
        path,
        message,
    }
}

fn attr(e: &BytesStart, name: &str) -> Option<String> {
    e.try_get_attribute(name)
        .ok()
        .flatten()
        .and_then(|a| a.normalized_value(XmlVersion::Implicit1_0).ok())
        .map(|v| v.into_owned())
}

/// Findings and tool errors from cppcheck's `--xml-version=2` output. The first `<location>` of
/// a result is where it is reported.
pub fn parse(xml: &str) -> std::result::Result<Output, quick_xml::Error> {
    let mut reader = Reader::from_str(xml);
    let mut output = Output::default();
    let mut current: Option<RawFinding> = None;
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == "error" => {
                let severity = attr(&e, "severity").unwrap_or_default();
                let level = match severity.as_str() {
                    "error" => Level::Error,
                    "warning" | "portability" | "performance" => Level::Warning,
                    _ => Level::Note,
                };
                let finding = RawFinding {
                    tool: "cppcheck".into(),
                    rule_id: attr(&e, "id").unwrap_or_default(),
                    level,
                    message: attr(&e, "msg").unwrap_or_default(),
                    path: attr(&e, "file0").unwrap_or_default().into(),
                    line: 0,
                    column: 0,
                };
                if matches!(
                    severity.as_str(),
                    "error" | "warning" | "portability" | "performance" | "style" | "information"
                ) {
                    current = Some(finding);
                }
            }
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == "location" => {
                if let Some(f) = current.as_mut().filter(|f| f.line == 0) {
                    f.path = attr(&e, "file").unwrap_or_default().into();
                    f.line = attr(&e, "line").and_then(|v| v.parse().ok()).unwrap_or(0);
                    f.column = attr(&e, "column").and_then(|v| v.parse().ok()).unwrap_or(0);
                }
            }
            Event::End(e) if e.name().as_ref() == "error" => {
                if let Some(f) = current.take() {
                    if FAILURE_IDS.contains(&f.rule_id.as_str()) {
                        output
                            .errors
                            .push(tool_error(f.path.to_string_lossy().into_owned(), f.message));
                    } else {
                        output.findings.push(f);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    // A result written as an empty element has no End event.
    output.findings.extend(current);
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    // R12: results map to findings with their first location and a severity-based level.
    #[test]
    fn r12_parses_real_xml() {
        let out = parse(include_str!("../../tests/fixtures/cppcheck/buggy.xml")).unwrap();
        let got: Vec<_> = out
            .findings
            .iter()
            .map(|f| {
                (
                    f.rule_id.as_str(),
                    f.level,
                    f.path.to_str().unwrap(),
                    f.line,
                    f.column,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("nullPointer", Level::Error, "null.cpp", 3, 13),
                ("constVariablePointer", Level::Note, "null.cpp", 2, 10),
                ("uninitvar", Level::Error, "uninit.cpp", 3, 12),
                ("unassignedVariable", Level::Note, "uninit.cpp", 2, 9),
            ]
        );
        assert_eq!(out.findings[0].message, "Null pointer dereference: p");
        assert!(out.errors.is_empty());
    }

    // R19: results that mean cppcheck failed on a file are tool errors, not findings.
    #[test]
    fn r19_syntax_errors_are_tool_errors() {
        let xml = r#"<results version="2"><errors>
            <error id="syntaxError" severity="error" msg="syntax error" file0="bad.cpp">
                <location file="bad.cpp" line="4" column="1"/></error>
            <error id="uninitvar" severity="error" msg="Uninitialized variable: x">
                <location file="ok.cpp" line="2" column="5"/></error>
        </errors></results>"#;
        let out = parse(xml).unwrap();
        assert_eq!(
            out.errors,
            [tool_error("bad.cpp".into(), "syntax error".into())]
        );
        assert_eq!(out.findings.len(), 1);
    }
}
