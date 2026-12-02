//! Clang source-based coverage: merges the profiles the tests wrote and summarizes them per
//! project file with `llvm-cov export -summary-only` (R24, R32).

use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::analyzers::failure;
use crate::error::Result;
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

/// Coverage of the project files, with totals over those files only.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Coverage {
    pub lines: Counts,
    pub functions: Counts,
    pub files: Vec<FileCoverage>,
}

impl Coverage {
    /// The `coverage` object of `report.json` (R32).
    pub fn json(&self) -> Value {
        let files: Vec<_> =
            self.files.iter().map(|f| json!({"path": f.path, "lines": f.lines.json(), "functions": f.functions.json()})).collect();
        json!({"lines": self.lines.json(), "functions": self.functions.json(), "files": files})
    }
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
    Ok(serde_json::from_slice(&run.stdout)
        .map(|v| parse(&v, scope))
        .map_err(|e| format!("unreadable llvm-cov output: {e}")))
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
        let runner = FakeRunner::new([ok(""), ok(&fixture().to_string())]);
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
        assert!(
            collect(&runner, &dir.path().join("none"), &binaries, &scope)
                .unwrap()
                .is_err()
        );
    }
}
