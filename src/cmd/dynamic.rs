//! `temper dynamic`: runs the test suite under each enabled profile and gates on sanitizer
//! reports and failed tests (R15, R20, R21, R22, R23, R32, R33).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use crate::config::{Config, DynamicProfile, Level};
use crate::dynamic::{self, Ctx};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::findings::{self, Finding, RawFinding, Scope, State};
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::{self, ToolInfo};
use crate::toolchain::{Probes, Status, Tool};

pub fn run(
    project: &Project,
    config: &Config,
    out: &Path,
    runner: &dyn Runner,
    profiles: &[DynamicProfile],
    jobs: usize,
) -> Result<Verdict> {
    let probes = Probes::run(runner, &project.root, Tool::all())?;
    let canonical = |p: &Path| fs::canonicalize(p).map_err(|e| Error::io(p, e));
    let (source, out) = (canonical(&project.source_dir)?, canonical(out)?);
    let ctx = Ctx {
        runner,
        project,
        config,
        probes: &probes,
        source: &source,
        out: &out,
        jobs,
    };

    let (mut raw, mut external, mut tool_errors, mut tools) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut coverage = None;
    for &profile in profiles {
        let output = dynamic::run(&ctx, profile)?;
        raw.extend(output.findings);
        external.extend(output.external);
        tool_errors.extend(output.errors);
        coverage = coverage.or(output.coverage);
        if let Some(why) = &output.skipped {
            let gate = if config.dynamic.min_line_coverage.is_some() {
                "; min_line_coverage not applied"
            } else {
                ""
            };
            eprintln!(
                "temper dynamic: {} profile {why}{gate}",
                dynamic::build_profile(profile).name()
            );
        }
        tools.push(ToolInfo {
            name: dynamic::build_profile(profile).name().into(),
            version: output.skipped.unwrap_or_else(|| compiler(&probes, profile)),
        });
    }

    let scope = Scope::new(&source, &[&out], &[])?;
    let mut findings = findings::normalize(raw, &scope);
    findings.extend(external.into_iter().map(external_finding));
    // Every report and failed test is an error-level finding, so any finding fails the gate (R22).
    let mut verdict = findings::gate(&findings, Level::Note);
    if let (Some(min), Some(c)) = (config.dynamic.min_line_coverage, &coverage) {
        if c.lines.percent() < min {
            eprintln!(
                "temper dynamic: line coverage {} is below dynamic.min_line_coverage {min}%",
                c.lines.describe()
            );
            verdict = Verdict::GateFailed;
        }
    }

    let dir = out.join("dynamic");
    fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
    sarif::write(&dir.join("findings.sarif"), &tools, &findings, &source)?;
    let environment = BTreeMap::from([
        ("os".to_owned(), std::env::consts::OS.to_owned()),
        ("arch".to_owned(), std::env::consts::ARCH.to_owned()),
        ("temper".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ]);
    let report = Report {
        command: "dynamic",
        verdict,
        tools: &tools,
        environment: &environment,
        findings: &findings,
        tool_errors: &tool_errors,
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: coverage.as_ref(),
        benchmarks: None,
        comparison: None,
    };
    report.write(&out, report::step_summary().as_deref())?;
    eprintln!(
        "temper dynamic: {} findings; report in {}",
        findings.len(),
        dir.join("report.md").display()
    );

    if tool_errors.is_empty() {
        Ok(verdict)
    } else {
        Err(Error::Environment(format!(
            "{} test run(s) failed to complete; see {}",
            tool_errors.len(),
            dir.join("report.md").display()
        )))
    }
}

/// The compiler the profile builds with: clang when found (always for coverage), else GCC.
fn compiler(probes: &Probes, profile: DynamicProfile) -> String {
    let version = |tool| match probes.status(tool) {
        Status::Found(Some(v)) => Some(v.to_string()),
        _ => None,
    };
    let clang = version(Tool::ClangXx).map(|v| format!("clang {v}"));
    let gcc = || version(Tool::Gxx).map(|v| format!("gcc {v}"));
    let found = if profile == DynamicProfile::Coverage {
        clang
    } else {
        clang.or_else(gcc)
    };
    found.unwrap_or_else(|| "unknown".to_owned())
}

/// A finding outside the source root keeps its absolute path, which `findings::normalize` would
/// drop, and is fingerprinted from its tool, rule and location.
fn external_finding(r: RawFinding) -> Finding {
    let path = r.path.to_string_lossy().into_owned();
    let digest = Sha256::digest(format!("{}\0{}\0{path}\0{}", r.tool, r.rule_id, r.line));
    let fingerprint = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
    Finding {
        tool: r.tool,
        rule_id: r.rule_id,
        level: r.level,
        message: r.message,
        path,
        line: r.line,
        column: r.column,
        fingerprint,
        state: State::New,
    }
}
