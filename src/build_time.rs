//! Build-time profiling via `.ninja_log` and Clang `-ftime-trace`.
//!
//! Parses per-translation-unit compile durations from Ninja's `.ninja_log` (and/or Clang's
//! `-ftime-trace` `ExecuteCompiler` events), aggregates heaviest `#include`d headers (`Source`)
//! and template instantiations (`InstantiateClass` / `InstantiateFunction`), and gates compile-time
//! regressions in head-only or `--base` comparison mode.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};

use crate::compdb;
use crate::config::BuildTimeConfig;
use crate::error::{Error, Result, Verdict};

/// Timing for one compiled translation unit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitTiming {
    /// Project-relative source path (or build output path when unmapped).
    pub source: String,
    /// Total compile duration in milliseconds.
    pub duration_ms: u64,
    /// Optional Clang frontend duration in milliseconds (from `-ftime-trace`).
    pub frontend_ms: Option<u64>,
    /// Optional Clang backend duration in milliseconds (from `-ftime-trace`).
    pub backend_ms: Option<u64>,
}

impl UnitTiming {
    pub fn json(&self) -> Value {
        let mut obj = json!({
            "source": self.source,
            "duration_ms": self.duration_ms,
        });
        if let Some(fe) = self.frontend_ms {
            obj["frontend_ms"] = json!(fe);
        }
        if let Some(be) = self.backend_ms {
            obj["backend_ms"] = json!(be);
        }
        obj
    }
}

/// Aggregated inclusive parse time of one `#include`d header across all translation units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderTiming {
    pub header: String,
    pub total_ms: u64,
    pub count: usize,
}

impl HeaderTiming {
    pub fn json(&self) -> Value {
        json!({
            "header": self.header,
            "total_ms": self.total_ms,
            "count": self.count,
        })
    }
}

/// Aggregated instantiation time of one C++ template across all translation units.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemplateTiming {
    pub name: String,
    pub total_ms: u64,
    pub count: usize,
}

impl TemplateTiming {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "total_ms": self.total_ms,
            "count": self.count,
        })
    }
}

/// Complete build-time profile for one clean build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildTimeProfile {
    /// Wall-clock build duration in milliseconds.
    pub wall_ms: u64,
    /// Sum of all translation unit compile times in milliseconds (CPU compile time).
    pub total_tu_ms: u64,
    /// Number of timed translation units.
    pub unit_count: usize,
    /// Whether Clang `-ftime-trace` JSON files were collected.
    pub has_time_trace: bool,
    /// All timed translation units, sorted descending by `duration_ms`.
    pub units: Vec<UnitTiming>,
    /// Heaviest headers (inclusive parse time), sorted descending by `total_ms`.
    pub headers: Vec<HeaderTiming>,
    /// Heaviest template instantiations, sorted descending by `total_ms`.
    pub templates: Vec<TemplateTiming>,
    /// Maximum number of rows to display per table in `report.md`.
    pub top: usize,
    /// Absolute gate violations (from `max_total_ms` / `max_tu_ms`).
    pub gate_reasons: Vec<String>,
}

impl BuildTimeProfile {
    pub fn json(&self) -> Value {
        let top_units: Vec<Value> = self
            .units
            .iter()
            .take(self.top)
            .map(UnitTiming::json)
            .collect();
        let top_headers: Vec<Value> = self
            .headers
            .iter()
            .take(self.top)
            .map(HeaderTiming::json)
            .collect();
        let top_templates: Vec<Value> = self
            .templates
            .iter()
            .take(self.top)
            .map(TemplateTiming::json)
            .collect();
        json!({
            "wall_ms": self.wall_ms,
            "total_tu_ms": self.total_tu_ms,
            "unit_count": self.unit_count,
            "has_time_trace": self.has_time_trace,
            "slowest_units": top_units,
            "heaviest_headers": top_headers,
            "heaviest_templates": top_templates,
            "gate_reasons": self.gate_reasons,
        })
    }
}

/// Classification of a `--base` vs head build-time comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeClass {
    Regression,
    Improvement,
    NoChange,
}

impl TimeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            TimeClass::Regression => "regression",
            TimeClass::Improvement => "improvement",
            TimeClass::NoChange => "no_change",
        }
    }
}

/// Per-translation-unit delta between base and head builds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitDelta {
    pub source: String,
    pub base_ms: u64,
    pub head_ms: u64,
    pub delta_ms: i64,
}

impl UnitDelta {
    pub fn json(&self) -> Value {
        json!({
            "source": self.source,
            "base_ms": self.base_ms,
            "head_ms": self.head_ms,
            "delta_ms": self.delta_ms,
        })
    }
}

/// Comparison of a base build-time profile against a head build-time profile.
#[derive(Debug, Clone, PartialEq)]
pub struct BuildTimeComparison {
    pub base_total_ms: u64,
    pub head_total_ms: u64,
    pub delta_ms: i64,
    pub delta_pct: f64,
    pub base_wall_ms: u64,
    pub head_wall_ms: u64,
    pub class: TimeClass,
    pub reasons: Vec<String>,
    pub top_regressions: Vec<UnitDelta>,
    pub head_profile: BuildTimeProfile,
}

impl BuildTimeComparison {
    pub fn json(&self) -> Value {
        json!({
            "base_total_ms": self.base_total_ms,
            "head_total_ms": self.head_total_ms,
            "delta_ms": self.delta_ms,
            "delta_pct": self.delta_pct,
            "base_wall_ms": self.base_wall_ms,
            "head_wall_ms": self.head_wall_ms,
            "class": self.class.as_str(),
            "reasons": self.reasons,
            "top_regressions": self.top_regressions.iter().map(UnitDelta::json).collect::<Vec<_>>(),
            "head_profile": self.head_profile.json(),
        })
    }
}

/// Parsed `.ninja_log` entries (last entry per output path).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NinjaLog {
    pub entries: BTreeMap<String, u64>,
    pub wall_ms: u64,
}

/// Parses Ninja's `.ninja_log` (v5 or v6) format.
pub fn parse_ninja_log(text: &str) -> NinjaLog {
    let mut entries = BTreeMap::new();
    let mut min_start: Option<u64> = None;
    let mut max_end: u64 = 0;

    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut cols = line.split('\t');
        let (Some(start_s), Some(end_s), Some(_mtime), Some(output)) =
            (cols.next(), cols.next(), cols.next(), cols.next())
        else {
            continue;
        };
        let (Ok(start), Ok(end)) = (start_s.parse::<u64>(), end_s.parse::<u64>()) else {
            continue;
        };
        let dur = end.saturating_sub(start);
        entries.insert(output.to_owned(), dur);
        min_start = Some(min_start.map_or(start, |m| m.min(start)));
        max_end = max_end.max(end);
    }

    let wall_ms = min_start.map_or(0, |s| max_end.saturating_sub(s));
    NinjaLog { entries, wall_ms }
}

/// Parsed summary of a single Clang `-ftime-trace` JSON file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TraceSummary {
    pub execute_compiler_us: Option<u64>,
    pub frontend_us: Option<u64>,
    pub backend_us: Option<u64>,
    /// Header path -> (total microseconds, occurrence count).
    pub headers: BTreeMap<String, (u64, usize)>,
    /// Template specialization name -> (total microseconds, occurrence count).
    pub templates: BTreeMap<String, (u64, usize)>,
}

#[derive(Deserialize)]
struct TraceFile {
    #[serde(rename = "traceEvents", default)]
    trace_events: Vec<TraceEvent>,
}

#[derive(Deserialize)]
struct TraceEvent {
    #[serde(default)]
    ph: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    ts: Option<u64>,
    #[serde(default)]
    dur: Option<u64>,
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    args: Option<TraceArgs>,
}

#[derive(Deserialize)]
struct TraceArgs {
    #[serde(default)]
    detail: Option<String>,
}

/// Parses one Clang `-ftime-trace` JSON document.
pub fn parse_time_trace(json_text: &str, project_root: &Path) -> Result<TraceSummary> {
    let file: TraceFile = serde_json::from_str(json_text)
        .map_err(|e| Error::Environment(format!("invalid -ftime-trace JSON: {e}")))?;
    let mut summary = TraceSummary::default();
    // Modern Clang emits `Source` header events as async `ph: "b"` / `ph: "e"` pairs with `ts`
    // and `id`; older Clang emits them as `ph: "X"` with `dur`. Support both.
    let mut open_sources: BTreeMap<u64, Vec<(u64, String)>> = BTreeMap::new();

    for ev in file.trace_events {
        if ev.name == "Source" {
            if ev.ph == "b" {
                if let (Some(ts), Some(detail)) = (ev.ts, ev.args.and_then(|a| a.detail)) {
                    if !detail.is_empty() {
                        open_sources
                            .entry(ev.id.unwrap_or(0))
                            .or_default()
                            .push((ts, detail));
                    }
                }
                continue;
            }
            if ev.ph == "e" {
                if let Some(end_ts) = ev.ts {
                    if let Some((start_ts, detail)) =
                        open_sources.get_mut(&ev.id.unwrap_or(0)).and_then(Vec::pop)
                    {
                        let dur = end_ts.saturating_sub(start_ts);
                        let key = normalize_display_path(&detail, project_root);
                        let entry = summary.headers.entry(key).or_insert((0, 0));
                        entry.0 = entry.0.saturating_add(dur);
                        entry.1 += 1;
                    }
                }
                continue;
            }
        }
        if ev.ph != "X" {
            continue;
        }
        let Some(dur) = ev.dur else { continue };
        match ev.name.as_str() {
            "ExecuteCompiler" => {
                summary.execute_compiler_us = Some(
                    summary
                        .execute_compiler_us
                        .map_or(dur, |prev| prev.max(dur)),
                );
            }
            "Frontend" | "Total Frontend" => {
                if summary.frontend_us.is_none() || ev.name == "Total Frontend" {
                    summary.frontend_us = Some(dur);
                }
            }
            "Backend" | "Total Backend" => {
                if summary.backend_us.is_none() || ev.name == "Total Backend" {
                    summary.backend_us = Some(dur);
                }
            }
            "Source" => {
                if let Some(detail) = ev.args.and_then(|a| a.detail) {
                    if !detail.is_empty() {
                        let key = normalize_display_path(&detail, project_root);
                        let entry = summary.headers.entry(key).or_insert((0, 0));
                        entry.0 = entry.0.saturating_add(dur);
                        entry.1 += 1;
                    }
                }
            }
            "InstantiateClass" | "InstantiateFunction" => {
                if let Some(detail) = ev.args.and_then(|a| a.detail) {
                    if !detail.is_empty() {
                        let entry = summary.templates.entry(detail).or_insert((0, 0));
                        entry.0 = entry.0.saturating_add(dur);
                        entry.1 += 1;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(summary)
}

fn normalize_display_path(raw: &str, project_root: &Path) -> String {
    let clean = compdb::normalize(Path::new(raw));
    if let Ok(rel) = clean.strip_prefix(project_root) {
        rel.to_string_lossy().into_owned()
    } else {
        clean.to_string_lossy().into_owned()
    }
}

fn us_to_ms(us: u64) -> u64 {
    us.saturating_add(500) / 1000
}

fn is_object_output(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".o") || lower.ends_with(".obj")
}

/// Extracts the `-o <output>` path from a `compile_commands.json` argument vector.
fn output_arg(args: &[String]) -> Option<&str> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" {
            return iter.next().map(String::as_str);
        }
        if let Some(rest) = arg.strip_prefix("-o") {
            if !rest.is_empty() {
                return Some(rest);
            }
        }
    }
    None
}

/// Best-effort fallback source name from a CMake Ninja output path such as
/// `CMakeFiles/app.dir/src/main.cpp.o`.
fn source_from_ninja_output(output: &str) -> String {
    let stripped = if let Some(idx) = output.find(".dir/") {
        &output[idx + 5..]
    } else {
        output
    };
    stripped
        .strip_suffix(".o")
        .or_else(|| stripped.strip_suffix(".obj"))
        .unwrap_or(stripped)
        .to_owned()
}

/// Locates the sibling Clang `-ftime-trace` JSON file for an object path.
fn find_trace_file(build_dir: &Path, output_rel: &str) -> Option<PathBuf> {
    let obj_path = if Path::new(output_rel).is_absolute() {
        PathBuf::from(output_rel)
    } else {
        build_dir.join(output_rel)
    };
    let replaced = obj_path.with_extension("json");
    if replaced.is_file() {
        return Some(replaced);
    }
    let appended = PathBuf::from(format!("{}.json", obj_path.display()));
    if appended.is_file() {
        return Some(appended);
    }
    None
}

/// Collects build-time data from `<build_dir>/.ninja_log`, `compile_commands.json`, and any
/// sibling Clang `-ftime-trace` `.json` files.
pub fn collect(
    build_dir: &Path,
    project_root: &Path,
    wall_fallback_ms: u64,
    top: usize,
) -> Result<BuildTimeProfile> {
    let canon_root = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let canon_build = fs::canonicalize(build_dir).unwrap_or_else(|_| build_dir.to_path_buf());

    // Map object output path (relative to build_dir) -> project-relative source path.
    let units_db = compdb::load(&canon_build.join("compile_commands.json"))?;
    let mut obj_to_source: BTreeMap<String, String> = BTreeMap::new();
    for u in &units_db {
        if let Some(obj) = output_arg(&u.args) {
            let obj_path = if Path::new(obj).is_absolute() {
                compdb::normalize(Path::new(obj))
            } else {
                compdb::normalize(&u.directory.join(obj))
            };
            let rel_obj = obj_path
                .strip_prefix(&canon_build)
                .unwrap_or(&obj_path)
                .to_string_lossy()
                .into_owned();
            let src = normalize_display_path(&u.file.to_string_lossy(), &canon_root);
            obj_to_source.insert(rel_obj, src);
        }
    }

    let ninja_path = canon_build.join(".ninja_log");
    let ninja = if ninja_path.is_file() {
        let text = fs::read_to_string(&ninja_path).map_err(|e| Error::io(&ninja_path, e))?;
        Some(parse_ninja_log(&text))
    } else {
        None
    };

    let mut has_time_trace = false;
    let mut all_headers: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    let mut all_templates: BTreeMap<String, (u64, usize)> = BTreeMap::new();
    let mut units: Vec<UnitTiming> = Vec::new();

    // Candidate object paths: prefer .ninja_log when present, else compile_commands.json outputs.
    let candidates: Vec<(String, Option<u64>)> = if let Some(ref log) = ninja {
        log.entries
            .iter()
            .filter(|(out, _)| obj_to_source.contains_key(*out) || is_object_output(out))
            .map(|(out, &dur)| (out.clone(), Some(dur)))
            .collect()
    } else {
        obj_to_source
            .keys()
            .map(|out| (out.clone(), None))
            .collect()
    };

    for (obj_rel, ninja_ms) in candidates {
        let trace = match find_trace_file(&canon_build, &obj_rel) {
            Some(path) => {
                let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
                match parse_time_trace(&text, &canon_root) {
                    Ok(t) => {
                        has_time_trace = true;
                        for (h, (us, cnt)) in &t.headers {
                            let e = all_headers.entry(h.clone()).or_insert((0, 0));
                            e.0 = e.0.saturating_add(*us);
                            e.1 += *cnt;
                        }
                        for (name, (us, cnt)) in &t.templates {
                            let e = all_templates.entry(name.clone()).or_insert((0, 0));
                            e.0 = e.0.saturating_add(*us);
                            e.1 += *cnt;
                        }
                        Some(t)
                    }
                    Err(_) => None,
                }
            }
            None => None,
        };

        let duration_ms = match (ninja_ms, trace.as_ref().and_then(|t| t.execute_compiler_us)) {
            (Some(ms), _) => ms,
            (None, Some(us)) => us_to_ms(us),
            (None, None) => continue,
        };
        let source = obj_to_source
            .get(&obj_rel)
            .cloned()
            .unwrap_or_else(|| source_from_ninja_output(&obj_rel));
        let frontend_ms = trace.as_ref().and_then(|t| t.frontend_us).map(us_to_ms);
        let backend_ms = trace.as_ref().and_then(|t| t.backend_us).map(us_to_ms);
        units.push(UnitTiming {
            source,
            duration_ms,
            frontend_ms,
            backend_ms,
        });
    }

    units.sort_by(|a, b| {
        Reverse(a.duration_ms)
            .cmp(&Reverse(b.duration_ms))
            .then_with(|| a.source.cmp(&b.source))
    });

    let mut header_vec: Vec<(String, u64, usize)> = all_headers
        .into_iter()
        .map(|(h, (us, cnt))| (h, us, cnt))
        .collect();
    header_vec.sort_by(|a, b| Reverse(a.1).cmp(&Reverse(b.1)).then_with(|| a.0.cmp(&b.0)));
    let headers = header_vec
        .into_iter()
        .map(|(header, us, count)| HeaderTiming {
            header,
            total_ms: us_to_ms(us),
            count,
        })
        .collect();

    let mut template_vec: Vec<(String, u64, usize)> = all_templates
        .into_iter()
        .map(|(name, (us, cnt))| (name, us, cnt))
        .collect();
    template_vec.sort_by(|a, b| Reverse(a.1).cmp(&Reverse(b.1)).then_with(|| a.0.cmp(&b.0)));
    let templates = template_vec
        .into_iter()
        .map(|(name, us, count)| TemplateTiming {
            name,
            total_ms: us_to_ms(us),
            count,
        })
        .collect();

    let total_tu_ms: u64 = units.iter().map(|u| u.duration_ms).sum();
    let unit_count = units.len();
    let wall_ms = ninja
        .as_ref()
        .map(|n| n.wall_ms)
        .filter(|&w| w > 0)
        .unwrap_or(wall_fallback_ms);

    Ok(BuildTimeProfile {
        wall_ms,
        total_tu_ms,
        unit_count,
        has_time_trace,
        units,
        headers,
        templates,
        top,
        gate_reasons: Vec::new(),
    })
}

/// Evaluates absolute build-time gates (`max_total_ms`, `max_tu_ms`) in head-only mode.
pub fn evaluate_head(profile: &mut BuildTimeProfile, cfg: &BuildTimeConfig) -> Verdict {
    let mut reasons = Vec::new();
    if let Some(limit) = cfg.max_total_ms {
        if profile.total_tu_ms > limit {
            reasons.push(format!(
                "total compile time {} ms exceeds max_total_ms ({limit} ms)",
                profile.total_tu_ms
            ));
        }
    }
    if let Some(limit) = cfg.max_tu_ms {
        for u in &profile.units {
            if u.duration_ms > limit {
                reasons.push(format!(
                    "TU {} ({} ms) exceeds max_tu_ms ({limit} ms)",
                    u.source, u.duration_ms
                ));
            }
        }
    }
    profile.gate_reasons = reasons;
    if profile.gate_reasons.is_empty() {
        Verdict::Pass
    } else {
        Verdict::GateFailed
    }
}

/// Compares `base` against `head` and evaluates compile-time regression gates.
pub fn compare(
    base: &BuildTimeProfile,
    mut head: BuildTimeProfile,
    cfg: &BuildTimeConfig,
) -> (BuildTimeComparison, Verdict) {
    let base_total = base.total_tu_ms;
    let head_total = head.total_tu_ms;
    let delta_ms = head_total as i64 - base_total as i64;
    let delta_pct = if base_total == 0 {
        if head_total == 0 { 0.0 } else { 100.0 }
    } else {
        (delta_ms as f64 / base_total as f64) * 100.0
    };

    let mut reasons = Vec::new();
    if delta_ms > 0 && delta_pct > cfg.max_delta_pct {
        reasons.push(format!(
            "total compile time grew by +{delta_pct:.1}% (+{delta_ms} ms, limit +{:.1}%)",
            cfg.max_delta_pct
        ));
    }
    if let Some(limit) = cfg.max_delta_ms {
        if delta_ms > limit as i64 {
            reasons.push(format!(
                "total compile time grew by +{delta_ms} ms (limit +{limit} ms)"
            ));
        }
    }
    let _ = evaluate_head(&mut head, cfg);
    reasons.extend(head.gate_reasons.iter().cloned());

    let class = if !reasons.is_empty() {
        TimeClass::Regression
    } else if delta_ms < 0 && delta_pct.abs() > cfg.max_delta_pct {
        TimeClass::Improvement
    } else {
        TimeClass::NoChange
    };

    let base_by_source: BTreeMap<&str, u64> = base
        .units
        .iter()
        .map(|u| (u.source.as_str(), u.duration_ms))
        .collect();
    let mut regressions: Vec<UnitDelta> = head
        .units
        .iter()
        .map(|u| {
            let b = base_by_source.get(u.source.as_str()).copied().unwrap_or(0);
            UnitDelta {
                source: u.source.clone(),
                base_ms: b,
                head_ms: u.duration_ms,
                delta_ms: u.duration_ms as i64 - b as i64,
            }
        })
        .filter(|d| d.delta_ms > 0)
        .collect();
    regressions.sort_by(|a, b| {
        Reverse(a.delta_ms)
            .cmp(&Reverse(b.delta_ms))
            .then_with(|| a.source.cmp(&b.source))
    });
    regressions.truncate(head.top);

    let verdict = if class == TimeClass::Regression {
        Verdict::GateFailed
    } else {
        Verdict::Pass
    };

    (
        BuildTimeComparison {
            base_total_ms: base_total,
            head_total_ms: head_total,
            delta_ms,
            delta_pct,
            base_wall_ms: base.wall_ms,
            head_wall_ms: head.wall_ms,
            class,
            reasons,
            top_regressions: regressions,
            head_profile: head,
        },
        verdict,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ninja_log_v5_and_v6_keeping_latest_entry() {
        let log = "\
# ninja log v6
0\t120\t1700000000\tCMakeFiles/app.dir/src/a.cpp.o\tabc1
10\t500\t1700000000\tCMakeFiles/app.dir/src/b.cpp.o\tabc2
500\t600\t1700000000\tapp\tabc3
600\t750\t1700000001\tCMakeFiles/app.dir/src/a.cpp.o\tabc4
";
        let parsed = parse_ninja_log(log);
        assert_eq!(parsed.entries["CMakeFiles/app.dir/src/a.cpp.o"], 150);
        assert_eq!(parsed.entries["CMakeFiles/app.dir/src/b.cpp.o"], 490);
        assert_eq!(parsed.entries["app"], 100);
        assert_eq!(parsed.wall_ms, 750);
    }

    #[test]
    fn parses_clang_time_trace_headers_and_templates() {
        let trace = r#"{
            "traceEvents": [
                {"pid":1,"tid":1,"ph":"X","ts":0,"dur":250000,"name":"ExecuteCompiler"},
                {"pid":1,"tid":1,"ph":"X","ts":10,"dur":180000,"name":"Frontend"},
                {"pid":1,"tid":1,"ph":"X","ts":180010,"dur":60000,"name":"Backend"},
                {"pid":1,"tid":1,"ph":"X","ts":20,"dur":90000,"name":"Source","args":{"detail":"/proj/include/heavy.hpp"}},
                {"pid":1,"tid":1,"ph":"b","ts":30,"id":0,"name":"Source","args":{"detail":"/usr/include/vector"}},
                {"pid":1,"tid":1,"ph":"e","ts":40030,"id":0,"name":"Source"},
                {"pid":1,"tid":1,"ph":"X","ts":40,"dur":30000,"name":"InstantiateClass","args":{"detail":"std::vector<int>"}},
                {"pid":1,"tid":1,"ph":"X","ts":50,"dur":12000,"name":"InstantiateFunction","args":{"detail":"compute<double>"}},
                {"pid":1,"tid":1,"ph":"X","ts":60,"dur":10000,"name":"InstantiateClass","args":{"detail":"std::vector<int>"}},
                {"pid":1,"tid":1,"ph":"M","ts":0,"name":"process_name"}
            ]
        }"#;
        let summary = parse_time_trace(trace, Path::new("/proj")).unwrap();
        assert_eq!(summary.execute_compiler_us, Some(250_000));
        assert_eq!(summary.frontend_us, Some(180_000));
        assert_eq!(summary.backend_us, Some(60_000));
        assert_eq!(summary.headers["include/heavy.hpp"], (90_000, 1));
        assert_eq!(summary.headers["/usr/include/vector"], (40_000, 1));
        assert_eq!(summary.templates["std::vector<int>"], (40_000, 2));
        assert_eq!(summary.templates["compute<double>"], (12_000, 1));
    }

    #[test]
    fn collect_merges_ninja_log_compdb_and_time_trace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let build = dir.path().join("build");
        fs::create_dir_all(root.join("src")).unwrap();
        fs::create_dir_all(build.join("CMakeFiles/app.dir/src")).unwrap();
        let canon_root = fs::canonicalize(&root).unwrap();
        let canon_build = fs::canonicalize(&build).unwrap();

        let compdb_json = json!([
            {
                "directory": canon_build.to_string_lossy(),
                "command": "clang++ -ftime-trace -c src/a.cpp -o CMakeFiles/app.dir/src/a.cpp.o",
                "file": canon_root.join("src/a.cpp").to_string_lossy()
            },
            {
                "directory": canon_build.to_string_lossy(),
                "command": "clang++ -ftime-trace -c src/b.cpp -o CMakeFiles/app.dir/src/b.cpp.o",
                "file": canon_root.join("src/b.cpp").to_string_lossy()
            }
        ]);
        fs::write(
            canon_build.join("compile_commands.json"),
            serde_json::to_string(&compdb_json).unwrap(),
        )
        .unwrap();

        let ninja_log = "# ninja log v6\n\
            0\t300\t1\tCMakeFiles/app.dir/src/a.cpp.o\th1\n\
            0\t800\t1\tCMakeFiles/app.dir/src/b.cpp.o\th2\n\
            800\t900\t1\tapp\th3\n";
        fs::write(canon_build.join(".ninja_log"), ninja_log).unwrap();

        let trace_b = json!({
            "traceEvents": [
                {"ph": "X", "dur": 790000, "name": "ExecuteCompiler"},
                {"ph": "X", "dur": 500000, "name": "Frontend"},
                {"ph": "X", "dur": 250000, "name": "Backend"},
                {"ph": "X", "dur": 300000, "name": "Source", "args": {"detail": canon_root.join("src/heavy.hpp").to_string_lossy()}},
                {"ph": "X", "dur": 120000, "name": "InstantiateClass", "args": {"detail": "Matrix<4,4>"}}
            ]
        });
        fs::write(
            canon_build.join("CMakeFiles/app.dir/src/b.cpp.json"),
            serde_json::to_string(&trace_b).unwrap(),
        )
        .unwrap();

        let profile = collect(&canon_build, &canon_root, 1000, 10).unwrap();
        assert!(profile.has_time_trace);
        assert_eq!(profile.wall_ms, 900);
        assert_eq!(profile.total_tu_ms, 1100);
        assert_eq!(profile.unit_count, 2);
        assert_eq!(profile.units[0].source, "src/b.cpp");
        assert_eq!(profile.units[0].duration_ms, 800);
        assert_eq!(profile.units[0].frontend_ms, Some(500));
        assert_eq!(profile.units[0].backend_ms, Some(250));
        assert_eq!(profile.units[1].source, "src/a.cpp");
        assert_eq!(profile.units[1].duration_ms, 300);
        assert_eq!(profile.headers[0].header, "src/heavy.hpp");
        assert_eq!(profile.headers[0].total_ms, 300);
        assert_eq!(profile.templates[0].name, "Matrix<4,4>");
        assert_eq!(profile.templates[0].total_ms, 120);
    }

    #[test]
    fn head_only_and_compare_gates() {
        let mut base = BuildTimeProfile {
            wall_ms: 500,
            total_tu_ms: 1000,
            unit_count: 2,
            has_time_trace: false,
            units: vec![
                UnitTiming {
                    source: "src/a.cpp".into(),
                    duration_ms: 600,
                    frontend_ms: None,
                    backend_ms: None,
                },
                UnitTiming {
                    source: "src/b.cpp".into(),
                    duration_ms: 400,
                    frontend_ms: None,
                    backend_ms: None,
                },
            ],
            headers: vec![],
            templates: vec![],
            top: 10,
            gate_reasons: vec![],
        };

        let mut cfg = BuildTimeConfig {
            max_total_ms: Some(900),
            max_tu_ms: Some(500),
            ..Default::default()
        };
        assert_eq!(evaluate_head(&mut base, &cfg), Verdict::GateFailed);
        assert_eq!(base.gate_reasons.len(), 2);

        cfg.max_total_ms = None;
        cfg.max_tu_ms = None;
        cfg.max_delta_pct = 15.0;
        let head = BuildTimeProfile {
            wall_ms: 700,
            total_tu_ms: 1300,
            unit_count: 2,
            has_time_trace: false,
            units: vec![
                UnitTiming {
                    source: "src/a.cpp".into(),
                    duration_ms: 900,
                    frontend_ms: None,
                    backend_ms: None,
                },
                UnitTiming {
                    source: "src/b.cpp".into(),
                    duration_ms: 400,
                    frontend_ms: None,
                    backend_ms: None,
                },
            ],
            headers: vec![],
            templates: vec![],
            top: 10,
            gate_reasons: vec![],
        };

        let (cmp, verdict) = compare(&base, head, &cfg);
        assert_eq!(verdict, Verdict::GateFailed);
        assert_eq!(cmp.class, TimeClass::Regression);
        assert_eq!(cmp.delta_ms, 300);
        assert!((cmp.delta_pct - 30.0).abs() < 0.01);
        assert_eq!(cmp.top_regressions.len(), 1);
        assert_eq!(cmp.top_regressions[0].source, "src/a.cpp");
        assert_eq!(cmp.top_regressions[0].delta_ms, 300);
    }
}
