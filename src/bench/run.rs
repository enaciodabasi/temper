//! Runs benchmark executables or external commands across supported harnesses
//! (Google Benchmark, Catch2, nanobench, custom) and parses their output (R25, R29, R30).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use super::{Sample, parse as bench_parse};
use crate::analyzers::failure;
use crate::config::{BenchHarness, BenchOutput, RepeatMode};
use crate::error::{Error, Result};
use crate::exec::{self, Cmd, Runner};

/// How every benchmark runs.
pub struct Options<'a> {
    pub repetitions: u32,
    /// Passed through to the harness filter mechanism.
    pub filter: Option<&'a str>,
    /// Pin to this CPU with `taskset -c` (R30).
    pub cpu: Option<u32>,
}

/// What to execute for one benchmark target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Executable {
    /// A CMake-built executable (staged onto remotes when `--remote` is used).
    Binary(PathBuf),
    /// An external command/script (`program` + base `args`), local-only.
    Command(Vec<String>),
}

/// Resolved per-target invocation parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Display/log name (used for `Sample.executable` and log file names).
    pub name: String,
    pub executable: Executable,
    pub harness: BenchHarness,
    pub args: Vec<String>,
    pub filter_args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub output: BenchOutput,
    pub repeat: RepeatMode,
}

impl Target {
    /// Convenience constructor for a standard Google Benchmark executable.
    pub fn google_benchmark(exe: PathBuf) -> Self {
        let name = exe.file_name().map_or_else(
            || exe.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        Self {
            name,
            executable: Executable::Binary(exe),
            harness: BenchHarness::GoogleBenchmark,
            args: Vec::new(),
            filter_args: Vec::new(),
            env: BTreeMap::new(),
            output: BenchOutput::File,
            repeat: RepeatMode::Internal,
        }
    }

    pub fn result_extension(&self) -> &'static str {
        match self.harness {
            BenchHarness::Catch2 => "xml",
            BenchHarness::GoogleBenchmark | BenchHarness::Nanobench | BenchHarness::Custom => {
                "json"
            }
        }
    }
}

/// Directories used for placeholder expansion and `TEMPER_*` environment variables.
pub struct Context<'a> {
    pub cwd: &'a Path,
    pub build_dir: &'a Path,
    pub source_dir: &'a Path,
}

/// Rendered argv + env for a single invocation (shared by local and remote execution).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invocation {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Builds the invocation (program, args, env) for one execution of `target`.
pub fn build_invocation(
    target: &Target,
    program_override: Option<&str>,
    results: &Path,
    ctx: &Context<'_>,
    opts: &Options<'_>,
) -> Invocation {
    let per_run_reps = match target.repeat {
        RepeatMode::Internal => opts.repetitions,
        RepeatMode::External => 1,
    };
    let reps_str = per_run_reps.to_string();
    let out_str = results.to_string_lossy();
    let build_str = ctx.build_dir.to_string_lossy();
    let source_str = ctx.source_dir.to_string_lossy();
    let expand = |s: &str| {
        let mut v = s
            .replace("{repetitions}", &reps_str)
            .replace("{out}", &out_str)
            .replace("{build_dir}", &build_str)
            .replace("{source_dir}", &source_str);
        if let Some(filter) = opts.filter {
            v = v.replace("{filter}", filter);
        }
        v
    };

    let (base_prog, base_args): (String, Vec<String>) = match (&target.executable, program_override)
    {
        (_, Some(prog)) => (prog.to_owned(), Vec::new()),
        (Executable::Binary(path), None) => (path.to_string_lossy().into_owned(), Vec::new()),
        (Executable::Command(argv), None) => {
            let prog = argv.first().map(|s| expand(s)).unwrap_or_default();
            let rest = argv.iter().skip(1).map(|s| expand(s)).collect();
            (prog, rest)
        }
    };

    let mut args = Vec::new();
    let program = match opts.cpu {
        Some(cpu) => {
            args.push("-c".into());
            args.push(cpu.to_string());
            args.push(base_prog);
            "taskset".into()
        }
        None => base_prog,
    };
    args.extend(base_args);

    match target.harness {
        BenchHarness::GoogleBenchmark => {
            args.push(format!("--benchmark_repetitions={per_run_reps}"));
            args.push("--benchmark_format=json".into());
            if target.output == BenchOutput::File {
                args.push(format!("--benchmark_out={out_str}"));
                args.push("--benchmark_out_format=json".into());
            }
            if let Some(filter) = opts.filter {
                if target.filter_args.is_empty() {
                    args.push(format!("--benchmark_filter={filter}"));
                }
            }
        }
        BenchHarness::Catch2 => {
            args.push("--reporter".into());
            args.push("xml".into());
            if target.output == BenchOutput::File {
                args.push("--out".into());
                args.push(out_str.as_ref().to_owned());
            }
            if let Some(filter) = opts.filter {
                if target.filter_args.is_empty() {
                    args.push(filter.to_owned());
                }
            }
        }
        BenchHarness::Nanobench | BenchHarness::Custom => {}
    }

    for arg in &target.args {
        args.push(expand(arg));
    }
    if opts.filter.is_some() {
        for arg in &target.filter_args {
            args.push(expand(arg));
        }
    }

    let mut env_map = BTreeMap::new();
    env_map.insert("TEMPER_REPETITIONS".into(), reps_str.clone());
    env_map.insert("TEMPER_BUILD_DIR".into(), build_str.as_ref().to_owned());
    env_map.insert("TEMPER_SOURCE_DIR".into(), source_str.as_ref().to_owned());
    if target.output == BenchOutput::File {
        env_map.insert("TEMPER_OUT".into(), results.to_string_lossy().into_owned());
    }
    if let Some(filter) = opts.filter {
        env_map.insert("TEMPER_FILTER".into(), filter.to_owned());
    }
    for (k, v) in &target.env {
        env_map.insert(k.clone(), expand(v));
    }

    Invocation {
        program,
        args,
        env: env_map.into_iter().collect(),
    }
}

/// Builds a local [`Cmd`] for one execution of `target`.
pub fn target_command(
    target: &Target,
    results: &Path,
    ctx: &Context<'_>,
    opts: &Options<'_>,
) -> Cmd {
    let inv = build_invocation(target, None, results, ctx, opts);
    let mut cmd = Cmd::new(inv.program, ctx.cwd).args(inv.args);
    for (k, v) in inv.env {
        cmd = cmd.env(k, v);
    }
    cmd
}

/// The Google Benchmark command for `exe`, writing its JSON results to `results`, from `cwd`.
pub fn command(exe: &Path, results: &Path, cwd: &Path, opts: &Options) -> Cmd {
    let target = Target::google_benchmark(exe.to_path_buf());
    let ctx = Context {
        cwd,
        build_dir: cwd,
        source_dir: cwd,
    };
    target_command(&target, results, &ctx, opts)
}

/// Runs `target` locally (once for `Internal`, or `opts.repetitions` times for `External`)
/// and returns its parsed samples and optional harness version.
pub fn run_target(
    runner: &dyn Runner,
    target: &Target,
    results: &Path,
    ctx: &Context<'_>,
    opts: &Options<'_>,
) -> Result<(Vec<Sample>, Option<String>)> {
    let runs = match target.repeat {
        RepeatMode::Internal => 1,
        RepeatMode::External => opts.repetitions,
    };
    let mut all_samples = Vec::new();
    let mut version = None;
    for rep in 1..=runs {
        if let Some(err) = exec::interrupted_error() {
            return Err(err);
        }
        let rep_results = if runs == 1 {
            results.to_path_buf()
        } else {
            rep_path(results, rep)
        };
        let cmd = target_command(target, &rep_results, ctx, opts);
        let output = runner.run(&cmd)?;
        if !output.success() {
            return Err(Error::Environment(format!(
                "benchmark executable {} failed: {}",
                target.name,
                failure(&output)
            )));
        }
        let text = match target.output {
            BenchOutput::File => {
                fs::read_to_string(&rep_results).map_err(|e| Error::io(&rep_results, e))?
            }
            BenchOutput::Stdout => {
                let text = String::from_utf8_lossy(&output.stdout).into_owned();
                fs::write(&rep_results, &text).map_err(|e| Error::io(&rep_results, e))?;
                text
            }
        };
        // Google Benchmark exits 0 with a 0-byte JSON file when --benchmark_filter matches nothing.
        if target.harness == BenchHarness::GoogleBenchmark
            && opts.filter.is_some()
            && text.trim().is_empty()
        {
            continue;
        }
        let (samples, v) =
            bench_parse::parse(target.harness, &text, &target.name).map_err(|e| {
                Error::Environment(format!(
                    "benchmark executable {} wrote unreadable results to {}: {e}",
                    target.name,
                    rep_results.display()
                ))
            })?;
        all_samples.extend(samples);
        version = version.or(v);
    }
    Ok((all_samples, version))
}

/// Runs a Google Benchmark `exe` and returns its samples and library version.
pub fn run(
    runner: &dyn Runner,
    exe: &Path,
    results: &Path,
    cwd: &Path,
    opts: &Options,
) -> Result<(Vec<Sample>, Option<String>)> {
    let target = Target::google_benchmark(exe.to_path_buf());
    let ctx = Context {
        cwd,
        build_dir: cwd,
        source_dir: cwd,
    };
    run_target(runner, &target, results, &ctx, opts)
}

/// Parses Google Benchmark JSON (re-exported for callers/tests).
pub fn parse(
    text: &str,
    executable: &str,
) -> std::result::Result<(Vec<Sample>, Option<String>), String> {
    bench_parse::parse_google_benchmark(text, executable)
}

/// Inserts `-rep<N>` before the extension of `path` (e.g. `foo.xml` -> `foo-rep1.xml`).
pub fn rep_path(path: &Path, rep: u32) -> PathBuf {
    let stem = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()))
        .unwrap_or_default();
    path.with_file_name(format!("{stem}-rep{rep}{ext}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output};
    use std::path::PathBuf;

    const RESULTS: &str = include_str!("../../tests/fixtures/bench/sum_bench.json");

    // R25: only repetition rows count, normalized to nanoseconds.
    #[test]
    fn r25_parses_repetitions_only() {
        let (samples, version) = parse(RESULTS, "sum_bench").unwrap();
        assert_eq!(version.as_deref(), Some("v1.10.0"));
        assert_eq!(samples.len(), 9);
        let names: std::collections::BTreeSet<_> =
            samples.iter().map(|s| s.benchmark.as_str()).collect();
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["BM_Copy", "BM_Sum/4096", "BM_Sum/64"]
        );
        let micro = r#"{"benchmarks": [{"run_name": "X", "run_type": "iteration", "real_time": 2.5, "time_unit": "us"}]}"#;
        assert_eq!(parse(micro, "x").unwrap().0[0].real_time_ns, 2500.0);
        assert!(parse("{", "x").is_err());
        assert!(parse(r#"{"benchmarks": [{"run_type": "iteration"}]}"#, "x").is_err());
    }

    // R25, R30: repetitions, JSON output, filter and pinning reach the command line.
    #[test]
    fn r25_r30_command_line() {
        let opts = Options {
            repetitions: 4,
            filter: Some("BM_Sum"),
            cpu: Some(2),
        };
        let cmd = command(
            Path::new("/b/x_bench"),
            Path::new("/o/x.json"),
            Path::new("/b"),
            &opts,
        );
        assert_eq!(cmd.program, "taskset");
        assert_eq!(
            cmd.args,
            [
                "-c",
                "2",
                "/b/x_bench",
                "--benchmark_repetitions=4",
                "--benchmark_format=json",
                "--benchmark_out=/o/x.json",
                "--benchmark_out_format=json",
                "--benchmark_filter=BM_Sum",
            ]
        );
        let plain = Options {
            repetitions: 1,
            filter: None,
            cpu: None,
        };
        assert_eq!(
            command(
                Path::new("/b/x_bench"),
                Path::new("/o/x.json"),
                Path::new("/b"),
                &plain
            )
            .program,
            "/b/x_bench"
        );
    }

    // Design, error handling: a failing executable or unreadable output is exit 3, naming it.
    #[test]
    fn failures_name_the_executable() {
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join("r.json");
        let opts = Options {
            repetitions: 1,
            filter: None,
            cpu: None,
        };
        let exe = PathBuf::from("/b/crash_bench");
        let crashed = FakeRunner::new([Ok(Output {
            status: None,
            ..Output::default()
        })]);
        let err = run(&crashed, &exe, &results, dir.path(), &opts).unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err.to_string().contains("crash_bench"), "{err}");

        fs::write(&results, "not json").unwrap();
        let ok = FakeRunner::new([Ok(Output {
            status: Some(0),
            ..Output::default()
        })]);
        let err = run(&ok, &exe, &results, dir.path(), &opts).unwrap_err();
        assert!(
            err.to_string().contains("crash_bench wrote unreadable"),
            "{err}"
        );

        // 0-match --filter writes an empty file and succeeds with zero samples.
        fs::write(&results, "").unwrap();
        let filtered = Options {
            repetitions: 1,
            filter: Some("BM_Missing"),
            cpu: None,
        };
        let ok = FakeRunner::new([Ok(Output {
            status: Some(0),
            ..Output::default()
        })]);
        assert_eq!(
            run(&ok, &exe, &results, dir.path(), &filtered).unwrap(),
            (Vec::new(), None)
        );
    }

    #[test]
    fn build_invocation_expands_templates_filter_args_and_env() {
        let mut env = BTreeMap::new();
        env.insert("EXTRA".into(), "{build_dir}/data".into());
        let target = Target {
            name: "my_custom".into(),
            executable: Executable::Command(vec!["python3".into(), "{source_dir}/bench.py".into()]),
            harness: BenchHarness::Custom,
            args: vec![
                "--reps".into(),
                "{repetitions}".into(),
                "--out".into(),
                "{out}".into(),
            ],
            filter_args: vec!["--filter".into(), "{filter}".into()],
            env,
            output: BenchOutput::File,
            repeat: RepeatMode::Internal,
        };
        let ctx = Context {
            cwd: Path::new("/src"),
            build_dir: Path::new("/build"),
            source_dir: Path::new("/src"),
        };
        let opts = Options {
            repetitions: 5,
            filter: Some("parse"),
            cpu: None,
        };
        let inv = build_invocation(&target, None, Path::new("/out/r.json"), &ctx, &opts);
        assert_eq!(inv.program, "python3");
        assert_eq!(
            inv.args,
            [
                "/src/bench.py",
                "--reps",
                "5",
                "--out",
                "/out/r.json",
                "--filter",
                "parse",
            ]
        );
        let env_map: BTreeMap<_, _> = inv.env.into_iter().collect();
        assert_eq!(env_map["TEMPER_REPETITIONS"], "5");
        assert_eq!(env_map["TEMPER_FILTER"], "parse");
        assert_eq!(env_map["TEMPER_OUT"], "/out/r.json");
        assert_eq!(env_map["TEMPER_BUILD_DIR"], "/build");
        assert_eq!(env_map["TEMPER_SOURCE_DIR"], "/src");
        assert_eq!(env_map["EXTRA"], "/build/data");

        // Without filter, filter_args are omitted and TEMPER_FILTER is absent.
        let no_filter = Options {
            repetitions: 5,
            filter: None,
            cpu: None,
        };
        let inv2 = build_invocation(&target, None, Path::new("/out/r.json"), &ctx, &no_filter);
        assert!(!inv2.args.iter().any(|a| a == "--filter"));
        assert!(!inv2.env.iter().any(|(k, _)| k == "TEMPER_FILTER"));
    }

    #[test]
    fn run_target_external_repeat_collects_samples_across_runs() {
        let dir = tempfile::tempdir().unwrap();
        let results = dir.path().join("custom.json");
        let target = Target {
            name: "ext_bench".into(),
            executable: Executable::Command(vec!["fake".into()]),
            harness: BenchHarness::Custom,
            args: Vec::new(),
            filter_args: Vec::new(),
            env: BTreeMap::new(),
            output: BenchOutput::Stdout,
            repeat: RepeatMode::External,
        };
        let runner = FakeRunner::new([
            Ok(Output {
                status: Some(0),
                stdout: br#"[{"name":"op","time_ns":100.0}]"#.to_vec(),
                ..Output::default()
            }),
            Ok(Output {
                status: Some(0),
                stdout: br#"[{"name":"op","time_ns":110.0}]"#.to_vec(),
                ..Output::default()
            }),
            Ok(Output {
                status: Some(0),
                stdout: br#"[{"name":"op","time_ns":105.0}]"#.to_vec(),
                ..Output::default()
            }),
        ]);
        let ctx = Context {
            cwd: dir.path(),
            build_dir: dir.path(),
            source_dir: dir.path(),
        };
        let opts = Options {
            repetitions: 3,
            filter: None,
            cpu: None,
        };
        let (samples, version) = run_target(&runner, &target, &results, &ctx, &opts).unwrap();
        assert_eq!(version, None);
        assert_eq!(samples.len(), 3);
        assert_eq!(runner.calls().len(), 3);
        assert!(dir.path().join("custom-rep1.json").is_file());
        assert!(dir.path().join("custom-rep3.json").is_file());
    }
}
