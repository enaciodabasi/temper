//! Valgrind memcheck runner and XML report parser for `temper dynamic --profiles valgrind`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use quick_xml::Reader;
use quick_xml::events::Event;
use serde_json::Value;

use super::Output;
use super::sanitizer_log::{Frame, Report};
use crate::analyzers::failure;
use crate::config::{DynamicConfig, Level};
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};
use crate::findings::{RawFinding, ToolError};

/// One CTest case discovered from `ctest --show-only=json-v1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestCase {
    pub name: String,
    pub command: Vec<String>,
    pub cwd: PathBuf,
    pub env: Vec<(String, String)>,
}

/// Resolves an optional `dynamic.valgrind_suppressions` file, failing with exit 2 if missing.
pub fn resolve_suppression(project_root: &Path, cfg: &DynamicConfig) -> Result<Option<PathBuf>> {
    let Some(rel) = &cfg.valgrind_suppressions else {
        return Ok(None);
    };
    let path = if rel.is_absolute() {
        rel.clone()
    } else {
        project_root.join(rel)
    };
    if !path.is_file() {
        return Err(Error::Config(format!(
            "suppression file not found: {}",
            rel.display()
        )));
    }
    let abs = fs::canonicalize(&path).map_err(|e| Error::io(&path, e))?;
    Ok(Some(abs))
}

/// Discovers CTest test cases (command, working directory, environment) from
/// `ctest --show-only=json-v1` output. Returns `None` when `stdout` is not valid JSON (e.g. fake
/// `ctest` in `it_doctor`).
pub fn parse_ctest_json(stdout: &str, default_cwd: &Path) -> Option<Vec<TestCase>> {
    let root: Value = serde_json::from_str(stdout).ok()?;
    let mut tests = Vec::new();
    for entry in root["tests"].as_array()? {
        let Some(name) = entry["name"].as_str() else {
            continue;
        };
        let command: Vec<String> = entry["command"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
        if command.is_empty() {
            continue;
        }
        let mut cwd = default_cwd.to_path_buf();
        let mut env = Vec::new();
        for prop in entry["properties"].as_array().into_iter().flatten() {
            match prop["name"].as_str() {
                Some("WORKING_DIRECTORY") => {
                    if let Some(dir) = prop["value"].as_str() {
                        cwd = PathBuf::from(dir);
                    }
                }
                Some("ENVIRONMENT") => {
                    for kv in prop["value"].as_array().into_iter().flatten() {
                        if let Some(pair) = kv.as_str() {
                            if let Some((k, v)) = pair.split_once('=') {
                                env.push((k.to_owned(), v.to_owned()));
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        tests.push(TestCase {
            name: name.to_owned(),
            command,
            cwd,
            env,
        });
    }
    Some(tests)
}

/// Runs every discovered CTest test case under `valgrind --tool=memcheck --xml=yes` and
/// classifies the resulting errors and plain test failures.
pub fn run(
    runner: &dyn Runner,
    build: &Path,
    log_dir: &Path,
    source: &Path,
    out: &Path,
    cfg: &DynamicConfig,
    suppression: Option<&Path>,
) -> Result<Output> {
    clear_xml_logs(log_dir)?;
    let tests = if !cfg.target.is_empty() {
        crate::dynamic::targets::resolve_test_cases(build, &cfg.target)?
    } else {
        let mut show = Cmd::new("ctest", log_dir).args([
            "--test-dir".into(),
            build.to_string_lossy().into_owned(),
            "--show-only=json-v1".into(),
        ]);
        show = show.args(&cfg.ctest_args);
        let show_out = runner.run(&show)?;
        let Some(tests) = parse_ctest_json(&String::from_utf8_lossy(&show_out.stdout), build)
        else {
            return Ok(Output::default());
        };
        if tests.is_empty() {
            return Err(Error::Environment(format!(
                "CTest found no tests in {} for the valgrind profile; temper dynamic needs tests added with add_test()",
                build.display()
            )));
        }
        tests
    };

    let timeout = Duration::from_secs(u64::from(cfg.test_timeout_s.get()));
    let mut output = Output::default();
    for (idx, test) in tests.iter().enumerate() {
        let xml_path = log_dir.join(format!("valgrind.{idx}.xml"));
        let cwd = if test.cwd.is_dir() {
            test.cwd.as_path()
        } else {
            log_dir
        };
        let mut cmd = Cmd::new("valgrind", cwd)
            .args([
                "--tool=memcheck".into(),
                "--leak-check=full".into(),
                "--track-origins=yes".into(),
                "--error-exitcode=1".into(),
                "--xml=yes".into(),
                format!("--xml-file={}", xml_path.display()),
            ])
            .timeout(timeout);
        if let Some(supp) = suppression {
            cmd = cmd.arg(format!("--suppressions={}", supp.display()));
        }
        cmd = cmd.args(&cfg.valgrind_args);
        cmd = cmd.args(&test.command);
        for (k, v) in &test.env {
            cmd = cmd.env(k, v);
        }

        let run = runner.run(&cmd)?;
        let reports = match fs::read_to_string(&xml_path) {
            Ok(xml) => parse_xml(&xml).unwrap_or_else(|e| {
                output.errors.push(ToolError {
                    tool: "valgrind".into(),
                    path: xml_path.to_string_lossy().into_owned(),
                    message: format!("invalid valgrind XML for test '{}': {e}", test.name),
                });
                Vec::new()
            }),
            Err(_) => Vec::new(),
        };

        if reports.is_empty() && !run.success() {
            output.findings.push(RawFinding {
                tool: "valgrind".into(),
                rule_id: "test-failure".into(),
                level: Level::Error,
                message: format!("test '{}' failed: {}", test.name, failure(&run)),
                path: PathBuf::new(),
                line: 0,
                column: 0,
            });
            continue;
        }

        for report in reports {
            let loc = report
                .location(source, out)
                .map(|(f, external)| (f.path.clone(), f.line, f.column, external));
            match loc {
                Some((path, line, column, false)) => output.findings.push(RawFinding {
                    tool: "valgrind".into(),
                    rule_id: report.rule_id,
                    level: Level::Error,
                    message: report.message,
                    path,
                    line,
                    column,
                }),
                Some((path, line, column, true)) => output.external.push(RawFinding {
                    tool: "valgrind".into(),
                    rule_id: report.rule_id,
                    level: Level::Error,
                    message: report.message,
                    path,
                    line,
                    column,
                }),
                None => output.external.push(RawFinding {
                    tool: "valgrind".into(),
                    rule_id: report.rule_id,
                    level: Level::Error,
                    message: report.message,
                    path: PathBuf::new(),
                    line: 0,
                    column: 0,
                }),
            }
        }
    }
    Ok(output)
}

fn clear_xml_logs(log_dir: &Path) -> Result<()> {
    for entry in fs::read_dir(log_dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("valgrind.") && name.ends_with(".xml") {
            let path = entry.path();
            fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
        }
    }
    Ok(())
}

/// Parses Valgrind `--xml=yes` output into `sanitizer_log::Report` entries.
pub fn parse_xml(xml: &str) -> std::result::Result<Vec<Report>, String> {
    let mut reader = Reader::from_str(xml);
    let mut reports = Vec::new();
    let mut in_error = false;
    let mut in_xwhat = false;
    let mut in_first_stack = false;
    let mut seen_stack = false;
    let mut in_frame = false;
    let mut tag = String::new();

    let mut kind = String::new();
    let mut what = String::new();
    let mut xwhat_text = String::new();
    let mut frames: Vec<Frame> = Vec::new();
    let mut f_dir = String::new();
    let mut f_file = String::new();
    let mut f_line = String::new();

    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let name = e.name().as_ref().to_owned();
                match name.as_str() {
                    "error" => {
                        in_error = true;
                        in_xwhat = false;
                        in_first_stack = false;
                        seen_stack = false;
                        kind.clear();
                        what.clear();
                        xwhat_text.clear();
                        frames.clear();
                    }
                    "xwhat" if in_error => in_xwhat = true,
                    "stack" if in_error && !seen_stack => {
                        in_first_stack = true;
                        seen_stack = true;
                    }
                    "frame" if in_first_stack => {
                        in_frame = true;
                        f_dir.clear();
                        f_file.clear();
                        f_line.clear();
                    }
                    _ => {}
                }
                tag = name;
            }
            Ok(Event::Text(e)) if in_error => {
                let text = e.as_ref();
                match tag.as_str() {
                    "kind" if !in_frame && !in_xwhat => kind.push_str(text),
                    "what" if !in_frame && !in_xwhat => what.push_str(text),
                    "text" if in_xwhat => xwhat_text.push_str(text),
                    "dir" if in_frame => f_dir.push_str(text),
                    "file" if in_frame => f_file.push_str(text),
                    "line" if in_frame => f_line.push_str(text),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                match e.name().as_ref() {
                    "error" if in_error => {
                        let k = kind.trim();
                        if !k.is_empty() {
                            let message = if !xwhat_text.trim().is_empty() {
                                xwhat_text.trim().to_owned()
                            } else if !what.trim().is_empty() {
                                what.trim().to_owned()
                            } else {
                                k.to_owned()
                            };
                            reports.push(Report {
                                rule_id: format!("valgrind/{k}"),
                                message,
                                frames: std::mem::take(&mut frames),
                            });
                        }
                        in_error = false;
                    }
                    "xwhat" => in_xwhat = false,
                    "stack" => in_first_stack = false,
                    "frame" if in_frame => {
                        let file = f_file.trim();
                        let dir = f_dir.trim();
                        if !file.is_empty() {
                            let path = if dir.is_empty() {
                                PathBuf::from(file)
                            } else {
                                PathBuf::from(dir).join(file)
                            };
                            let line = f_line.trim().parse::<u32>().unwrap_or(0);
                            frames.push(Frame {
                                path,
                                line,
                                column: 0,
                            });
                        }
                        in_frame = false;
                    }
                    _ => {}
                }
                tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => return Err(e.to_string()),
            _ => {}
        }
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valgrind_xml_invalid_read_and_leak() {
        let xml = r#"<?xml version="1.0"?>
<valgrindoutput>
<protocolversion>4</protocolversion>
<error>
  <kind>InvalidRead</kind>
  <what>Invalid read of size 4</what>
  <stack>
    <frame>
      <ip>0x1091A2</ip>
      <fn>read_freed()</fn>
      <dir>/tmp/p</dir>
      <file>helpers.cpp</file>
      <line>6</line>
    </frame>
  </stack>
  <auxwhat>Address 0x4a4c040 is 0 bytes inside a block of size 4 free'd</auxwhat>
  <stack>
    <frame>
      <dir>/tmp/p</dir>
      <file>other.cpp</file>
      <line>99</line>
    </frame>
  </stack>
</error>
<error>
  <kind>Leak_DefinitelyLost</kind>
  <xwhat>
    <text>4 bytes in 1 blocks are definitely lost in loss record 1 of 1</text>
    <leakedbytes>4</leakedbytes>
    <leakedblocks>1</leakedblocks>
  </xwhat>
  <stack>
    <frame>
      <dir>/tmp/p</dir>
      <file>leak.cpp</file>
      <line>12</line>
    </frame>
  </stack>
</error>
</valgrindoutput>
"#;
        let reports = parse_xml(xml).unwrap();
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].rule_id, "valgrind/InvalidRead");
        assert_eq!(reports[0].message, "Invalid read of size 4");
        assert_eq!(reports[0].frames.len(), 1);
        assert_eq!(
            reports[0].frames[0].path,
            PathBuf::from("/tmp/p/helpers.cpp")
        );
        assert_eq!(reports[0].frames[0].line, 6);

        assert_eq!(reports[1].rule_id, "valgrind/Leak_DefinitelyLost");
        assert!(reports[1].message.contains("4 bytes in 1 blocks"));
        assert_eq!(reports[1].frames[0].path, PathBuf::from("/tmp/p/leak.cpp"));
        assert_eq!(reports[1].frames[0].line, 12);
    }

    #[test]
    fn parses_ctest_json_with_workdir_and_env() {
        let json = r#"{
            "tests": [
                {
                    "name": "uaf",
                    "command": ["/b/uaf_test", "--fast"],
                    "properties": [
                        {"name": "WORKING_DIRECTORY", "value": "/b/sub"},
                        {"name": "ENVIRONMENT", "value": ["FOO=1", "BAR=baz"]}
                    ]
                }
            ]
        }"#;
        let tests = parse_ctest_json(json, Path::new("/b")).unwrap();
        assert_eq!(tests.len(), 1);
        assert_eq!(tests[0].name, "uaf");
        assert_eq!(tests[0].command, ["/b/uaf_test", "--fast"]);
        assert_eq!(tests[0].cwd, PathBuf::from("/b/sub"));
        assert_eq!(
            tests[0].env,
            vec![("FOO".into(), "1".into()), ("BAR".into(), "baz".into())]
        );
    }
}
