//! Benchmarks: discovers Google Benchmark executables, runs them, and summarizes the repetitions
//! per benchmark (R25, R29, R30).

pub mod compare;
pub mod discover;
pub mod noise;
pub mod parse;
pub mod run;
pub mod stats;
pub mod worktree;

use std::collections::BTreeMap;

use serde_json::{Value, json};

/// Which side of a base-versus-head comparison produced a sample (R26).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Base,
    Head,
}

impl Side {
    pub fn name(self) -> &'static str {
        match self {
            Side::Base => "base",
            Side::Head => "head",
        }
    }
}

/// One repetition of one benchmark.
#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub benchmark: String,
    /// File name of the executable that ran it.
    pub executable: String,
    pub real_time_ns: f64,
}

/// The repetitions of one benchmark, summarized (R29).
#[derive(Debug, Clone, PartialEq)]
pub struct Benchmark {
    pub name: String,
    pub executable: String,
    pub repetitions: usize,
    pub median_ns: f64,
    /// Coefficient of variation: sample standard deviation over mean.
    pub cv: f64,
}

impl Benchmark {
    /// One entry of the `benchmarks` array of `report.json` (R32).
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "executable": self.executable,
            "repetitions": self.repetitions,
            "median_ns": self.median_ns,
            "cv": self.cv,
        })
    }
}

/// One summary per benchmark and executable, sorted by name.
pub fn summarize(samples: &[Sample]) -> Vec<Benchmark> {
    let mut groups: BTreeMap<(&str, &str), Vec<f64>> = BTreeMap::new();
    for s in samples {
        groups
            .entry((&s.benchmark, &s.executable))
            .or_default()
            .push(s.real_time_ns);
    }
    groups
        .into_iter()
        .map(|((name, executable), mut times)| {
            times.sort_by(f64::total_cmp);
            Benchmark {
                name: name.to_owned(),
                executable: executable.to_owned(),
                repetitions: times.len(),
                median_ns: median(&times),
                cv: cv(&times),
            }
        })
        .collect()
}

/// The median of sorted, non-empty `times`.
pub(crate) fn median(times: &[f64]) -> f64 {
    let mid = times.len() / 2;
    if times.len() % 2 == 0 {
        (times[mid - 1] + times[mid]) / 2.0
    } else {
        times[mid]
    }
}

/// Sample standard deviation over mean; 0 for fewer than two samples or a zero mean.
fn cv(times: &[f64]) -> f64 {
    let n = times.len() as f64;
    let mean = times.iter().sum::<f64>() / n;
    if times.len() < 2 || mean == 0.0 {
        return 0.0;
    }
    let variance = times.iter().map(|t| (t - mean).powi(2)).sum::<f64>() / (n - 1.0);
    variance.sqrt() / mean
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(benchmark: &str, real_time_ns: f64) -> Sample {
        Sample {
            benchmark: benchmark.into(),
            executable: "a_bench".into(),
            real_time_ns,
        }
    }

    // R29: median and coefficient of variation per benchmark.
    #[test]
    fn r29_median_and_cv_per_benchmark() {
        let samples = [
            sample("BM_B", 30.0),
            sample("BM_A", 2.0),
            sample("BM_B", 10.0),
            sample("BM_B", 20.0),
            sample("BM_A", 4.0),
        ];
        let got = summarize(&samples);
        assert_eq!(
            got.iter()
                .map(|b| (b.name.as_str(), b.repetitions, b.median_ns))
                .collect::<Vec<_>>(),
            [("BM_A", 2, 3.0), ("BM_B", 3, 20.0)]
        );
        // BM_B: mean 20, sample standard deviation 10.
        assert!((got[1].cv - 0.5).abs() < 1e-12, "{}", got[1].cv);
        assert_eq!(summarize(&[sample("BM_C", 5.0)])[0].cv, 0.0);
        assert_eq!(got[0].json()["median_ns"], 3.0);
    }
}
