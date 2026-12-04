//! Source coverage: Clang (`llvm-profdata` + `llvm-cov export -summary-only`) and GCC
//! (`gcov --json-format --stdout`), summarized per project file (R24, R32).

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::analyzers::failure;
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};
use crate::findings::Scope;

/// Covered and total lines or functions.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub covered: u64,
    pub count: u64,
}

impl Counts {
    /// Coverage in percent; nothing to cover counts as fully covered.
    pub fn percent(self) -> f64 {
        if self.count == 0 {
            100.0
        } else {
            self.covered as f64 * 100.0 / self.count as f64
        }
    }

    fn json(self) -> Value {
        json!({"covered": self.covered, "count": self.count, "percent": self.percent()})
    }

    /// `45.5% (5/11)`.
    pub fn describe(self) -> String {
        format!("{:.1}% ({}/{})", self.percent(), self.covered, self.count)
    }

    fn add(&mut self, other: Counts) {
        self.covered += other.covered;
        self.count += other.count;
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FileCoverage {
    /// Relative to the source root, with `/` separators.
    pub path: String,
    pub lines: Counts,
    pub functions: Counts,
}

/// Per-file diff coverage (newly added/modified executable lines only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffFileCoverage {
    pub path: String,
    pub lines: Counts,
    pub uncovered_lines: Vec<u64>,
}

/// Diff coverage across all files changed since `base_ref`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffCoverage {
    pub base_ref: String,
    pub lines: Counts,
    pub files: Vec<DiffFileCoverage>,
}

impl DiffCoverage {
    pub fn json(&self) -> Value {
        let files: Vec<_> = self
            .files
            .iter()
            .map(|f| {
                json!({
                    "path": f.path,
                    "lines": f.lines.json(),
                    "uncovered_lines": f.uncovered_lines,
                })
            })
            .collect();
        json!({
            "base_ref": self.base_ref,
            "lines": self.lines.json(),
            "files": files,
        })
    }
}

/// Coverage of the project files, with totals over those files only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Coverage {
    pub lines: Counts,
    pub functions: Counts,
    pub files: Vec<FileCoverage>,
    /// Scoped LCOV tracefile (`lcov.info`) with project-relative `SF:` paths.
    pub lcov: Option<String>,
    /// Diff coverage for lines changed since `--changed-since REF`.
    pub diff: Option<DiffCoverage>,
}

impl Coverage {
    /// The `coverage` object of `report.json` (R32).
    pub fn json(&self) -> Value {
        let files: Vec<_> =
            self.files.iter().map(|f| json!({"path": f.path, "lines": f.lines.json(), "functions": f.functions.json()})).collect();
        let mut obj =
            json!({"lines": self.lines.json(), "functions": self.functions.json(), "files": files});
        if let Some(diff) = &self.diff {
            obj["diff"] = diff.json();
        }
        obj
    }
}

/// Intersects changed 1-based line numbers with per-line LCOV coverage (`SF:` / `DA:`),
/// computing coverage strictly over newly added or modified executable lines.
pub fn compute_diff(
    base_ref: &str,
    lcov: &str,
    changed: &BTreeMap<String, BTreeSet<u64>>,
) -> DiffCoverage {
    let mut lcov_lines: BTreeMap<String, BTreeMap<u64, u64>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in lcov.lines() {
        if let Some(path) = line.strip_prefix("SF:") {
            current = Some(path.trim().to_owned());
        } else if line == "end_of_record" {
            current = None;
        } else if let (Some(path), Some(rest)) = (&current, line.strip_prefix("DA:")) {
            let mut parts = rest.split(',');
            if let (Some(ln_s), Some(cnt_s)) = (parts.next(), parts.next()) {
                if let (Ok(ln), Ok(cnt)) = (ln_s.trim().parse::<u64>(), cnt_s.trim().parse::<u64>())
                {
                    let entry = lcov_lines
                        .entry(path.clone())
                        .or_default()
                        .entry(ln)
                        .or_insert(0);
                    *entry = (*entry).max(cnt);
                }
            }
        }
    }

    let mut total = Counts::default();
    let mut files = Vec::new();
    for (path, changed_set) in changed {
        let Some(exec_lines) = lcov_lines.get(path) else {
            continue;
        };
        let mut counts = Counts::default();
        let mut uncovered = Vec::new();
        for &ln in changed_set {
            if let Some(&hits) = exec_lines.get(&ln) {
                counts.count += 1;
                if hits > 0 {
                    counts.covered += 1;
                } else {
                    uncovered.push(ln);
                }
            }
        }
        if counts.count > 0 {
            total.add(counts);
            files.push(DiffFileCoverage {
                path: path.clone(),
                lines: counts,
                uncovered_lines: uncovered,
            });
        }
    }

    DiffCoverage {
        base_ref: base_ref.to_owned(),
        lines: total,
        files,
    }
}

/// Formats sorted line numbers as compact ranges, e.g. `[2, 3, 4, 9]` -> `"2-4, 9"`.
pub fn format_line_ranges(lines: &[u64]) -> String {
    if lines.is_empty() {
        return "-".to_owned();
    }
    let mut parts = Vec::new();
    let mut start = lines[0];
    let mut prev = lines[0];
    for &n in &lines[1..] {
        if n == prev + 1 {
            prev = n;
        } else {
            parts.push(if start == prev {
                start.to_string()
            } else {
                format!("{start}-{prev}")
            });
            start = n;
            prev = n;
        }
    }
    parts.push(if start == prev {
        start.to_string()
    } else {
        format!("{start}-{prev}")
    });
    parts.join(", ")
}

/// The project files of an `llvm-cov export -summary-only` document, sorted by path. Files
/// outside `scope` (system headers, the build tree) do not count, also not in the totals.
pub fn parse(export: &Value, scope: &Scope) -> Coverage {
    let counts = |s: &Value| Counts {
        covered: s["covered"].as_u64().unwrap_or(0),
        count: s["count"].as_u64().unwrap_or(0),
    };
    let mut coverage = Coverage::default();
    let files = export["data"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|d| d["files"].as_array().into_iter().flatten());
    for file in files {
        let Some(path) = file["filename"]
            .as_str()
            .and_then(|p| scope.relative(Path::new(p)))
        else {
            continue;
        };
        let (lines, functions) = (
            counts(&file["summary"]["lines"]),
            counts(&file["summary"]["functions"]),
        );
        coverage.lines.add(lines);
        coverage.functions.add(functions);
        coverage.files.push(FileCoverage {
            path,
            lines,
            functions,
        });
    }
    coverage.files.sort_by(|a, b| a.path.cmp(&b.path));
    coverage
}

/// The C++ compiler CMake identified, from the configure output in `build_log`. CMake prints it
/// only when it identifies the compiler, so on later runs of a working build this is `None`.
pub fn compiler_id(build_log: &str) -> Option<String> {
    build_log
        .lines()
        .find_map(|l| l.strip_prefix("-- The CXX compiler identification is "))
        .map(|id| id.trim().to_owned())
}

/// Merges the `.profraw` files in `profiles` and summarizes them for `binaries`. The inner
/// error is a tool error message.
pub fn collect(
    runner: &dyn Runner,
    profiles: &Path,
    binaries: &[PathBuf],
    scope: &Scope,
) -> Result<std::result::Result<Coverage, String>> {
    let mut raw: Vec<String> = fs::read_dir(profiles)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "profraw"))
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    // Sorted so the merge command line, and commands.log, are the same on every run.
    raw.sort();
    if raw.is_empty() || binaries.is_empty() {
        return Ok(Err(
            "no coverage data: no instrumented test executable wrote a profile".into(),
        ));
    }
    let merged = profiles.with_file_name("merged.profdata");
    let merge = Cmd::new("llvm-profdata", profiles)
        .args(["merge", "-sparse", "-o"])
        .arg(merged.to_string_lossy())
        .args(raw);
    let run = runner.run(&merge)?;
    if !run.success() {
        return Ok(Err(format!(
            "llvm-profdata merge failed: {}",
            failure(&run)
        )));
    }
    let mut export = Cmd::new("llvm-cov", profiles)
        .args(["export", "-summary-only"])
        .arg(format!("-instr-profile={}", merged.display()))
        .arg(binaries[0].to_string_lossy());
    export = export.args(
        binaries[1..]
            .iter()
            .map(|b| format!("-object={}", b.display())),
    );
    let run = runner.run(&export)?;
    if !run.success() {
        return Ok(Err(format!("llvm-cov export failed: {}", failure(&run))));
    }
    let mut coverage = match serde_json::from_slice(&run.stdout) {
        Ok(v) => parse(&v, scope),
        Err(e) => return Ok(Err(format!("unreadable llvm-cov output: {e}"))),
    };
    let mut lcov_cmd = Cmd::new("llvm-cov", profiles)
        .args(["export", "-format=lcov"])
        .arg(format!("-instr-profile={}", merged.display()))
        .arg(binaries[0].to_string_lossy());
    lcov_cmd = lcov_cmd.args(
        binaries[1..]
            .iter()
            .map(|b| format!("-object={}", b.display())),
    );
    let lcov_run = runner.run(&lcov_cmd)?;
    if !lcov_run.success() {
        return Ok(Err(format!(
            "llvm-cov export -format=lcov failed: {}",
            failure(&lcov_run)
        )));
    }
    coverage.lcov = Some(filter_lcov(
        &String::from_utf8_lossy(&lcov_run.stdout),
        scope,
    ));
    Ok(Ok(coverage))
}

/// Filters an LCOV tracefile to files inside `scope`, rewriting `SF:` to project-relative paths
/// and sorting records deterministically by path.
pub fn filter_lcov(raw: &str, scope: &Scope) -> String {
    let mut records: Vec<(String, String)> = Vec::new();
    let mut current: Vec<&str> = Vec::new();
    for line in raw.lines() {
        current.push(line);
        if line == "end_of_record" {
            if let Some(rel) = current
                .iter()
                .find_map(|l| l.strip_prefix("SF:"))
                .and_then(|p| scope.relative(Path::new(p)))
            {
                let mut block = String::new();
                for l in &current {
                    if l.starts_with("SF:") {
                        let _ = writeln!(block, "SF:{rel}");
                    } else {
                        let _ = writeln!(block, "{l}");
                    }
                }
                records.push((rel, block));
            }
            current.clear();
        }
    }
    records.sort_by(|a, b| a.0.cmp(&b.0));
    records.into_iter().map(|(_, block)| block).collect()
}

/// Parses `gcov --json-format --stdout` NDJSON (one JSON document per `.gcno` file), merging
/// shared headers across translation units and keeping only files in `scope` (R24).
pub fn parse_gcov(ndjson: &str, scope: &Scope) -> std::result::Result<Coverage, String> {
    type FileStats = (BTreeMap<u64, u64>, BTreeMap<(String, u64), u64>);
    let mut merged: BTreeMap<String, FileStats> = BTreeMap::new();
    for line in ndjson.lines().filter(|l| !l.trim().is_empty()) {
        let doc: Value =
            serde_json::from_str(line).map_err(|e| format!("unreadable gcov output: {e}"))?;
        let cwd = doc["current_working_directory"].as_str().map(Path::new);
        for file in doc["files"].as_array().into_iter().flatten() {
            let Some(raw_path) = file["file"].as_str() else {
                continue;
            };
            let p = Path::new(raw_path);
            let full = match (p.is_absolute(), cwd) {
                (false, Some(base)) => base.join(p),
                _ => p.to_path_buf(),
            };
            let Some(rel) = scope.relative(&full) else {
                continue;
            };
            let (lines, funcs) = merged.entry(rel).or_default();
            for l in file["lines"].as_array().into_iter().flatten() {
                if let Some(num) = l["line_number"].as_u64() {
                    let count = l["count"].as_u64().unwrap_or(0);
                    let entry = lines.entry(num).or_insert(0);
                    *entry = (*entry).max(count);
                }
            }
            for f in file["functions"].as_array().into_iter().flatten() {
                if let Some(name) = f["name"].as_str() {
                    let start = f["start_line"].as_u64().unwrap_or(0);
                    let count = f["execution_count"].as_u64().unwrap_or(0);
                    let entry = funcs.entry((name.to_owned(), start)).or_insert(0);
                    *entry = (*entry).max(count);
                }
            }
        }
    }
    let mut coverage = Coverage::default();
    let mut lcov = String::new();
    for (path, (lines_map, funcs_map)) in merged {
        let lines = Counts {
            covered: lines_map.values().filter(|&&c| c > 0).count() as u64,
            count: lines_map.len() as u64,
        };
        let functions = Counts {
            covered: funcs_map.values().filter(|&&c| c > 0).count() as u64,
            count: funcs_map.len() as u64,
        };
        let _ = writeln!(lcov, "SF:{path}");
        for (name, start) in funcs_map.keys() {
            let _ = writeln!(lcov, "FN:{start},{name}");
        }
        for ((name, _), count) in &funcs_map {
            let _ = writeln!(lcov, "FNDA:{count},{name}");
        }
        let _ = writeln!(lcov, "FNF:{}", functions.count);
        let _ = writeln!(lcov, "FNH:{}", functions.covered);
        for (line, count) in &lines_map {
            let _ = writeln!(lcov, "DA:{line},{count}");
        }
        let _ = writeln!(lcov, "LF:{}", lines.count);
        let _ = writeln!(lcov, "LH:{}", lines.covered);
        let _ = writeln!(lcov, "end_of_record");
        coverage.lines.add(lines);
        coverage.functions.add(functions);
        coverage.files.push(FileCoverage {
            path,
            lines,
            functions,
        });
    }
    coverage.lcov = Some(lcov);
    Ok(coverage)
}

/// Removes stale `.gcda` files under `build_dir` before running tests so re-runs do not
/// accumulate counts.
pub fn clear_gcda(build_dir: &Path) -> Result<()> {
    for path in collect_ext(build_dir, "gcda") {
        fs::remove_file(&path).map_err(|e| Error::io(&path, e))?;
    }
    Ok(())
}

/// Collects GCC coverage from all `.gcno` files in `build_dir` via `gcov --json-format --stdout`,
/// running from `log_dir` so nothing is written into the source tree.
pub fn collect_gcov(
    runner: &dyn Runner,
    build_dir: &Path,
    log_dir: &Path,
    scope: &Scope,
) -> Result<std::result::Result<Coverage, String>> {
    let gcda = collect_ext(build_dir, "gcda");
    let mut gcno: Vec<String> = collect_ext(build_dir, "gcno")
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect();
    gcno.sort();
    if gcda.is_empty() || gcno.is_empty() {
        return Ok(Err(
            "no coverage data: no instrumented test executable wrote a profile".into(),
        ));
    }
    let cmd = Cmd::new("gcov", log_dir)
        .args(["--json-format", "--stdout"])
        .args(gcno);
    let run = runner.run(&cmd)?;
    if !run.success() {
        return Ok(Err(format!("gcov failed: {}", failure(&run))));
    }
    Ok(parse_gcov(&String::from_utf8_lossy(&run.stdout), scope))
}

fn collect_ext(dir: &Path, ext: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if p.extension().is_some_and(|e| e == ext) {
                out.push(p);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output};

    fn fixture() -> Value {
        serde_json::from_str(include_str!(
            "../../tests/fixtures/llvm-cov/clean-extra.json"
        ))
        .unwrap()
    }

    // R24: per-file and total line and function coverage of the files in scope only.
    #[test]
    fn r24_summarizes_project_files_only() {
        let scope = Scope::new(Path::new("/tmp/p"), &[], &["clean_test.cpp".to_owned()]).unwrap();
        let coverage = parse(&fixture(), &scope);
        let files: Vec<_> = coverage
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.lines.describe(), f.functions.describe()))
            .collect();
        assert_eq!(
            files,
            [
                ("clean.cpp", "100.0% (1/1)".into(), "100.0% (1/1)".into()),
                ("extra.cpp", "0.0% (0/6)".into(), "0.0% (0/1)".into())
            ]
        );
        assert_eq!(
            (coverage.lines, coverage.functions),
            (
                Counts {
                    covered: 1,
                    count: 7
                },
                Counts {
                    covered: 1,
                    count: 2
                }
            )
        );
        assert_eq!(
            coverage.json()["files"][1]["lines"],
            json!({"covered": 0, "count": 6, "percent": 0.0})
        );
        assert_eq!(Counts::default().percent(), 100.0);
    }

    // AC2: the identified compiler comes from CMake's configure output.
    #[test]
    fn reads_the_identified_compiler() {
        let log = "-- The C compiler identification is GNU 15.2.0\n-- The CXX compiler identification is GNU 15.2.0\n";
        assert_eq!(compiler_id(log).as_deref(), Some("GNU 15.2.0"));
        assert_eq!(compiler_id("-- Configuring done\n"), None);
    }

    // R24: profiles are merged, then exported for every test executable.
    #[test]
    fn r24_merges_and_exports() {
        let dir = tempfile::tempdir().unwrap();
        let profiles = dir.path().join("profraw");
        fs::create_dir(&profiles).unwrap();
        fs::write(profiles.join("1-2.profraw"), "").unwrap();
        let ok = |stdout: &str| {
            Ok(Output {
                status: Some(0),
                stdout: stdout.as_bytes().to_vec(),
                ..Output::default()
            })
        };
        let sample_lcov = "\
SF:/tmp/p/clean.cpp
FN:1,_Z3addii
FNDA:1,_Z3addii
FNF:1
FNH:1
DA:1,1
LF:1
LH:1
end_of_record
SF:/usr/include/stdio.h
DA:10,1
LF:1
LH:1
end_of_record
";
        let runner = FakeRunner::new([ok(""), ok(&fixture().to_string()), ok(sample_lcov)]);
        let binaries = [PathBuf::from("/b/a_test"), PathBuf::from("/b/b_test")];
        let scope = Scope::new(Path::new("/tmp/p"), &[], &[]).unwrap();
        let coverage = collect(&runner, &profiles, &binaries, &scope)
            .unwrap()
            .unwrap();
        assert_eq!(
            coverage.lines,
            Counts {
                covered: 5,
                count: 11
            }
        );
        let lcov = coverage.lcov.as_deref().unwrap();
        assert!(lcov.contains("SF:clean.cpp\n"), "{lcov}");
        assert!(!lcov.contains("/usr/include/stdio.h"), "{lcov}");
        let calls = runner.calls();
        let merged = dir.path().join("merged.profdata").display().to_string();
        assert_eq!(
            calls[0].args,
            [
                "merge".to_owned(),
                "-sparse".into(),
                "-o".into(),
                merged.clone(),
                profiles.join("1-2.profraw").display().to_string()
            ]
        );
        assert_eq!(
            calls[1].args,
            [
                "export".to_owned(),
                "-summary-only".into(),
                format!("-instr-profile={merged}"),
                "/b/a_test".into(),
                "-object=/b/b_test".into()
            ]
        );
        assert_eq!(
            calls[2].args,
            [
                "export".to_owned(),
                "-format=lcov".into(),
                format!("-instr-profile={merged}"),
                "/b/a_test".into(),
                "-object=/b/b_test".into()
            ]
        );
        assert!(
            collect(&runner, &dir.path().join("none"), &binaries, &scope)
                .unwrap()
                .is_err()
        );
    }

    // T14 AC3 (R24): gcov NDJSON merges shared headers across TUs and keeps 0%-covered units.
    #[test]
    fn t14_ac3_parses_gcov_ndjson_merging_headers_and_zero_covered_units() {
        let scope = Scope::new(Path::new("/tmp/p"), &[], &[]).unwrap();
        let ndjson = include_str!("../../tests/fixtures/coverage/gcov.ndjson");
        let cov = parse_gcov(ndjson, &scope).unwrap();
        let files: Vec<_> = cov
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.lines.describe(), f.functions.describe()))
            .collect();
        assert_eq!(
            files,
            [
                ("a.cpp", "75.0% (3/4)".into(), "100.0% (2/2)".into()),
                ("b.cpp", "0.0% (0/1)".into(), "0.0% (0/1)".into()),
                ("shared.hpp", "50.0% (1/2)".into(), "50.0% (1/2)".into()),
            ]
        );
        assert_eq!(
            (cov.lines, cov.functions),
            (
                Counts {
                    covered: 4,
                    count: 7
                },
                Counts {
                    covered: 3,
                    count: 5
                }
            )
        );
        let lcov = cov.lcov.as_deref().unwrap();
        assert!(lcov.contains("SF:a.cpp\n"), "{lcov}");
        assert!(lcov.contains("SF:b.cpp\n"), "{lcov}");
        assert!(lcov.contains("SF:shared.hpp\n"), "{lcov}");
        assert!(lcov.contains("LF:4\nLH:3\nend_of_record\n"), "{lcov}");
        // Overlapping line/function in shared.hpp across two TUs: max-merged without double-counting.
        let overlap = concat!(
            r#"{"current_working_directory":"/tmp/p","files":[{"file":"/tmp/p/shared.hpp","functions":[{"name":"_Z3dbli","start_line":1,"execution_count":0}],"lines":[{"line_number":1,"count":0}]}]}"#,
            "\n",
            r#"{"current_working_directory":"/tmp/p","files":[{"file":"/tmp/p/shared.hpp","functions":[{"name":"_Z3dbli","start_line":1,"execution_count":2}],"lines":[{"line_number":1,"count":2}]}]}"#,
        );
        let merged = parse_gcov(overlap, &scope).unwrap();
        assert_eq!(merged.files.len(), 1);
        assert_eq!(
            merged.lines,
            Counts {
                covered: 1,
                count: 1
            }
        );
        assert_eq!(
            merged.functions,
            Counts {
                covered: 1,
                count: 1
            }
        );
    }

    // T14 AC2: collect_gcov invokes gcov --json-format --stdout on sorted .gcno files and errors
    // when no .gcda profile was written.
    #[test]
    fn t14_ac2_collect_gcov_invokes_gcov_and_requires_gcda() {
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("build");
        fs::create_dir_all(&build).unwrap();
        fs::write(build.join("a.gcno"), b"").unwrap();
        let scope = Scope::new(Path::new("/tmp/p"), &[], &[]).unwrap();
        let empty = FakeRunner::new([]);
        assert!(
            collect_gcov(&empty, &build, dir.path(), &scope)
                .unwrap()
                .is_err()
        );

        fs::write(build.join("a.gcda"), b"").unwrap();
        let ndjson = include_str!("../../tests/fixtures/coverage/gcov.ndjson");
        let runner = FakeRunner::new([Ok(Output {
            status: Some(0),
            stdout: ndjson.as_bytes().to_vec(),
            ..Output::default()
        })]);
        let cov = collect_gcov(&runner, &build, dir.path(), &scope)
            .unwrap()
            .unwrap();
        assert_eq!(cov.lines.covered, 4);
        let calls = runner.calls();
        assert_eq!(calls[0].program, "gcov");
        assert_eq!(
            calls[0].args,
            [
                "--json-format".to_owned(),
                "--stdout".into(),
                build.join("a.gcno").display().to_string()
            ]
        );
    }

    #[test]
    fn filter_lcov_scopes_rewrites_sf_and_sorts() {
        let raw = "\
SF:/tmp/p/z.cpp
DA:1,1
LF:1
LH:1
end_of_record
SF:/tmp/p/excluded.cpp
DA:1,0
LF:1
LH:0
end_of_record
SF:/usr/include/c++/vector
DA:5,1
LF:1
LH:1
end_of_record
SF:/tmp/p/a.cpp
DA:2,3
LF:1
LH:1
end_of_record
";
        let scope = Scope::new(Path::new("/tmp/p"), &[], &["excluded.cpp".into()]).unwrap();
        let filtered = filter_lcov(raw, &scope);
        assert_eq!(
            filtered,
            "\
SF:a.cpp
DA:2,3
LF:1
LH:1
end_of_record
SF:z.cpp
DA:1,1
LF:1
LH:1
end_of_record
"
        );
    }

    #[test]
    fn compute_diff_intersects_changed_lines_with_lcov_and_formats_ranges() {
        let lcov = "\
SF:a.cpp
DA:1,5
DA:2,0
DA:3,0
DA:4,0
DA:10,2
DA:11,0
end_of_record
";
        let changed = BTreeMap::from([(
            "a.cpp".to_owned(),
            BTreeSet::from([1, 2, 3, 4, 5, 11]), // line 5 is non-executable (comment/blank)
        )]);
        let diff = compute_diff("main", lcov, &changed);
        assert_eq!(diff.base_ref, "main");
        assert_eq!(
            diff.lines,
            Counts {
                covered: 1,
                count: 5
            }
        );
        assert!((diff.lines.percent() - 20.0).abs() < 1e-6);
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].uncovered_lines, [2, 3, 4, 11]);
        assert_eq!(
            format_line_ranges(&diff.files[0].uncovered_lines),
            "2-4, 11"
        );
        assert_eq!(format_line_ranges(&[]), "-");
    }
}
