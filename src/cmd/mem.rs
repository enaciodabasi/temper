//! `temper mem`: runtime heap memory and allocation profiling via Valgrind DHAT,
//! with optional `--base` comparison via detached git worktrees and regression gating.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::bench::worktree::{self, Worktree};
use crate::build::{self, Profile};
use crate::config::{Config, ProjectConfig};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::mem::{self, MemComparison, MemProfile};
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::{Probes, Status, Tool};

/// Command-line options for `temper mem`.
pub struct Options<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub filter: Option<&'a str>,
    pub top: Option<usize>,
    pub jobs: usize,
}

pub fn run(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
) -> Result<Verdict> {
    let out = fs::canonicalize(out).map_err(|e| Error::io(out, e))?;
    let top_sites = opts.top.unwrap_or(config.mem.top_sites);
    let tool_infos = collect_tool_infos(probes);
    let mut env = report::base_environment();

    match opts.base {
        None => run_head_only(
            project,
            &config.project,
            config,
            probes,
            &out,
            runner,
            opts,
            top_sites,
            &tool_infos,
            &env,
        ),
        Some(base_ref) => run_compare(
            project,
            &config.project,
            config,
            probes,
            &out,
            runner,
            opts,
            base_ref,
            top_sites,
            &tool_infos,
            &mut env,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_head_only(
    project: &Project,
    eff_project: &ProjectConfig,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    top_sites: usize,
    tool_infos: &[ToolInfo],
    env: &BTreeMap<String, String>,
) -> Result<Verdict> {
    let mut profile = build_and_measure(
        runner,
        project,
        eff_project,
        config,
        probes,
        out,
        opts.jobs,
        opts.filter,
        top_sites,
    )?;
    let verdict = mem::evaluate_head(&mut profile, &config.mem);
    for reason in &profile.gate_reasons {
        eprintln!("temper mem: gate failed: {reason}");
    }
    write_report(out, verdict, tool_infos, env, Some(&profile), None)?;
    eprintln!(
        "temper mem: {} test(s), max peak {} B, total {} B in {} allocs ({}); report in {}",
        profile.tests.len(),
        profile.max_peak_bytes,
        profile.total_allocated_bytes,
        profile.total_allocs,
        if verdict == Verdict::Pass {
            "pass"
        } else {
            "fail"
        },
        out.join("mem/report.md").display()
    );
    Ok(verdict)
}

#[allow(clippy::too_many_arguments)]
fn run_compare(
    project: &Project,
    eff_project: &ProjectConfig,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    base_ref: &str,
    top_sites: usize,
    tool_infos: &[ToolInfo],
    env: &mut BTreeMap<String, String>,
) -> Result<Verdict> {
    let base_wt = Worktree::create(runner, &project.root, out, base_ref, "base")?;
    let head_wt = match opts.head {
        Some(head_ref) => Some(Worktree::create(
            runner,
            &project.root,
            out,
            head_ref,
            "head",
        )?),
        None => {
            if worktree::is_dirty(runner, &project.root)? {
                eprintln!(
                    "temper mem: warning: working tree has uncommitted changes; they are included in the head measurement"
                );
            }
            None
        }
    };

    let base_proj = Project::find(base_wt.path(), eff_project)?;
    let head_root = head_wt
        .as_ref()
        .map_or(project.root.as_path(), Worktree::path);
    let head_proj = Project::find(head_root, eff_project)?;

    let sides = out.join("sides").join("mem");
    let (base_out, head_out) = (sides.join("base"), sides.join("head"));
    fs::create_dir_all(&base_out).map_err(|e| Error::io(&base_out, e))?;
    fs::create_dir_all(&head_out).map_err(|e| Error::io(&head_out, e))?;

    let base_profile = build_and_measure(
        runner,
        &base_proj,
        eff_project,
        config,
        probes,
        &base_out,
        opts.jobs,
        opts.filter,
        top_sites,
    )?;
    let head_profile = build_and_measure(
        runner,
        &head_proj,
        eff_project,
        config,
        probes,
        &head_out,
        opts.jobs,
        opts.filter,
        top_sites,
    )?;

    let head_label = opts.head.unwrap_or("working tree");
    env.insert("base".into(), base_ref.to_owned());
    env.insert("head".into(), head_label.to_owned());

    let (comparison, verdict) = mem::compare(
        base_ref,
        head_label,
        &base_profile,
        &head_profile,
        &config.mem,
    );
    for reason in &comparison.gate_reasons {
        eprintln!("temper mem: gate failed: {reason}");
    }
    write_report(
        out,
        verdict,
        tool_infos,
        env,
        Some(&head_profile),
        Some(&comparison),
    )?;
    eprintln!(
        "temper mem: compared {} test(s) vs {base_ref} ({}); report in {}",
        comparison.deltas.len(),
        if verdict == Verdict::Pass {
            "pass"
        } else {
            "fail"
        },
        out.join("mem/report.md").display()
    );
    Ok(verdict)
}

#[allow(clippy::too_many_arguments)]
fn build_and_measure(
    runner: &dyn Runner,
    project: &Project,
    eff_project: &ProjectConfig,
    config: &Config,
    probes: &Probes,
    side_out: &Path,
    jobs: usize,
    filter: Option<&str>,
    top_sites: usize,
) -> Result<MemProfile> {
    let build_ctx = build::Ctx {
        runner,
        project,
        config: eff_project,
        probes,
        out: side_out,
        jobs,
    };
    if !config.dynamic.target.is_empty() {
        crate::bench::discover::write_query(&side_out.join("build").join(Profile::Mem.name()))?;
    }
    let build_dir = build::prepare(&build_ctx, Profile::Mem)?;
    let log_dir = side_out.join("logs").join(Profile::Mem.name());
    mem::run_tests(
        runner,
        &build_dir,
        &log_dir,
        &config.mem,
        &config.dynamic.target,
        filter,
        top_sites,
    )
}

fn collect_tool_infos(probes: &Probes) -> Vec<ToolInfo> {
    [Tool::Cmake, Tool::Ctest, Tool::Valgrind]
        .into_iter()
        .filter(|&t| matches!(probes.status(t), Status::Found(_)))
        .map(|t| ToolInfo {
            name: t.program().to_owned(),
            version: match probes.status(t) {
                Status::Found(Some(v)) => v.to_string(),
                _ => "unknown".to_owned(),
            },
        })
        .collect()
}

fn write_report(
    out: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    environment: &BTreeMap<String, String>,
    profile: Option<&MemProfile>,
    comparison: Option<&MemComparison>,
) -> Result<()> {
    let generated_at = report::timestamp(SystemTime::now());
    let report = Report {
        command: "mem",
        verdict,
        tools,
        environment,
        findings: &[],
        tool_errors: &[],
        generated_at: &generated_at,
        coverage: None,
        benchmarks: None,
        comparison: None,
        matrix: None,
        sizes: None,
        size_comparison: None,
        abi: None,
        abi_comparison: None,
        build_time: None,
        build_time_comparison: None,
        mem: profile,
        mem_comparison: comparison,
    };
    report.write(out, report::step_summary().as_deref())
}
