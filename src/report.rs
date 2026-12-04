//! `<out>/<command>/report.json` and `report.md`, plus the GitHub step summary (R32, R33).

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::abi::{LibraryAbi, LibraryDiff};
use crate::bench::Benchmark;
use crate::bench::compare::{BenchVerdict, Class};
use crate::build_time::{BuildTimeComparison, BuildTimeProfile};
use crate::dynamic::coverage::Coverage;
use crate::error::{Error, Result, Verdict};
use crate::findings::{Finding, State, ToolError, level_str};
use crate::mem::{MemComparison, MemProfile};
use crate::sarif::ToolInfo;
use crate::size::{TargetDelta, TargetSize};

pub const SCHEMA_VERSION: u32 = 1;

/// The outcome of one command, as both report files show it.
pub struct Report<'a> {
    pub command: &'a str,
    pub verdict: Verdict,
    pub tools: &'a [ToolInfo],
    pub environment: &'a BTreeMap<String, String>,
    pub findings: &'a [Finding],
    pub tool_errors: &'a [ToolError],
    /// From [`timestamp`]; injected so that tests stay deterministic.
    pub generated_at: &'a str,
    /// Project coverage, when the `coverage` profile ran (R24).
    pub coverage: Option<&'a Coverage>,
    /// Benchmark summaries, from `temper bench` (R29).
    pub benchmarks: Option<&'a [Benchmark]>,
    /// Per-benchmark comparison verdicts, from `temper bench --base` (R27, R31).
    pub comparison: Option<&'a [BenchVerdict]>,
    /// Multi-target summary, from `temper bench --remote a,b`.
    pub matrix: Option<&'a [MatrixEntry]>,
    /// Binary size measurements, from `temper size`.
    pub sizes: Option<&'a [TargetSize]>,
    /// Per-target size deltas, from `temper size --base`.
    pub size_comparison: Option<&'a [TargetDelta]>,
    /// Exported symbol inventories, from `temper abi`.
    pub abi: Option<&'a [LibraryAbi]>,
    /// Per-library ABI diffs, from `temper abi --base`.
    pub abi_comparison: Option<&'a [LibraryDiff]>,
    /// Build-time profile, from `temper build-time`.
    pub build_time: Option<&'a BuildTimeProfile>,
    /// Build-time comparison, from `temper build-time --base`.
    pub build_time_comparison: Option<&'a BuildTimeComparison>,
    /// Runtime heap memory profile, from `temper mem`.
    pub mem: Option<&'a MemProfile>,
    /// Runtime heap memory comparison, from `temper mem --base`.
    pub mem_comparison: Option<&'a MemComparison>,
}

/// One target's outcome in a multi-target `temper bench --remote a,b` matrix run.
#[derive(Debug, Clone)]
pub struct MatrixEntry {
    pub target: String,
    pub host: String,
    pub arch: String,
    pub verdict: Verdict,
    pub report_path: String,
    pub benchmarks: Option<Vec<Benchmark>>,
    pub comparison: Option<Vec<BenchVerdict>>,
}

impl MatrixEntry {
    fn verdict_name(&self) -> &'static str {
        match self.verdict {
            Verdict::Pass => "pass",
            Verdict::GateFailed => "fail",
        }
    }

    fn benchmark_count(&self) -> usize {
        if let Some(c) = &self.comparison {
            c.len()
        } else if let Some(b) = &self.benchmarks {
            b.len()
        } else {
            0
        }
    }

    fn regression_count(&self) -> usize {
        self.comparison.as_ref().map_or(0, |c| {
            c.iter().filter(|v| v.class == Class::Regression).count()
        })
    }

    fn json(&self) -> Value {
        let mut obj = json!({
            "target": self.target,
            "host": self.host,
            "arch": self.arch,
            "verdict": self.verdict_name(),
            "report": self.report_path,
            "benchmarks_count": self.benchmark_count(),
            "regressions": self.regression_count(),
        });
        if let Some(benchmarks) = &self.benchmarks {
            obj["benchmarks"] = benchmarks.iter().map(Benchmark::json).collect();
        }
        if let Some(comparison) = &self.comparison {
            obj["comparison"] = comparison.iter().map(BenchVerdict::json).collect();
        }
        obj
    }
}

impl Report<'_> {
    /// 3 when any tool failed, else the verdict's code (R4, R19).
    pub fn exit_code(&self) -> u8 {
        if self.tool_errors.is_empty() {
            self.verdict.exit_code()
        } else {
            3
        }
    }

    fn verdict_name(&self) -> &'static str {
        match (self.tool_errors.is_empty(), self.verdict) {
            (false, _) => "error",
            (true, Verdict::Pass) => "pass",
            (true, Verdict::GateFailed) => "fail",
        }
    }

    /// New findings first, then by level (most severe first) and location.
    fn sorted(&self) -> Vec<&Finding> {
        let mut findings: Vec<_> = self.findings.iter().collect();
        findings.sort_by_key(|f| {
            (
                f.state,
                Reverse(f.level),
                &f.path,
                f.line,
                f.column,
                &f.tool,
                &f.rule_id,
            )
        });
        findings
    }

    fn counts(&self) -> [(&'static str, usize); 7] {
        let count =
            |pred: &dyn Fn(&Finding) -> bool| self.findings.iter().filter(|f| pred(f)).count();
        [
            ("findings", self.findings.len()),
            ("new", count(&|f| f.state == State::New)),
            ("baselined", count(&|f| f.state == State::Baselined)),
            ("error", count(&|f| level_str(f.level) == "error")),
            ("warning", count(&|f| level_str(f.level) == "warning")),
            ("note", count(&|f| level_str(f.level) == "note")),
            ("tool_errors", self.tool_errors.len()),
        ]
    }

    pub fn json(&self) -> Value {
        let counts: serde_json::Map<String, Value> = self
            .counts()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.into()))
            .collect();
        let mut json = json!({
            "schema_version": SCHEMA_VERSION,
            "command": self.command,
            "verdict": self.verdict_name(),
            "exit_code": self.exit_code(),
            "generated_at": self.generated_at,
            "tools": self.tools,
            "environment": self.environment,
            "counts": counts,
            "findings": self.sorted(),
            "tool_errors": self.tool_errors,
        });
        if let Some(coverage) = self.coverage {
            json["coverage"] = coverage.json();
        }
        if let Some(benchmarks) = self.benchmarks {
            json["benchmarks"] = benchmarks.iter().map(Benchmark::json).collect();
        }
        if let Some(comparison) = self.comparison {
            json["comparison"] = comparison.iter().map(BenchVerdict::json).collect();
        }
        if let Some(matrix) = self.matrix {
            json["matrix"] = matrix.iter().map(MatrixEntry::json).collect();
        }
        if let Some(sizes) = self.sizes {
            json["sizes"] = sizes.iter().map(TargetSize::json).collect();
        }
        if let Some(size_comparison) = self.size_comparison {
            json["size_comparison"] = size_comparison.iter().map(TargetDelta::json).collect();
        }
        if let Some(abi) = self.abi {
            json["abi"] = abi.iter().map(LibraryAbi::json).collect();
        }
        if let Some(abi_comparison) = self.abi_comparison {
            json["abi_comparison"] = abi_comparison.iter().map(LibraryDiff::json).collect();
        }
        if let Some(build_time) = self.build_time {
            json["build_time"] = build_time.json();
        }
        if let Some(build_time_comparison) = self.build_time_comparison {
            json["build_time_comparison"] = build_time_comparison.json();
        }
        if let Some(mem) = self.mem {
            json["mem"] = mem.json();
        }
        if let Some(mem_comparison) = self.mem_comparison {
            json["mem_comparison"] = mem_comparison.json();
        }
        json
    }

    pub fn markdown(&self) -> String {
        let mut md = format!(
            "# temper {}: {}\n\nExit code {}. Generated {}.\n\n",
            self.command,
            self.verdict_name(),
            self.exit_code(),
            self.generated_at
        );
        let counts = self.counts();
        table(
            &mut md,
            &counts.map(|(k, _)| k),
            [counts.map(|(_, v)| v.to_string()).to_vec()],
        );
        md.push_str("\n## Tools\n\n");
        table(
            &mut md,
            &["Tool", "Version"],
            self.tools
                .iter()
                .map(|t| vec![t.name.clone(), t.version.clone()]),
        );
        md.push_str("\n## Environment\n\n");
        table(
            &mut md,
            &["Key", "Value"],
            self.environment
                .iter()
                .map(|(k, v)| vec![k.clone(), v.clone()]),
        );
        if let Some(c) = self.coverage {
            md.push_str("\n## Coverage\n\n");
            let total = vec![
                "Total".to_owned(),
                c.lines.describe(),
                c.functions.describe(),
            ];
            let files = c
                .files
                .iter()
                .map(|f| vec![f.path.clone(), f.lines.describe(), f.functions.describe()]);
            table(
                &mut md,
                &["File", "Lines", "Functions"],
                std::iter::once(total).chain(files),
            );
            if let Some(d) = &c.diff {
                md.push_str(&format!("\n### Diff coverage (since {})\n\n", d.base_ref));
                let diff_total = vec!["Total".to_owned(), d.lines.describe(), "-".to_owned()];
                let diff_files = d.files.iter().map(|f| {
                    vec![
                        f.path.clone(),
                        f.lines.describe(),
                        crate::dynamic::coverage::format_line_ranges(&f.uncovered_lines),
                    ]
                });
                table(
                    &mut md,
                    &["File", "Diff lines", "Uncovered lines"],
                    std::iter::once(diff_total).chain(diff_files),
                );
            }
        }
        if let Some(benchmarks) = self.benchmarks {
            md.push_str("\n## Benchmarks\n\n");
            let rows = benchmarks.iter().map(|b| {
                vec![
                    b.name.clone(),
                    b.executable.clone(),
                    format!("{:.1} ns", b.median_ns),
                    format!("{:.2}%", b.cv * 100.0),
                    b.repetitions.to_string(),
                ]
            });
            let header = ["Benchmark", "Executable", "Median", "CV", "Repetitions"];
            table(&mut md, &header, rows);
        }
        if let Some(comparison) = self.comparison {
            md.push_str("\n## Benchmark comparison\n\n");
            let fmt_ns = |v: Option<f64>| v.map_or_else(|| "-".into(), |x| format!("{x:.1} ns"));
            let rows = comparison.iter().map(|v| {
                vec![
                    v.benchmark.clone(),
                    v.executable.clone(),
                    fmt_ns(v.median_base),
                    fmt_ns(v.median_head),
                    v.delta_pct
                        .map_or_else(|| "-".into(), |d| format!("{d:+.2}%")),
                    v.p_value.map_or_else(|| "-".into(), |p| format!("{p:.4}")),
                    v.class.as_str().to_owned(),
                ]
            });
            let header = [
                "Benchmark",
                "Executable",
                "Base",
                "Head",
                "Delta",
                "p-value",
                "Class",
            ];
            table(&mut md, &header, rows);
        }
        if let Some(matrix) = self.matrix {
            md.push_str("\n## Target matrix\n\n");
            let summary_rows = matrix.iter().map(|m| {
                vec![
                    m.target.clone(),
                    m.arch.clone(),
                    m.host.clone(),
                    m.verdict_name().to_owned(),
                    m.benchmark_count().to_string(),
                    m.regression_count().to_string(),
                    m.report_path.clone(),
                ]
            });
            table(
                &mut md,
                &[
                    "Target",
                    "Arch",
                    "Host",
                    "Verdict",
                    "Benchmarks",
                    "Regressions",
                    "Report",
                ],
                summary_rows,
            );

            let mut names = BTreeSet::new();
            for entry in matrix {
                if let Some(bs) = &entry.benchmarks {
                    for b in bs {
                        names.insert(b.name.clone());
                    }
                }
                if let Some(cs) = &entry.comparison {
                    for c in cs {
                        names.insert(c.benchmark.clone());
                    }
                }
            }
            if !names.is_empty() {
                md.push_str("\n## Cross-target comparison\n\n");
                let mut header_owned = Vec::with_capacity(matrix.len() + 1);
                header_owned.push("Benchmark".to_owned());
                for m in matrix {
                    header_owned.push(format!("{} ({})", m.target, m.arch));
                }
                let header_refs: Vec<&str> = header_owned.iter().map(String::as_str).collect();
                let rows = names.iter().map(|name| {
                    let mut row = Vec::with_capacity(matrix.len() + 1);
                    row.push(name.clone());
                    for entry in matrix {
                        let cell = if let Some(cs) = &entry.comparison {
                            cs.iter().find(|c| &c.benchmark == name).map_or_else(
                                || "-".to_owned(),
                                |c| match c.delta_pct {
                                    Some(d) => format!("{d:+.1}% ({})", c.class.as_str()),
                                    None => c.class.as_str().to_owned(),
                                },
                            )
                        } else if let Some(bs) = &entry.benchmarks {
                            bs.iter().find(|b| &b.name == name).map_or_else(
                                || "-".to_owned(),
                                |b| format!("{:.1} ns", b.median_ns),
                            )
                        } else {
                            "-".to_owned()
                        };
                        row.push(cell);
                    }
                    row
                });
                table(&mut md, &header_refs, rows);
            }
        }
        if let Some(sizes) = self.sizes {
            md.push_str("\n## Binary sizes\n\n");
            let rows = sizes.iter().map(|t| {
                vec![
                    t.target.clone(),
                    t.kind.clone(),
                    fmt_bytes(t.sections.text),
                    fmt_bytes(t.sections.rodata),
                    fmt_bytes(t.sections.data),
                    fmt_bytes(t.sections.bss),
                    fmt_bytes(t.sections.total),
                    t.stripped_bytes.map_or_else(|| "-".into(), fmt_bytes),
                    fmt_bytes(t.file_bytes),
                ]
            });
            table(
                &mut md,
                &[
                    "Target", "Kind", ".text", ".rodata", ".data", ".bss", "Total", "Stripped",
                    "File",
                ],
                rows,
            );
            if self.size_comparison.is_none() {
                for t in sizes {
                    if t.top_symbols.is_empty() {
                        continue;
                    }
                    md.push_str(&format!("\n### Top symbols: {}\n\n", t.target));
                    let sym_rows = t.top_symbols.iter().map(|s| {
                        let tag = if s.is_template { "template" } else { "" };
                        vec![
                            s.name.clone(),
                            s.kind.to_string(),
                            fmt_bytes(s.bytes),
                            tag.to_owned(),
                        ]
                    });
                    table(&mut md, &["Symbol", "Type", "Size", "Tag"], sym_rows);
                }
            }
        }
        if let Some(deltas) = self.size_comparison {
            md.push_str("\n## Size comparison\n\n");
            let fmt_opt = |v: Option<u64>| v.map_or_else(|| "-".into(), fmt_bytes);
            let fmt_d = |v: Option<i64>| v.map_or_else(|| "-".into(), fmt_delta_bytes);
            let rows = deltas.iter().map(|d| {
                vec![
                    d.target.clone(),
                    fmt_opt(d.base_total),
                    fmt_opt(d.head_total),
                    fmt_d(d.delta_total),
                    d.delta_pct
                        .map_or_else(|| "-".into(), |p| format!("{p:+.2}%")),
                    fmt_d(d.delta_text),
                    fmt_d(d.delta_rodata),
                    fmt_d(d.delta_data),
                    fmt_d(d.delta_bss),
                    fmt_d(d.delta_stripped),
                    d.class.as_str().to_owned(),
                ]
            });
            table(
                &mut md,
                &[
                    "Target",
                    "Base",
                    "Head",
                    "Delta",
                    "Delta %",
                    "Δ.text",
                    "Δ.rodata",
                    "Δ.data",
                    "Δ.bss",
                    "ΔStripped",
                    "Class",
                ],
                rows,
            );
            for d in deltas {
                if d.top_symbol_deltas.is_empty() {
                    continue;
                }
                md.push_str(&format!("\n### Top symbol deltas: {}\n\n", d.target));
                let sym_rows = d.top_symbol_deltas.iter().map(|s| {
                    let tag = if s.is_template { "template" } else { "" };
                    vec![
                        s.name.clone(),
                        s.kind.to_string(),
                        fmt_bytes(s.base_bytes),
                        fmt_bytes(s.head_bytes),
                        fmt_delta_bytes(s.delta_bytes),
                        tag.to_owned(),
                    ]
                });
                table(
                    &mut md,
                    &["Symbol", "Type", "Base", "Head", "Delta", "Tag"],
                    sym_rows,
                );
            }
        }
        if let Some(libs) = self.abi {
            if self.abi_comparison.is_none() {
                md.push_str("\n## Shared-library ABI inventory\n\n");
                let rows = libs.iter().map(|l| {
                    vec![
                        l.target.clone(),
                        l.artifact.clone(),
                        l.symbols.len().to_string(),
                    ]
                });
                table(&mut md, &["Library", "Artifact", "Exported symbols"], rows);
            }
        }
        if let Some(diffs) = self.abi_comparison {
            md.push_str("\n## ABI comparison\n\n");
            let fmt_cnt = |c: Option<usize>| c.map_or_else(|| "-".into(), |n| n.to_string());
            let rows = diffs.iter().map(|d| {
                vec![
                    d.target.clone(),
                    fmt_cnt(d.base_count),
                    fmt_cnt(d.head_count),
                    d.removed.len().to_string(),
                    d.changed.len().to_string(),
                    d.added.len().to_string(),
                    d.class.as_str().to_owned(),
                ]
            });
            table(
                &mut md,
                &[
                    "Library", "Base", "Head", "Removed", "Changed", "Added", "Class",
                ],
                rows,
            );
            for d in diffs {
                let mut detail_rows = Vec::new();
                for s in &d.removed {
                    detail_rows.push(vec![
                        "removed".to_owned(),
                        s.kind.to_string(),
                        s.demangled.clone(),
                        s.detail.clone(),
                    ]);
                }
                for s in &d.changed {
                    detail_rows.push(vec![
                        "changed".to_owned(),
                        s.kind.to_string(),
                        s.demangled.clone(),
                        s.detail.clone(),
                    ]);
                }
                for s in &d.added {
                    detail_rows.push(vec![
                        "added".to_owned(),
                        s.kind.to_string(),
                        s.demangled.clone(),
                        s.detail.clone(),
                    ]);
                }
                if !detail_rows.is_empty() {
                    md.push_str(&format!("\n### Symbol changes: {}\n\n", d.target));
                    table(
                        &mut md,
                        &["Change", "Type", "Symbol", "Detail"],
                        detail_rows,
                    );
                }
                if let Some(summary) = &d.abidiff_summary {
                    md.push_str(&format!(
                        "\n### abidiff summary: {}\n\n```text\n{summary}\n```\n",
                        d.target
                    ));
                }
            }
        }
        if let Some(cmp) = self.build_time_comparison {
            md.push_str("\n## Build-Time Comparison\n\n");
            let wall_delta = cmp.head_wall_ms as i64 - cmp.base_wall_ms as i64;
            let wall_pct = if cmp.base_wall_ms == 0 {
                if cmp.head_wall_ms == 0 { 0.0 } else { 100.0 }
            } else {
                (wall_delta as f64 / cmp.base_wall_ms as f64) * 100.0
            };
            let rows = vec![
                vec![
                    "Total TU compile time".to_owned(),
                    fmt_ms(cmp.base_total_ms),
                    fmt_ms(cmp.head_total_ms),
                    format!("{} ({:+.1}%)", fmt_delta_ms(cmp.delta_ms), cmp.delta_pct),
                    cmp.class.as_str().to_owned(),
                ],
                vec![
                    "Wall-clock build time".to_owned(),
                    fmt_ms(cmp.base_wall_ms),
                    fmt_ms(cmp.head_wall_ms),
                    format!("{} ({:+.1}%)", fmt_delta_ms(wall_delta), wall_pct),
                    "-".to_owned(),
                ],
            ];
            table(&mut md, &["Metric", "Base", "Head", "Delta", "Class"], rows);
            if !cmp.reasons.is_empty() {
                md.push('\n');
                for r in &cmp.reasons {
                    md.push_str(&format!("- Gate: {r}\n"));
                }
            }
            if !cmp.top_regressions.is_empty() {
                md.push_str("\n### Slowest Regressing Translation Units\n\n");
                let rows = cmp.top_regressions.iter().map(|u| {
                    vec![
                        u.source.clone(),
                        fmt_ms(u.base_ms),
                        fmt_ms(u.head_ms),
                        fmt_delta_ms(u.delta_ms),
                    ]
                });
                table(&mut md, &["Source", "Base", "Head", "Delta"], rows);
            }
        }
        if let Some(bt) = self.build_time {
            md.push_str("\n## Build-Time Profile\n\n");
            let trace_label = if bt.has_time_trace {
                "Clang -ftime-trace + .ninja_log"
            } else {
                ".ninja_log"
            };
            table(
                &mut md,
                &["Metric", "Value"],
                vec![
                    vec!["Wall-clock build time".into(), fmt_ms(bt.wall_ms)],
                    vec!["Total TU compile time".into(), fmt_ms(bt.total_tu_ms)],
                    vec!["Translation units".into(), bt.unit_count.to_string()],
                    vec!["Trace source".into(), trace_label.into()],
                ],
            );
            if !bt.gate_reasons.is_empty() && self.build_time_comparison.is_none() {
                md.push('\n');
                for r in &bt.gate_reasons {
                    md.push_str(&format!("- Gate: {r}\n"));
                }
            }
            if bt.units.is_empty() {
                md.push_str("\nNo timed translation units were recorded.\n");
            } else {
                md.push_str("\n### Slowest Translation Units\n\n");
                if bt.has_time_trace {
                    let rows = bt.units.iter().take(bt.top).map(|u| {
                        vec![
                            u.source.clone(),
                            fmt_ms(u.duration_ms),
                            u.frontend_ms.map_or_else(|| "-".into(), fmt_ms),
                            u.backend_ms.map_or_else(|| "-".into(), fmt_ms),
                        ]
                    });
                    table(&mut md, &["Source", "Total", "Frontend", "Backend"], rows);
                } else {
                    let rows = bt
                        .units
                        .iter()
                        .take(bt.top)
                        .map(|u| vec![u.source.clone(), fmt_ms(u.duration_ms)]);
                    table(&mut md, &["Source", "Total"], rows);
                }
            }
            if !bt.headers.is_empty() {
                md.push_str("\n### Heaviest Headers (-ftime-trace)\n\n");
                let rows = bt
                    .headers
                    .iter()
                    .take(bt.top)
                    .map(|h| vec![h.header.clone(), fmt_ms(h.total_ms), h.count.to_string()]);
                table(&mut md, &["Header", "Total (inclusive)", "Includes"], rows);
            }
            if !bt.templates.is_empty() {
                md.push_str("\n### Heaviest Template Instantiations (-ftime-trace)\n\n");
                let rows = bt
                    .templates
                    .iter()
                    .take(bt.top)
                    .map(|t| vec![t.name.clone(), fmt_ms(t.total_ms), t.count.to_string()]);
                table(&mut md, &["Template", "Total", "Count"], rows);
            }
            if !bt.has_time_trace && bt.unit_count > 0 {
                md.push_str(
                    "\n_Note: Header and template breakdowns require Clang (`-ftime-trace`)._\n",
                );
            }
        }
        if let Some(cmp) = self.mem_comparison {
            md.push_str("\n## Memory Comparison\n\n");
            let rows = cmp.deltas.iter().map(|d| {
                let peak_delta = match d.peak_delta_pct {
                    Some(pct) => format!("{} ({pct:+.1}%)", fmt_delta_bytes(d.peak_delta_bytes)),
                    None => fmt_delta_bytes(d.peak_delta_bytes),
                };
                let alloc_delta = match d.allocs_delta_pct {
                    Some(pct) => format!("{:+} ({pct:+.1}%)", d.allocs_delta),
                    None => format!("{:+}", d.allocs_delta),
                };
                vec![
                    d.name.clone(),
                    d.base_peak_bytes.map_or_else(|| "-".into(), fmt_bytes),
                    d.head_peak_bytes.map_or_else(|| "-".into(), fmt_bytes),
                    peak_delta,
                    alloc_delta,
                    d.status.as_str().to_owned(),
                ]
            });
            table(
                &mut md,
                &[
                    "Test",
                    "Base Peak",
                    "Head Peak",
                    "Peak Delta",
                    "Allocs Delta",
                    "Status",
                ],
                rows,
            );
            if !cmp.gate_reasons.is_empty() {
                md.push('\n');
                for r in &cmp.gate_reasons {
                    md.push_str(&format!("- Gate: {r}\n"));
                }
            }
        }
        if let Some(mem) = self.mem {
            md.push_str("\n## Memory Profile\n\n");
            if mem.tests.is_empty() {
                md.push_str("No tests were profiled.\n");
            } else {
                let rows = mem.tests.iter().map(|t| {
                    vec![
                        t.name.clone(),
                        fmt_bytes(t.peak_bytes),
                        fmt_bytes(t.total_bytes),
                        t.total_blocks.to_string(),
                        fmt_bytes(t.end_bytes),
                    ]
                });
                table(
                    &mut md,
                    &["Test", "Peak Heap", "Total Allocated", "Allocs", "At Exit"],
                    rows,
                );
                if !mem.gate_reasons.is_empty() && self.mem_comparison.is_none() {
                    md.push('\n');
                    for r in &mem.gate_reasons {
                        md.push_str(&format!("- Gate: {r}\n"));
                    }
                }
                for t in &mem.tests {
                    if !t.top_sites.is_empty() {
                        md.push_str(&format!("\n### Top Allocation Sites: `{}`\n\n", t.name));
                        let site_rows = t.top_sites.iter().map(|s| {
                            vec![
                                s.location.clone(),
                                fmt_bytes(s.peak_bytes),
                                fmt_bytes(s.total_bytes),
                                s.total_blocks.to_string(),
                            ]
                        });
                        table(&mut md, &["Location", "Peak", "Total", "Allocs"], site_rows);
                    }
                }
            }
        }
        if !self.findings.is_empty() {
            md.push_str("\n## Findings\n\n");
            let rows = self.sorted().into_iter().map(|f| {
                let state = match f.state {
                    State::New => "new",
                    State::Baselined => "baselined",
                };
                let mut location = f.path.clone();
                for n in [f.line, f.column].into_iter().take_while(|&n| n > 0) {
                    location.push_str(&format!(":{n}"));
                }
                let rule = format!("{}: {}", f.tool, f.rule_id);
                vec![
                    state.into(),
                    level_str(f.level).into(),
                    location,
                    rule,
                    f.message.clone(),
                ]
            });
            table(
                &mut md,
                &["State", "Level", "Location", "Rule", "Message"],
                rows,
            );
        }
        if !self.tool_errors.is_empty() {
            md.push_str("\n## Tool errors\n\n");
            let rows = self
                .tool_errors
                .iter()
                .map(|e| vec![e.tool.clone(), e.path.clone(), e.message.clone()]);
            table(&mut md, &["Tool", "Path", "Message"], rows);
        }
        md
    }

    /// Writes both files under `<out>/<command>/`, then appends `report.md` to `step_summary`.
    pub fn write(&self, out_dir: &Path, step_summary: Option<&Path>) -> Result<()> {
        let dir = out_dir.join(self.command);
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let json = serde_json::to_string_pretty(&self.json()).expect("report serializes") + "\n";
        let md = self.markdown();
        for (name, text) in [("report.json", &json), ("report.md", &md)] {
            let path = dir.join(name);
            fs::write(&path, text).map_err(|e| Error::io(path, e))?;
        }
        if let Some(path) = step_summary {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| write!(f, "\n{md}"))
                .map_err(|e| Error::io(path, e))?;
        }
        crate::annotations::emit(self);
        Ok(())
    }
}

/// Base environment metadata shared by every subcommand report.
pub fn base_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("os".to_owned(), std::env::consts::OS.to_owned()),
        ("arch".to_owned(), std::env::consts::ARCH.to_owned()),
        ("temper".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ])
}

fn fmt_bytes(b: u64) -> String {
    if b >= 1024 * 1024 {
        format!("{:.2} MiB ({b} B)", b as f64 / (1024.0 * 1024.0))
    } else if b >= 1024 {
        format!("{:.1} KiB ({b} B)", b as f64 / 1024.0)
    } else {
        format!("{b} B")
    }
}

fn fmt_delta_bytes(d: i64) -> String {
    if d == 0 {
        return "0 B".to_owned();
    }
    let sign = if d > 0 { "+" } else { "-" };
    let abs = d.unsigned_abs();
    if abs >= 1024 * 1024 {
        format!("{sign}{:.2} MiB ({d:+} B)", abs as f64 / (1024.0 * 1024.0))
    } else if abs >= 1024 {
        format!("{sign}{:.1} KiB ({d:+} B)", abs as f64 / 1024.0)
    } else {
        format!("{d:+} B")
    }
}

fn fmt_ms(ms: u64) -> String {
    if ms >= 1000 {
        format!("{:.2} s ({ms} ms)", ms as f64 / 1000.0)
    } else {
        format!("{ms} ms")
    }
}

fn fmt_delta_ms(d: i64) -> String {
    if d == 0 {
        return "0 ms".to_owned();
    }
    let sign = if d > 0 { "+" } else { "-" };
    let abs = d.unsigned_abs();
    if abs >= 1000 {
        format!("{sign}{:.2} s ({d:+} ms)", abs as f64 / 1000.0)
    } else {
        format!("{d:+} ms")
    }
}

/// Appends a Markdown table; cell text is escaped so it cannot break the row.
fn table(md: &mut String, header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    // GitHub renders `<...>` as HTML, `\|` as a cell break and `*p` as emphasis: escape them.
    let cell = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '\\' | '|' | '*' | '_' | '`' | '[' => out.extend(['\\', c]),
                '<' => out.push_str("&lt;"),
                '\r' | '\n' => out.push(' '),
                c => out.push(c),
            }
        }
        out
    };
    md.push_str(&format!(
        "| {} |\n|{}\n",
        header.join(" | "),
        "---|".repeat(header.len())
    ));
    for row in rows {
        let row: Vec<_> = row.iter().map(|c| cell(c)).collect();
        md.push_str(&format!("| {} |\n", row.join(" | ")));
    }
}

/// The file named by `GITHUB_STEP_SUMMARY`, when set (R33).
pub fn step_summary() -> Option<PathBuf> {
    std::env::var_os("GITHUB_STEP_SUMMARY")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `now` as an RFC 3339 UTC timestamp, such as `2026-12-02T13:05:06Z`.
pub fn timestamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Civil date from days since 1970-01-01, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::Level;
    use crate::findings::tests::raw;
    use crate::findings::{Scope, gate, normalize};

    fn sample(
        dir: &Path,
    ) -> (
        Vec<Finding>,
        Vec<ToolError>,
        Vec<ToolInfo>,
        BTreeMap<String, String>,
    ) {
        let scope = Scope::new(dir, &[], &[]).unwrap();
        let mut input = vec![
            raw(
                "src/b.cpp",
                7,
                "bugprone-use-after-move",
                "'v' used after it was moved",
            ),
            raw(
                "src/a.cpp",
                3,
                "cert-err33-c",
                r"return value | ignored by std::vector<int>::at \",
            ),
            raw("src/a.cpp", 1, "style", "baselined one"),
        ];
        input[0].level = Level::Error;
        input[1].tool = "cppcheck".into();
        let mut findings = normalize(input, &scope);
        findings
            .iter_mut()
            .filter(|f| f.rule_id == "style")
            .for_each(|f| f.state = State::Baselined);
        let errors = vec![ToolError {
            tool: "clang-tidy".into(),
            path: "src/c.cpp".into(),
            message: "crashed (signal 11)".into(),
        }];
        let tools = vec![
            ToolInfo {
                name: "clang-tidy".into(),
                version: "23.1.6".into(),
            },
            ToolInfo {
                name: "cppcheck".into(),
                version: "2.22.0".into(),
            },
        ];
        let env = BTreeMap::from([("os".to_owned(), "linux".to_owned())]);
        (findings, errors, tools, env)
    }

    // R32: both files hold the verdict, counts, tool versions and environment; tool errors force
    // exit 3. R33: report.md is appended to the step summary file.
    #[test]
    fn r32_r33_writes_reports_and_step_summary() {
        let dir = tempfile::tempdir().unwrap();
        let (findings, errors, tools, env) = sample(dir.path());
        let report = Report {
            command: "static",
            verdict: gate(&findings, Level::Warning),
            tools: &tools,
            environment: &env,
            findings: &findings,
            tool_errors: &errors,
            generated_at: "2026-12-02T13:05:06Z",
            coverage: None,
            benchmarks: None,
            comparison: None,
            matrix: None,
            sizes: None,
            size_comparison: None,
            abi: None,
            abi_comparison: None,
            build_time: None,
            build_time_comparison: None,
            mem: None,
            mem_comparison: None,
        };
        let summary = dir.path().join("summary.md");
        fs::write(&summary, "previous step\n").unwrap();
        report.write(dir.path(), Some(&summary)).unwrap();

        let json = fs::read_to_string(dir.path().join("static/report.json")).unwrap();
        let md = fs::read_to_string(dir.path().join("static/report.md")).unwrap();
        insta::assert_snapshot!("report_json", json);
        insta::assert_snapshot!("report_md", md);
        assert_eq!(
            fs::read_to_string(&summary).unwrap(),
            format!("previous step\n\n{md}")
        );

        let clean = Report {
            tool_errors: &[],
            ..report
        };
        assert_eq!((clean.verdict_name(), clean.exit_code()), ("fail", 1));
    }

    #[test]
    fn r32_timestamp_is_rfc3339_utc() {
        let cases = [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_796_216_706, "2026-12-02T13:05:06Z"),
            (4_107_542_399, "2100-02-28T23:59:59Z"),
        ];
        for (secs, want) in cases {
            assert_eq!(timestamp(UNIX_EPOCH + Duration::from_secs(secs)), want);
        }
    }

    #[test]
    fn matrix_report_renders_summary_and_cross_target_table() {
        let env = base_environment();
        let matrix = vec![
            MatrixEntry {
                target: "local".into(),
                host: "local".into(),
                arch: "x86_64".into(),
                verdict: Verdict::Pass,
                report_path: "remotes/local/bench/report.md".into(),
                benchmarks: Some(vec![Benchmark {
                    name: "BM_Sum/64".into(),
                    executable: "sum_bench".into(),
                    median_ns: 12.5,
                    cv: 0.01,
                    repetitions: 5,
                }]),
                comparison: None,
            },
            MatrixEntry {
                target: "rpi4".into(),
                host: "pi@192.168.1.42".into(),
                arch: "aarch64".into(),
                verdict: Verdict::Pass,
                report_path: "remotes/rpi4/bench/report.md".into(),
                benchmarks: Some(vec![Benchmark {
                    name: "BM_Sum/64".into(),
                    executable: "sum_bench".into(),
                    median_ns: 48.0,
                    cv: 0.02,
                    repetitions: 5,
                }]),
                comparison: None,
            },
        ];
        let report = Report {
            command: "bench",
            verdict: Verdict::Pass,
            tools: &[],
            environment: &env,
            findings: &[],
            tool_errors: &[],
            generated_at: "2026-12-03T12:00:00Z",
            coverage: None,
            benchmarks: None,
            comparison: None,
            matrix: Some(&matrix),
            sizes: None,
            size_comparison: None,
            abi: None,
            abi_comparison: None,
            build_time: None,
            build_time_comparison: None,
            mem: None,
            mem_comparison: None,
        };
        let json = report.json();
        assert_eq!(json["matrix"].as_array().unwrap().len(), 2);
        assert_eq!(json["matrix"][1]["arch"], "aarch64");
        let md = report.markdown();
        assert!(md.contains("## Target matrix"), "{md}");
        assert!(md.contains("## Cross-target comparison"), "{md}");
        assert!(md.contains("local (x86_64)"), "{md}");
        assert!(md.contains("rpi4 (aarch64)"), "{md}");
        assert!(md.contains("12.5 ns"), "{md}");
        assert!(md.contains("48.0 ns"), "{md}");
    }
}
