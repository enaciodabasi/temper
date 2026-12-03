//! `temper.toml` loading (R3). Every key is optional; an absent file means all defaults.

use std::fs;
use std::io::ErrorKind;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde::{Deserialize, Deserializer};

use crate::error::{Error, Result};

pub const FILE_NAME: &str = "temper.toml";

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub project: ProjectConfig,
    #[serde(rename = "static")]
    pub static_: StaticConfig,
    pub dynamic: DynamicConfig,
    pub bench: BenchConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProjectConfig {
    pub source_dir: Option<PathBuf>,
    pub preset: Option<String>,
    pub toolchain_file: Option<PathBuf>,
    pub cmake_args: Vec<String>,
    pub generator: Option<String>,
    pub compiler_launcher: CompilerLauncher,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompilerLauncher {
    #[default]
    Auto,
    Ccache,
    Sccache,
    None,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct StaticConfig {
    pub tools: Vec<StaticTool>,
    pub exclude: Vec<String>,
    pub fail_on: Level,
    pub clang_tidy_checks: Option<String>,
    pub cppcheck_args: Vec<String>,
    pub cppcheck_exclude: Vec<String>,
    pub iwyu_args: Vec<String>,
}

impl Default for StaticConfig {
    fn default() -> Self {
        Self {
            tools: vec![StaticTool::ClangTidy, StaticTool::Cppcheck],
            exclude: Vec::new(),
            fail_on: Level::Warning,
            clang_tidy_checks: None,
            cppcheck_args: Vec::new(),
            cppcheck_exclude: Vec::new(),
            iwyu_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DynamicConfig {
    pub profiles: Vec<DynamicProfile>,
    pub exclude: Vec<String>,
    pub ctest_args: Vec<String>,
    pub test_timeout_s: NonZeroU32,
    #[serde(deserialize_with = "percentage")]
    pub min_line_coverage: Option<f64>,
    pub lsan_suppressions: Option<PathBuf>,
    pub tsan_suppressions: Option<PathBuf>,
    pub ubsan_suppressions: Option<PathBuf>,
    pub valgrind_suppressions: Option<PathBuf>,
    pub valgrind_args: Vec<String>,
}

impl Default for DynamicConfig {
    fn default() -> Self {
        Self {
            profiles: vec![DynamicProfile::AsanUbsan, DynamicProfile::Tsan],
            exclude: Vec::new(),
            ctest_args: Vec::new(),
            test_timeout_s: NonZeroU32::new(300).expect("nonzero"),
            min_line_coverage: None,
            lsan_suppressions: None,
            tsan_suppressions: None,
            ubsan_suppressions: None,
            valgrind_suppressions: None,
            valgrind_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BenchConfig {
    pub targets: Vec<String>,
    pub repetitions: NonZeroU32,
    pub rounds: NonZeroU32,
    #[serde(deserialize_with = "probability")]
    pub alpha: f64,
    #[serde(deserialize_with = "non_negative")]
    pub threshold_pct: f64,
    pub cpu: Option<u32>,
}

impl Default for BenchConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            repetitions: NonZeroU32::new(10).expect("nonzero"),
            rounds: NonZeroU32::new(3).expect("nonzero"),
            alpha: 0.05,
            threshold_pct: 5.0,
            cpu: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum StaticTool {
    ClangTidy,
    Cppcheck,
    GccAnalyzer,
    ClangFormat,
    Iwyu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum Level {
    Note,
    Warning,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum DynamicProfile {
    AsanUbsan,
    Tsan,
    Msan,
    Valgrind,
    Coverage,
}

/// Loads `explicit`, or else `<root>/temper.toml` when it exists, or else the defaults.
pub fn load(root: &Path, explicit: Option<&Path>) -> Result<Config> {
    let path = explicit.map_or_else(|| root.join(FILE_NAME), Path::to_path_buf);
    let src = match fs::read_to_string(&path) {
        Ok(src) => src,
        Err(e) if e.kind() == ErrorKind::NotFound && explicit.is_none() => {
            return Ok(Config::default());
        }
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return Err(Error::Config(format!("{}: {e}", path.display())));
        }
        Err(e) => return Err(Error::io(path, e)),
    };
    toml::from_str(&src).map_err(|e| describe(&path, &src, &e))
}

/// Formats a parse error as `PATH:LINE: message`, naming the key whose value is invalid.
fn describe(path: &Path, src: &str, err: &toml::de::Error) -> Error {
    let msg = err.message().trim();
    let Some(span) = err.span() else {
        return Error::Config(format!("{}: {msg}", path.display()));
    };
    let start = span.start.min(src.len());
    let line_no = src[..start].matches('\n').count() + 1;
    let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
    let line = src[line_start..].lines().next().unwrap_or_default();
    let detail = match (msg.strip_prefix("unknown field"), line.split_once('=')) {
        (Some(rest), _) => format!("unknown key{rest}"),
        (None, Some((key, _))) if line_start + key.len() < start => {
            format!("invalid value for '{}': {msg}", key.trim())
        }
        _ => msg.to_owned(),
    };
    Error::Config(format!("{}:{line_no}: {detail}", path.display()))
}

fn checked<E: serde::de::Error>(v: f64, ok: bool, expected: &str) -> Result<f64, E> {
    if ok {
        Ok(v)
    } else {
        Err(E::custom(format!("expected {expected}, got {v}")))
    }
}

fn probability<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let v = f64::deserialize(d)?;
    checked(v, v > 0.0 && v < 1.0, "a number between 0 and 1, exclusive")
}

fn non_negative<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
    let v = f64::deserialize(d)?;
    checked(v, v >= 0.0, "a number of at least 0")
}

fn percentage<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let v = f64::deserialize(d)?;
    checked(v, (0.0..=100.0).contains(&v), "a percentage from 0 to 100").map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    // R3: without temper.toml the documented defaults apply.
    #[test]
    fn r3_absent_file_gives_documented_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = load(dir.path(), None).unwrap();
        assert_eq!(
            cfg.static_.tools,
            [StaticTool::ClangTidy, StaticTool::Cppcheck]
        );
        assert_eq!(cfg.static_.fail_on, Level::Warning);
        assert_eq!(
            cfg.dynamic.profiles,
            [DynamicProfile::AsanUbsan, DynamicProfile::Tsan]
        );
        assert_eq!(cfg.dynamic.test_timeout_s.get(), 300);
        let b = &cfg.bench;
        assert_eq!((b.repetitions.get(), b.rounds.get()), (10, 3));
        assert_eq!((b.alpha, b.threshold_pct), (0.05, 5.0));
    }

    // R3: given keys override defaults; omitted keys in the same table keep theirs.
    #[test]
    fn r3_file_values_override_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let src = "[static]\ntools = [\"gcc-analyzer\"]\n[dynamic]\nmin_line_coverage = 80\n";
        fs::write(dir.path().join(FILE_NAME), src).unwrap();
        let cfg = load(dir.path(), None).unwrap();
        assert_eq!(cfg.static_.tools, [StaticTool::GccAnalyzer]);
        assert_eq!(cfg.static_.fail_on, Level::Warning);
        assert_eq!(cfg.dynamic.min_line_coverage, Some(80.0));
    }
}
