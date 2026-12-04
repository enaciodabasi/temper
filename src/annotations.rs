//! GitHub Actions workflow-command annotations (`::error`, `::warning`, `::notice`) for inline
//! PR diff diagnostics and file-less gate failures.

use std::cmp::Reverse;
use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{OnceLock, RwLock};

use clap::ValueEnum;

use crate::abi::AbiClass;
use crate::bench::compare::Class as BenchClass;
use crate::config::Level;
use crate::error::Verdict;
use crate::findings::{Finding, State};
use crate::report::Report;
use crate::size::SizeClass;

/// Per-severity cap matching GitHub Actions' per-step limit (10 errors + 10 warnings).
pub const MAX_PER_LEVEL: usize = 10;

/// Controls when GitHub Actions workflow-command annotations are printed to stdout.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, ValueEnum)]
pub enum AnnotationsMode {
    /// Emit automatically when `GITHUB_ACTIONS=true` is set in the environment.
    #[default]
    Auto,
    /// Always emit GitHub Actions workflow commands (`::error`, `::warning`, `::notice`).
    Github,
    /// Never emit workflow commands.
    None,
}

impl AnnotationsMode {
    fn to_u8(self) -> u8 {
        match self {
            Self::Auto => 0,
            Self::Github => 1,
            Self::None => 2,
        }
    }

    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Github,
            2 => Self::None,
            _ => Self::Auto,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Github => "github",
            Self::None => "none",
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(0);
static PATH_PREFIX: OnceLock<RwLock<String>> = OnceLock::new();

fn prefix_lock() -> &'static RwLock<String> {
    PATH_PREFIX.get_or_init(|| RwLock::new(String::new()))
}

/// Configures the process-wide annotation mode (called once from `lib::run`).
pub fn set_mode(mode: AnnotationsMode) {
    MODE.store(mode.to_u8(), Ordering::Relaxed);
}

/// Configures the repo-relative prefix for `project.source_dir` when it is a subdirectory of
/// `project.root` (so `file=` paths match the repository root on PR diffs).
pub fn set_path_prefix(root: &Path, source_dir: &Path) {
    let prefix = source_dir
        .strip_prefix(root)
        .ok()
        .map(|rel| {
            rel.components()
                .map(|c| c.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
        })
        .unwrap_or_default();
    if let Ok(mut guard) = prefix_lock().write() {
        *guard = prefix;
    }
}

/// Returns `true` when GitHub Actions annotations should be emitted for this process.
pub fn is_enabled() -> bool {
    match AnnotationsMode::from_u8(MODE.load(Ordering::Relaxed)) {
        AnnotationsMode::Github => true,
        AnnotationsMode::None => false,
        AnnotationsMode::Auto => std::env::var("GITHUB_ACTIONS").ok().as_deref() == Some("true"),
    }
}

/// Emits GitHub Actions workflow commands for `report` to stdout when annotations are enabled.
pub fn emit(report: &Report<'_>) {
    if !is_enabled() {
        return;
    }
    let prefix = prefix_lock().read().map(|g| g.clone()).unwrap_or_default();
    for line in render(report, &prefix) {
        println!("{line}");
    }
}

/// Renders GitHub Actions workflow-command lines for `report`.
///
/// - Only `State::New` findings are emitted (baselined findings are skipped).
/// - Findings are sorted by severity (`error` -> `warning` -> `note`), capped at `MAX_PER_LEVEL`
///   per severity with a single overflow `::notice` if truncated.
/// - Non-finding gate failures (`coverage`, `bench`, `size`, `abi`, `build-time`, `mem`) emit
///   file-less `::error` workflow commands.
pub fn render(report: &Report<'_>, path_prefix: &str) -> Vec<String> {
    let mut lines = Vec::new();
    let mut emitted_errors = 0usize;
    let mut emitted_warnings = 0usize;
    let mut emitted_notices = 0usize;
    let mut omitted_findings = 0usize;

    let mut new_findings: Vec<&Finding> = report
        .findings
        .iter()
        .filter(|f| f.state == State::New)
        .collect();
    new_findings.sort_by_key(|f| {
        (
            Reverse(f.level),
            f.path.as_str(),
            f.line,
            f.column,
            f.tool.as_str(),
            f.rule_id.as_str(),
        )
    });

    for f in new_findings {
        let (cmd, count) = match f.level {
            Level::Error => ("error", &mut emitted_errors),
            Level::Warning => ("warning", &mut emitted_warnings),
            Level::Note => ("notice", &mut emitted_notices),
        };
        if *count >= MAX_PER_LEVEL {
            omitted_findings += 1;
            continue;
        }
        *count += 1;
        lines.push(format_finding(cmd, f, path_prefix));
    }

    if omitted_findings > 0 {
        lines.push(format_fileless(
            "notice",
            &format!("temper {}", report.command),
            &format!(
                "{omitted_findings} additional new finding(s) omitted (GitHub Actions per-step cap); see {}/report.md",
                report.command
            ),
        ));
    }

    // File-less gate errors for non-finding gates.
    let mut gate_errors: Vec<(String, String)> = Vec::new();

    if let Some(comparison) = report.comparison {
        for v in comparison {
            if v.class == BenchClass::Regression {
                let detail = match (v.delta_pct, v.median_base, v.median_head) {
                    (Some(pct), Some(base), Some(head)) => {
                        format!("regression {pct:+.1}% (base {base:.2} -> head {head:.2})")
                    }
                    _ => "performance regression detected".to_owned(),
                };
                gate_errors.push((format!("temper bench ({})", v.benchmark), detail));
            }
        }
    }

    if let Some(deltas) = report.size_comparison {
        for d in deltas {
            if d.class == SizeClass::Regression {
                let detail = if d.reasons.is_empty() {
                    "binary size regression".to_owned()
                } else {
                    d.reasons.join("; ")
                };
                gate_errors.push((format!("temper size ({})", d.target), detail));
            }
        }
    }

    if let Some(diffs) = report.abi_comparison {
        for d in diffs {
            if d.class == AbiClass::Breaking {
                let detail = if d.reasons.is_empty() {
                    "breaking ABI change detected".to_owned()
                } else {
                    d.reasons.join("; ")
                };
                gate_errors.push((format!("temper abi ({})", d.target), detail));
            }
        }
    }

    if let Some(cmp) = report.build_time_comparison {
        for r in &cmp.reasons {
            gate_errors.push(("temper build-time".to_owned(), r.clone()));
        }
    } else if let Some(bt) = report.build_time {
        for r in &bt.gate_reasons {
            gate_errors.push(("temper build-time".to_owned(), r.clone()));
        }
    }

    if let Some(cmp) = report.mem_comparison {
        for r in &cmp.gate_reasons {
            gate_errors.push(("temper mem".to_owned(), r.clone()));
        }
    } else if let Some(mem) = report.mem {
        for r in &mem.gate_reasons {
            gate_errors.push(("temper mem".to_owned(), r.clone()));
        }
    }

    // Fallback for head-only gates without per-item reasons (e.g. dynamic coverage gate or
    // head-only size max_bytes gate).
    if report.verdict == Verdict::GateFailed
        && gate_errors.is_empty()
        && emitted_errors == 0
        && emitted_warnings == 0
    {
        if let Some(cov) = report.coverage {
            let mut detail = format!("line coverage {:.1}%", cov.lines.percent());
            if let Some(diff) = &cov.diff {
                detail.push_str(&format!(", diff coverage {:.1}%", diff.lines.percent()));
            }
            detail.push_str(&format!("; see {}/report.md", report.command));
            gate_errors.push((format!("temper {} (coverage)", report.command), detail));
        } else {
            gate_errors.push((
                format!("temper {}", report.command),
                format!(
                    "{} gate failed; see {}/report.md",
                    report.command, report.command
                ),
            ));
        }
    }

    let mut omitted_gates = 0usize;
    for (title, msg) in gate_errors {
        if emitted_errors >= MAX_PER_LEVEL {
            omitted_gates += 1;
            continue;
        }
        emitted_errors += 1;
        lines.push(format_fileless("error", &title, &msg));
    }
    if omitted_gates > 0 {
        lines.push(format_fileless(
            "notice",
            &format!("temper {}", report.command),
            &format!(
                "{omitted_gates} additional gate failure(s) omitted; see {}/report.md",
                report.command
            ),
        ));
    }

    lines
}

fn format_finding(cmd: &str, f: &Finding, path_prefix: &str) -> String {
    let mut props = Vec::new();
    if !f.path.is_empty() && !f.path.starts_with('/') {
        let rel = if path_prefix.is_empty() {
            f.path.clone()
        } else {
            format!("{path_prefix}/{}", f.path)
        };
        props.push(format!("file={}", escape_property(&rel)));
    }
    if f.line > 0 {
        props.push(format!("line={}", f.line));
        if f.column > 0 {
            props.push(format!("col={}", f.column));
        }
    }
    let title = format!("{} ({})", f.tool, f.rule_id);
    props.push(format!("title={}", escape_property(&title)));
    format!("::{cmd} {}::{}", props.join(","), escape_data(&f.message))
}

fn format_fileless(cmd: &str, title: &str, message: &str) -> String {
    format!(
        "::{cmd} title={}::{}",
        escape_property(title),
        escape_data(message)
    )
}

fn escape_data(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            c => out.push(c),
        }
    }
    out
}

fn escape_property(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            ':' => out.push_str("%3A"),
            ',' => out.push_str("%2C"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;
    use crate::mem::MemProfile;

    fn empty_report<'a>(
        command: &'a str,
        verdict: Verdict,
        findings: &'a [Finding],
        env: &'a BTreeMap<String, String>,
    ) -> Report<'a> {
        Report {
            command,
            verdict,
            tools: &[],
            environment: env,
            findings,
            tool_errors: &[],
            generated_at: "2026-12-04T00:00:00Z",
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
        }
    }

    #[test]
    fn renders_new_findings_skips_baselined_and_escapes_special_chars() {
        let env = BTreeMap::new();
        let findings = vec![
            Finding {
                tool: "clang-tidy".into(),
                rule_id: "bugprone-foo".into(),
                level: Level::Warning,
                message: "50% bad\nline2".into(),
                path: "src/a.cpp".into(),
                line: 12,
                column: 5,
                fingerprint: "1111".into(),
                state: State::New,
            },
            Finding {
                tool: "cppcheck".into(),
                rule_id: "nullPointer".into(),
                level: Level::Error,
                message: "null deref".into(),
                path: "src/b.cpp".into(),
                line: 7,
                column: 0,
                fingerprint: "2222".into(),
                state: State::New,
            },
            Finding {
                tool: "compiler-warnings".into(),
                rule_id: "-Wunused-variable".into(),
                level: Level::Warning,
                message: "legacy".into(),
                path: "src/old.cpp".into(),
                line: 1,
                column: 1,
                fingerprint: "3333".into(),
                state: State::Baselined,
            },
        ];
        let rep = empty_report("static", Verdict::GateFailed, &findings, &env);
        let lines = render(&rep, "cpp");
        assert_eq!(lines.len(), 2);
        // Errors are sorted before warnings.
        assert_eq!(
            lines[0],
            "::error file=cpp/src/b.cpp,line=7,title=cppcheck (nullPointer)::null deref"
        );
        assert_eq!(
            lines[1],
            "::warning file=cpp/src/a.cpp,line=12,col=5,title=clang-tidy (bugprone-foo)::50%25 bad%0Aline2"
        );
    }

    #[test]
    fn caps_findings_per_level_and_emits_overflow_notice() {
        let env = BTreeMap::new();
        let findings: Vec<Finding> = (1..=13)
            .map(|i| Finding {
                tool: "compiler-warnings".into(),
                rule_id: "-Wunused-variable".into(),
                level: Level::Warning,
                message: format!("unused {i}"),
                path: "a.cpp".into(),
                line: i,
                column: 1,
                fingerprint: format!("{i:04}"),
                state: State::New,
            })
            .collect();
        let rep = empty_report("static", Verdict::GateFailed, &findings, &env);
        let lines = render(&rep, "");
        assert_eq!(lines.len(), MAX_PER_LEVEL + 1);
        assert!(
            lines
                .last()
                .unwrap()
                .starts_with("::notice title=temper static::3 additional")
        );
    }

    #[test]
    fn renders_fileless_gate_errors_for_non_finding_commands() {
        let env = BTreeMap::new();
        let mut mem = MemProfile::default();
        mem.gate_reasons
            .push("alloc_test: peak heap grew +40.0% > max_peak_delta_pct 10.0%".into());
        let mut rep = empty_report("mem", Verdict::GateFailed, &[], &env);
        rep.mem = Some(&mem);
        let lines = render(&rep, "");
        assert_eq!(
            lines,
            vec![
                "::error title=temper mem::alloc_test: peak heap grew +40.0%25 > max_peak_delta_pct 10.0%25"
            ]
        );
    }
}
