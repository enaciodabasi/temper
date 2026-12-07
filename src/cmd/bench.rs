//! `temper bench`: head-only benchmark runs (R25, R29, R30) and `--base` comparison with
//! temporary git worktrees, alternating rounds, Mann-Whitney U and regression gating
//! (R2, R26 to R28, R31 to R33).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::bench::compare::{self, Class, MIN_RELIABLE_SAMPLES};
use crate::bench::noise::Noise;
use crate::bench::worktree::{self, Worktree};
use crate::bench::{self, Sample, Side, discover, parse as bench_parse, run};
use crate::build::{self, Profile};
use crate::config::{BenchHarness, BenchOutput, Config, ProjectConfig, RemoteConfig, RepeatMode};
use crate::error::{Error, Result, Verdict};
use crate::exec::{self, Cmd, Runner};
use crate::project::Project;
use crate::remote::{
    RemoteInfo, SshSession, probe::thermal_warnings, probe_remote, probe_thermals,
};
use crate::report::{self, MatrixEntry, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::Probes;

/// One execution target for `temper bench`.
#[derive(Debug, Clone, Copy)]
pub enum TargetSpec<'a> {
    Local,
    Remote(&'a str, &'a RemoteConfig),
}

impl<'a> TargetSpec<'a> {
    fn name(self) -> &'a str {
        match self {
            Self::Local => "local",
            Self::Remote(name, _) => name,
        }
    }

    fn host(self) -> &'a str {
        match self {
            Self::Local => "local",
            Self::Remote(_, cfg) => cfg.host.as_str(),
        }
    }

    fn as_remote(self) -> Option<(&'a str, &'a RemoteConfig)> {
        match self {
            Self::Local => None,
            Self::Remote(name, cfg) => Some((name, cfg)),
        }
    }
}

/// Command-line options for `temper bench`.
pub struct Options<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub filter: Option<&'a str>,
    pub targets: &'a [TargetSpec<'a>],
    pub jobs: usize,
}

struct SingleOutcome {
    verdict: Verdict,
    arch: String,
    benchmarks: Option<Vec<bench::Benchmark>>,
    comparison: Option<Vec<compare::BenchVerdict>>,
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
    if opts.targets.len() <= 1 {
        let target = opts.targets.first().copied().unwrap_or(TargetSpec::Local);
        let build_out = build_root(&out, target.as_remote());
        let outcome = run_single(
            project,
            config,
            probes,
            &out,
            &build_out,
            runner,
            opts,
            target,
            report::step_summary().as_deref(),
        )?;
        return Ok(outcome.verdict);
    }

    let mut entries = Vec::with_capacity(opts.targets.len());
    let mut overall = Verdict::Pass;
    for &target in opts.targets {
        if let Some(err) = exec::interrupted_error() {
            return Err(err);
        }
        eprintln!(
            "temper bench: running target '{}' ({})",
            target.name(),
            target.host()
        );
        let target_out = out.join("remotes").join(target.name());
        fs::create_dir_all(&target_out).map_err(|e| Error::io(&target_out, e))?;
        let outcome = run_single(
            project,
            config,
            probes,
            &target_out,
            &target_out,
            runner,
            opts,
            target,
            None,
        )?;
        if outcome.verdict == Verdict::GateFailed {
            overall = Verdict::GateFailed;
        }
        entries.push(MatrixEntry {
            target: target.name().to_owned(),
            host: target.host().to_owned(),
            arch: outcome.arch,
            verdict: outcome.verdict,
            report_path: format!("remotes/{}/bench/report.md", target.name()),
            benchmarks: outcome.benchmarks,
            comparison: outcome.comparison,
        });
    }

    let mut env = report::base_environment();
    let names: Vec<&str> = opts.targets.iter().map(|t| t.name()).collect();
    env.insert("targets".into(), names.join(", "));
    Report {
        command: "bench",
        verdict: overall,
        tools: &[],
        environment: &env,
        findings: &[],
        tool_errors: &[],
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: None,
        benchmarks: None,
        comparison: None,
        matrix: Some(&entries),
        sizes: None,
        size_comparison: None,
        abi: None,
        abi_comparison: None,
        build_time: None,
        build_time_comparison: None,
        mem: None,
        mem_comparison: None,
    }
    .write(&out, report::step_summary().as_deref())?;

    let failed_targets = entries
        .iter()
        .filter(|e| e.verdict == Verdict::GateFailed)
        .count();
    eprintln!(
        "temper bench: matrix across {} targets ({failed_targets} failed); report in {}",
        entries.len(),
        out.join("bench/report.md").display()
    );
    Ok(overall)
}

#[allow(clippy::too_many_arguments)]
fn run_single(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    target: TargetSpec<'_>,
    step_summary: Option<&Path>,
) -> Result<SingleOutcome> {
    match opts.base {
        None => run_head_only(
            project,
            config,
            probes,
            out,
            build_out,
            runner,
            opts,
            target,
            step_summary,
        ),
        Some(base_ref) => run_compare(
            project,
            config,
            probes,
            out,
            build_out,
            runner,
            opts,
            target,
            base_ref,
            step_summary,
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_head_only(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    target: TargetSpec<'_>,
    step_summary: Option<&Path>,
) -> Result<SingleOutcome> {
    let remote = target.as_remote();
    check_remote_compatibility(config, remote)?;
    let eff_project = effective_project(config, remote);
    fs::create_dir_all(build_out).map_err(|e| Error::io(build_out, e))?;

    let (build, bench_targets) = build_and_discover(
        runner,
        project,
        &eff_project,
        config,
        probes,
        build_out,
        opts.jobs,
    )?;
    if bench_targets.is_empty() {
        eprintln!(
            "temper bench: no benchmark executables found; list them in bench.targets, [[bench.target]], or link benchmark::benchmark"
        );
    }

    let configured_cpu = configured_cpu(config, remote);
    let (mut executor, noise, cpu) = Executor::prepare(runner, configured_cpu, remote, out)?;
    executor.stage_side("head", &project.root, &build, &bench_targets)?;

    let run_opts = run::Options {
        repetitions: config.bench.repetitions.get(),
        filter: opts.filter,
        cpu,
    };
    let logs = out.join("logs").join("bench");
    fs::create_dir_all(&logs).map_err(|e| Error::io(&logs, e))?;
    let mut samples = Vec::new();
    let mut versions: BTreeMap<&'static str, Option<String>> = BTreeMap::new();
    for bt in &bench_targets {
        let results = logs.join(format!("{}.{}", bt.name, bt.result_extension()));
        let (found, v) =
            executor.run_target("head", bt, &results, &build, &project.root, &run_opts)?;
        samples.extend(found);
        let entry = versions.entry(bt.harness.as_str()).or_insert(None);
        if entry.is_none() {
            *entry = v;
        }
    }
    let env = executor.finish_and_env(&noise, configured_cpu, cpu);
    let arch = env
        .get("remote_arch")
        .or_else(|| env.get("arch"))
        .cloned()
        .unwrap_or_else(|| "unknown".to_owned());
    drop(executor);

    let benchmarks = bench::summarize(&samples);
    write_report(
        out,
        Verdict::Pass,
        &versions,
        &env,
        Some(&benchmarks),
        None,
        step_summary,
    )?;
    eprintln!(
        "temper bench: {} benchmarks; report in {}",
        benchmarks.len(),
        out.join("bench/report.md").display()
    );
    Ok(SingleOutcome {
        verdict: Verdict::Pass,
        arch,
        benchmarks: Some(benchmarks),
        comparison: None,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_compare(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    build_out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    target: TargetSpec<'_>,
    base_ref: &str,
    step_summary: Option<&Path>,
) -> Result<SingleOutcome> {
    let remote = target.as_remote();
    check_remote_compatibility(config, remote)?;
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
                    "temper bench: warning: working tree has uncommitted changes; they are included in the head run"
                );
            }
            None
        }
    };

    let eff_project = effective_project(config, remote);
    let base_proj = Project::find(base_wt.path(), &eff_project)?;
    let head_root = head_wt
        .as_ref()
        .map_or(project.root.as_path(), Worktree::path);
    let head_proj = Project::find(head_root, &eff_project)?;

    let sides = build_out.join("sides");
    let (base_out, head_out) = (sides.join("base"), sides.join("head"));
    fs::create_dir_all(&base_out).map_err(|e| Error::io(&base_out, e))?;
    fs::create_dir_all(&head_out).map_err(|e| Error::io(&head_out, e))?;

    let (base_build, base_targets) = build_and_discover(
        runner,
        &base_proj,
        &eff_project,
        config,
        probes,
        &base_out,
        opts.jobs,
    )?;
    let (head_build, head_targets) = build_and_discover(
        runner,
        &head_proj,
        &eff_project,
        config,
        probes,
        &head_out,
        opts.jobs,
    )?;
    if base_targets.is_empty() && head_targets.is_empty() {
        eprintln!(
            "temper bench: no benchmark executables found; list them in bench.targets, [[bench.target]], or link benchmark::benchmark"
        );
    }

    let configured_cpu = configured_cpu(config, remote);
    let (mut executor, noise, cpu) = Executor::prepare(runner, configured_cpu, remote, out)?;
    executor.stage_side("base", base_wt.path(), &base_build, &base_targets)?;
    executor.stage_side("head", head_root, &head_build, &head_targets)?;

    let run_opts = run::Options {
        repetitions: config.bench.repetitions.get(),
        filter: opts.filter,
        cpu,
    };
    let logs = out.join("logs").join("bench");
    fs::create_dir_all(&logs).map_err(|e| Error::io(&logs, e))?;

    let (mut base_samples, mut head_samples) = (Vec::<Sample>::new(), Vec::<Sample>::new());
    let mut versions: BTreeMap<&'static str, Option<String>> = BTreeMap::new();
    for round in 1..=config.bench.rounds.get() {
        if let Some(err) = exec::interrupted_error() {
            return Err(err);
        }
        let order = if round % 2 == 1 {
            [Side::Base, Side::Head]
        } else {
            [Side::Head, Side::Base]
        };
        for side in order {
            let (build_dir, source_dir, targets, sink) = match side {
                Side::Base => (
                    &base_build,
                    base_wt.path(),
                    &base_targets,
                    &mut base_samples,
                ),
                Side::Head => (&head_build, head_root, &head_targets, &mut head_samples),
            };
            for bt in targets {
                let results = logs.join(format!(
                    "{}-{}-r{round}.{}",
                    side.name(),
                    bt.name,
                    bt.result_extension()
                ));
                let (found, v) = executor.run_target(
                    side.name(),
                    bt,
                    &results,
                    build_dir,
                    source_dir,
                    &run_opts,
                )?;
                sink.extend(found);
                let entry = versions.entry(bt.harness.as_str()).or_insert(None);
                if entry.is_none() {
                    *entry = v;
                }
            }
        }
    }

    let env = executor.finish_and_env(&noise, configured_cpu, cpu);
    let arch = env
        .get("remote_arch")
        .or_else(|| env.get("arch"))
        .cloned()
        .unwrap_or_else(|| "unknown".to_owned());
    drop(executor);

    // Release worktrees before reporting (they also drop automatically on any error or interrupt).
    drop(head_wt);
    drop(base_wt);

    let verdicts = compare::compare(
        &base_samples,
        &head_samples,
        config.bench.alpha,
        config.bench.threshold_pct,
    );
    if verdicts.iter().any(|v| {
        v.median_base.is_some()
            && v.median_head.is_some()
            && (v.samples_base < MIN_RELIABLE_SAMPLES || v.samples_head < MIN_RELIABLE_SAMPLES)
    }) {
        eprintln!(
            "temper bench: warning: fewer than {MIN_RELIABLE_SAMPLES} samples per side; p-values may be unreliable"
        );
    }
    let verdict = compare::gate(&verdicts);
    write_report(
        out,
        verdict,
        &versions,
        &env,
        None,
        Some(&verdicts),
        step_summary,
    )?;
    let regressions = verdicts
        .iter()
        .filter(|v| v.class == Class::Regression)
        .count();
    eprintln!(
        "temper bench: {} benchmarks ({regressions} regressions); report in {}",
        verdicts.len(),
        out.join("bench/report.md").display()
    );
    Ok(SingleOutcome {
        verdict,
        arch,
        benchmarks: None,
        comparison: Some(verdicts),
    })
}

#[allow(clippy::too_many_arguments)]
fn write_report(
    out: &Path,
    verdict: Verdict,
    versions: &BTreeMap<&'static str, Option<String>>,
    env: &BTreeMap<String, String>,
    benchmarks: Option<&[bench::Benchmark]>,
    comparison: Option<&[compare::BenchVerdict]>,
    step_summary: Option<&Path>,
) -> Result<()> {
    let tools: Vec<ToolInfo> = if versions.is_empty() {
        vec![ToolInfo {
            name: "google-benchmark".into(),
            version: "unknown".into(),
        }]
    } else {
        versions
            .iter()
            .map(|(&name, version)| ToolInfo {
                name: name.into(),
                version: version.clone().unwrap_or_else(|| "unknown".into()),
            })
            .collect()
    };
    Report {
        command: "bench",
        verdict,
        tools: &tools,
        environment: env,
        findings: &[],
        tool_errors: &[],
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: None,
        benchmarks,
        comparison,
        matrix: None,
        sizes: None,
        size_comparison: None,
        abi: None,
        abi_comparison: None,
        build_time: None,
        build_time_comparison: None,
        mem: None,
        mem_comparison: None,
    }
    .write(out, step_summary)
}

fn effective_project(config: &Config, remote: Option<(&str, &RemoteConfig)>) -> ProjectConfig {
    match remote {
        Some((_, r)) => config.project.for_remote(r),
        None => config.project.clone(),
    }
}

fn configured_cpu(config: &Config, remote: Option<(&str, &RemoteConfig)>) -> Option<u32> {
    remote.and_then(|(_, r)| r.cpu).or(config.bench.cpu)
}

fn build_root(out: &Path, remote: Option<(&str, &RemoteConfig)>) -> PathBuf {
    match remote {
        Some((name, _)) => out.join("remotes").join(name),
        None => out.to_path_buf(),
    }
}

fn check_remote_compatibility(
    config: &Config,
    remote: Option<(&str, &RemoteConfig)>,
) -> Result<()> {
    let Some((remote_name, _)) = remote else {
        return Ok(());
    };
    for entry in &config.bench.target {
        if entry.is_external_command() {
            return Err(Error::Config(format!(
                "remote '{remote_name}': [[bench.target]] '{}' uses an external 'command', which is not supported with --remote (use a CMake target instead)",
                entry.name
            )));
        }
    }
    Ok(())
}

fn build_and_discover(
    runner: &dyn Runner,
    project: &Project,
    project_cfg: &ProjectConfig,
    config: &Config,
    probes: &Probes,
    out: &Path,
    jobs: usize,
) -> Result<(PathBuf, Vec<run::Target>)> {
    let build = out.join("build").join(Profile::Bench.name());
    if config.bench.skip_build {
        let targets = config
            .bench
            .target
            .iter()
            .map(|entry| run::Target {
                name: entry.name.clone(),
                executable: run::Executable::Command(entry.command.clone()),
                harness: entry.harness,
                args: entry.args.clone(),
                filter_args: entry.filter_args.clone(),
                env: entry.env.clone(),
                output: entry.effective_output(),
                repeat: entry.effective_repeat(),
            })
            .collect();
        return Ok((build, targets));
    }

    discover::write_query(&build)?;
    let ctx = build::Ctx {
        runner,
        project,
        config: project_cfg,
        probes,
        out,
        jobs,
    };
    let build = build::prepare(&ctx, Profile::Bench)?;

    if !config.bench.target.is_empty() {
        let cmake_names: Vec<String> = config
            .bench
            .target
            .iter()
            .filter_map(|e| e.cmake_target_name().map(str::to_owned))
            .collect();
        let resolved_paths = if cmake_names.is_empty() {
            Vec::new()
        } else {
            discover::executables(&build, &cmake_names)?
        };
        let mut path_iter = resolved_paths.into_iter();
        let mut targets = Vec::with_capacity(config.bench.target.len());
        for entry in &config.bench.target {
            let executable = if entry.is_external_command() {
                run::Executable::Command(entry.command.clone())
            } else {
                let exe = path_iter.next().ok_or_else(|| {
                    Error::Config(format!(
                        "[[bench.target]] '{}': failed to resolve CMake executable",
                        entry.name
                    ))
                })?;
                run::Executable::Binary(exe)
            };
            targets.push(run::Target {
                name: entry.name.clone(),
                executable,
                harness: entry.harness,
                args: entry.args.clone(),
                filter_args: entry.filter_args.clone(),
                env: entry.env.clone(),
                output: entry.effective_output(),
                repeat: entry.effective_repeat(),
            });
        }
        return Ok((build, targets));
    }

    let executables = discover::executables(&build, &config.bench.targets)?;
    let targets = executables
        .into_iter()
        .map(run::Target::google_benchmark)
        .collect();
    Ok((build, targets))
}

enum Executor<'a> {
    Local { runner: &'a dyn Runner },
    Remote(Box<RemoteExecutor<'a>>),
}

struct RemoteExecutor<'a> {
    name: &'a str,
    config: &'a RemoteConfig,
    session: SshSession<'a>,
    info: RemoteInfo,
    staged_dirs: BTreeMap<String, String>,
}

impl<'a> Executor<'a> {
    fn prepare(
        runner: &'a dyn Runner,
        configured_cpu: Option<u32>,
        remote: Option<(&'a str, &'a RemoteConfig)>,
        out: &Path,
    ) -> Result<(Self, Noise, Option<u32>)> {
        match remote {
            None => {
                let (noise, cpu) = probe_local_noise_and_cpu(runner, configured_cpu, out)?;
                Ok((Self::Local { runner }, noise, cpu))
            }
            Some((name, cfg)) => {
                let session = SshSession::connect(runner, name, cfg, out)?;
                let info = probe_remote(&session, configured_cpu)?;
                for warning in info.noise.warnings() {
                    eprintln!(
                        "temper bench: warning: remote '{name}': {warning}; results may be noisy"
                    );
                }
                let cpu = match configured_cpu {
                    Some(c) if info.has_taskset => Some(c),
                    Some(_) => {
                        eprintln!(
                            "temper bench: warning: taskset not found on remote '{name}'; runs are not pinned to a CPU"
                        );
                        None
                    }
                    None => None,
                };
                let noise = info.noise.clone();
                Ok((
                    Self::Remote(Box::new(RemoteExecutor {
                        name,
                        config: cfg,
                        session,
                        info,
                        staged_dirs: BTreeMap::new(),
                    })),
                    noise,
                    cpu,
                ))
            }
        }
    }

    fn stage_side(
        &mut self,
        side_key: &str,
        project_root: &Path,
        build_dir: &Path,
        targets: &[run::Target],
    ) -> Result<()> {
        let Self::Remote(remote) = self else {
            return Ok(());
        };
        let executables: Vec<PathBuf> = targets
            .iter()
            .filter_map(|t| match &t.executable {
                run::Executable::Binary(p) => Some(p.clone()),
                run::Executable::Command(_) => None,
            })
            .collect();
        if executables.is_empty() {
            return Ok(());
        }
        let mut paths = executables;
        paths.extend(discover::shared_libraries(build_dir)?);
        for extra in &remote.config.stage_files {
            let resolved = if extra.is_absolute() {
                extra.clone()
            } else {
                project_root.join(extra)
            };
            if !resolved.exists() {
                return Err(Error::Environment(format!(
                    "remote '{}': stage_files entry {} not found",
                    remote.name,
                    resolved.display()
                )));
            }
            paths.push(resolved);
        }
        let dest = remote.session.stage(side_key, &paths)?;
        remote.staged_dirs.insert(side_key.to_owned(), dest);
        Ok(())
    }

    fn run_target(
        &self,
        side_key: &str,
        target: &run::Target,
        results: &Path,
        build_dir: &Path,
        source_dir: &Path,
        opts: &run::Options<'_>,
    ) -> Result<(Vec<Sample>, Option<String>)> {
        match self {
            Self::Local { runner } => {
                let cwd = match &target.executable {
                    run::Executable::Binary(_) => build_dir,
                    run::Executable::Command(_) => source_dir,
                };
                let ctx = run::Context {
                    cwd,
                    build_dir,
                    source_dir,
                };
                run::run_target(*runner, target, results, &ctx, opts)
            }
            Self::Remote(remote) => {
                let exe = match &target.executable {
                    run::Executable::Binary(p) => p,
                    run::Executable::Command(_) => {
                        return Err(Error::Config(format!(
                            "remote '{}': [[bench.target]] '{}' uses an external 'command', which is not supported with --remote",
                            remote.name, target.name
                        )));
                    }
                };
                let exe_name = exe.file_name().map_or_else(
                    || exe.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                let remote_dir = remote.staged_dirs.get(side_key).ok_or_else(|| {
                    Error::Environment(format!("remote staging directory missing for {side_key}"))
                })?;

                let is_default_gbench = target.harness == BenchHarness::GoogleBenchmark
                    && target.args.is_empty()
                    && target.filter_args.is_empty()
                    && target.env.is_empty()
                    && target.repeat == RepeatMode::Internal;
                if is_default_gbench {
                    let text = remote.session.run_bench(remote_dir, &exe_name, opts)?;
                    fs::write(results, &text).map_err(|e| Error::io(results, e))?;
                    if opts.filter.is_some() && text.trim().is_empty() {
                        return Ok((Vec::new(), None));
                    }
                    return bench_parse::parse(target.harness, &text, &target.name).map_err(|e| {
                        Error::Environment(format!(
                            "remote benchmark executable {} on {} wrote unreadable results: {e}",
                            target.name,
                            remote.session.host()
                        ))
                    });
                }

                let runs = match target.repeat {
                    RepeatMode::Internal => 1,
                    RepeatMode::External => opts.repetitions,
                };
                let remote_exe = format!("{remote_dir}/{exe_name}");
                let remote_dir_path = Path::new(remote_dir);
                let ctx = run::Context {
                    cwd: remote_dir_path,
                    build_dir: remote_dir_path,
                    source_dir: remote_dir_path,
                };
                let mut all_samples = Vec::new();
                let mut version = None;
                for rep in 1..=runs {
                    if let Some(err) = exec::interrupted_error() {
                        return Err(err);
                    }
                    let local_results = if runs == 1 {
                        results.to_path_buf()
                    } else {
                        run::rep_path(results, rep)
                    };
                    let remote_out = if target.output == BenchOutput::File {
                        Some(format!(
                            "{remote_dir}/.temper-out-{}-r{rep}.{}",
                            target.name,
                            target.result_extension()
                        ))
                    } else {
                        None
                    };
                    let out_path = remote_out
                        .as_deref()
                        .map(Path::new)
                        .unwrap_or(remote_dir_path);
                    let inv =
                        run::build_invocation(target, Some(&remote_exe), out_path, &ctx, opts);
                    let text = remote.session.run_bench_command(
                        remote_dir,
                        &target.name,
                        &inv,
                        remote_out.as_deref(),
                    )?;
                    fs::write(&local_results, &text).map_err(|e| Error::io(&local_results, e))?;
                    if target.harness == BenchHarness::GoogleBenchmark
                        && opts.filter.is_some()
                        && text.trim().is_empty()
                    {
                        continue;
                    }
                    let (samples, v) =
                        bench_parse::parse(target.harness, &text, &target.name).map_err(|e| {
                            Error::Environment(format!(
                                "remote benchmark executable {} on {} wrote unreadable results: {e}",
                                target.name,
                                remote.session.host()
                            ))
                        })?;
                    all_samples.extend(samples);
                    version = version.or(v);
                }
                Ok((all_samples, version))
            }
        }
    }

    fn finish_and_env(
        &self,
        noise: &Noise,
        configured_cpu: Option<u32>,
        effective_cpu: Option<u32>,
    ) -> BTreeMap<String, String> {
        let mut env = environment(noise, configured_cpu, effective_cpu);
        if let Self::Remote(remote) = self {
            let after = probe_thermals(&remote.session, effective_cpu);
            for warning in thermal_warnings(&remote.info.thermal, &after) {
                eprintln!("temper bench: warning: {warning}");
            }
            env.extend(remote.info.environment(remote.name, remote.session.host()));
        }
        env
    }
}

fn probe_local_noise_and_cpu(
    runner: &dyn Runner,
    configured_cpu: Option<u32>,
    out: &Path,
) -> Result<(Noise, Option<u32>)> {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let noise = Noise::probe(
        Path::new("/sys/devices/system/cpu"),
        Path::new("/proc/loadavg"),
        cpus,
    );
    for warning in noise.warnings() {
        eprintln!("temper bench: warning: {warning}; results may be noisy");
    }
    let cpu = match configured_cpu {
        Some(c) => match runner.run(&Cmd::new("taskset", out).arg("--version")) {
            Ok(o) if o.success() => Some(c),
            Err(err @ Error::Interrupted(_)) => return Err(err),
            _ => {
                eprintln!("temper bench: warning: taskset not found; runs are not pinned to a CPU");
                None
            }
        },
        None => None,
    };
    Ok((noise, cpu))
}

fn environment(
    noise: &Noise,
    configured_cpu: Option<u32>,
    effective_cpu: Option<u32>,
) -> BTreeMap<String, String> {
    let mut env = report::base_environment();
    env.extend(noise.environment());
    let pinning = match (configured_cpu, effective_cpu) {
        (_, Some(c)) => format!("cpu {c}"),
        (Some(_), None) => "off (taskset not found)".into(),
        (None, None) => "off".into(),
    };
    env.insert("cpu_pinning".into(), pinning);
    env
}
