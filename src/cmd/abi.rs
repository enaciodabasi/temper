//! `temper abi`: shared-library exported symbol inspection and `--base` ABI regression gating.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::abi::{self, AbiClass, AbidiffOutcome, LibraryAbi, LibraryDiff};
use crate::bench::discover;
use crate::bench::worktree::{self, Worktree};
use crate::build::{self, Profile};
use crate::config::{Config, ProjectConfig, RemoteConfig};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::{self, Probes, Status, Tool};

/// Command-line options for `temper abi`.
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
    let nm_tool = toolchain::nm_tool(probes)
        .ok_or_else(|| Error::Environment("neither llvm-nm nor nm was found".into()))?;
    let use_abidiff = config.abi.use_abidiff && toolchain::has_abidiff(probes);
    let tool_infos = collect_tool_infos(probes, nm_tool, use_abidiff);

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
            probes,
            &out,
            &build_out,
            runner,
            opts,
            nm_tool,
            &tool_infos,
            &env,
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
            nm_tool,
            use_abidiff,
            &tool_infos,
            &mut env,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_head_only(
    project: &Project,
    eff_project: &ProjectConfig,
    probes: &Probes,
    out: &Path,
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    nm_tool: Tool,
    tool_infos: &[ToolInfo],
    env: &BTreeMap<String, String>,
) -> Result<Verdict> {
    let libs = build_and_inspect(
        runner,
        project,
        eff_project,
        probes,
        build_out,
        opts.targets,
        opts.jobs,
        nm_tool,
    )?;
    if libs.is_empty() {
        eprintln!("temper abi: no shared-library targets found");
    }
    write_report(out, Verdict::Pass, tool_infos, env, Some(&libs), None)?;
    let total_syms: usize = libs.iter().map(|l| l.symbols.len()).sum();
    eprintln!(
        "temper abi: {} shared library(ies), {total_syms} exported symbol(s); report in {}",
        libs.len(),
        out.join("abi/report.md").display()
    );
    Ok(Verdict::Pass)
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
    nm_tool: Tool,
    use_abidiff: bool,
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
                    "temper abi: warning: working tree has uncommitted changes; they are included in the head inspection"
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

    let base_libs = build_and_inspect(
        runner,
        &base_proj,
        eff_project,
        probes,
        &base_out,
        opts.targets,
        opts.jobs,
        nm_tool,
    )?;
    let head_libs = build_and_inspect(
        runner,
        &head_proj,
        eff_project,
        probes,
        &head_out,
        opts.targets,
        opts.jobs,
        nm_tool,
    )?;

    let mut abidiff_results: BTreeMap<String, AbidiffOutcome> = BTreeMap::new();
    if use_abidiff {
        let base_by_name: BTreeMap<&str, &LibraryAbi> =
            base_libs.iter().map(|l| (l.target.as_str(), l)).collect();
        for head_lib in &head_libs {
            if let Some(base_lib) = base_by_name.get(head_lib.target.as_str()) {
                let outcome = abi::run_abidiff(
                    runner,
                    &project.root,
                    &base_lib.artifact_path,
                    &head_lib.artifact_path,
                )?;
                abidiff_results.insert(head_lib.target.clone(), outcome);
            }
        }
    }

    env.insert("base".into(), base_ref.to_owned());
    env.insert(
        "head".into(),
        opts.head.unwrap_or("working-tree").to_owned(),
    );

    let (diffs, verdict) = abi::compare(&base_libs, &head_libs, &config.abi, &abidiff_results)?;
    let breaking = diffs
        .iter()
        .filter(|d| matches!(d.class, AbiClass::Breaking | AbiClass::Removed))
        .count();
    for d in diffs
        .iter()
        .filter(|d| matches!(d.class, AbiClass::Breaking | AbiClass::Removed))
    {
        eprintln!(
            "temper abi: breaking change in {}: {}",
            d.target,
            d.reasons.join("; ")
        );
    }

    write_report(
        out,
        verdict,
        tool_infos,
        env,
        Some(&head_libs),
        Some(&diffs),
    )?;
    eprintln!(
        "temper abi: {} library(ies) compared ({breaking} breaking); report in {}",
        diffs.len(),
        out.join("abi/report.md").display()
    );
    Ok(verdict)
}

#[allow(clippy::too_many_arguments)]
fn build_and_inspect(
    runner: &dyn Runner,
    project: &Project,
    eff_project: &ProjectConfig,
    probes: &Probes,
    build_out: &Path,
    targets: &[String],
    jobs: usize,
    nm_tool: Tool,
) -> Result<Vec<LibraryAbi>> {
    let build_dir = build_out.join("build").join(Profile::Abi.name());
    discover::write_query(&build_dir)?;
    let ctx = build::Ctx {
        runner,
        project,
        config: eff_project,
        probes,
        out: build_out,
        jobs,
    };
    let build_dir: PathBuf = build::prepare(&ctx, Profile::Abi)?;
    let found = discover::shared_library_targets(&build_dir, targets)?;
    let mut libs = Vec::with_capacity(found.len());
    for target in &found {
        libs.push(abi::inspect_library(
            runner,
            &project.root,
            &build_dir,
            target,
            nm_tool,
        )?);
    }
    Ok(libs)
}

fn collect_tool_infos(probes: &Probes, nm_tool: Tool, use_abidiff: bool) -> Vec<ToolInfo> {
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
    push(&mut infos, nm_tool);
    if use_abidiff {
        push(&mut infos, Tool::Abidiff);
    }
    infos
}

fn write_report(
    out: &Path,
    verdict: Verdict,
    tools: &[ToolInfo],
    environment: &BTreeMap<String, String>,
    abi: Option<&[LibraryAbi]>,
    abi_comparison: Option<&[LibraryDiff]>,
) -> Result<()> {
    Report {
        command: "abi",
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
        sizes: None,
        size_comparison: None,
        abi,
        abi_comparison,
        build_time: None,
        build_time_comparison: None,
        mem: None,
        mem_comparison: None,
    }
    .write(out, report::step_summary().as_deref())
}
