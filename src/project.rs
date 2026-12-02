//! The CMake project: where its sources are and which C++ standard it builds with (R7, R8).

use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;

use crate::config::ProjectConfig;
use crate::error::{Error, Result};

static STD_FLAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-std=(?:c|gnu)\+\+(\w+)").expect("valid regex"));

#[derive(Debug, Clone)]
pub struct Project {
    pub root: PathBuf,
    /// The directory holding the top-level `CMakeLists.txt`: `project.source_dir` or the root.
    pub source_dir: PathBuf,
}

impl Project {
    /// Fails with exit 2 when there is no `CMakeLists.txt` (R8).
    pub fn find(root: &Path, cfg: &ProjectConfig) -> Result<Self> {
        let source_dir = cfg
            .source_dir
            .as_ref()
            .map_or_else(|| root.to_path_buf(), |d| root.join(d));
        if !source_dir.join("CMakeLists.txt").is_file() {
            return Err(Error::Usage(format!(
                "no CMakeLists.txt in {}; pass the CMake project root with -C",
                source_dir.display()
            )));
        }
        Ok(Project {
            root: root.to_path_buf(),
            source_dir,
        })
    }

    /// The newest standard in the first compile database found: temper's own builds under
    /// `<out>/build/`, then `build/` and the source and root directories.
    pub fn cxx_standard(&self, out_dir: &Path) -> Option<(CxxStandard, PathBuf)> {
        let mut dbs: Vec<PathBuf> = fs::read_dir(out_dir.join("build"))
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path().join("compile_commands.json"))
            .collect();
        dbs.sort();
        dbs.extend(
            [&self.source_dir.join("build"), &self.source_dir, &self.root]
                .map(|d| d.join("compile_commands.json")),
        );
        dbs.into_iter()
            .find_map(|db| standard_in(&db).map(|s| (s, db)))
    }
}

/// A C++ standard, kept as its year so that comparisons work across the 1998/2003 wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CxxStandard(u16);

impl CxxStandard {
    pub const CXX23: Self = CxxStandard(2023);

    /// Maps the part after `-std=c++` or `-std=gnu++`, including draft names such as `2b`.
    fn from_flag(value: &str) -> Option<Self> {
        let year = match value {
            "98" => 1998,
            "03" => 2003,
            "0x" | "11" => 2011,
            "1y" | "14" => 2014,
            "1z" | "17" => 2017,
            "2a" | "20" => 2020,
            "2b" | "23" => 2023,
            "2c" | "26" => 2026,
            _ => return None,
        };
        Some(CxxStandard(year))
    }
}

impl fmt::Display for CxxStandard {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "C++{:02}", self.0 % 100)
    }
}

/// The newest `-std=` in a compile database; `None` when it is absent, unreadable or has none.
fn standard_in(db: &Path) -> Option<CxxStandard> {
    let text = fs::read_to_string(db).ok()?;
    let entries: Vec<serde_json::Value> = serde_json::from_str(&text).ok()?;
    let lines = entries
        .iter()
        .filter_map(|e| match (&e["arguments"], &e["command"]) {
            (serde_json::Value::Array(args), _) => Some(
                args.iter()
                    .filter_map(|a| a.as_str())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            (_, serde_json::Value::String(cmd)) => Some(cmd.clone()),
            _ => None,
        });
    lines
        .flat_map(|line| {
            let flags: Vec<_> = STD_FLAG
                .captures_iter(&line)
                .filter_map(|c| CxxStandard::from_flag(&c[1]))
                .collect();
            flags
        })
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    // R7: every spelling of a standard, including the draft names, maps to its release.
    #[test]
    fn r7_std_flag_spellings() {
        let cases = [
            ("98", "C++98"),
            ("03", "C++03"),
            ("0x", "C++11"),
            ("1y", "C++14"),
            ("1z", "C++17"),
            ("2a", "C++20"),
            ("2b", "C++23"),
            ("23", "C++23"),
            ("2c", "C++26"),
        ];
        for (flag, want) in cases {
            assert_eq!(
                CxxStandard::from_flag(flag)
                    .map(|s| s.to_string())
                    .as_deref(),
                Some(want)
            );
        }
        assert!(CxxStandard::from_flag("03") > CxxStandard::from_flag("98"));
        assert_eq!(CxxStandard::from_flag("17x"), None);
    }
}
