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
use crate::config::Config;
use crate::error::{Error, Result, Verdict};
use crate::exec::{self, Cmd, Runner};
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::{Probes, Tool};

/// Command-line options for `temper bench`.
pub struct Options<'a> {
    pub base: Option<&'a str>,
    pub head: Option<&'a str>,
    pub filter: Option<&'a str>,
    pub jobs: usize,
}

pub fn run(
    project: &Project,
    config: &Config,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
) -> Result<Verdict> {
    let probes = Probes::run(runner, &project.root, Tool::all())?;
    let out = fs::canonicalize(out).map_err(|e| Error::io(out, e))?;
    match opts.base {
        None => run_head_only(project, config, &probes, &out, runner, opts),
        Some(base_ref) => run_compare(project, config, &probes, &out, runner, opts, base_ref),
    }
}

fn run_head_only(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
) -> Result<Verdict> {
    let (build, executables) = build_and_discover(runner, project, config, probes, out, opts.jobs)?;
    if executables.is_empty() {
        eprintln!(
            "temper bench: no Google Benchmark executables found; list them in bench.targets or link benchmark::benchmark"
        );
    }

    let (noise, cpu) = probe_noise_and_cpu(runner, config, out)?;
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
        let (found, v) = run::run(runner, exe, &results, &build, &run_opts)?;
        samples.extend(found);
        version = version.or(v);
    }
    let benchmarks = bench::summarize(&samples);
    write_report(
        out,
        Verdict::Pass,
        version,
        &noise,
        config.bench.cpu,
        cpu,
        Some(&benchmarks),
        None,
    )?;
    eprintln!(
        "temper bench: {} benchmarks; report in {}",
        benchmarks.len(),
        out.join("bench/report.md").display()
    );
    Ok(Verdict::Pass)
}

fn run_compare(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &dyn Runner,
    opts: &Options<'_>,
    base_ref: &str,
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
                    "temper bench: warning: working tree has uncommitted changes; they are included in the head run"
                );
            }
            None
        }
    };

    let base_proj = Project::find(base_wt.path(), &config.project)?;
    let head_root = head_wt
        .as_ref()
        .map_or(project.root.as_path(), Worktree::path);
    let head_proj = Project::find(head_root, &config.project)?;

    let sides = out.join("sides");
    let (base_out, head_out) = (sides.join("base"), sides.join("head"));
    fs::create_dir_all(&base_out).map_err(|e| Error::io(&base_out, e))?;
    fs::create_dir_all(&head_out).map_err(|e| Error::io(&head_out, e))?;

    let (base_build, base_exes) =
        build_and_discover(runner, &base_proj, config, probes, &base_out, opts.jobs)?;
    let (head_build, head_exes) =
        build_and_discover(runner, &head_proj, config, probes, &head_out, opts.jobs)?;
    if base_exes.is_empty() && head_exes.is_empty() {
        eprintln!(
            "temper bench: no Google Benchmark executables found; list them in bench.targets or link benchmark::benchmark"
        );
    }

    let (noise, cpu) = probe_noise_and_cpu(runner, config, out)?;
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
        if exec::is_interrupted() {
            return Err(Error::Interrupted);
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
                let (found, v) = run::run(runner, exe, &results, build_dir, &run_opts)?;
                sink.extend(found);
                version = version.or(v);
            }
        }
    }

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
        &noise,
        config.bench.cpu,
        cpu,
        None,
        Some(&verdicts),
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
    Ok(verdict)
}

#[allow(clippy::too_many_arguments)]
fn write_report(
    out: &Path,
    verdict: Verdict,
    version: Option<String>,
    noise: &Noise,
    configured_cpu: Option<u32>,
    effective_cpu: Option<u32>,
    benchmarks: Option<&[bench::Benchmark]>,
    comparison: Option<&[compare::BenchVerdict]>,
) -> Result<()> {
    let tools = [ToolInfo {
        name: "google-benchmark".into(),
        version: version.unwrap_or_else(|| "unknown".into()),
    }];
    let env = environment(noise, configured_cpu, effective_cpu);
    Report {
        command: "bench",
        verdict,
        tools: &tools,
        environment: &env,
        findings: &[],
        tool_errors: &[],
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: None,
        benchmarks,
        comparison,
    }
    .write(out, report::step_summary().as_deref())
}

fn build_and_discover(
    runner: &dyn Runner,
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    jobs: usize,
) -> Result<(PathBuf, Vec<PathBuf>)> {
    discover::write_query(&out.join("build").join(Profile::Bench.name()))?;
    let ctx = build::Ctx {
        runner,
        project,
        config: &config.project,
        probes,
        out,
        jobs,
    };
    let build = build::prepare(&ctx, Profile::Bench)?;
    let executables = discover::executables(&build, &config.bench.targets)?;
    Ok((build, executables))
}

fn probe_noise_and_cpu(
    runner: &dyn Runner,
    config: &Config,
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
    let cpu = match config.bench.cpu {
        Some(c) => match runner.run(&Cmd::new("taskset", out).arg("--version")) {
            Ok(o) if o.success() => Some(c),
            Err(Error::Interrupted) => return Err(Error::Interrupted),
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
    let mut env = BTreeMap::from([
        ("os".to_owned(), std::env::consts::OS.to_owned()),
        ("arch".to_owned(), std::env::consts::ARCH.to_owned()),
        ("temper".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ]);
    env.extend(noise.environment());
    let pinning = match (configured_cpu, effective_cpu) {
        (_, Some(c)) => format!("cpu {c}"),
        (Some(_), None) => "off (taskset not found)".into(),
        (None, None) => "off".into(),
    };
    env.insert("cpu_pinning".into(), pinning);
    env
}
