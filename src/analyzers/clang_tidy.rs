//! clang-tidy: one process per translation unit, text output parsed into findings (R12, R19),
//! with an optional content-addressed per-TU cache under `<out>/cache/clang-tidy/`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::sync::atomic::{AtomicU64, Ordering};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Analyzer, Ctx, Output, failure, parallel};
use crate::changed;
use crate::compdb::{self, Unit};
use crate::config::Level;
use crate::error::Result;
use crate::exec::Cmd;
use crate::findings::{RawFinding, ToolError};
use crate::toolchain::Tool;

/// Checks used when the project has no `.clang-tidy` and `static.clang_tidy_checks` is unset.
pub const DEFAULT_CHECKS: &str = "-*,bugprone-*,clang-analyzer-*,cert-*,concurrency-*,performance-*,\
portability-*,-bugprone-easily-swappable-parameters";

const CACHE_SCHEMA: u32 = 1;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

static DIAGNOSTIC: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.+?):(\d+):(\d+): (warning|error|note): (.*?)(?: \[([^\]\s]+)\])?$")
        .expect("valid regex")
});

pub struct ClangTidy;

#[derive(Debug, Serialize, Deserialize)]
struct CacheEntry {
    schema: u32,
    findings: Vec<CachedFinding>,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedFinding {
    rule_id: String,
    level: String,
    message: String,
    path: String,
    line: u32,
    column: u32,
}

impl From<&RawFinding> for CachedFinding {
    fn from(f: &RawFinding) -> Self {
        let level = match f.level {
            Level::Error => "error",
            Level::Warning => "warning",
            Level::Note => "note",
        };
        Self {
            rule_id: f.rule_id.clone(),
            level: level.to_owned(),
            message: f.message.clone(),
            path: f.path.to_string_lossy().into_owned(),
            line: f.line,
            column: f.column,
        }
    }
}

impl From<CachedFinding> for RawFinding {
    fn from(c: CachedFinding) -> Self {
        let level = match c.level.as_str() {
            "error" => Level::Error,
            "note" => Level::Note,
            _ => Level::Warning,
        };
        Self {
            tool: "clang-tidy".into(),
            rule_id: c.rule_id,
            level,
            message: c.message,
            path: PathBuf::from(c.path),
            line: c.line,
            column: c.column,
        }
    }
}

enum UnitRun {
    Cached(Vec<RawFinding>),
    Executed(crate::exec::Output, Option<String>),
}

impl Analyzer for ClangTidy {
    fn name(&self) -> &'static str {
        "clang-tidy"
    }

    fn tool(&self) -> Tool {
        Tool::ClangTidy
    }

    fn run(&self, ctx: &Ctx) -> Result<Output> {
        let header_filter = format!(
            "--header-filter=^{}/",
            regex::escape(&ctx.source.to_string_lossy())
        );
        let checks = match (
            &ctx.config.clang_tidy_checks,
            ctx.source.join(".clang-tidy").is_file(),
        ) {
            (Some(checks), _) => Some(checks.as_str()),
            (None, true) => None,
            (None, false) => Some(DEFAULT_CHECKS),
        };

        let cache_dir = ctx.out.join("cache").join("clang-tidy");
        let ninja_deps = if ctx.config.clang_tidy_cache && !ctx.fix {
            match (ctx.build_dir, ctx.clang_tidy_version) {
                (Some(bd), Some(_)) => changed::load_ninja_deps(ctx.runner, bd),
                _ => None,
            }
        } else {
            None
        };

        // Serialize --fix runs so parallel TUs do not race when editing shared headers.
        let jobs = if ctx.fix { 1 } else { ctx.jobs };
        let runs = parallel(ctx.units, jobs, |unit| -> Result<UnitRun> {
            let key = match (&ninja_deps, ctx.clang_tidy_version) {
                (Some(deps_map), Some(ver)) => {
                    changed::unit_deps(unit, deps_map).and_then(|deps| {
                        cache_key(ctx.source, unit, &deps, ver, &header_filter, checks)
                    })
                }
                _ => None,
            };
            if let Some(k) = &key {
                if let Some(cached) = read_cache(&cache_dir, k) {
                    return Ok(UnitRun::Cached(cached));
                }
            }

            let mut cmd = Cmd::new("clang-tidy", ctx.source).args([
                "-p".to_owned(),
                ctx.db_dir.to_string_lossy().into_owned(),
                unit.file.to_string_lossy().into_owned(),
                "--quiet".to_owned(),
                header_filter.clone(),
                // A project's WarningsAsErrors would make findings look like tool failures (R19).
                "--warnings-as-errors=-*".to_owned(),
            ]);
            if ctx.fix {
                cmd = cmd.arg("--fix");
            }
            if let Some(checks) = checks {
                cmd = cmd.arg(format!("--checks={checks}"));
            }
            let out = ctx.runner.run(&cmd)?;
            Ok(UnitRun::Executed(out, key))
        });

        let mut output = Output::default();
        for (unit, run) in ctx.units.iter().zip(runs) {
            match run? {
                UnitRun::Cached(findings) => {
                    output.findings.extend(findings);
                }
                UnitRun::Executed(run, key) => {
                    let findings = parse(&String::from_utf8_lossy(&run.stdout));
                    if run.success() {
                        if let Some(k) = &key {
                            write_cache(&cache_dir, k, &findings);
                        }
                    } else {
                        let message = failure(&run);
                        output.errors.push(ToolError {
                            tool: self.name().into(),
                            path: unit
                                .file
                                .strip_prefix(ctx.source)
                                .unwrap_or(&unit.file)
                                .to_string_lossy()
                                .into(),
                            message,
                        });
                    }
                    output.findings.extend(findings);
                }
            }
        }
        Ok(output)
    }
}

/// Computes a content-addressed SHA-256 cache key for `unit` over:
/// tool version, header filter, checks, ancestor `.clang-tidy` files, clang-rewritten compiler
/// flags, TU source bytes, and all transitive Ninja dependency file bytes.
/// Returns `None` if any input file cannot be read (so stale entries are never produced).
fn cache_key(
    source: &Path,
    unit: &Unit,
    deps: &[PathBuf],
    tool_version: &str,
    header_filter: &str,
    checks: Option<&str>,
) -> Option<String> {
    let mut h = Sha256::new();
    let feed_str = |h: &mut Sha256, tag: &str, s: &str| {
        h.update(tag.as_bytes());
        h.update(b"\0");
        h.update((s.len() as u64).to_le_bytes());
        h.update(s.as_bytes());
    };

    feed_str(&mut h, "schema", &CACHE_SCHEMA.to_string());
    feed_str(&mut h, "version", tool_version);
    feed_str(&mut h, "header_filter", header_filter);
    feed_str(&mut h, "checks", checks.unwrap_or("<from-dot-clang-tidy>"));

    // Hash every `.clang-tidy` file walking up from unit's directory to source root.
    for cfg_path in ancestor_clang_tidy_files(source, &unit.file) {
        let bytes = fs::read(&cfg_path).ok()?;
        feed_str(&mut h, "cfg", &cfg_path.to_string_lossy());
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }

    // Hash clang-rewritten compile flags (what clang-tidy actually consumes).
    let rewritten = compdb::for_clang(std::slice::from_ref(unit));
    let u = rewritten.first().unwrap_or(unit);
    feed_str(&mut h, "dir", &u.directory.to_string_lossy());
    for arg in &u.args {
        feed_str(&mut h, "arg", arg);
    }

    // Hash TU + all transitive header dependencies in deterministic sorted order.
    let mut files: BTreeSet<PathBuf> = BTreeSet::new();
    files.insert(unit.file.clone());
    for d in deps {
        files.insert(d.clone());
    }
    for path in files {
        let bytes = fs::read(&path).ok()?;
        feed_str(&mut h, "file", &path.to_string_lossy());
        h.update((bytes.len() as u64).to_le_bytes());
        h.update(&bytes);
    }

    let digest = h.finalize();
    Some(digest.iter().map(|b| format!("{b:02x}")).collect())
}

fn ancestor_clang_tidy_files(source: &Path, unit_file: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut cur = unit_file.parent();
    while let Some(dir) = cur {
        let candidate = dir.join(".clang-tidy");
        if candidate.is_file() {
            found.push(candidate);
        }
        if dir == source {
            break;
        }
        cur = dir.parent();
    }
    found
}

fn read_cache(cache_dir: &Path, key: &str) -> Option<Vec<RawFinding>> {
    let text = fs::read_to_string(cache_dir.join(format!("{key}.json"))).ok()?;
    let entry: CacheEntry = serde_json::from_str(&text).ok()?;
    if entry.schema != CACHE_SCHEMA {
        return None;
    }
    Some(entry.findings.into_iter().map(RawFinding::from).collect())
}

fn write_cache(cache_dir: &Path, key: &str, findings: &[RawFinding]) {
    if fs::create_dir_all(cache_dir).is_err() {
        return;
    }
    let entry = CacheEntry {
        schema: CACHE_SCHEMA,
        findings: findings.iter().map(CachedFinding::from).collect(),
    };
    let Ok(json) = serde_json::to_string(&entry) else {
        return;
    };
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = cache_dir.join(format!("{key}.{}.{seq}.tmp", std::process::id()));
    let dest = cache_dir.join(format!("{key}.json"));
    if fs::write(&tmp, json).is_ok() {
        let _ = fs::rename(&tmp, &dest);
    }
}

/// Findings from clang-tidy's output. `note:` lines explain the finding before them and are
/// not findings themselves.
pub fn parse(text: &str) -> Vec<RawFinding> {
    text.lines()
        .filter_map(|line| DIAGNOSTIC.captures(line))
        .filter(|c| &c[4] != "note")
        .map(|c| RawFinding {
            tool: "clang-tidy".into(),
            rule_id: c.get(6).map_or("clang-tidy", |m| m.as_str()).into(),
            level: if &c[4] == "error" {
                Level::Error
            } else {
                Level::Warning
            },
            message: c[5].into(),
            path: c[1].into(),
            line: c[2].parse().unwrap_or(0),
            column: c[3].parse().unwrap_or(0),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::compdb::Unit;
    use crate::config::StaticConfig;
    use crate::exec::{FakeRunner, Output as RunOutput};

    const FIXTURE: &str = include_str!("../../tests/fixtures/clang-tidy/buggy.txt");

    // R12: warnings become findings with their check name; notes and path-less errors do not.
    #[test]
    fn r12_parses_real_output() {
        let findings = parse(FIXTURE);
        let got: Vec<_> = findings
            .iter()
            .map(|f| {
                (
                    f.rule_id.as_str(),
                    f.path.to_str().unwrap(),
                    f.line,
                    f.column,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                (
                    "clang-analyzer-core.NullDereference",
                    "/tmp/p/null.cpp",
                    3,
                    12
                ),
                (
                    "clang-analyzer-core.uninitialized.UndefReturn",
                    "/tmp/p/uninit.cpp",
                    3,
                    5
                ),
            ]
        );
        assert_eq!(
            findings[0].message,
            "Dereference of null pointer (loaded from variable 'p')"
        );
    }

    // R19: a unit whose run crashes becomes a tool error; the other units are still analyzed.
    #[test]
    fn r19_crash_on_one_unit_is_a_tool_error() {
        let crashed = RunOutput {
            status: None,
            stderr: b"Stack dump:\n".to_vec(),
            ..RunOutput::default()
        };
        let ok = RunOutput {
            status: Some(0),
            stdout: FIXTURE.as_bytes().to_vec(),
            ..RunOutput::default()
        };
        let runner = FakeRunner::new([Ok(crashed), Ok(ok)]);
        let unit = |f: &str| Unit {
            file: Path::new("/tmp/p").join(f),
            directory: "/tmp/p".into(),
            args: vec![],
        };
        let units = [unit("a.cpp"), unit("b.cpp")];
        let config = StaticConfig::default();
        let ctx = Ctx {
            runner: &runner,
            source: Path::new("/tmp/p"),
            out: Path::new("/tmp/out"),
            db_dir: Path::new("/tmp/db"),
            build_dir: None,
            clang_tidy_version: None,
            units: &units,
            jobs: 1,
            config: &config,
            fix: false,
        };
        let out = ClangTidy.run(&ctx).unwrap();
        assert_eq!(out.errors.len(), 1);
        assert_eq!(
            (out.errors[0].path.as_str(), out.errors[0].message.as_str()),
            ("a.cpp", "killed by a signal: Stack dump:")
        );
        assert_eq!(out.findings.len(), 2);
        assert_eq!(runner.calls().len(), 2);
        assert!(
            runner.calls()[0]
                .args
                .contains(&format!("--checks={DEFAULT_CHECKS}"))
        );
        assert!(
            runner.calls()[1]
                .args
                .contains(&"--warnings-as-errors=-*".to_owned())
        );
    }

    #[test]
    fn cache_key_invalidates_on_header_config_flag_or_version_change() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path();
        let cpp = src.join("a.cpp");
        let hdr = src.join("h.hpp");
        let cfg = src.join(".clang-tidy");
        fs::write(&cpp, "#include \"h.hpp\"\nint f() { return X; }\n").unwrap();
        fs::write(&hdr, "#define X 1\n").unwrap();
        fs::write(&cfg, "Checks: 'bugprone-*'\n").unwrap();

        let unit = Unit {
            file: cpp.clone(),
            directory: src.to_path_buf(),
            args: vec!["clang++".into(), "-O2".into(), "-c".into(), "a.cpp".into()],
        };
        let deps = vec![cpp.clone(), hdr.clone()];

        let k0 = cache_key(src, &unit, &deps, "23.1.6", "--header-filter=^/", None).unwrap();
        // Identical inputs -> identical key.
        assert_eq!(
            k0,
            cache_key(src, &unit, &deps, "23.1.6", "--header-filter=^/", None).unwrap()
        );
        // Header content change invalidates.
        fs::write(&hdr, "#define X 2\n").unwrap();
        let k_hdr = cache_key(src, &unit, &deps, "23.1.6", "--header-filter=^/", None).unwrap();
        assert_ne!(k0, k_hdr);
        // .clang-tidy content change invalidates.
        fs::write(&cfg, "Checks: 'cert-*'\n").unwrap();
        let k_cfg = cache_key(src, &unit, &deps, "23.1.6", "--header-filter=^/", None).unwrap();
        assert_ne!(k_hdr, k_cfg);
        // Tool version change invalidates.
        let k_ver = cache_key(src, &unit, &deps, "24.0.0", "--header-filter=^/", None).unwrap();
        assert_ne!(k_cfg, k_ver);
        // Compiler flag change invalidates.
        let mut unit2 = unit.clone();
        unit2.args.push("-DDEBUG=1".into());
        let k_flag = cache_key(src, &unit2, &deps, "23.1.6", "--header-filter=^/", None).unwrap();
        assert_ne!(k_cfg, k_flag);
    }

    #[test]
    fn cache_roundtrip_serves_second_run_without_invoking_clang_tidy() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        let out = dir.path().join("out");
        let build = out.join("build/static");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join(".ninja_deps"), b"fake").unwrap();

        let cpp = src.join("a.cpp");
        fs::write(&cpp, "int f() { return 0; }\n").unwrap();
        let ninja_deps_out = format!(
            "CMakeFiles/app.dir/a.cpp.o: #deps 1, deps mtime 1 (VALID)\n    {}\n",
            cpp.display()
        );
        let unit = Unit {
            file: cpp.clone(),
            directory: build.clone(),
            args: vec![
                "clang++".into(),
                "-c".into(),
                cpp.to_string_lossy().into_owned(),
                "-o".into(),
                "CMakeFiles/app.dir/a.cpp.o".into(),
            ],
        };
        let units = [unit];
        let config = StaticConfig::default();

        // Run 1: ninja -t deps + clang-tidy (cache miss -> writes cache).
        let r1 = FakeRunner::new([
            Ok(RunOutput {
                status: Some(0),
                stdout: ninja_deps_out.as_bytes().to_vec(),
                ..RunOutput::default()
            }),
            Ok(RunOutput {
                status: Some(0),
                stdout: FIXTURE.as_bytes().to_vec(),
                ..RunOutput::default()
            }),
        ]);
        let ctx1 = Ctx {
            runner: &r1,
            source: &src,
            out: &out,
            db_dir: &out,
            build_dir: Some(&build),
            clang_tidy_version: Some("23.1.6"),
            units: &units,
            jobs: 1,
            config: &config,
            fix: false,
        };
        let res1 = ClangTidy.run(&ctx1).unwrap();
        assert_eq!(res1.findings.len(), 2);
        assert_eq!(r1.calls().len(), 2);

        // Run 2: ninja -t deps only — clang-tidy is NOT invoked!
        let r2 = FakeRunner::new([Ok(RunOutput {
            status: Some(0),
            stdout: ninja_deps_out.as_bytes().to_vec(),
            ..RunOutput::default()
        })]);
        let ctx2 = Ctx {
            runner: &r2,
            ..ctx1
        };
        let res2 = ClangTidy.run(&ctx2).unwrap();
        assert_eq!(res2.findings.len(), 2);
        assert_eq!(r2.calls().len(), 1);
        assert_eq!(r2.calls()[0].program, "ninja");
    }
}
