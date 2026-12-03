//! Runs one Google Benchmark executable and reads its JSON output (R25, R29, R30).

use std::fs;
use std::path::Path;

use serde_json::Value;

use super::Sample;
use crate::analyzers::failure;
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};

/// How every executable runs.
pub struct Options<'a> {
    pub repetitions: u32,
    /// Passed through as `--benchmark_filter`.
    pub filter: Option<&'a str>,
    /// Pin to this CPU with `taskset -c` (R30).
    pub cpu: Option<u32>,
}

/// The command for `exe`, writing its JSON results to `results`, from `cwd`.
pub fn command(exe: &Path, results: &Path, cwd: &Path, opts: &Options) -> Cmd {
    let mut cmd = match opts.cpu {
        Some(cpu) => Cmd::new("taskset", cwd)
            .args(["-c".to_owned(), cpu.to_string()])
            .arg(exe.to_string_lossy()),
        None => Cmd::new(exe.to_string_lossy(), cwd),
    };
    cmd = cmd.args([
        format!("--benchmark_repetitions={}", opts.repetitions),
        "--benchmark_format=json".into(),
        format!("--benchmark_out={}", results.display()),
        "--benchmark_out_format=json".into(),
    ]);
    if let Some(filter) = opts.filter {
        cmd = cmd.arg(format!("--benchmark_filter={filter}"));
    }
    cmd
}

/// Runs `exe` and returns its samples and the Google Benchmark version. A crash, a non-zero exit
/// or unreadable output is exit 3 and names the executable.
pub fn run(
    runner: &dyn Runner,
    exe: &Path,
    results: &Path,
    cwd: &Path,
    opts: &Options,
) -> Result<(Vec<Sample>, Option<String>)> {
    let name = exe.file_name().map_or_else(
        || exe.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let output = runner.run(&command(exe, results, cwd, opts))?;
    if !output.success() {
        return Err(Error::Environment(format!(
            "benchmark executable {name} failed: {}",
            failure(&output)
        )));
    }
    let text = fs::read_to_string(results).map_err(|e| Error::io(results, e))?;
    // Google Benchmark exits 0 with a 0-byte JSON file when --benchmark_filter matches nothing.
    if opts.filter.is_some() && text.trim().is_empty() {
        return Ok((Vec::new(), None));
    }
    parse(&text, &name).map_err(|e| {
        Error::Environment(format!(
            "benchmark executable {name} wrote unreadable results to {}: {e}",
            results.display()
        ))
    })
}

/// The per-repetition rows of a Google Benchmark JSON document, with `real_time` in
/// nanoseconds; aggregate rows (mean, median, stddev, cv) are left out.
pub fn parse(
    text: &str,
    executable: &str,
) -> std::result::Result<(Vec<Sample>, Option<String>), String> {
    let json: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let rows = json["benchmarks"].as_array().ok_or("no benchmarks array")?;
    let mut samples = Vec::new();
    for row in rows.iter().filter(|r| r["run_type"] == "iteration") {
        let name = row["run_name"].as_str().or(row["name"].as_str());
        let (Some(name), Some(time)) = (name, row["real_time"].as_f64()) else {
            return Err(format!("row without run_name or real_time: {row}"));
        };
        let scale = match row["time_unit"].as_str().unwrap_or("ns") {
            "ns" => 1.0,
            "us" => 1e3,
            "ms" => 1e6,
            "s" => 1e9,
            unit => return Err(format!("unknown time_unit '{unit}'")),
        };
        samples.push(Sample {
            benchmark: name.to_owned(),
            executable: executable.to_owned(),
            real_time_ns: time * scale,
        });
    }
    let version = json["context"]["library_version"]
        .as_str()
        .map(str::to_owned);
    Ok((samples, version))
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
}
