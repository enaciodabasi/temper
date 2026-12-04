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
use crate::bench::{self, Sample, Side, discover, run};
use crate::build::{self, Profile};
use crate::config::{Config, ProjectConfig, RemoteConfig};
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
    let eff_project = effective_project(config, remote);
    fs::create_dir_all(build_out).map_err(|e| Error::io(build_out, e))?;

    let (build, executables) = build_and_discover(
        runner,
        project,
        &eff_project,
        config,
        probes,
        build_out,
        opts.jobs,
    )?;
    if executables.is_empty() {
        eprintln!(
            "temper bench: no Google Benchmark executables found; list them in bench.targets or link benchmark::benchmark"
        );
    }

    let configured_cpu = configured_cpu(config, remote);
    let (mut executor, noise, cpu) = Executor::prepare(runner, configured_cpu, remote, out)?;
    executor.stage_side("head", &project.root, &build, &executables)?;

    let run_opts = run::Options {
        repetitions: config.bench.repetitions.get(),
        filter: opts.filter,
        cpu,
    };
    let logs = out.join("logs").join("bench");
    fs::create_dir_all(&logs).map_err(|e| Error::io(&logs, e))?;
    let (mut samples, mut version) = (Vec::new(), None);
    for exe in &executables {
        let name = exe.file_name().unwrap_or(exe.as_os_str()).to_string_lossy();
        let results = logs.join(format!("{name}.json"));
        let (found, v) = executor.run_executable("head", exe, &results, &build, &run_opts)?;
        samples.extend(found);
        version = version.or(v);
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
        version,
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

    let (base_build, base_exes) = build_and_discover(
        runner,
        &base_proj,
        &eff_project,
        config,
        probes,
        &base_out,
        opts.jobs,
    )?;
    let (head_build, head_exes) = build_and_discover(
        runner,
        &head_proj,
        &eff_project,
        config,
        probes,
        &head_out,
        opts.jobs,
    )?;
    if base_exes.is_empty() && head_exes.is_empty() {
        eprintln!(
            "temper bench: no Google Benchmark executables found; list them in bench.targets or link benchmark::benchmark"
        );
    }

    let configured_cpu = configured_cpu(config, remote);
    let (mut executor, noise, cpu) = Executor::prepare(runner, configured_cpu, remote, out)?;
    executor.stage_side("base", base_wt.path(), &base_build, &base_exes)?;
    executor.stage_side("head", head_root, &head_build, &head_exes)?;

    let run_opts = run::Options {
        repetitions: config.bench.repetitions.get(),
        filter: opts.filter,
        cpu,
    };
    let logs = out.join("logs").join("bench");
    fs::create_dir_all(&logs).map_err(|e| Error::io(&logs, e))?;

    let (mut base_samples, mut head_samples) = (Vec::<Sample>::new(), Vec::<Sample>::new());
    let mut version = None;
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
            let (build_dir, exes, sink) = match side {
                Side::Base => (&base_build, &base_exes, &mut base_samples),
                Side::Head => (&head_build, &head_exes, &mut head_samples),
            };
            for exe in exes {
                let name = exe.file_name().unwrap_or(exe.as_os_str()).to_string_lossy();
                let results = logs.join(format!("{}-{name}-r{round}.json", side.name()));
                let (found, v) =
                    executor.run_executable(side.name(), exe, &results, build_dir, &run_opts)?;
                sink.extend(found);
                version = version.or(v);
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
        version,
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
    version: Option<String>,
    env: &BTreeMap<String, String>,
    benchmarks: Option<&[bench::Benchmark]>,
    comparison: Option<&[compare::BenchVerdict]>,
    step_summary: Option<&Path>,
) -> Result<()> {
    let tools = [ToolInfo {
        name: "google-benchmark".into(),
        version: version.unwrap_or_else(|| "unknown".into()),
    }];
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

fn build_and_discover(
    runner: &dyn Runner,
    project: &Project,
    project_cfg: &ProjectConfig,
    config: &Config,
    probes: &Probes,
    out: &Path,
    jobs: usize,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    discover::write_query(&out.join("build").join(Profile::Bench.name()))?;
    let ctx = build::Ctx {
        runner,
        project,
        config: project_cfg,
        probes,
        out,
        jobs,
    };
    let build = build::prepare(&ctx, Profile::Bench)?;
    let executables = discover::executables(&build, &config.bench.targets)?;
    Ok((build, executables))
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
        executables: &[PathBuf],
    ) -> Result<()> {
        let Self::Remote(remote) = self else {
            return Ok(());
        };
        if executables.is_empty() {
            return Ok(());
        }
        let mut paths: Vec<PathBuf> = executables.to_vec();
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

    fn run_executable(
        &self,
        side_key: &str,
        exe: &Path,
        results: &Path,
        build_dir: &Path,
        opts: &run::Options<'_>,
    ) -> Result<(Vec<Sample>, Option<String>)> {
        match self {
            Self::Local { runner } => run::run(*runner, exe, results, build_dir, opts),
            Self::Remote(remote) => {
                let exe_name = exe.file_name().map_or_else(
                    || exe.display().to_string(),
                    |n| n.to_string_lossy().into_owned(),
                );
                let remote_dir = remote.staged_dirs.get(side_key).ok_or_else(|| {
                    Error::Environment(format!("remote staging directory missing for {side_key}"))
                })?;
                let text = remote.session.run_bench(remote_dir, &exe_name, opts)?;
                fs::write(results, &text).map_err(|e| Error::io(results, e))?;
                if opts.filter.is_some() && text.trim().is_empty() {
                    return Ok((Vec::new(), None));
                }
                run::parse(&text, &exe_name).map_err(|e| {
                    Error::Environment(format!(
                        "remote benchmark executable {exe_name} on {} wrote unreadable results: {e}",
                        remote.session.host()
                    ))
                })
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
