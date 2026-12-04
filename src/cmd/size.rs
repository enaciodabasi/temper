//! `temper size`: binary size and bloat measurement, `--base` comparison via detached git
//! worktrees, and regression gating.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::bench::discover;
use crate::bench::worktree::{self, Worktree};
use crate::build::{self, Profile};
use crate::config::{Config, ProjectConfig, RemoteConfig};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::size::{self, SizeClass, TargetDelta, TargetSize, Tools};
use crate::toolchain::{self, Probes, Status, Tool};

/// Command-line options for `temper size`.
pub struct Options<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub targets: &'a [String],
    pub remote: Option<(&'a str, &'a RemoteConfig)>,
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
    let size_tool = toolchain::size_tool(probes)
        .ok_or_else(|| Error::Environment("neither llvm-size nor size was found".into()))?;
    let nm_tool = toolchain::nm_tool(probes);
    let strip_tool = toolchain::strip_tool(probes);
    let tools = Tools {
        size: size_tool,
        nm: nm_tool,
        strip: strip_tool,
    };
    let tool_infos = collect_tool_infos(probes, &tools);
    let eff_project = match opts.remote {
        Some((_, r)) => config.project.for_remote(r),
        None => config.project.clone(),
    };
    let build_out = match opts.remote {
        Some((name, _)) => out.join("remotes").join(name),
        None => out.clone(),
    };
    fs::create_dir_all(&build_out).map_err(|e| Error::io(&build_out, e))?;

    let mut env = report::base_environment();
    if let Some((name, _)) = opts.remote {
        env.insert("remote".into(), name.to_owned());
    }

    match opts.base {
        None => run_head_only(
            project,
            &eff_project,
            config,
            probes,
            &out,
            &build_out,
            runner,
            opts,
            &tools,
            &tool_infos,
            &mut env,
        ),
        Some(base_ref) => run_compare(
            project,
            &eff_project,
            config,
            probes,
            &out,
            &build_out,
            runner,
            opts,
            base_ref,
            &tools,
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
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    tools: &Tools,
    tool_infos: &[ToolInfo],
    env: &mut BTreeMap<String, String>,
) -> Result<Verdict> {
    let targets = build_and_measure(
        runner,
        project,
        eff_project,
        config,
        probes,
        build_out,
        out,
        opts.targets,
        opts.jobs,
        tools,
    )?;
    if targets.is_empty() {
        eprintln!("temper size: no executable or shared-library targets found");
    }
    let (verdict, violations) = size::gate_head_only(&targets, &config.size);
    for v in &violations {
        eprintln!("temper size: gate failed: {v}");
    }
    write_report(out, verdict, tool_infos, env, Some(&targets), None)?;
    eprintln!(
        "temper size: {} target(s) ({}); report in {}",
        targets.len(),
        if verdict == Verdict::Pass {
            "pass"
        } else {
            "fail"
        },
        out.join("size/report.md").display()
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
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    base_ref: &str,
    tools: &Tools,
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
                    "temper size: warning: working tree has uncommitted changes; they are included in the head measurement"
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

    let sides = build_out.join("sides");
    let (base_out, head_out) = (sides.join("base"), sides.join("head"));
    fs::create_dir_all(&base_out).map_err(|e| Error::io(&base_out, e))?;
    fs::create_dir_all(&head_out).map_err(|e| Error::io(&head_out, e))?;

    let base_targets = build_and_measure(
        runner,
        &base_proj,
        eff_project,
        config,
        probes,
        &base_out,
        out,
        opts.targets,
        opts.jobs,
        tools,
    )?;
    let head_targets = build_and_measure(
        runner,
        &head_proj,
        eff_project,
        config,
        probes,
        &head_out,
        out,
        opts.targets,
        opts.jobs,
        tools,
    )?;

    env.insert("base".into(), base_ref.to_owned());
    env.insert(
        "head".into(),
        opts.head.unwrap_or("working-tree").to_owned(),
    );

    let (deltas, verdict) = size::compare(&base_targets, &head_targets, &config.size);
    let regressions = deltas
        .iter()
        .filter(|d| d.class == SizeClass::Regression)
        .count();
    for d in deltas.iter().filter(|d| d.class == SizeClass::Regression) {
        eprintln!(
            "temper size: regression in {}: {}",
            d.target,
            d.reasons.join("; ")
        );
    }

    write_report(
        out,
        verdict,
        tool_infos,
        env,
        Some(&head_targets),
        Some(&deltas),
    )?;
    eprintln!(
        "temper size: {} target(s) compared ({regressions} regression(s)); report in {}",
        deltas.len(),
        out.join("size/report.md").display()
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
    build_out: &Path,
    report_out: &Path,
    targets: &[String],
    jobs: usize,
    tools: &Tools,
) -> Result<Vec<TargetSize>> {
    let build_dir = build_out.join("build").join(Profile::Size.name());
    discover::write_query(&build_dir)?;
    let ctx = build::Ctx {
        runner,
        project,
        config: eff_project,
        probes,
        out: build_out,
        jobs,
    };
    let build_dir: PathBuf = build::prepare(&ctx, Profile::Size)?;
    let found = discover::binary_targets(&build_dir, targets, config.size.include_shared_libs)?;
    let tmp_dir = report_out.join("size").join("tmp");
    let mut measured = Vec::with_capacity(found.len());
    for target in &found {
        measured.push(size::measure_target(
            runner,
            &project.root,
            &tmp_dir,
            &build_dir,
            target,
            tools,
            config.size.top_symbols,
        )?);
    }
    let _ = fs::remove_dir_all(&tmp_dir);
    Ok(measured)
}

fn collect_tool_infos(probes: &Probes, tools: &Tools) -> Vec<ToolInfo> {
    let mut infos = Vec::new();
    let push = |infos: &mut Vec<ToolInfo>, tool: Tool| {
        let version = match probes.status(tool) {
            Status::Found(Some(v)) => v.to_string(),
            Status::Found(None) => "unknown".to_owned(),
            Status::Missing => "missing".to_owned(),
        };
        infos.push(ToolInfo {
            name: tool.program().to_owned(),
            version,
        });
    };
    push(&mut infos, tools.size);
    if let Some(nm) = tools.nm {
        push(&mut infos, nm);
    }
    if let Some(strip) = tools.strip {
        push(&mut infos, strip);
    }
    infos
}

fn write_report(
    out: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    environment: &BTreeMap<String, String>,
    sizes: Option<&[TargetSize]>,
    size_comparison: Option<&[TargetDelta]>,
) -> Result<()> {
    Report {
        command: "size",
        verdict,
        tools,
        environment,
        findings: &[],
        tool_errors: &[],
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: None,
        benchmarks: None,
        comparison: None,
        matrix: None,
        sizes,
        size_comparison,
        abi: None,
        abi_comparison: None,
        build_time: None,
        build_time_comparison: None,
        mem: None,
        mem_comparison: None,
    }
    .write(out, report::step_summary().as_deref())
}
