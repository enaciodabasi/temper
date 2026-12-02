//! The finding model shared by every analyzer: path filtering, dedup, fingerprints and the gate
//! (R14, R16, R17).

use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::compdb::normalize as normalize_path;
use crate::config::Level;
use crate::error::{Error, Result, Verdict};

/// A finding as an analyzer reports it, before filtering and fingerprinting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawFinding {
    pub tool: String,
    pub rule_id: String,
    pub level: Level,
    pub message: String,
    /// Absolute, or relative to the source root.
    pub path: PathBuf,
    /// 1-based; 0 when unknown.
    pub line: u32,
    /// 1-based; 0 when unknown.
    pub column: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    New,
    Baselined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Finding {
    pub tool: String,
    pub rule_id: String,
    #[serde(serialize_with = "level_name")]
    pub level: Level,
    pub message: String,
    /// Relative to the source root, with `/` separators.
    pub path: String,
    pub line: u32,
    pub column: u32,
    pub fingerprint: String,
    pub state: State,
}

/// An analyzer that crashed or failed on one unit. Never a finding, but it forces exit 3 (R19).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ToolError {
    pub tool: String,
    pub path: String,
    pub message: String,
}

pub fn level_str(level: Level) -> &'static str {
    match level {
        Level::Note => "note",
        Level::Warning => "warning",
        Level::Error => "error",
    }
}

fn level_name<S: serde::Serializer>(level: &Level, s: S) -> std::result::Result<S::Ok, S::Error> {
    s.serialize_str(level_str(*level))
}

/// Which paths count as project findings (R14).
pub struct Scope {
    source_root: PathBuf,
    build_dirs: Vec<PathBuf>,
    exclude: GlobSet,
}

impl Scope {
    /// `exclude` globs match source-root-relative paths; `*` does not cross `/`. An invalid glob
    /// is a configuration error (exit 2).
    pub fn new(source_root: &Path, build_dirs: &[&Path], exclude: &[String]) -> Result<Self> {
        let mut set = GlobSetBuilder::new();
        for pattern in exclude {
            let glob = GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|e| {
                    Error::Config(format!("static.exclude: invalid glob '{pattern}': {e}"))
                })?;
            set.add(glob);
        }
        let exclude = set
            .build()
            .map_err(|e| Error::Config(format!("static.exclude: {e}")))?;
        let build_dirs = build_dirs.iter().map(|d| normalize_path(d)).collect();
        Ok(Scope {
            source_root: normalize_path(source_root),
            build_dirs,
            exclude,
        })
    }

    /// The `/`-separated path relative to the source root, or `None` when out of scope.
    pub fn relative(&self, path: &Path) -> Option<String> {
        let path = normalize_path(&self.source_root.join(path));
        if self.build_dirs.iter().any(|d| path.starts_with(d)) {
            return None;
        }
        let rel = path.strip_prefix(&self.source_root).ok()?;
        let rel: Vec<_> = rel
            .components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect();
        let rel = rel.join("/");
        (!rel.is_empty() && !self.exclude.is_match(&rel)).then_some(rel)
    }
}

/// Drops out-of-scope findings, merges duplicates from several units, sorts by location and
/// fingerprints the rest as `New` (R14, R16).
pub fn normalize(raw: Vec<RawFinding>, scope: &Scope) -> Vec<Finding> {
    let mut findings: Vec<Finding> = raw
        .into_iter()
        .filter_map(|r| {
            let path = scope.relative(&r.path)?;
            Some(Finding {
                tool: r.tool,
                rule_id: r.rule_id,
                level: r.level,
                message: r.message,
                path,
                line: r.line,
                column: r.column,
                fingerprint: String::new(),
                state: State::New,
            })
        })
        .collect();
    // The same finding from several units, or through different spellings of a path, is kept once.
    findings.sort_by(|a, b| location(a).cmp(&location(b)));
    findings.dedup_by(|a, b| location(a) == location(b));
    fingerprint(&mut findings, &scope.source_root);
    findings
}

fn location(f: &Finding) -> (&str, u32, u32, &str, &str, Level, &str) {
    (
        &f.path, f.line, f.column, &f.tool, &f.rule_id, f.level, &f.message,
    )
}

/// SHA-256 over `tool \0 rule_id \0 path \0 normalized_line \0 occurrence`, first 16 hex digits.
/// The line number and message are left out, so edits elsewhere and rewording keep it (R16).
/// `findings` must be sorted by location, which orders the occurrences.
fn fingerprint(findings: &mut [Finding], source_root: &Path) {
    let mut files: HashMap<String, Vec<String>> = HashMap::new();
    let mut occurrences: BTreeMap<(String, String, String, String), usize> = BTreeMap::new();
    for f in findings {
        let lines = files.entry(f.path.clone()).or_insert_with(|| {
            // Lossy, so a stray Latin-1 byte does not blank every line of the file (R16).
            let bytes = fs::read(source_root.join(&f.path)).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            text.lines()
                .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
                .collect()
        });
        let line = f
            .line
            .checked_sub(1)
            .and_then(|i| lines.get(i as usize))
            .cloned()
            .unwrap_or_default();
        let key = (f.tool.clone(), f.rule_id.clone(), f.path.clone(), line);
        let occurrence = occurrences.entry(key.clone()).or_insert(0);
        let input = format!("{}\0{}\0{}\0{}\0{occurrence}", key.0, key.1, key.2, key.3);
        *occurrence += 1;
        f.fingerprint =
            Sha256::digest(input.as_bytes())
                .iter()
                .take(8)
                .fold(String::new(), |mut s, b| {
                    let _ = write!(s, "{b:02x}");
                    s
                });
    }
}

/// Fails when any new finding is at or above `fail_on` (R17).
pub fn gate(findings: &[Finding], fail_on: Level) -> Verdict {
    if findings
        .iter()
        .any(|f| f.state == State::New && f.level >= fail_on)
    {
        Verdict::GateFailed
    } else {
        Verdict::Pass
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn raw(path: &str, line: u32, rule: &str, message: &str) -> RawFinding {
        RawFinding {
            tool: "clang-tidy".into(),
            rule_id: rule.into(),
            level: Level::Warning,
            message: message.into(),
            path: path.into(),
            line,
            column: 5,
        }
    }

    // R14: findings outside the source root, in a build dir or under an exclude glob are dropped;
    // the same finding from several units is kept once.
    #[test]
    fn r14_filters_and_merges() {
        let scope = Scope::new(
            Path::new("/p"),
            &[Path::new("/p/.temper/out")],
            &["third_party/**".into(), "*.cpp".into()],
        )
        .unwrap();
        let input = vec![
            raw("/p/src/a.hpp", 3, "r", "m"),
            raw("/p/src/../src/a.hpp", 3, "r", "m"),
            raw("src/a.hpp", 3, "r", "m"),
            raw("/usr/include/vector", 10, "r", "m"),
            raw("/p/.temper/out/build/static/gen.cpp", 1, "r", "m"),
            raw("/p/third_party/lib/x.cpp", 2, "r", "m"),
            raw("/p/src/third_party.cpp", 2, "r", "m"),
            raw("/p/x.cpp", 1, "r", "m"),
        ];
        let paths: Vec<_> = normalize(input, &scope)
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(paths, ["src/a.hpp", "src/third_party.cpp"]);
        assert!(
            Scope::new(Path::new("/p"), &[], &["a/[".into()]).is_err_and(|e| e.exit_code() == 2)
        );
    }

    // R16: the fingerprint survives inserted lines and reworded messages, and identical source
    // lines get distinct fingerprints through the occurrence index.
    #[test]
    fn r16_fingerprint_is_stable() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.cpp");
        let scope = Scope::new(dir.path(), &[], &[]).unwrap();
        let fp = |findings: Vec<RawFinding>| -> Vec<String> {
            normalize(findings, &scope)
                .into_iter()
                .map(|f| f.fingerprint)
                .collect()
        };

        fs::write(&file, "int f() {\n  int *p = 0;\n  return *p;\n}\n").unwrap();
        let before = fp(vec![raw("a.cpp", 3, "deref", "null deref of p")]);
        fs::write(
            &file,
            "// new\n\n#include <x>\nint f() {\n  int *p = 0;\n    return   *p;\n}\n",
        )
        .unwrap();
        let after = fp(vec![raw(
            "a.cpp",
            6,
            "deref",
            "dereference of null pointer p",
        )]);
        assert_eq!(before, after);
        assert_eq!(before[0].len(), 16);
        assert_ne!(fp(vec![raw("a.cpp", 6, "other", "m")]), before);

        fs::write(&file, "x();\nx();\n").unwrap();
        let twins = fp(vec![raw("a.cpp", 1, "r", "m"), raw("a.cpp", 2, "r", "m")]);
        assert_ne!(twins[0], twins[1]);
        // A file that is not valid UTF-8 still contributes its lines: a finding added above does
        // not shift the occurrence of the old one.
        fs::write(&file, b"// caf\xe9\nint *p = 0;\nreturn *p;\n").unwrap();
        let before = fp(vec![raw("a.cpp", 3, "deref", "m")]);
        fs::write(&file, b"// caf\xe9\n\n\nint *p = 0;\nreturn *p;\n").unwrap();
        let after = fp(vec![
            raw("a.cpp", 4, "deref", "m"),
            raw("a.cpp", 5, "deref", "m"),
        ]);
        assert_eq!(before[0], after[1]);
        // An unreadable file still yields a fingerprint.
        assert_eq!(fp(vec![raw("missing.cpp", 1, "r", "m")])[0].len(), 16);
    }

    // R17: only new findings at or above fail_on fail the gate.
    #[test]
    fn r17_gate_counts_new_findings_at_or_above_fail_on() {
        let scope = Scope::new(Path::new("/p"), &[], &[]).unwrap();
        let mut findings = normalize(vec![raw("a.cpp", 1, "r", "m")], &scope);
        assert_eq!(gate(&findings, Level::Warning), Verdict::GateFailed);
        assert_eq!(gate(&findings, Level::Error), Verdict::Pass);
        findings[0].state = State::Baselined;
        assert_eq!(gate(&findings, Level::Note), Verdict::Pass);
    }
}
