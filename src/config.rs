//! `temper.toml` loading (R3). Every key is optional; an absent file means all defaults.

use std::collections::BTreeMap;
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
    pub size: SizeConfig,
    pub abi: AbiConfig,
    pub build_time: BuildTimeConfig,
    pub mem: MemConfig,
    pub check: CheckConfig,
    pub remotes: BTreeMap<String, RemoteConfig>,
}

impl Config {
    /// Looks up a named `[remotes.<name>]` entry, returning exit-2 usage error if unknown.
    pub fn remote(&self, name: &str) -> Result<&RemoteConfig> {
        self.remotes.get(name).ok_or_else(|| {
            if self.remotes.is_empty() {
                Error::Usage(format!(
                    "unknown remote '{name}': no [remotes.<name>] entries defined in {FILE_NAME}"
                ))
            } else {
                let known: Vec<&str> = self.remotes.keys().map(String::as_str).collect();
                Error::Usage(format!(
                    "unknown remote '{name}'; configured remotes: {}",
                    known.join(", ")
                ))
            }
        })
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoteConfig {
    /// SSH destination (`user@host`, `host`, or an alias from `~/.ssh/config`).
    #[serde(deserialize_with = "safe_ssh_arg")]
    pub host: String,
    /// Optional CMake configure preset overriding `[project].preset`.
    #[serde(default)]
    pub preset: Option<String>,
    /// Optional CMake toolchain file overriding `[project].toolchain_file`.
    #[serde(default)]
    pub toolchain_file: Option<PathBuf>,
    /// Extra CMake configure arguments appended to `[project].cmake_args`.
    #[serde(default)]
    pub cmake_args: Vec<String>,
    /// Remote staging directory root (default: `/tmp/temper`).
    #[serde(default = "default_remote_dir", deserialize_with = "safe_remote_dir")]
    pub remote_dir: String,
    /// Optional CPU index for `taskset -c` on the remote board (overrides `[bench].cpu`).
    #[serde(default)]
    pub cpu: Option<u32>,
    /// Optional extra files or directories (relative to project root) to stage next to benchmarks.
    #[serde(default)]
    pub stage_files: Vec<PathBuf>,
    /// Optional extra SSH options passed via `-o` (e.g. `Port=2222`).
    #[serde(default)]
    pub ssh_options: Vec<String>,
}

fn default_remote_dir() -> String {
    "/tmp/temper".to_owned()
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

impl ProjectConfig {
    /// Returns a copy of `self` with a remote's cross-compilation overrides applied.
    pub fn for_remote(&self, remote: &RemoteConfig) -> Self {
        let mut merged = self.clone();
        if let Some(preset) = &remote.preset {
            merged.preset = Some(preset.clone());
        }
        if let Some(tc) = &remote.toolchain_file {
            merged.toolchain_file = Some(tc.clone());
        }
        merged.cmake_args.extend(remote.cmake_args.iter().cloned());
        merged
    }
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
    pub clang_tidy_cache: bool,
    pub cppcheck_args: Vec<String>,
    pub cppcheck_exclude: Vec<String>,
    pub iwyu_args: Vec<String>,
    pub compiler_warning_flags: Vec<String>,
}

impl Default for StaticConfig {
    fn default() -> Self {
        Self {
            tools: vec![StaticTool::ClangTidy, StaticTool::Cppcheck],
            exclude: Vec::new(),
            fail_on: Level::Warning,
            clang_tidy_checks: None,
            clang_tidy_cache: true,
            cppcheck_args: Vec::new(),
            cppcheck_exclude: Vec::new(),
            iwyu_args: Vec::new(),
            compiler_warning_flags: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DynamicConfig {
    pub profiles: Vec<DynamicProfile>,
    pub exclude: Vec<String>,
    pub ctest_args: Vec<String>,
    /// Per-target non-CTest configuration (`[[dynamic.target]]`). Replaces CTest when set.
    pub target: Vec<DynamicTargetConfig>,
    pub test_timeout_s: NonZeroU32,
    #[serde(deserialize_with = "percentage")]
    pub min_line_coverage: Option<f64>,
    #[serde(deserialize_with = "percentage")]
    pub min_diff_line_coverage: Option<f64>,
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
            target: Vec::new(),
            test_timeout_s: NonZeroU32::new(300).expect("nonzero"),
            min_line_coverage: None,
            min_diff_line_coverage: None,
            lsan_suppressions: None,
            tsan_suppressions: None,
            ubsan_suppressions: None,
            valgrind_suppressions: None,
            valgrind_args: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TestRunner {
    #[default]
    Gtest,
    Catch2,
}

impl TestRunner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Gtest => "gtest",
            Self::Catch2 => "catch2",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DynamicTargetConfig {
    /// Display/log name, and default CMake executable target name when `target` is omitted.
    pub name: String,
    /// Optional CMake executable target name override.
    #[serde(default)]
    pub target: Option<String>,
    /// Test framework runner (`gtest` or `catch2`).
    #[serde(default)]
    pub runner: TestRunner,
    /// Extra arguments passed to the test executable.
    #[serde(default)]
    pub args: Vec<String>,
    /// Extra environment variables passed to the test executable.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl DynamicTargetConfig {
    pub fn cmake_target_name(&self) -> &str {
        self.target.as_deref().unwrap_or(self.name.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BenchConfig {
    pub targets: Vec<String>,
    /// Per-target benchmark configuration (`[[bench.target]]`). Replaces auto-discovery when set.
    pub target: Vec<BenchTargetConfig>,
    /// Skip CMake configure/build; requires all `[[bench.target]]` entries to use `command`.
    pub skip_build: bool,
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
            target: Vec::new(),
            skip_build: false,
            repetitions: NonZeroU32::new(10).expect("nonzero"),
            rounds: NonZeroU32::new(3).expect("nonzero"),
            alpha: 0.05,
            threshold_pct: 5.0,
            cpu: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenchHarness {
    #[default]
    GoogleBenchmark,
    Catch2,
    Nanobench,
    Custom,
}

impl BenchHarness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::GoogleBenchmark => "google-benchmark",
            Self::Catch2 => "catch2",
            Self::Nanobench => "nanobench",
            Self::Custom => "custom",
        }
    }

    pub fn default_output(self) -> BenchOutput {
        match self {
            Self::GoogleBenchmark | Self::Catch2 => BenchOutput::File,
            Self::Nanobench | Self::Custom => BenchOutput::Stdout,
        }
    }

    pub fn default_repeat(self) -> RepeatMode {
        match self {
            Self::Catch2 => RepeatMode::External,
            Self::GoogleBenchmark | Self::Nanobench | Self::Custom => RepeatMode::Internal,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BenchOutput {
    Stdout,
    File,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RepeatMode {
    Internal,
    External,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchTargetConfig {
    /// Display/log name, and default CMake executable target name when `target` and `command` are omitted.
    pub name: String,
    /// Optional CMake executable target name (overrides `name`; mutually exclusive with `command`).
    #[serde(default)]
    pub target: Option<String>,
    /// Optional external command/script argv (mutually exclusive with `target`).
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub harness: BenchHarness,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub filter_args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub output: Option<BenchOutput>,
    #[serde(default)]
    pub repeat: Option<RepeatMode>,
}

impl BenchTargetConfig {
    pub fn effective_output(&self) -> BenchOutput {
        self.output.unwrap_or_else(|| self.harness.default_output())
    }

    pub fn effective_repeat(&self) -> RepeatMode {
        self.repeat.unwrap_or_else(|| self.harness.default_repeat())
    }

    pub fn is_external_command(&self) -> bool {
        !self.command.is_empty()
    }

    pub fn cmake_target_name(&self) -> Option<&str> {
        if self.is_external_command() {
            None
        } else {
            Some(self.target.as_deref().unwrap_or(self.name.as_str()))
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SizeConfig {
    /// Specific CMake targets (executables or shared libraries) to measure.
    /// Empty means all executables (and shared libraries when `include_shared_libs` is true).
    pub targets: Vec<String>,
    /// Maximum allowed growth percentage in `--base` comparison before failing the gate.
    #[serde(deserialize_with = "non_negative")]
    pub max_delta_pct: f64,
    /// Optional maximum allowed growth in bytes in `--base` comparison before failing the gate.
    pub max_delta_bytes: Option<u64>,
    /// Optional absolute maximum loadable size in bytes (gates even without `--base`).
    pub max_bytes: Option<u64>,
    /// Number of top symbols (or top symbol deltas in `--base` mode) to include in reports.
    pub top_symbols: usize,
    /// Include shared libraries when auto-discovering targets.
    pub include_shared_libs: bool,
}

impl Default for SizeConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            max_delta_pct: 5.0,
            max_delta_bytes: None,
            max_bytes: None,
            top_symbols: 15,
            include_shared_libs: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AbiConfig {
    /// Specific shared-library CMake targets to check. Empty = all shared libraries.
    pub targets: Vec<String>,
    /// Glob patterns (matched against mangled or demangled symbol names) to ignore.
    pub ignore_symbols: Vec<String>,
    /// Fail the gate when an exported symbol is added (strict ABI freeze).
    pub fail_on_added: bool,
    /// Run `abidiff` (libabigail) in addition to `nm -D` when installed.
    pub use_abidiff: bool,
}

impl Default for AbiConfig {
    fn default() -> Self {
        Self {
            targets: Vec::new(),
            ignore_symbols: Vec::new(),
            fail_on_added: false,
            use_abidiff: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BuildTimeConfig {
    /// Number of slowest translation units, headers, and templates to show in reports.
    pub top: usize,
    /// Maximum allowed total compile-time growth percentage in `--base` comparison before failing.
    #[serde(deserialize_with = "non_negative")]
    pub max_delta_pct: f64,
    /// Optional maximum allowed total compile-time growth in milliseconds in `--base` comparison.
    pub max_delta_ms: Option<u64>,
    /// Optional absolute maximum total compile time in milliseconds (gates even without `--base`).
    pub max_total_ms: Option<u64>,
    /// Optional absolute maximum single translation unit compile time in milliseconds.
    pub max_tu_ms: Option<u64>,
}

impl Default for BuildTimeConfig {
    fn default() -> Self {
        Self {
            top: 15,
            max_delta_pct: 15.0,
            max_delta_ms: None,
            max_total_ms: None,
            max_tu_ms: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MemConfig {
    /// Specific CTest test names to profile. Empty means all discovered CTest tests.
    pub tests: Vec<String>,
    /// Extra arguments passed to `ctest --show-only=json-v1`.
    pub ctest_args: Vec<String>,
    /// Per-test timeout in seconds.
    pub test_timeout_s: NonZeroU32,
    /// Number of top allocation sites to show per test in reports.
    pub top_sites: usize,
    /// Maximum allowed peak heap growth percentage in `--base` comparison before failing.
    #[serde(deserialize_with = "non_negative")]
    pub max_peak_delta_pct: f64,
    /// Optional maximum allowed peak heap growth in bytes in `--base` comparison.
    pub max_peak_delta_bytes: Option<u64>,
    /// Optional maximum allowed total allocated bytes growth percentage in `--base` comparison.
    #[serde(deserialize_with = "opt_non_negative")]
    pub max_total_delta_pct: Option<f64>,
    /// Optional maximum allowed allocation count growth percentage in `--base` comparison.
    #[serde(deserialize_with = "opt_non_negative")]
    pub max_allocs_delta_pct: Option<f64>,
    /// Optional absolute maximum peak heap bytes per test (gates even without `--base`).
    pub max_peak_bytes: Option<u64>,
    /// Optional absolute maximum total allocated bytes per test (gates even without `--base`).
    pub max_total_bytes: Option<u64>,
    /// Optional absolute maximum allocation count per test (gates even without `--base`).
    pub max_allocs: Option<u64>,
}

impl Default for MemConfig {
    fn default() -> Self {
        Self {
            tests: Vec::new(),
            ctest_args: Vec::new(),
            test_timeout_s: NonZeroU32::new(300).expect("nonzero"),
            top_sites: 10,
            max_peak_delta_pct: 10.0,
            max_peak_delta_bytes: None,
            max_total_delta_pct: None,
            max_allocs_delta_pct: None,
            max_peak_bytes: None,
            max_total_bytes: None,
            max_allocs: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
pub enum CheckStage {
    Static,
    Dynamic,
    Bench,
    Size,
    Abi,
    BuildTime,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CheckConfig {
    /// Stages to run in `temper check`. Defaults to `["static", "dynamic"]`.
    pub stages: Vec<CheckStage>,
    /// Stop after the first failing or erroring stage.
    pub fail_fast: bool,
}

impl Default for CheckConfig {
    fn default() -> Self {
        Self {
            stages: vec![CheckStage::Static, CheckStage::Dynamic],
            fail_fast: false,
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
    CompilerWarnings,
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
    let cfg: Config = toml::from_str(&src).map_err(|e| describe(&path, &src, &e))?;
    for name in cfg.remotes.keys() {
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || name == "."
            || name == ".."
            || name == "local"
        {
            return Err(Error::Config(format!(
                "{}: invalid remote name '{name}': use ASCII letters, digits, '-', '_', '.' (and not 'local')",
                path.display()
            )));
        }
    }
    validate_dynamic(&path, &cfg.dynamic)?;
    validate_bench(&path, &cfg.bench)?;
    Ok(cfg)
}

fn validate_dynamic(path: &Path, dynamic: &DynamicConfig) -> Result<()> {
    if !dynamic.target.is_empty() && !dynamic.ctest_args.is_empty() {
        return Err(Error::Config(format!(
            "{}: cannot set both dynamic.ctest_args and [[dynamic.target]]",
            path.display()
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in &dynamic.target {
        if entry.name.trim().is_empty()
            || entry.name.contains('/')
            || entry.name.contains('\\')
            || entry.name == "."
            || entry.name == ".."
        {
            return Err(Error::Config(format!(
                "{}: invalid [[dynamic.target]] name '{}': must be non-empty without path separators",
                path.display(),
                entry.name
            )));
        }
        if !seen.insert(entry.name.as_str()) {
            return Err(Error::Config(format!(
                "{}: duplicate [[dynamic.target]] name '{}'",
                path.display(),
                entry.name
            )));
        }
        if let Some(target) = &entry.target {
            if target.trim().is_empty() {
                return Err(Error::Config(format!(
                    "{}: [[dynamic.target]] '{}' has an empty 'target' name",
                    path.display(),
                    entry.name
                )));
            }
        }
    }
    Ok(())
}

fn validate_bench(path: &Path, bench: &BenchConfig) -> Result<()> {
    if !bench.targets.is_empty() && !bench.target.is_empty() {
        return Err(Error::Config(format!(
            "{}: cannot set both bench.targets and [[bench.target]]",
            path.display()
        )));
    }
    let mut seen = std::collections::BTreeSet::new();
    for entry in &bench.target {
        if entry.name.trim().is_empty()
            || entry.name.contains('/')
            || entry.name.contains('\\')
            || entry.name == "."
            || entry.name == ".."
        {
            return Err(Error::Config(format!(
                "{}: invalid [[bench.target]] name '{}': must be non-empty without path separators",
                path.display(),
                entry.name
            )));
        }
        if !seen.insert(entry.name.as_str()) {
            return Err(Error::Config(format!(
                "{}: duplicate [[bench.target]] name '{}'",
                path.display(),
                entry.name
            )));
        }
        if entry.target.is_some() && !entry.command.is_empty() {
            return Err(Error::Config(format!(
                "{}: [[bench.target]] '{}' cannot set both 'target' and 'command'",
                path.display(),
                entry.name
            )));
        }
        if let Some(program) = entry.command.first() {
            if program.trim().is_empty() {
                return Err(Error::Config(format!(
                    "{}: [[bench.target]] '{}' has an empty command program",
                    path.display(),
                    entry.name
                )));
            }
        }
    }
    if bench.skip_build
        && (bench.target.is_empty() || bench.target.iter().any(|t| !t.is_external_command()))
    {
        return Err(Error::Config(format!(
            "{}: bench.skip_build = true requires [[bench.target]] entries with 'command' (no CMake targets)",
            path.display()
        )));
    }
    Ok(())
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

fn opt_non_negative<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let v = f64::deserialize(d)?;
    checked(v, v >= 0.0, "a number of at least 0").map(Some)
}

fn percentage<'de, D: Deserializer<'de>>(d: D) -> Result<Option<f64>, D::Error> {
    let v = f64::deserialize(d)?;
    checked(v, (0.0..=100.0).contains(&v), "a percentage from 0 to 100").map(Some)
}

fn safe_ssh_arg<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed != s {
        return Err(serde::de::Error::custom(
            "must be non-empty without leading or trailing whitespace",
        ));
    }
    if s.starts_with('-') {
        return Err(serde::de::Error::custom("must not start with '-'"));
    }
    if s.chars().any(char::is_whitespace) {
        return Err(serde::de::Error::custom("must not contain whitespace"));
    }
    Ok(s)
}

fn safe_remote_dir<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    let s = String::deserialize(d)?;
    if s.trim().is_empty() || s.starts_with('-') || s.contains('\n') || s.contains('\0') {
        return Err(serde::de::Error::custom(
            "must be a non-empty path not starting with '-'",
        ));
    }
    Ok(s)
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

    #[test]
    fn remote_config_parses_and_merges_project_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let src = r#"
[project]
cmake_args = ["-DFOO=1"]

[remotes.rpi4]
host = "pi@192.168.1.42"
toolchain_file = "cmake/aarch64.cmake"
cmake_args = ["-DARM64=ON"]
cpu = 3
stage_files = ["testdata"]
ssh_options = ["Port=2222"]
"#;
        fs::write(dir.path().join(FILE_NAME), src).unwrap();
        let cfg = load(dir.path(), None).unwrap();
        let rpi = cfg.remote("rpi4").unwrap();
        assert_eq!(rpi.host, "pi@192.168.1.42");
        assert_eq!(rpi.remote_dir, "/tmp/temper");
        assert_eq!(rpi.cpu, Some(3));
        assert_eq!(rpi.ssh_options, ["Port=2222"]);

        let merged = cfg.project.for_remote(rpi);
        assert_eq!(
            merged.toolchain_file,
            Some(PathBuf::from("cmake/aarch64.cmake"))
        );
        assert_eq!(merged.cmake_args, ["-DFOO=1", "-DARM64=ON"]);

        let err = cfg.remote("missing").unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("rpi4"));
    }

    #[test]
    fn remote_config_rejects_unsafe_host_and_name() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(FILE_NAME),
            "[remotes.bad]\nhost = \"-oProxyCommand=evil\"\n",
        )
        .unwrap();
        assert_eq!(load(dir.path(), None).unwrap_err().exit_code(), 2);

        fs::write(
            dir.path().join(FILE_NAME),
            "[remotes.\"../escape\"]\nhost = \"pi@board\"\n",
        )
        .unwrap();
        assert_eq!(load(dir.path(), None).unwrap_err().exit_code(), 2);

        fs::write(
            dir.path().join(FILE_NAME),
            "[remotes.local]\nhost = \"pi@board\"\n",
        )
        .unwrap();
        assert_eq!(load(dir.path(), None).unwrap_err().exit_code(), 2);
    }

    #[test]
    fn bench_target_config_parses_harnesses_and_defaults() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(FILE_NAME),
            r#"
[bench]
repetitions = 5

[[bench.target]]
name = "catch_suite"
target = "catch_exe"
harness = "catch2"
args = ["--benchmark-samples", "50"]

[[bench.target]]
name = "nano_suite"
harness = "nanobench"

[[bench.target]]
name = "custom_script"
command = ["python3", "bench.py"]
harness = "custom"
args = ["--reps", "{repetitions}", "--out", "{out}"]
filter_args = ["--filter", "{filter}"]
env = { MODE = "fast" }
output = "file"
repeat = "external"
"#,
        )
        .unwrap();
        let cfg = load(dir.path(), None).unwrap();
        assert!(!cfg.bench.skip_build);
        assert_eq!(cfg.bench.target.len(), 3);

        let t0 = &cfg.bench.target[0];
        assert_eq!(t0.harness, BenchHarness::Catch2);
        assert_eq!(t0.cmake_target_name(), Some("catch_exe"));
        assert_eq!(t0.effective_output(), BenchOutput::File);
        assert_eq!(t0.effective_repeat(), RepeatMode::External);

        let t1 = &cfg.bench.target[1];
        assert_eq!(t1.harness, BenchHarness::Nanobench);
        assert_eq!(t1.cmake_target_name(), Some("nano_suite"));
        assert_eq!(t1.effective_output(), BenchOutput::Stdout);
        assert_eq!(t1.effective_repeat(), RepeatMode::Internal);

        let t2 = &cfg.bench.target[2];
        assert_eq!(t2.harness, BenchHarness::Custom);
        assert!(t2.is_external_command());
        assert_eq!(t2.cmake_target_name(), None);
        assert_eq!(t2.effective_output(), BenchOutput::File);
        assert_eq!(t2.effective_repeat(), RepeatMode::External);
        assert_eq!(t2.env.get("MODE").map(String::as_str), Some("fast"));
    }

    #[test]
    fn bench_target_config_validation_errors() {
        let dir = tempfile::tempdir().unwrap();

        // Both bench.targets and [[bench.target]]
        fs::write(
            dir.path().join(FILE_NAME),
            "[bench]\ntargets = [\"a\"]\n[[bench.target]]\nname = \"b\"\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("cannot set both"), "{err}");

        // Duplicate [[bench.target]] names
        fs::write(
            dir.path().join(FILE_NAME),
            "[[bench.target]]\nname = \"dup\"\n[[bench.target]]\nname = \"dup\"\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("duplicate"), "{err}");

        // Both target and command
        fs::write(
            dir.path().join(FILE_NAME),
            "[[bench.target]]\nname = \"both\"\ntarget = \"exe\"\ncommand = [\"sh\", \"x.sh\"]\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(
            err.to_string().contains("both 'target' and 'command'"),
            "{err}"
        );

        // skip_build = true with CMake target
        fs::write(
            dir.path().join(FILE_NAME),
            "[bench]\nskip_build = true\n[[bench.target]]\nname = \"cmake_exe\"\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("skip_build"), "{err}");

        // skip_build = true with external command succeeds
        fs::write(
            dir.path().join(FILE_NAME),
            "[bench]\nskip_build = true\n[[bench.target]]\nname = \"s\"\ncommand = [\"sh\", \"b.sh\"]\nharness = \"custom\"\n",
        )
        .unwrap();
        assert!(load(dir.path(), None).unwrap().bench.skip_build);
    }

    #[test]
    fn dynamic_target_config_parses_and_validates() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join(FILE_NAME),
            r#"
[[dynamic.target]]
name = "unit_gtest"
runner = "gtest"
args = ["--gtest_filter=Math.*"]
env = { FOO = "bar" }

[[dynamic.target]]
name = "unit_catch2"
target = "catch2_exe"
runner = "catch2"
"#,
        )
        .unwrap();
        let cfg = load(dir.path(), None).unwrap();
        assert_eq!(cfg.dynamic.target.len(), 2);
        assert_eq!(cfg.dynamic.target[0].runner, TestRunner::Gtest);
        assert_eq!(cfg.dynamic.target[0].cmake_target_name(), "unit_gtest");
        assert_eq!(cfg.dynamic.target[1].runner, TestRunner::Catch2);
        assert_eq!(cfg.dynamic.target[1].cmake_target_name(), "catch2_exe");

        // Mixing ctest_args and [[dynamic.target]] fails.
        fs::write(
            dir.path().join(FILE_NAME),
            "[dynamic]\nctest_args = [\"-R\", \"foo\"]\n[[dynamic.target]]\nname = \"t\"\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("cannot set both"), "{err}");

        // Duplicate names fail.
        fs::write(
            dir.path().join(FILE_NAME),
            "[[dynamic.target]]\nname = \"dup\"\n[[dynamic.target]]\nname = \"dup\"\n",
        )
        .unwrap();
        let err = load(dir.path(), None).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("duplicate"), "{err}");
    }
}
