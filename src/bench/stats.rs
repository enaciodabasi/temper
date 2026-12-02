//! Two-sided Mann-Whitney U test using the normal approximation with tie and continuity
//! correction (R27).

/// Result of a two-sided Mann-Whitney U test.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MwuResult {
    /// U statistic for the first sample (`a`).
    pub u: f64,
    /// Standardized z-score (with continuity and tie correction).
    pub z: f64,
    /// Two-sided p-value in `[0.0, 1.0]`.
    pub p_value: f64,
}

/// Computes the two-sided Mann-Whitney U test matching
/// `scipy.stats.mannwhitneyu(a, b, alternative="two-sided", method="asymptotic", use_continuity=True)`.
pub fn mann_whitney_u(a: &[f64], b: &[f64]) -> MwuResult {
    let (n1, n2) = (a.len(), b.len());
    if n1 == 0 || n2 == 0 {
        return MwuResult {
            u: 0.0,
            z: 0.0,
            p_value: 1.0,
        };
    }

    let mut tagged: Vec<(f64, bool)> = Vec::with_capacity(n1 + n2);
    tagged.extend(a.iter().map(|&v| (v, true)));
    tagged.extend(b.iter().map(|&v| (v, false)));
    tagged.sort_by(|x, y| x.0.total_cmp(&y.0));

    let mut r1 = 0.0;
    let mut tie_term = 0.0;
    let mut i = 0;
    while i < tagged.len() {
        let mut j = i + 1;
        while j < tagged.len() && tagged[j].0.total_cmp(&tagged[i].0).is_eq() {
            j += 1;
        }
        let count = (j - i) as f64;
        // 1-based average rank of indices i..j.
        let avg_rank = (i + 1 + j) as f64 / 2.0;
        let in_a = tagged[i..j].iter().filter(|x| x.1).count() as f64;
        r1 += in_a * avg_rank;
        if j - i > 1 {
            tie_term += count * count * count - count;
        }
        i = j;
    }

    let (nf1, nf2) = (n1 as f64, n2 as f64);
    let n = nf1 + nf2;
    let u1 = r1 - nf1 * (nf1 + 1.0) / 2.0;
    let mu = nf1 * nf2 / 2.0;
    let variance = (nf1 * nf2 / 12.0) * ((n + 1.0) - tie_term / (n * (n - 1.0)));
    if variance <= 0.0 {
        return MwuResult {
            u: u1,
            z: 0.0,
            p_value: 1.0,
        };
    }
    let sigma = variance.sqrt();
    let diff = (u1 - mu).abs();
    let z_abs = (diff - 0.5).max(0.0) / sigma;
    let z = if u1 >= mu { z_abs } else { -z_abs };
    let p_value = erfc(z_abs / std::f64::consts::SQRT_2).clamp(0.0, 1.0);
    MwuResult { u: u1, z, p_value }
}

/// Complementary error function `erfc(x)` for `x >= 0` (Abramowitz & Stegun 7.1.26, max error < 1.5e-7).
fn erfc(x: f64) -> f64 {
    let t = 1.0 / (1.0 + 0.327_591_1 * x);
    let poly = t
        * (0.254_829_592
            + t * (-0.284_496_736
                + t * (1.421_413_741 + t * (-1.453_152_027 + t * 1.061_405_429))));
    poly * (-x * x).exp()
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;

    use super::*;

    const REFERENCE: &str = include_str!("../../tests/fixtures/mwu_reference.json");

    #[derive(Deserialize)]
    struct Fixture {
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    struct Case {
        name: String,
        a: Vec<f64>,
        b: Vec<f64>,
        u: f64,
        p: f64,
    }

    // AC3 (R27): matches SciPy mannwhitneyu(method="asymptotic") within 1e-6 on all reference cases.
    #[test]
    fn ac3_r27_matches_scipy_reference() {
        let fixture: Fixture = serde_json::from_str(REFERENCE).unwrap();
        assert!(!fixture.cases.is_empty());
        for case in fixture.cases {
            let got = mann_whitney_u(&case.a, &case.b);
            assert!(
                (got.u - case.u).abs() < 1e-6,
                "{}: u={} want {}",
                case.name,
                got.u,
                case.u
            );
            assert!(
                (got.p_value - case.p).abs() < 1e-6,
                "{}: p={} want {}",
                case.name,
                got.p_value,
                case.p
            );
        }
    }

    #[test]
    fn empty_sample_returns_p_one() {
        assert_eq!(mann_whitney_u(&[], &[1.0, 2.0]).p_value, 1.0);
        assert_eq!(mann_whitney_u(&[1.0], &[]).p_value, 1.0);
    }
}
