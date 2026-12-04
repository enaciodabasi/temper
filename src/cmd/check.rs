//! `temper check`: runs the configured quality gates (`static`, `dynamic`, and optionally
//! `bench`) in one invocation and writes a unified summary report under `<out>/check/`.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::time::SystemTime;

use serde_json::{Value, json};

use crate::cmd;
use crate::config::{Config, DynamicProfile, Level, StaticTool};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::Project;
use crate::report;
use crate::toolchain::Probes;

pub struct Options<'a> {
    pub tools: &'a [StaticTool],
    pub fail_on: Option<Level>,
    pub changed_since: Option<&'a str>,
    pub profiles: &'a [DynamicProfile],
    pub run_static: bool,
    pub run_dynamic: bool,
    pub run_size: bool,
    pub run_abi: bool,
    pub run_build_time: bool,
    pub run_bench: bool,
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub filter: Option<&'a str>,
    pub fail_fast: bool,
    pub jobs: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageStatus {
    Pass,
    Fail,
    Error,
    Skipped,
}

impl StageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Fail => "fail",
            Self::Error => "error",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StageResult {
    pub name: &'static str,
    pub status: StageStatus,
    pub exit_code: u8,
    pub report: Option<String>,
    pub message: Option<String>,
}

impl StageResult {
    fn json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "status": self.status.as_str(),
            "exit_code": self.exit_code,
        });
        if let Some(report) = &self.report {
            obj["report"] = json!(report);
        }
        if let Some(msg) = &self.message {
            obj["message"] = json!(msg);
        }
        obj
    }
}

pub fn run(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &(dyn Runner + Sync),
    opts: &Options<'_>,
) -> Result<Verdict> {
    let mut enabled: Vec<&'static str> = Vec::new();
    if opts.run_static {
        enabled.push("static");
    }
    if opts.run_dynamic {
        enabled.push("dynamic");
    }
    if opts.run_size {
        enabled.push("size");
    }
    if opts.run_abi {
        enabled.push("abi");
    }
    if opts.run_build_time {
        enabled.push("build-time");
    }
    if opts.run_bench {
        enabled.push("bench");
    }

    let mut stages: Vec<StageResult> = Vec::with_capacity(enabled.len());
    let mut stopped = false;

    for &name in &enabled {
        if stopped {
            stages.push(StageResult {
                name,
                status: StageStatus::Skipped,
                exit_code: 0,
                report: None,
                message: Some("skipped due to --fail-fast".to_owned()),
            });
            continue;
        }

        let outcome = match name {
            "static" => {
                let static_opts = cmd::r#static::Options {
                    tools: opts.tools,
                    update_baseline: false,
                    fail_on: opts.fail_on,
                    changed_since: opts.changed_since,
                    fix: false,
                    jobs: opts.jobs,
                };
                cmd::r#static::run(project, config, probes, out, runner, &static_opts)
            }
            "dynamic" => cmd::dynamic::run(
                project,
                config,
                probes,
                out,
                runner,
                opts.profiles,
                None,
                opts.changed_since,
                opts.jobs,
            ),
            "size" => {
                let size_opts = cmd::size::Options {
                    base: opts.base,
                    head: opts.head,
                    targets: &[],
                    remote: None,
                    jobs: opts.jobs,
                };
                cmd::size::run(project, config, probes, out, runner, &size_opts)
            }
            "abi" => {
                let abi_opts = cmd::abi::Options {
                    base: opts.base,
                    head: opts.head,
                    targets: &[],
                    remote: None,
                    jobs: opts.jobs,
                };
                cmd::abi::run(project, config, probes, out, runner, &abi_opts)
            }
            "build-time" => {
                let bt_opts = cmd::build_time::Options {
                    base: opts.base,
                    head: opts.head,
                    top: None,
                    jobs: opts.jobs,
                };
                cmd::build_time::run(project, config, probes, out, runner, &bt_opts)
            }
            "bench" => {
                let targets = [cmd::bench::TargetSpec::Local];
                let bench_opts = cmd::bench::Options {
                    base: opts.base,
                    head: opts.head,
                    filter: opts.filter,
                    targets: &targets,
                    jobs: opts.jobs,
                };
                cmd::bench::run(project, config, probes, out, runner, &bench_opts)
            }
            _ => unreachable!("unknown check stage {name}"),
        };

        let result = match outcome {
            Ok(Verdict::Pass) => StageResult {
                name,
                status: StageStatus::Pass,
                exit_code: 0,
                report: Some(format!("{name}/report.md")),
                message: None,
            },
            Ok(Verdict::GateFailed) => StageResult {
                name,
                status: StageStatus::Fail,
                exit_code: 1,
                report: Some(format!("{name}/report.md")),
                message: None,
            },
            Err(err @ (Error::Usage(_) | Error::Config(_))) => return Err(err),
            Err(err) => StageResult {
                name,
                status: StageStatus::Error,
                exit_code: err.exit_code(),
                report: out
                    .join(name)
                    .join("report.md")
                    .is_file()
                    .then(|| format!("{name}/report.md")),
                message: Some(err.to_string()),
            },
        };

        if opts.fail_fast && matches!(result.status, StageStatus::Fail | StageStatus::Error) {
            stopped = true;
        }
        stages.push(result);
    }

    let (overall_verdict, overall_code) = summarize_outcome(&stages);
    let generated_at = report::timestamp(SystemTime::now());
    let dir = out.join("check");
    write_check_report(
        &dir,
        overall_verdict,
        overall_code,
        &generated_at,
        &stages,
        report::step_summary().as_deref(),
    )?;

    let summary: Vec<String> = stages
        .iter()
        .map(|s| format!("{}={}", s.name, s.status.as_str()))
        .collect();
    eprintln!(
        "temper check: {}; report in {}",
        summary.join(", "),
        dir.join("report.md").display()
    );

    let errored: Vec<&str> = stages
        .iter()
        .filter(|s| s.status == StageStatus::Error)
        .map(|s| s.name)
        .collect();
    if !errored.is_empty() {
        return Err(Error::Environment(format!(
            "check stage(s) errored ({}); see {}",
            errored.join(", "),
            dir.join("report.md").display()
        )));
    }
    if stages.iter().any(|s| s.status == StageStatus::Fail) {
        return Ok(Verdict::GateFailed);
    }
    Ok(Verdict::Pass)
}

fn summarize_outcome(stages: &[StageResult]) -> (&'static str, u8) {
    if stages.iter().any(|s| s.status == StageStatus::Error) {
        ("error", 3)
    } else if stages.iter().any(|s| s.status == StageStatus::Fail) {
        ("fail", 1)
    } else {
        ("pass", 0)
    }
}

fn render_json(verdict: &str, exit_code: u8, generated_at: &str, stages: &[StageResult]) -> Value {
    json!({
        "schema_version": report::SCHEMA_VERSION,
        "command": "check",
        "verdict": verdict,
        "exit_code": exit_code,
        "generated_at": generated_at,
        "environment": report::base_environment(),
        "stages": stages.iter().map(StageResult::json).collect::<Vec<_>>(),
    })
}

fn render_markdown(
    verdict: &str,
    exit_code: u8,
    generated_at: &str,
    stages: &[StageResult],
) -> String {
    let mut md = format!(
        "# temper check: {verdict}\n\nExit code {exit_code}. Generated {generated_at}.\n\n"
    );
    md.push_str("| Stage | Status | Exit code | Report | Details |\n");
    md.push_str("| --- | --- | --- | --- | --- |\n");
    for s in stages {
        let rep = s.report.as_deref().unwrap_or("-");
        let msg = s.message.as_deref().unwrap_or("-");
        md.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            escape_cell(s.name),
            escape_cell(s.status.as_str()),
            s.exit_code,
            escape_cell(rep),
            escape_cell(msg),
        ));
    }
    md
}

fn escape_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '|' | '*' | '_' | '`' | '[' => out.extend(['\\', c]),
            '<' => out.push_str("&lt;"),
            '\r' | '\n' => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn write_check_report(
    dir: &Path,
    verdict: &str,
    exit_code: u8,
    generated_at: &str,
    stages: &[StageResult],
    step_summary: Option<&Path>,
) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let json = serde_json::to_string_pretty(&render_json(verdict, exit_code, generated_at, stages))
        .expect("check report serializes")
        + "\n";
    let md = render_markdown(verdict, exit_code, generated_at, stages);
    fs::write(dir.join("report.json"), json).map_err(|e| Error::io(dir.join("report.json"), e))?;
    fs::write(dir.join("report.md"), &md).map_err(|e| Error::io(dir.join("report.md"), e))?;
    if let Some(path) = step_summary {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| write!(f, "\n{md}"))
            .map_err(|e| Error::io(path, e))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summarize_outcome_prioritizes_error_over_fail_over_pass() {
        let pass = StageResult {
            name: "static",
            status: StageStatus::Pass,
            exit_code: 0,
            report: Some("static/report.md".into()),
            message: None,
        };
        let fail = StageResult {
            name: "dynamic",
            status: StageStatus::Fail,
            exit_code: 1,
            report: Some("dynamic/report.md".into()),
            message: None,
        };
        let err = StageResult {
            name: "bench",
            status: StageStatus::Error,
            exit_code: 3,
            report: None,
            message: Some("boom".into()),
        };

        assert_eq!(summarize_outcome(std::slice::from_ref(&pass)), ("pass", 0));
        assert_eq!(
            summarize_outcome(&[pass.clone(), fail.clone()]),
            ("fail", 1)
        );
        assert_eq!(summarize_outcome(&[pass, fail, err]), ("error", 3));
    }

    #[test]
    fn writes_json_markdown_and_step_summary() {
        let dir = tempfile::tempdir().unwrap();
        let summary = dir.path().join("summary.md");
        let stages = vec![
            StageResult {
                name: "static",
                status: StageStatus::Pass,
                exit_code: 0,
                report: Some("static/report.md".into()),
                message: None,
            },
            StageResult {
                name: "dynamic",
                status: StageStatus::Fail,
                exit_code: 1,
                report: Some("dynamic/report.md".into()),
                message: None,
            },
        ];
        write_check_report(
            &dir.path().join("check"),
            "fail",
            1,
            "2026-12-03T00:00:00Z",
            &stages,
            Some(&summary),
        )
        .unwrap();

        let json: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("check/report.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(json["command"], "check");
        assert_eq!(json["verdict"], "fail");
        assert_eq!(json["exit_code"], 1);
        assert_eq!(json["stages"].as_array().unwrap().len(), 2);

        let md = fs::read_to_string(dir.path().join("check/report.md")).unwrap();
        assert!(md.contains("# temper check: fail"));
        assert!(md.contains("| static | pass | 0 |"));
        assert!(md.contains("| dynamic | fail | 1 |"));

        let step = fs::read_to_string(&summary).unwrap();
        assert!(step.contains("# temper check: fail"));
    }
}
