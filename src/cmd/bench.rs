//! `temper bench` without `--base`: builds the `bench` profile, runs its Google Benchmark
//! executables, and reports median and CV per benchmark with no gate (R25, R29, R30, R32, R33).

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::time::SystemTime;

use crate::bench::noise::Noise;
use crate::bench::{self, discover, run};
use crate::build::{self, Profile};
use crate::config::Config;
use crate::error::{Error, Result, Verdict};
use crate::exec::{Cmd, Runner};
use crate::project::Project;
use crate::report::{self, Report};
use crate::sarif::ToolInfo;
use crate::toolchain::{Probes, Tool};

pub fn run(
    project: &Project,
    config: &Config,
    out: &Path,
    runner: &dyn Runner,
    filter: Option<&str>,
    jobs: usize,
) -> Result<Verdict> {
    let probes = Probes::run(runner, &project.root, Tool::all())?;
    let out = fs::canonicalize(out).map_err(|e| Error::io(out, e))?;
    discover::write_query(&out.join("build").join(Profile::Bench.name()))?;
    let ctx = build::Ctx {
        runner,
        project,
        config: &config.project,
        probes: &probes,
        out: &out,
        jobs,
    };
    let build = build::prepare(&ctx, Profile::Bench)?;
    let executables = discover::executables(&build, &config.bench.targets)?;
    if executables.is_empty() {
        eprintln!(
            "temper bench: no Google Benchmark executables found; list them in bench.targets or link benchmark::benchmark"
        );
    }

    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let noise = Noise::probe(
        Path::new("/sys/devices/system/cpu"),
        Path::new("/proc/loadavg"),
        cpus,
    );
    for warning in noise.warnings() {
        eprintln!("temper bench: warning: {warning}; results may be noisy");
    }
    let cpu = config.bench.cpu.filter(|_| {
        let found = runner
            .run(&Cmd::new("taskset", &out).arg("--version"))
            .is_ok_and(|o| o.success());
        if !found {
            eprintln!("temper bench: warning: taskset not found; runs are not pinned to a CPU");
        }
        found
    });

    let opts = run::Options {
        repetitions: config.bench.repetitions.get(),
        filter,
        cpu,
    };
    let logs = out.join("logs").join("bench");
    fs::create_dir_all(&logs).map_err(|e| Error::io(&logs, e))?;
    let (mut samples, mut version) = (Vec::new(), None);
    for exe in &executables {
        let name = exe.file_name().unwrap_or(exe.as_os_str()).to_string_lossy();
        let results = logs.join(format!("{name}.json"));
        let (found, v) = run::run(runner, exe, &results, &build, &opts)?;
        samples.extend(found);
        version = version.or(v);
    }
    let benchmarks = bench::summarize(&samples);

    let tools = [ToolInfo {
        name: "google-benchmark".into(),
        version: version.unwrap_or_else(|| "unknown".into()),
    }];
    let mut environment = BTreeMap::from([
        ("os".to_owned(), std::env::consts::OS.to_owned()),
        ("arch".to_owned(), std::env::consts::ARCH.to_owned()),
        ("temper".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ]);
    environment.extend(noise.environment());
    let pinning = match (config.bench.cpu, cpu) {
        (_, Some(c)) => format!("cpu {c}"),
        (Some(_), None) => "off (taskset not found)".into(),
        (None, None) => "off".into(),
    };
    environment.insert("cpu_pinning".into(), pinning);
    let report = Report {
        command: "bench",
        verdict: Verdict::Pass,
        tools: &tools,
        environment: &environment,
        findings: &[],
        tool_errors: &[],
        generated_at: &report::timestamp(SystemTime::now()),
        coverage: None,
        benchmarks: Some(&benchmarks),
    };
    report.write(&out, report::step_summary().as_deref())?;
    eprintln!(
        "temper bench: {} benchmarks; report in {}",
        benchmarks.len(),
        out.join("bench/report.md").display()
    );
    Ok(Verdict::Pass)
}
