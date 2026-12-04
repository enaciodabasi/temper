//! `temper dynamic`: runs the test suite under each enabled profile and gates on sanitizer
//! reports and failed tests (R15, R20, R21, R22, R23, R32, R33).

use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::changed;
use crate::cmd;
use crate::config::{Config, DynamicProfile, Level, RemoteConfig};
use crate::dynamic::{self, Ctx, RemoteTarget, coverage};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::findings::{self, Finding, RawFinding, Scope, State};
use crate::project::Project;
use crate::remote::{SshSession, probe_remote};
use crate::sarif::ToolInfo;
use crate::toolchain::Probes;

#[allow(clippy::too_many_arguments)]
pub fn run(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    profiles: &[DynamicProfile],
    remote: Option<(&str, &RemoteConfig)>,
    changed_since: Option<&str>,
    jobs: usize,
) -> Result<Verdict> {
    let canonical = |p: &Path| fs::canonicalize(p).map_err(|e| Error::io(p, e));
    let (source, out) = (canonical(&project.source_dir)?, canonical(out)?);
    let eff_project = match remote {
        Some((_, cfg)) => config.project.for_remote(cfg),
        None => config.project.clone(),
    };
    let build_out = match remote {
        Some((name, _)) => {
            let dir = out.join("remotes").join(name);
            fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
            dir
        }
        None => out.clone(),
    };
    let mut ssh_state = match remote {
        Some((name, cfg)) => {
            let session = SshSession::connect(runner, name, cfg, &out)?;
            let info = probe_remote(&session, cfg.cpu)?;
            let env = info.environment(name, &cfg.host);
            Some((name, cfg, session, env))
        }
        None => None,
    };

    let ctx = Ctx {
        runner,
        project,
        project_cfg: &eff_project,
        config,
        probes,
        source: &source,
        out: &out,
        build_out: &build_out,
        jobs,
    };

    let (mut raw, mut external, mut tool_errors, mut tools) =
        (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    let mut coverage = None;
    for &profile in profiles {
        let mut target = ssh_state
            .as_mut()
            .map(|(name, cfg, session, _)| RemoteTarget {
                name,
                config: cfg,
                session,
            });
        let output = dynamic::run(&ctx, profile, target.as_mut())?;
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
            version: output
                .skipped
                .or(output.compiler)
                .unwrap_or_else(|| "unknown".to_owned()),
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
    if let (Some(since), Some(c)) = (changed_since, coverage.as_mut()) {
        let changed = changed::changed_lines(runner, &project.root, &source, since)?;
        let diff = coverage::compute_diff(since, c.lcov.as_deref().unwrap_or(""), &changed);
        if let Some(min) = config.dynamic.min_diff_line_coverage {
            if diff.lines.percent() < min {
                eprintln!(
                    "temper dynamic: diff line coverage {} (since {since}) is below dynamic.min_diff_line_coverage {min}%",
                    diff.lines.describe()
                );
                verdict = Verdict::GateFailed;
            }
        }
        c.diff = Some(diff);
    } else if config.dynamic.min_diff_line_coverage.is_some() && coverage.is_some() {
        eprintln!(
            "temper dynamic: dynamic.min_diff_line_coverage is set but --changed-since was not passed; diff coverage gate not applied"
        );
    }

    let extra_env = ssh_state.as_ref().map(|(_, _, _, env)| env.clone());
    drop(ssh_state);

    let dir = out.join("dynamic");
    cmd::write_findings_report_with_env(
        "dynamic",
        &out,
        &source,
        verdict,
        &tools,
        &findings,
        &tool_errors,
        coverage.as_ref(),
        extra_env.as_ref(),
    )?;
    if let Some(lcov) = coverage.as_ref().and_then(|c| c.lcov.as_deref()) {
        let path = dir.join("lcov.info");
        fs::write(&path, lcov).map_err(|e| Error::io(&path, e))?;
    }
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
