//! Runtime heap memory & allocation profiling via Valgrind DHAT (`--tool=dhat`), with
//! head-only absolute caps and `--base` regression gating.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::time::Duration;

use regex::Regex;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::analyzers::failure;
use crate::config::MemConfig;
use crate::dynamic::valgrind::parse_ctest_json;
use crate::error::{Error, Result, Verdict};
use crate::exec::{Cmd, Runner};

/// One aggregated allocation site from DHAT's `pps` + `ftbl`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllocSite {
    pub location: String,
    pub peak_bytes: u64,
    pub total_bytes: u64,
    pub total_blocks: u64,
    pub end_bytes: u64,
}

impl AllocSite {
    pub fn json(&self) -> Value {
        json!({
            "location": self.location,
            "peak_bytes": self.peak_bytes,
            "total_bytes": self.total_bytes,
            "total_blocks": self.total_blocks,
            "end_bytes": self.end_bytes,
        })
    }
}

/// Heap memory summary for a single CTest test case.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestMem {
    pub name: String,
    /// Heap bytes live at global peak (`At t-gmax`).
    pub peak_bytes: u64,
    /// Heap blocks live at global peak (`At t-gmax`).
    pub peak_blocks: u64,
    /// Cumulative bytes allocated over the lifetime of the test (`Total`).
    pub total_bytes: u64,
    /// Cumulative allocation count over the lifetime of the test (`Total`).
    pub total_blocks: u64,
    /// Heap bytes still live at process exit (`At t-end`).
    pub end_bytes: u64,
    /// Heap blocks still live at process exit (`At t-end`).
    pub end_blocks: u64,
    pub top_sites: Vec<AllocSite>,
    pub gate_reasons: Vec<String>,
}

impl TestMem {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "peak_bytes": self.peak_bytes,
            "peak_blocks": self.peak_blocks,
            "total_bytes": self.total_bytes,
            "total_blocks": self.total_blocks,
            "end_bytes": self.end_bytes,
            "end_blocks": self.end_blocks,
            "top_sites": self.top_sites.iter().map(AllocSite::json).collect::<Vec<_>>(),
            "gate_reasons": self.gate_reasons,
        })
    }
}

/// Aggregated memory profile across all profiled CTest test cases.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemProfile {
    pub tests: Vec<TestMem>,
    pub max_peak_bytes: u64,
    pub total_allocated_bytes: u64,
    pub total_allocs: u64,
    pub gate_reasons: Vec<String>,
}

impl MemProfile {
    pub fn from_tests(tests: Vec<TestMem>) -> Self {
        let max_peak_bytes = tests.iter().map(|t| t.peak_bytes).max().unwrap_or(0);
        let total_allocated_bytes = tests.iter().map(|t| t.total_bytes).sum();
        let total_allocs = tests.iter().map(|t| t.total_blocks).sum();
        Self {
            tests,
            max_peak_bytes,
            total_allocated_bytes,
            total_allocs,
            gate_reasons: Vec::new(),
        }
    }

    pub fn json(&self) -> Value {
        json!({
            "test_count": self.tests.len(),
            "max_peak_bytes": self.max_peak_bytes,
            "total_allocated_bytes": self.total_allocated_bytes,
            "total_allocs": self.total_allocs,
            "tests": self.tests.iter().map(TestMem::json).collect::<Vec<_>>(),
            "gate_reasons": self.gate_reasons,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemStatus {
    Pass,
    Regression,
    Improvement,
    New,
    Removed,
}

impl MemStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MemStatus::Pass => "pass",
            MemStatus::Regression => "regression",
            MemStatus::Improvement => "improvement",
            MemStatus::New => "new",
            MemStatus::Removed => "removed",
        }
    }
}

/// Per-test memory delta between `--base` and head.
#[derive(Debug, Clone, PartialEq)]
pub struct TestDelta {
    pub name: String,
    pub base_peak_bytes: Option<u64>,
    pub head_peak_bytes: Option<u64>,
    pub peak_delta_bytes: i64,
    pub peak_delta_pct: Option<f64>,
    pub base_total_bytes: Option<u64>,
    pub head_total_bytes: Option<u64>,
    pub total_delta_bytes: i64,
    pub total_delta_pct: Option<f64>,
    pub base_total_blocks: Option<u64>,
    pub head_total_blocks: Option<u64>,
    pub allocs_delta: i64,
    pub allocs_delta_pct: Option<f64>,
    pub base_end_bytes: Option<u64>,
    pub head_end_bytes: Option<u64>,
    pub status: MemStatus,
    pub gate_reasons: Vec<String>,
}

impl TestDelta {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "base_peak_bytes": self.base_peak_bytes,
            "head_peak_bytes": self.head_peak_bytes,
            "peak_delta_bytes": self.peak_delta_bytes,
            "peak_delta_pct": self.peak_delta_pct,
            "base_total_bytes": self.base_total_bytes,
            "head_total_bytes": self.head_total_bytes,
            "total_delta_bytes": self.total_delta_bytes,
            "total_delta_pct": self.total_delta_pct,
            "base_total_blocks": self.base_total_blocks,
            "head_total_blocks": self.head_total_blocks,
            "allocs_delta": self.allocs_delta,
            "allocs_delta_pct": self.allocs_delta_pct,
            "base_end_bytes": self.base_end_bytes,
            "head_end_bytes": self.head_end_bytes,
            "status": self.status.as_str(),
            "gate_reasons": self.gate_reasons,
        })
    }
}

/// Full `--base` vs head memory comparison report.
#[derive(Debug, Clone, PartialEq)]
pub struct MemComparison {
    pub base_ref: String,
    pub head_ref: String,
    pub deltas: Vec<TestDelta>,
    pub gate_reasons: Vec<String>,
}

impl MemComparison {
    pub fn json(&self) -> Value {
        json!({
            "base_ref": self.base_ref,
            "head_ref": self.head_ref,
            "deltas": self.deltas.iter().map(TestDelta::json).collect::<Vec<_>>(),
            "gate_reasons": self.gate_reasons,
        })
    }
}

#[derive(Debug, Deserialize)]
struct DhatFile {
    #[serde(rename = "dhatFileVersion")]
    version: u32,
    #[serde(default)]
    pps: Vec<DhatPp>,
    #[serde(default)]
    ftbl: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct DhatPp {
    /// Total bytes allocated.
    #[serde(default)]
    tb: u64,
    /// Total blocks allocated.
    #[serde(default)]
    tbk: u64,
    /// Bytes live at global peak (`t-gmax`).
    #[serde(default)]
    gb: u64,
    /// Blocks live at global peak (`t-gmax`).
    #[serde(default)]
    gbk: u64,
    /// Bytes live at exit (`t-end`).
    #[serde(default)]
    eb: u64,
    /// Blocks live at exit (`t-end`).
    #[serde(default)]
    ebk: u64,
    /// Stack frame indices into `ftbl`.
    #[serde(default)]
    fs: Vec<usize>,
}

/// Parses a Valgrind DHAT v2 JSON file into a `TestMem` summary with aggregated top allocation
/// sites.
pub fn parse_dhat(json_text: &str, test_name: &str, top_sites: usize) -> Result<TestMem> {
    let parsed: DhatFile = serde_json::from_str(json_text)
        .map_err(|e| Error::Environment(format!("invalid DHAT output for '{test_name}': {e}")))?;
    if parsed.version != 2 {
        return Err(Error::Environment(format!(
            "unsupported DHAT file version {} for '{test_name}' (expected 2)",
            parsed.version
        )));
    }

    let mut peak_bytes: u64 = 0;
    let mut peak_blocks: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_blocks: u64 = 0;
    let mut end_bytes: u64 = 0;
    let mut end_blocks: u64 = 0;

    let mut by_loc: BTreeMap<String, AllocSite> = BTreeMap::new();
    for pp in &parsed.pps {
        peak_bytes = peak_bytes.saturating_add(pp.gb);
        peak_blocks = peak_blocks.saturating_add(pp.gbk);
        total_bytes = total_bytes.saturating_add(pp.tb);
        total_blocks = total_blocks.saturating_add(pp.tbk);
        end_bytes = end_bytes.saturating_add(pp.eb);
        end_blocks = end_blocks.saturating_add(pp.ebk);

        let loc = pick_frame(&pp.fs, &parsed.ftbl);
        let entry = by_loc.entry(loc.clone()).or_insert_with(|| AllocSite {
            location: loc,
            peak_bytes: 0,
            total_bytes: 0,
            total_blocks: 0,
            end_bytes: 0,
        });
        entry.peak_bytes = entry.peak_bytes.saturating_add(pp.gb);
        entry.total_bytes = entry.total_bytes.saturating_add(pp.tb);
        entry.total_blocks = entry.total_blocks.saturating_add(pp.tbk);
        entry.end_bytes = entry.end_bytes.saturating_add(pp.eb);
    }

    let mut sites: Vec<AllocSite> = by_loc.into_values().collect();
    sites.sort_by(|a, b| {
        b.peak_bytes
            .cmp(&a.peak_bytes)
            .then_with(|| b.total_bytes.cmp(&a.total_bytes))
            .then_with(|| a.location.cmp(&b.location))
    });
    sites.truncate(top_sites);

    Ok(TestMem {
        name: test_name.to_owned(),
        peak_bytes,
        peak_blocks,
        total_bytes,
        total_blocks,
        end_bytes,
        end_blocks,
        top_sites: sites,
        gate_reasons: Vec::new(),
    })
}

/// Picks the most informative application frame from a DHAT stack trace, skipping allocator and
/// STL/loader boilerplate when a deeper caller frame exists.
fn pick_frame(fs: &[usize], ftbl: &[String]) -> String {
    let mut fallback: Option<&str> = None;
    for &idx in fs {
        let Some(raw) = ftbl.get(idx).map(String::as_str) else {
            continue;
        };
        if raw == "[root]" {
            continue;
        }
        let cleaned = strip_hex_prefix(raw);
        if fallback.is_none() {
            fallback = Some(cleaned);
        }
        if !is_allocator_or_runtime_frame(cleaned) {
            return cleaned.to_owned();
        }
    }
    fallback.unwrap_or("[unknown]").to_owned()
}

fn strip_hex_prefix(frame: &str) -> &str {
    if let Some(rest) = frame.strip_prefix("0x") {
        if let Some((_, after)) = rest.split_once(": ") {
            return after;
        }
    }
    frame
}

fn is_allocator_or_runtime_frame(frame: &str) -> bool {
    const SKIP: &[&str] = &[
        "vgpreload_dhat",
        "malloc (",
        "calloc (",
        "realloc (",
        "operator new",
        "new_allocator.h:",
        "alloc_traits.h:",
        "stl_vector.h:",
        "basic_string.h:",
        "basic_string.tcc:",
        "libstdc++.so",
        "ld-linux",
        "libc.so",
        "call_init",
        "_dl_init",
    ];
    SKIP.iter().any(|needle| frame.contains(needle))
}

/// Discovers CTest test cases in `build`, runs each under `valgrind --tool=dhat`, and parses the
/// resulting DHAT JSON files.
pub fn run_tests(
    runner: &dyn Runner,
    build: &Path,
    log_dir: &Path,
    cfg: &MemConfig,
    dynamic_targets: &[crate::config::DynamicTargetConfig],
    filter: Option<&str>,
    top_sites: usize,
) -> Result<MemProfile> {
    let filter_re = filter
        .map(|pat| {
            Regex::new(pat)
                .map_err(|e| Error::Usage(format!("invalid --filter regex '{pat}': {e}")))
        })
        .transpose()?;

    fs::create_dir_all(log_dir).map_err(|e| Error::io(log_dir, e))?;
    clear_dhat_logs(log_dir)?;

    let mut tests = if !dynamic_targets.is_empty() {
        crate::dynamic::targets::resolve_test_cases(build, dynamic_targets)?
    } else {
        let mut show = Cmd::new("ctest", log_dir).args([
            "--test-dir".into(),
            build.to_string_lossy().into_owned(),
            "--show-only=json-v1".into(),
        ]);
        show = show.args(&cfg.ctest_args);
        let show_out = runner.run(&show)?;
        let Some(tests) = parse_ctest_json(&String::from_utf8_lossy(&show_out.stdout), build)
        else {
            return Ok(MemProfile::default());
        };
        tests
    };

    if !cfg.tests.is_empty() {
        tests.retain(|t| cfg.tests.iter().any(|want| want == &t.name));
    }
    if let Some(re) = &filter_re {
        tests.retain(|t| re.is_match(&t.name));
    }
    if tests.is_empty() {
        return Err(Error::Environment(format!(
            "CTest found no matching tests in {} for temper mem; add tests with add_test() or check --filter / [mem].tests",
            build.display()
        )));
    }

    let timeout = Duration::from_secs(u64::from(cfg.test_timeout_s.get()));
    let mut results = Vec::with_capacity(tests.len());
    for (idx, test) in tests.iter().enumerate() {
        let dhat_path = log_dir.join(format!("dhat.{idx}.json"));
        let cwd = if test.cwd.is_dir() {
            test.cwd.as_path()
        } else {
            log_dir
        };
        let mut cmd = Cmd::new("valgrind", cwd)
            .args([
                "--tool=dhat".to_owned(),
                format!("--dhat-out-file={}", dhat_path.display()),
            ])
            .args(&test.command)
            .timeout(timeout);
        for (k, v) in &test.env {
            cmd = cmd.env(k, v);
        }
        let run = runner.run(&cmd)?;
        if !run.success() {
            return Err(Error::Environment(format!(
                "test '{}' failed under valgrind --tool=dhat ({})",
                test.name,
                failure(&run)
            )));
        }
        let json_text = fs::read_to_string(&dhat_path).map_err(|e| Error::io(&dhat_path, e))?;
        results.push(parse_dhat(&json_text, &test.name, top_sites)?);
    }

    Ok(MemProfile::from_tests(results))
}

fn clear_dhat_logs(log_dir: &Path) -> Result<()> {
    let entries = match fs::read_dir(log_dir) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io(log_dir, e)),
    };
    for entry in entries {
        let entry = entry.map_err(|e| Error::io(log_dir, e))?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with("dhat.") && name.ends_with(".json") {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(())
}

/// Evaluates head-only absolute memory caps from `[mem]`.
pub fn evaluate_head(profile: &mut MemProfile, cfg: &MemConfig) -> Verdict {
    profile.gate_reasons.clear();
    for test in &mut profile.tests {
        let mut reasons = Vec::new();
        check_absolute_caps(test, cfg, &mut reasons);
        for reason in &reasons {
            profile
                .gate_reasons
                .push(format!("{}: {reason}", test.name));
        }
        test.gate_reasons = reasons;
    }
    if profile.gate_reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::GateFailed
    }
}

/// Compares `base` and `head` memory profiles per test and evaluates both relative and absolute
/// regression gates.
pub fn compare(
    base_ref: &str,
    head_ref: &str,
    base: &MemProfile,
    head: &MemProfile,
    cfg: &MemConfig,
) -> (MemComparison, Verdict) {
    let base_map: BTreeMap<&str, &TestMem> =
        base.tests.iter().map(|t| (t.name.as_str(), t)).collect();
    let head_map: BTreeMap<&str, &TestMem> =
        head.tests.iter().map(|t| (t.name.as_str(), t)).collect();
    let names: BTreeSet<&str> = base_map.keys().chain(head_map.keys()).copied().collect();

    let mut deltas = Vec::with_capacity(names.len());
    let mut gate_reasons = Vec::new();

    for name in names {
        let delta = match (base_map.get(name).copied(), head_map.get(name).copied()) {
            (Some(b), Some(h)) => {
                let peak_delta_bytes = signed_diff(h.peak_bytes, b.peak_bytes);
                let peak_delta_pct = pct_delta(h.peak_bytes, b.peak_bytes);
                let total_delta_bytes = signed_diff(h.total_bytes, b.total_bytes);
                let total_delta_pct = pct_delta(h.total_bytes, b.total_bytes);
                let allocs_delta = signed_diff(h.total_blocks, b.total_blocks);
                let allocs_delta_pct = pct_delta(h.total_blocks, b.total_blocks);

                let mut reasons = Vec::new();
                if peak_delta_bytes > 0 {
                    if let Some(pct) = peak_delta_pct {
                        if pct > cfg.max_peak_delta_pct {
                            reasons.push(format!(
                                "peak heap grew +{pct:.1}% ({:+}) > max_peak_delta_pct {:.1}%",
                                peak_delta_bytes, cfg.max_peak_delta_pct
                            ));
                        }
                    }
                    if let Some(max_bytes) = cfg.max_peak_delta_bytes {
                        if (peak_delta_bytes as u64) > max_bytes {
                            reasons.push(format!(
                                "peak heap grew +{peak_delta_bytes} B > max_peak_delta_bytes {max_bytes} B"
                            ));
                        }
                    }
                }
                if total_delta_bytes > 0 {
                    if let (Some(pct), Some(limit)) = (total_delta_pct, cfg.max_total_delta_pct) {
                        if pct > limit {
                            reasons.push(format!(
                                "total allocated grew +{pct:.1}% > max_total_delta_pct {limit:.1}%"
                            ));
                        }
                    }
                }
                if allocs_delta > 0 {
                    if let (Some(pct), Some(limit)) = (allocs_delta_pct, cfg.max_allocs_delta_pct) {
                        if pct > limit {
                            reasons.push(format!(
                                "allocation count grew +{pct:.1}% ({:+}) > max_allocs_delta_pct {limit:.1}%",
                                allocs_delta
                            ));
                        }
                    }
                }
                check_absolute_caps(h, cfg, &mut reasons);

                let status = if !reasons.is_empty() {
                    MemStatus::Regression
                } else if peak_delta_bytes < 0 {
                    MemStatus::Improvement
                } else {
                    MemStatus::Pass
                };
                for r in &reasons {
                    gate_reasons.push(format!("{name}: {r}"));
                }
                TestDelta {
                    name: name.to_owned(),
                    base_peak_bytes: Some(b.peak_bytes),
                    head_peak_bytes: Some(h.peak_bytes),
                    peak_delta_bytes,
                    peak_delta_pct,
                    base_total_bytes: Some(b.total_bytes),
                    head_total_bytes: Some(h.total_bytes),
                    total_delta_bytes,
                    total_delta_pct,
                    base_total_blocks: Some(b.total_blocks),
                    head_total_blocks: Some(h.total_blocks),
                    allocs_delta,
                    allocs_delta_pct,
                    base_end_bytes: Some(b.end_bytes),
                    head_end_bytes: Some(h.end_bytes),
                    status,
                    gate_reasons: reasons,
                }
            }
            (None, Some(h)) => {
                let mut reasons = Vec::new();
                check_absolute_caps(h, cfg, &mut reasons);
                let status = if reasons.is_empty() {
                    MemStatus::New
                } else {
                    MemStatus::Regression
                };
                for r in &reasons {
                    gate_reasons.push(format!("{name}: {r}"));
                }
                TestDelta {
                    name: name.to_owned(),
                    base_peak_bytes: None,
                    head_peak_bytes: Some(h.peak_bytes),
                    peak_delta_bytes: h.peak_bytes.min(i64::MAX as u64) as i64,
                    peak_delta_pct: None,
                    base_total_bytes: None,
                    head_total_bytes: Some(h.total_bytes),
                    total_delta_bytes: h.total_bytes.min(i64::MAX as u64) as i64,
                    total_delta_pct: None,
                    base_total_blocks: None,
                    head_total_blocks: Some(h.total_blocks),
                    allocs_delta: h.total_blocks.min(i64::MAX as u64) as i64,
                    allocs_delta_pct: None,
                    base_end_bytes: None,
                    head_end_bytes: Some(h.end_bytes),
                    status,
                    gate_reasons: reasons,
                }
            }
            (Some(b), None) => TestDelta {
                name: name.to_owned(),
                base_peak_bytes: Some(b.peak_bytes),
                head_peak_bytes: None,
                peak_delta_bytes: -(b.peak_bytes.min(i64::MAX as u64) as i64),
                peak_delta_pct: None,
                base_total_bytes: Some(b.total_bytes),
                head_total_bytes: None,
                total_delta_bytes: -(b.total_bytes.min(i64::MAX as u64) as i64),
                total_delta_pct: None,
                base_total_blocks: Some(b.total_blocks),
                head_total_blocks: None,
                allocs_delta: -(b.total_blocks.min(i64::MAX as u64) as i64),
                allocs_delta_pct: None,
                base_end_bytes: Some(b.end_bytes),
                head_end_bytes: None,
                status: MemStatus::Removed,
                gate_reasons: Vec::new(),
            },
            (None, None) => unreachable!(),
        };
        deltas.push(delta);
    }

    let verdict = if gate_reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::GateFailed
    };
    (
        MemComparison {
            base_ref: base_ref.to_owned(),
            head_ref: head_ref.to_owned(),
            deltas,
            gate_reasons,
        },
        verdict,
    )
}

fn check_absolute_caps(test: &TestMem, cfg: &MemConfig, reasons: &mut Vec<String>) {
    if let Some(limit) = cfg.max_peak_bytes {
        if test.peak_bytes > limit {
            reasons.push(format!(
                "peak heap {} B > max_peak_bytes {limit} B",
                test.peak_bytes
            ));
        }
    }
    if let Some(limit) = cfg.max_total_bytes {
        if test.total_bytes > limit {
            reasons.push(format!(
                "total allocated {} B > max_total_bytes {limit} B",
                test.total_bytes
            ));
        }
    }
    if let Some(limit) = cfg.max_allocs {
        if test.total_blocks > limit {
            reasons.push(format!(
                "allocation count {} > max_allocs {limit}",
                test.total_blocks
            ));
        }
    }
}

fn signed_diff(head: u64, base: u64) -> i64 {
    if head >= base {
        (head - base).min(i64::MAX as u64) as i64
    } else {
        -((base - head).min(i64::MAX as u64) as i64)
    }
}

fn pct_delta(head: u64, base: u64) -> Option<f64> {
    if base == 0 {
        return None;
    }
    Some(((head as f64 - base as f64) / base as f64) * 100.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_DHAT: &str = r#"{
        "dhatFileVersion": 2,
        "mode": "heap",
        "verb": "Allocated",
        "cmd": "/tmp/t",
        "pid": 13,
        "te": 1977339,
        "tg": 1955448,
        "pps": [
            {
                "tb": 73728, "tbk": 1, "tl": 19555,
                "mb": 73728, "mbk": 1,
                "gb": 73728, "gbk": 1,
                "eb": 0, "ebk": 0,
                "rb": 0, "wb": 16,
                "fs": [1, 2, 3]
            },
            {
                "tb": 40000, "tbk": 2, "tl": 6314,
                "mb": 40000, "mbk": 2,
                "gb": 40000, "gbk": 2,
                "eb": 128, "ebk": 1,
                "rb": 4, "wb": 40000,
                "fs": [4, 5, 6]
            }
        ],
        "ftbl": [
            "[root]",
            "0x4846828: malloc (in /usr/libexec/valgrind/vgpreload_dhat-amd64-linux.so)",
            "0x491C4A6: ??? (in /usr/lib/x86_64-linux-gnu/libstdc++.so.6.0.35)",
            "0x400571E: call_init.part.0 (dl-init.c:74)",
            "0x4846FA3: operator new(unsigned long) (in /usr/libexec/valgrind/vgpreload_dhat-amd64-linux.so)",
            "0x10908E: allocate (new_allocator.h:151)",
            "0x10908E: main (t.cpp:4)"
        ]
    }"#;

    #[test]
    fn parses_real_dhat_v2_json_and_picks_user_frame() {
        let mem = parse_dhat(SAMPLE_DHAT, "my_test", 5).unwrap();
        assert_eq!(mem.name, "my_test");
        assert_eq!(mem.peak_bytes, 113_728);
        assert_eq!(mem.peak_blocks, 3);
        assert_eq!(mem.total_bytes, 113_728);
        assert_eq!(mem.total_blocks, 3);
        assert_eq!(mem.end_bytes, 128);
        assert_eq!(mem.end_blocks, 1);
        assert_eq!(mem.top_sites.len(), 2);
        assert!(
            mem.top_sites.iter().any(|s| s.location == "main (t.cpp:4)"),
            "{:?}",
            mem.top_sites
        );
    }

    #[test]
    fn head_only_and_compare_gates() {
        let base_test = TestMem {
            name: "alloc_test".into(),
            peak_bytes: 100_000,
            peak_blocks: 10,
            total_bytes: 200_000,
            total_blocks: 20,
            end_bytes: 0,
            end_blocks: 0,
            top_sites: Vec::new(),
            gate_reasons: Vec::new(),
        };
        let head_test = TestMem {
            name: "alloc_test".into(),
            peak_bytes: 130_000,
            peak_blocks: 12,
            total_bytes: 300_000,
            total_blocks: 35,
            end_bytes: 0,
            end_blocks: 0,
            top_sites: Vec::new(),
            gate_reasons: Vec::new(),
        };
        let mut head_prof = MemProfile::from_tests(vec![head_test.clone()]);
        let cfg = MemConfig {
            max_peak_bytes: Some(120_000),
            max_peak_delta_pct: 10.0,
            max_total_delta_pct: Some(25.0),
            max_allocs_delta_pct: Some(50.0),
            ..MemConfig::default()
        };
        assert_eq!(evaluate_head(&mut head_prof, &cfg), Verdict::GateFailed);
        assert_eq!(head_prof.gate_reasons.len(), 1);

        let base_prof = MemProfile::from_tests(vec![base_test]);
        let (cmp, verdict) = compare("main", "HEAD", &base_prof, &head_prof, &cfg);
        assert_eq!(verdict, Verdict::GateFailed);
        assert_eq!(cmp.deltas.len(), 1);
        assert_eq!(cmp.deltas[0].status, MemStatus::Regression);
        assert_eq!(cmp.deltas[0].peak_delta_bytes, 30_000);
        // Exceeded max_peak_delta_pct (30% > 10%), max_total_delta_pct (50% > 25%),
        // max_allocs_delta_pct (75% > 50%), and max_peak_bytes (130k > 120k).
        assert_eq!(cmp.deltas[0].gate_reasons.len(), 4, "{:?}", cmp.deltas[0]);
    }
}
