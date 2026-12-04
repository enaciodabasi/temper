//! Static analyzers: each runs over the project's translation units and reports raw findings
//! and per-unit tool errors (R12, R19).

pub mod clang_format;
pub mod clang_tidy;
pub mod compiler_warnings;
pub mod cppcheck;
pub mod gcc_analyzer;
pub mod iwyu;

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use crate::compdb::Unit;
use crate::config::{StaticConfig, StaticTool};
use crate::error::Result;
use crate::exec::{self, Runner};
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

/// What every analyzer gets.
pub struct Ctx<'a> {
    pub runner: &'a (dyn Runner + Sync),
    /// Canonical source root.
    pub source: &'a Path,
    /// Canonical output directory.
    pub out: &'a Path,
    /// Directory holding the clang-family `compile_commands.json` of the project units.
    pub db_dir: &'a Path,
    /// Build directory for the static profile (used to read `.ninja_deps` for caching).
    pub build_dir: Option<&'a Path>,
    /// Probed `clang-tidy` version string (used as part of the clang-tidy cache key).
    pub clang_tidy_version: Option<&'a str>,
    pub units: &'a [Unit],
    pub jobs: usize,
    pub config: &'a StaticConfig,
    /// When true, analyzers that support auto-fix (`clang-format`, `clang-tidy`) edit files in
    /// place.
    pub fix: bool,
}

#[derive(Debug, Default)]
pub struct Output {
    pub findings: Vec<RawFinding>,
    pub errors: Vec<ToolError>,
    /// Why the analyzer did not run, shown in place of its version in the report.
    pub skipped: Option<String>,
    /// Optional tool version override reported by the analyzer itself (e.g. probed compiler).
    pub version: Option<String>,
}

pub trait Analyzer: Sync {
    fn name(&self) -> &'static str;
    fn tool(&self) -> Tool;
    fn run(&self, ctx: &Ctx) -> Result<Output>;
}

/// The analyzer for `tool`; `None` for analyzers not built yet.
pub fn analyzer(tool: StaticTool) -> Option<&'static dyn Analyzer> {
    match tool {
        StaticTool::ClangTidy => Some(&clang_tidy::ClangTidy),
        StaticTool::Cppcheck => Some(&cppcheck::Cppcheck),
        StaticTool::GccAnalyzer => Some(&gcc_analyzer::GccAnalyzer),
        StaticTool::ClangFormat => Some(&clang_format::ClangFormat),
        StaticTool::Iwyu => Some(&iwyu::Iwyu),
        StaticTool::CompilerWarnings => Some(&compiler_warnings::CompilerWarnings),
    }
}

/// Runs `job` over `items` on at most `jobs` threads; results keep the input order (R12).
pub fn parallel<T: Sync, R: Send>(
    items: &[T],
    jobs: usize,
    job: impl Fn(&T) -> R + Sync,
) -> Vec<R> {
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<R>>> = Mutex::new(items.iter().map(|_| None).collect());
    thread::scope(|s| {
        for _ in 0..jobs.clamp(1, items.len().max(1)) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(item) = items.get(i) else { break };
                    let result = job(item);
                    results.lock().expect("results lock poisoned")[i] = Some(result);
                }
            });
        }
    });
    let results = results.into_inner().expect("results lock poisoned");
    results
        .into_iter()
        .map(|r| r.expect("every item ran"))
        .collect()
}

/// Why a tool run failed: its status and the most telling line of its output.
pub(crate) fn failure(out: &exec::Output) -> String {
    let status = match out.status {
        _ if out.timed_out => "timed out".to_owned(),
        None => "killed by a signal".to_owned(),
        Some(code) => format!("exit {code}"),
    };
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    let line = text
        .lines()
        .find(|l| l.contains("error"))
        .or_else(|| text.lines().rev().find(|l| !l.trim().is_empty()));
    match line {
        Some(line) => format!("{status}: {}", line.trim()),
        None => status,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // R12: no more than `jobs` items run at once, and results keep the input order.
    #[test]
    fn r12_parallel_respects_jobs_and_order() {
        let (active, peak) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let items: Vec<usize> = (0..12).collect();
        let out = parallel(&items, 3, |&i| {
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            thread::sleep(Duration::from_millis(20));
            active.fetch_sub(1, Ordering::SeqCst);
            i * 2
        });
        assert_eq!(out, items.iter().map(|i| i * 2).collect::<Vec<_>>());
        assert!(
            (2..=3).contains(&peak.load(Ordering::SeqCst)),
            "peak {}",
            peak.load(Ordering::SeqCst)
        );
    }
}
