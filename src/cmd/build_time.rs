//! `temper build-time`: compile-time profiling via `.ninja_log` and Clang `-ftime-trace`,
//! with optional `--base` comparison via detached git worktrees and regression gating.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::{Instant, SystemTime};

use crate::bench::worktree::{self, Worktree};
use crate::build::{self, Profile};
use crate::build_time::{self, BuildTimeComparison, BuildTimeProfile};
use crate::config::{CompilerLauncher, Config, ProjectConfig};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::{Probes, Status, Tool};

/// Command-line options for `temper build-time`.
pub struct Options<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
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
    let top = opts.top.unwrap_or(config.build_time.top);

    // Disable compiler launchers (ccache/sccache) so build-time measurements reflect real
    // compilation rather than cache hits.
    let mut eff_project = config.project.clone();
    eff_project.compiler_launcher = CompilerLauncher::None;

    let tool_infos = collect_tool_infos(probes);
    let mut env = report::base_environment();

    match opts.base {
        None => run_head_only(
            project,
            &eff_project,
            config,
            probes,
            &out,
            runner,
            opts.jobs,
            top,
            &tool_infos,
            &env,
        ),
        Some(base_ref) => run_compare(
            project,
            &eff_project,
            config,
            probes,
            &out,
            runner,
            opts,
            base_ref,
            top,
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
    jobs: usize,
    top: usize,
    tool_infos: &[ToolInfo],
    env: &BTreeMap<String, String>,
) -> Result<Verdict> {
    let mut profile = build_and_collect(runner, project, eff_project, probes, out, jobs, top)?;
    let verdict = build_time::evaluate_head(&mut profile, &config.build_time);
    for reason in &profile.gate_reasons {
        eprintln!("temper build-time: gate failed: {reason}");
    }
    write_report(out, verdict, tool_infos, env, Some(&profile), None)?;
    eprintln!(
        "temper build-time: {} unit(s), total {} ms, wall {} ms ({}); report in {}",
        profile.unit_count,
        profile.total_tu_ms,
        profile.wall_ms,
        if verdict == Verdict::Pass {
            "pass"
        } else {
            "fail"
        },
        out.join("build-time/report.md").display()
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
    top: usize,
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
                    "temper build-time: warning: working tree has uncommitted changes; they are included in the head measurement"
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

    let sides = out.join("sides").join("build-time");
    let (base_out, head_out) = (sides.join("base"), sides.join("head"));
    fs::create_dir_all(&base_out).map_err(|e| Error::io(&base_out, e))?;
    fs::create_dir_all(&head_out).map_err(|e| Error::io(&head_out, e))?;

    let base_profile = build_and_collect(
        runner,
        &base_proj,
        eff_project,
        probes,
        &base_out,
        opts.jobs,
        top,
    )?;
    let head_profile = build_and_collect(
        runner,
        &head_proj,
        eff_project,
        probes,
        &head_out,
        opts.jobs,
        top,
    )?;

    env.insert("base".into(), base_ref.to_owned());
    env.insert(
        "head".into(),
        opts.head.unwrap_or("working-tree").to_owned(),
    );

    let (comparison, verdict) =
        build_time::compare(&base_profile, head_profile, &config.build_time);
    for reason in &comparison.reasons {
        eprintln!("temper build-time: regression: {reason}");
    }

    write_report(
        out,
        verdict,
        tool_infos,
        env,
        Some(&comparison.head_profile),
        Some(&comparison),
    )?;
    eprintln!(
        "temper build-time: {} ms -> {} ms ({:+.1}%, {}); report in {}",
        comparison.base_total_ms,
        comparison.head_total_ms,
        comparison.delta_pct,
        comparison.class.as_str(),
        out.join("build-time/report.md").display()
    );
    Ok(verdict)
}

fn build_and_collect(
    runner: &dyn Runner,
    project: &Project,
    eff_project: &ProjectConfig,
    probes: &Probes,
    build_out: &Path,
    jobs: usize,
    top: usize,
) -> Result<BuildTimeProfile> {
    // Clean any previous build-time directory so every TU is compiled fresh and timed accurately.
    let stale_dir = build_out.join("build").join(Profile::BuildTime.name());
    if stale_dir.exists() {
        fs::remove_dir_all(&stale_dir).map_err(|e| Error::io(&stale_dir, e))?;
    }

    let ctx = build::Ctx {
        runner,
        project,
        config: eff_project,
        probes,
        out: build_out,
        jobs,
    };
    let start = Instant::now();
    let build_dir = build::prepare(&ctx, Profile::BuildTime)?;
    let wall_fallback_ms = start.elapsed().as_millis() as u64;
    build_time::collect(&build_dir, &project.root, wall_fallback_ms, top)
}

fn collect_tool_infos(probes: &Probes) -> Vec<ToolInfo> {
    let mut infos = Vec::new();
    for tool in [Tool::Cmake, Tool::Ninja, Tool::ClangXx, Tool::Gxx] {
        if let Status::Found(v) = probes.status(tool) {
            infos.push(ToolInfo {
                name: tool.program().to_owned(),
                version: v
                    .as_ref()
                    .map_or_else(|| "found".to_owned(), ToString::to_string),
            });
        }
    }
    infos
}

fn write_report(
    out: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    environment: &BTreeMap<String, String>,
    profile: Option<&BuildTimeProfile>,
    comparison: Option<&BuildTimeComparison>,
) -> Result<()> {
    let generated_at = report::timestamp(SystemTime::now());
    let rep = Report {
        command: "build-time",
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
        build_time: profile,
        build_time_comparison: comparison,
        mem: None,
        mem_comparison: None,
    };
    rep.write(out, report::step_summary().as_deref())
}
