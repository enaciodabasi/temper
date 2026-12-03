//! Changed-file detection via git and dependency-aware translation unit filtering
//! for `temper static --changed-since <REF>`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::analyzers::failure;
use crate::bench::worktree::resolve_ref;
use crate::compdb::{self, Unit};
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};

/// File extensions treated as C/C++ headers or module interfaces when build dependency data
/// (`.ninja_deps`) is unavailable.
const HEADER_EXTS: &[&str] = &[
    "h", "hh", "hpp", "hxx", "h++", "inl", "ipp", "tpp", "txx", "inc", "ixx", "cppm",
];

/// Result of filtering project translation units against a set of changed files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterResult {
    pub units: Vec<Unit>,
    /// True when a header changed and Ninja dependency data was unavailable, so all units were
    /// kept as a conservative fallback.
    pub fell_back_to_all: bool,
}

/// Returns the canonical (or lexically normalized) paths of all files added, copied, modified,
/// renamed, or untracked since `since` (comparing `since` against the working tree).
pub fn changed_files(runner: &dyn Runner, repo: &Path, since: &str) -> Result<BTreeSet<PathBuf>> {
    let top = runner.run(&Cmd::new("git", repo).args(["rev-parse", "--show-toplevel"]))?;
    if !top.success() {
        return Err(Error::Environment(format!(
            "not a git repository (required by --changed-since): {}",
            failure(&top)
        )));
    }
    let repo_root_raw = PathBuf::from(String::from_utf8_lossy(&top.stdout).trim());
    let repo_root = canonical_or_normalize(&repo_root_raw);
    let sha = resolve_ref(runner, &repo_root, since)?;

    let diff = runner.run(&Cmd::new("git", &repo_root).args([
        "diff",
        "--name-only",
        "--diff-filter=ACMR",
        "-z",
        &sha,
        "--",
    ]))?;
    if !diff.success() {
        return Err(Error::Environment(format!(
            "git diff failed for '{since}': {}",
            failure(&diff)
        )));
    }

    let untracked = runner.run(&Cmd::new("git", &repo_root).args([
        "ls-files",
        "--others",
        "--exclude-standard",
        "-z",
    ]))?;
    if !untracked.success() {
        return Err(Error::Environment(format!(
            "git ls-files failed: {}",
            failure(&untracked)
        )));
    }

    let mut files = BTreeSet::new();
    for buf in [&diff.stdout, &untracked.stdout] {
        for rel in parse_nul_paths(buf) {
            files.insert(canonical_or_normalize(&repo_root.join(rel)));
        }
    }
    Ok(files)
}

/// Filters `units` to those affected by `changed`.
///
/// When `.ninja_deps` exists in `build_dir` and `ninja -t deps` succeeds, uses the compiler's
/// exact transitive header dependency graph. Otherwise, if any changed file is a header, falls
/// back to keeping all units.
pub fn filter_units(
    runner: &dyn Runner,
    build_dir: &Path,
    units: Vec<Unit>,
    changed: &BTreeSet<PathBuf>,
) -> FilterResult {
    if units.is_empty() || changed.is_empty() {
        return FilterResult {
            units: Vec::new(),
            fell_back_to_all: false,
        };
    }

    let has_changed_header = changed.iter().any(|p| is_header(p));
    let ninja_deps = load_ninja_deps(runner, build_dir);

    match ninja_deps {
        Some(deps_by_obj) => {
            let kept = units
                .into_iter()
                .filter(|unit| unit_affected(unit, changed, &deps_by_obj, has_changed_header))
                .collect();
            FilterResult {
                units: kept,
                fell_back_to_all: false,
            }
        }
        None if has_changed_header => FilterResult {
            units,
            fell_back_to_all: true,
        },
        None => {
            let kept = units
                .into_iter()
                .filter(|unit| changed.contains(&canonical_or_normalize(&unit.file)))
                .collect();
            FilterResult {
                units: kept,
                fell_back_to_all: false,
            }
        }
    }
}

fn unit_affected(
    unit: &Unit,
    changed: &BTreeSet<PathBuf>,
    deps_by_obj: &BTreeMap<PathBuf, Vec<PathBuf>>,
    has_changed_header: bool,
) -> bool {
    let unit_file = canonical_or_normalize(&unit.file);
    if changed.contains(&unit_file) {
        return true;
    }
    if let Some(obj) = output_object(unit) {
        if let Some(deps) = deps_by_obj.get(&obj) {
            return deps.iter().any(|d| changed.contains(d));
        }
    }
    let mut matched_any = false;
    for deps in deps_by_obj.values() {
        if deps.iter().any(|d| d == &unit_file) {
            matched_any = true;
            if deps.iter().any(|d| changed.contains(d)) {
                return true;
            }
        }
    }
    // If Ninja has no dependency record for this unit and a header changed, keep it conservatively.
    !matched_any && has_changed_header
}

fn load_ninja_deps(
    runner: &dyn Runner,
    build_dir: &Path,
) -> Option<BTreeMap<PathBuf, Vec<PathBuf>>> {
    if !build_dir.join(".ninja_deps").is_file() {
        return None;
    }
    let out = runner
        .run(&Cmd::new("ninja", build_dir).args(["-t", "deps"]))
        .ok()?;
    if !out.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    Some(parse_ninja_deps(&text, build_dir))
}

/// Parses `ninja -t deps` output into a map of normalized object path -> normalized dependency
/// paths. Targets with `deps not found` or `(STALE)` are omitted so callers fall back safely.
pub(crate) fn parse_ninja_deps(text: &str, build_dir: &Path) -> BTreeMap<PathBuf, Vec<PathBuf>> {
    let mut map: BTreeMap<PathBuf, Vec<PathBuf>> = BTreeMap::new();
    let mut current: Option<PathBuf> = None;

    for line in text.lines() {
        if line.is_empty() {
            current = None;
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(target) = &current {
                let dep = line.trim();
                if !dep.is_empty() {
                    map.entry(target.clone())
                        .or_default()
                        .push(canonical_or_normalize(&build_dir.join(dep)));
                }
            }
        } else if let Some((target, rest)) = line.split_once(": ") {
            if rest.starts_with("#deps") && !rest.contains("(STALE)") {
                let key = canonical_or_normalize(&build_dir.join(target));
                map.entry(key.clone()).or_default();
                current = Some(key);
            } else {
                current = None;
            }
        } else {
            current = None;
        }
    }

    map
}

fn output_object(unit: &Unit) -> Option<PathBuf> {
    let mut iter = unit.args.iter();
    while let Some(arg) = iter.next() {
        if arg == "-o" {
            return iter
                .next()
                .map(|o| canonical_or_normalize(&unit.directory.join(o)));
        }
        if let Some(rest) = arg.strip_prefix("-o") {
            if !rest.is_empty() {
                return Some(canonical_or_normalize(&unit.directory.join(rest)));
            }
        }
    }
    None
}

fn is_header(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| HEADER_EXTS.iter().any(|h| ext.eq_ignore_ascii_case(h)))
}

fn parse_nul_paths(bytes: &[u8]) -> Vec<PathBuf> {
    bytes
        .split(|&b| b == 0)
        .filter(|slice| !slice.is_empty())
        .map(|slice| PathBuf::from(String::from_utf8_lossy(slice).into_owned()))
        .collect()
}

fn canonical_or_normalize(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| compdb::normalize(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output};

    fn ok(stdout: &[u8]) -> Result<Output> {
        Ok(Output {
            status: Some(0),
            stdout: stdout.to_vec(),
            ..Output::default()
        })
    }

    fn fail(stderr: &str) -> Result<Output> {
        Ok(Output {
            status: Some(128),
            stderr: stderr.as_bytes().to_vec(),
            ..Output::default()
        })
    }

    fn unit(dir: &str, file: &str, obj: &str) -> Unit {
        Unit {
            file: PathBuf::from(file),
            directory: PathBuf::from(dir),
            args: vec![
                "c++".into(),
                "-c".into(),
                file.into(),
                "-o".into(),
                obj.into(),
            ],
        }
    }

    #[test]
    fn changed_files_combines_diff_and_untracked_with_spaces() {
        let runner = FakeRunner::new([
            ok(b"/repo\n"),
            ok(b"abcdef1234567890abcdef1234567890abcdef12\n"),
            ok(b"src/a.cpp\0src/with space.hpp\0"),
            ok(b"src/new.cpp\0"),
        ]);
        let files = changed_files(&runner, Path::new("/repo/sub"), "main").unwrap();
        assert_eq!(
            files,
            BTreeSet::from([
                PathBuf::from("/repo/src/a.cpp"),
                PathBuf::from("/repo/src/new.cpp"),
                PathBuf::from("/repo/src/with space.hpp"),
            ])
        );
    }

    #[test]
    fn changed_files_errors_outside_git_repo() {
        let runner = FakeRunner::new([fail("fatal: not a git repository")]);
        let err = changed_files(&runner, Path::new("/tmp/plain"), "HEAD").unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err.to_string().contains("not a git repository"), "{err}");
    }

    #[test]
    fn changed_files_errors_on_unknown_ref() {
        let runner = FakeRunner::new([ok(b"/repo\n"), fail("fatal: Needed a single revision")]);
        let err = changed_files(&runner, Path::new("/repo"), "no-such-ref").unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(err.to_string().contains("cannot resolve git ref"), "{err}");
    }

    #[test]
    fn parse_ninja_deps_reads_valid_entries_and_skips_stale_or_missing() {
        let sample = "\
CMakeFiles/app.dir/a.cpp.o: #deps 2, deps mtime 1700000000 (VALID)
    /repo/a.cpp
    /repo/common.hpp

CMakeFiles/app.dir/b.cpp.o: deps not found

CMakeFiles/app.dir/c.cpp.o: #deps 2, deps mtime 1700000000 (STALE)
    /repo/c.cpp
    /repo/common.hpp
";
        let deps = parse_ninja_deps(sample, Path::new("/repo/build"));
        assert_eq!(deps.len(), 1);
        assert_eq!(
            deps[Path::new("/repo/build/CMakeFiles/app.dir/a.cpp.o")],
            vec![
                PathBuf::from("/repo/a.cpp"),
                PathBuf::from("/repo/common.hpp")
            ]
        );
    }

    #[test]
    fn filter_units_uses_ninja_deps_for_changed_header() {
        let build = tempfile::tempdir().unwrap();
        fs::write(build.path().join(".ninja_deps"), b"").unwrap();
        let build_str = build.path().to_string_lossy().into_owned();
        let ninja_out = "\
CMakeFiles/app.dir/a.cpp.o: #deps 2, deps mtime 1 (VALID)
    /repo/a.cpp
    /repo/shared.hpp

CMakeFiles/app.dir/b.cpp.o: #deps 1, deps mtime 1 (VALID)
    /repo/b.cpp
";
        let runner = FakeRunner::new([ok(ninja_out.as_bytes())]);
        let units = vec![
            unit(&build_str, "/repo/a.cpp", "CMakeFiles/app.dir/a.cpp.o"),
            unit(&build_str, "/repo/b.cpp", "CMakeFiles/app.dir/b.cpp.o"),
        ];
        let changed = BTreeSet::from([PathBuf::from("/repo/shared.hpp")]);

        let res = filter_units(&runner, build.path(), units, &changed);
        assert!(!res.fell_back_to_all);
        let files: Vec<_> = res.units.iter().map(|u| u.file.as_path()).collect();
        assert_eq!(files, [Path::new("/repo/a.cpp")]);
    }

    #[test]
    fn filter_units_falls_back_to_all_when_header_changes_without_ninja_deps() {
        let build = tempfile::tempdir().unwrap();
        let build_str = build.path().to_string_lossy().into_owned();
        let runner = FakeRunner::new([]);
        let units = vec![
            unit(&build_str, "/repo/a.cpp", "a.o"),
            unit(&build_str, "/repo/b.cpp", "b.o"),
        ];
        let changed = BTreeSet::from([PathBuf::from("/repo/shared.hpp")]);

        let res = filter_units(&runner, build.path(), units, &changed);
        assert!(res.fell_back_to_all);
        assert_eq!(res.units.len(), 2);
    }

    #[test]
    fn filter_units_direct_match_without_ninja_deps_for_cpp_only() {
        let build = tempfile::tempdir().unwrap();
        let build_str = build.path().to_string_lossy().into_owned();
        let runner = FakeRunner::new([]);
        let units = vec![
            unit(&build_str, "/repo/a.cpp", "a.o"),
            unit(&build_str, "/repo/b.cpp", "b.o"),
        ];
        let changed = BTreeSet::from([PathBuf::from("/repo/b.cpp")]);

        let res = filter_units(&runner, build.path(), units, &changed);
        assert!(!res.fell_back_to_all);
        let files: Vec<_> = res.units.iter().map(|u| u.file.as_path()).collect();
        assert_eq!(files, [Path::new("/repo/b.cpp")]);
    }

    #[test]
    fn filter_units_non_header_non_tu_change_selects_nothing() {
        let build = tempfile::tempdir().unwrap();
        let build_str = build.path().to_string_lossy().into_owned();
        let runner = FakeRunner::new([]);
        let units = vec![unit(&build_str, "/repo/a.cpp", "a.o")];
        let changed = BTreeSet::from([PathBuf::from("/repo/README.md")]);

        let res = filter_units(&runner, build.path(), units, &changed);
        assert!(!res.fell_back_to_all);
        assert!(res.units.is_empty());
    }
}
