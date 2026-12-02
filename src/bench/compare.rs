//! Base-versus-head benchmark comparison, classification, and regression gate (R27, R28, R31).

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::{Sample, median, stats};
use crate::error::Verdict;

/// Minimum samples per side for reliable asymptotic Mann-Whitney U p-values.
pub const MIN_RELIABLE_SAMPLES: usize = 9;

/// Classification of one benchmark in a base-vs-head comparison (R27, R31).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Regression,
    Improvement,
    Unchanged,
    Added,
    Removed,
}

impl Class {
    pub fn as_str(self) -> &'static str {
        match self {
            Class::Regression => "regression",
            Class::Improvement => "improvement",
            Class::Unchanged => "unchanged",
            Class::Added => "added",
            Class::Removed => "removed",
        }
    }
}

/// Per-benchmark comparison outcome (R27, R31).
#[derive(Debug, Clone, PartialEq)]
pub struct BenchVerdict {
    pub benchmark: String,
    pub executable: String,
    pub median_base: Option<f64>,
    pub median_head: Option<f64>,
    pub delta_pct: Option<f64>,
    pub p_value: Option<f64>,
    pub class: Class,
    pub samples_base: usize,
    pub samples_head: usize,
}

impl BenchVerdict {
    /// One entry of the `comparison` array in `report.json` (R32).
    pub fn json(&self) -> Value {
        json!({
            "benchmark": self.benchmark,
            "executable": self.executable,
            "median_base": self.median_base,
            "median_head": self.median_head,
            "delta_pct": self.delta_pct,
            "p_value": self.p_value,
            "class": self.class.as_str(),
            "samples_base": self.samples_base,
            "samples_head": self.samples_head,
        })
    }
}

/// Compares `base` and `head` samples per benchmark, sorted by benchmark name (R27, R31).
pub fn compare(
    base: &[Sample],
    head: &[Sample],
    alpha: f64,
    threshold_pct: f64,
) -> Vec<BenchVerdict> {
    let mut grouped: BTreeMap<&str, (String, Vec<f64>, Vec<f64>)> = BTreeMap::new();
    for s in base {
        let entry = grouped
            .entry(&s.benchmark)
            .or_insert_with(|| (s.executable.clone(), Vec::new(), Vec::new()));
        entry.1.push(s.real_time_ns);
    }
    for s in head {
        let entry = grouped
            .entry(&s.benchmark)
            .or_insert_with(|| (s.executable.clone(), Vec::new(), Vec::new()));
        entry.2.push(s.real_time_ns);
    }

    grouped
        .into_iter()
        .map(|(name, (executable, mut b, mut h))| {
            b.sort_by(f64::total_cmp);
            h.sort_by(f64::total_cmp);
            let (samples_base, samples_head) = (b.len(), h.len());
            match (b.is_empty(), h.is_empty()) {
                (true, false) => BenchVerdict {
                    benchmark: name.to_owned(),
                    executable,
                    median_base: None,
                    median_head: Some(median(&h)),
                    delta_pct: None,
                    p_value: None,
                    class: Class::Added,
                    samples_base,
                    samples_head,
                },
                (false, true) => BenchVerdict {
                    benchmark: name.to_owned(),
                    executable,
                    median_base: Some(median(&b)),
                    median_head: None,
                    delta_pct: None,
                    p_value: None,
                    class: Class::Removed,
                    samples_base,
                    samples_head,
                },
                (false, false) => {
                    let mb = median(&b);
                    let mh = median(&h);
                    let delta_pct = if mb > 0.0 {
                        (mh - mb) / mb * 100.0
                    } else {
                        0.0
                    };
                    let p_value = stats::mann_whitney_u(&b, &h).p_value;
                    let class = classify(p_value, delta_pct, alpha, threshold_pct);
                    BenchVerdict {
                        benchmark: name.to_owned(),
                        executable,
                        median_base: Some(mb),
                        median_head: Some(mh),
                        delta_pct: Some(delta_pct),
                        p_value: Some(p_value),
                        class,
                        samples_base,
                        samples_head,
                    }
                }
                (true, true) => unreachable!("grouped entry always has at least one sample"),
            }
        })
        .collect()
}

fn classify(p_value: f64, delta_pct: f64, alpha: f64, threshold_pct: f64) -> Class {
    if p_value < alpha && delta_pct > threshold_pct {
        Class::Regression
    } else if p_value < alpha && delta_pct < -threshold_pct {
        Class::Improvement
    } else {
        Class::Unchanged
    }
}

/// Fails the gate if and only if any benchmark is classified as a regression (R28, R31).
pub fn gate(verdicts: &[BenchVerdict]) -> Verdict {
    if verdicts.iter().any(|v| v.class == Class::Regression) {
        Verdict::GateFailed
    } else {
        Verdict::Pass
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn samples(name: &str, times: &[f64]) -> Vec<Sample> {
        times
            .iter()
            .map(|&real_time_ns| Sample {
                benchmark: name.into(),
                executable: "sum_bench".into(),
                real_time_ns,
            })
            .collect()
    }

    // AC3 (R27), AC4 (R28), AC5 (R31): classification thresholds, added/removed, and gate.
    #[test]
    fn ac3_ac4_ac5_classification_and_gate() {
        let mut base = Vec::new();
        let mut head = Vec::new();
        // Regression: +50%, p << 0.05
        base.extend(samples("BM_Regress", &[100.0; 10]));
        head.extend(samples("BM_Regress", &[150.0; 10]));
        // Improvement: -40%, p << 0.05
        base.extend(samples("BM_Improve", &[100.0; 10]));
        head.extend(samples("BM_Improve", &[60.0; 10]));
        // Small shift (+2%, below 5% threshold) -> Unchanged even though p << 0.05
        base.extend(samples("BM_SmallShift", &[100.0; 10]));
        head.extend(samples("BM_SmallShift", &[102.0; 10]));
        // Added & Removed
        head.extend(samples("BM_Added", &[50.0; 5]));
        base.extend(samples("BM_Removed", &[80.0; 5]));

        let verdicts = compare(&base, &head, 0.05, 5.0);
        let class_of = |name: &str| verdicts.iter().find(|v| v.benchmark == name).unwrap().class;
        assert_eq!(class_of("BM_Regress"), Class::Regression);
        assert_eq!(class_of("BM_Improve"), Class::Improvement);
        assert_eq!(class_of("BM_SmallShift"), Class::Unchanged);
        assert_eq!(class_of("BM_Added"), Class::Added);
        assert_eq!(class_of("BM_Removed"), Class::Removed);
        assert_eq!(gate(&verdicts), Verdict::GateFailed);

        // Without the regression, added/removed/improvement/unchanged pass the gate.
        let no_regress: Vec<_> = verdicts
            .into_iter()
            .filter(|v| v.benchmark != "BM_Regress")
            .collect();
        assert_eq!(gate(&no_regress), Verdict::Pass);
    }
}
