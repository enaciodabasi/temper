//! Subcommand implementations.

pub mod abi;
pub mod bench;
pub mod build_time;
pub mod check;
pub mod doctor;
pub mod dynamic;
pub mod init;
pub mod mem;
pub mod size;
pub mod r#static;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::Verdict;
use crate::dynamic::coverage::Coverage;
use crate::error::{Error, Result};
use crate::findings::{Finding, ToolError};
use crate::report::{self, Report};
use crate::sarif::{self, ToolInfo};

/// Writes `findings.sarif`, `report.json`, and `report.md` under `<out>/<command>/` and appends
/// `report.md` to `GITHUB_STEP_SUMMARY` when set.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_findings_report(
    command: &'static str,
    out: &Path,
    source: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    findings: &[Finding],
    tool_errors: &[ToolError],
    coverage: Option<&Coverage>,
) -> Result<()> {
    write_findings_report_with_env(
        command,
        out,
        source,
        verdict,
        tools,
        findings,
        tool_errors,
        coverage,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn write_findings_report_with_env(
    command: &'static str,
    out: &Path,
    source: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    findings: &[Finding],
    tool_errors: &[ToolError],
    coverage: Option<&Coverage>,
    extra_env: Option<&BTreeMap<String, String>>,
) -> Result<()> {
    let dir = out.join(command);
    fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
    sarif::write(&dir.join("findings.sarif"), tools, findings, source)?;
    let mut environment = report::base_environment();
    if let Some(extra) = extra_env {
        environment.extend(extra.iter().map(|(k, v)| (k.clone(), v.clone())));
    }
    let report = Report {
        command,
        verdict,
        tools,
        environment: &environment,
        findings,
        tool_errors,
        generated_at: &report::timestamp(SystemTime::now()),
        coverage,
        benchmarks: None,
        comparison: None,
        matrix: None,
        sizes: None,
        size_comparison: None,
        abi: None,
        abi_comparison: None,
        build_time: None,
        build_time_comparison: None,
        mem: None,
        mem_comparison: None,
    };
    report.write(out, report::step_summary().as_deref())
}
