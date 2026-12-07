//! Tool discovery, version parsing and the per-subcommand requirement table (R7, R9).

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::config::{CompilerLauncher, DynamicProfile, ProjectConfig, StaticTool};
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};

const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const DOCKER_HINT: &str = "use the temper Docker image (docker/Dockerfile)";

static VERSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+\.\d+(?:\.\d+)?").expect("valid regex"));

/// A dotted version number as a tool prints it, such as `23.1.6`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version(String);

impl Version {
    /// The first dotted number in a tool's `--version` output.
    pub fn parse(output: &str) -> Option<Self> {
        VERSION.find(output).map(|m| Version(m.as_str().to_owned()))
    }

    pub fn major(&self) -> u32 {
        self.0
            .split('.')
            .next()
            .and_then(|m| m.parse().ok())
            .unwrap_or(0)
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tool {
    Cmake,
    Ctest,
    Ninja,
    ClangTidy,
    ClangFormat,
    Cppcheck,
    Iwyu,
    Clang,
    ClangXx,
    Gcc,
    Gxx,
    Gcov,
    LlvmProfdata,
    LlvmCov,
    Git,
    Taskset,
    Ccache,
    Sccache,
    Valgrind,
    LlvmSize,
    Size,
    LlvmNm,
    Nm,
    LlvmStrip,
    Strip,
    Bloaty,
    Abidiff,
}

/// Each tool with its program name and what to install to get it, in report order.
#[rustfmt::skip]
const TOOLS: [(Tool, &str, &str); 27] = [
    (Tool::Cmake, "cmake", "CMake >= 3.20"),
    (Tool::Ctest, "ctest", "CMake >= 3.20"),
    (Tool::Ninja, "ninja", "Ninja"),
    (Tool::ClangTidy, "clang-tidy", "LLVM >= 17"),
    (Tool::ClangFormat, "clang-format", "LLVM >= 17"),
    (Tool::Cppcheck, "cppcheck", "cppcheck"),
    (Tool::Iwyu, "include-what-you-use", "include-what-you-use"),
    (Tool::Clang, "clang", "LLVM >= 17"),
    (Tool::ClangXx, "clang++", "LLVM >= 17"),
    (Tool::Gcc, "gcc", "GCC >= 13"),
    (Tool::Gxx, "g++", "GCC >= 13"),
    (Tool::Gcov, "gcov", "GCC >= 13"),
    (Tool::LlvmProfdata, "llvm-profdata", "LLVM >= 17"),
    (Tool::LlvmCov, "llvm-cov", "LLVM >= 17"),
    (Tool::Git, "git", "git"),
    (Tool::Taskset, "taskset", "util-linux"),
    (Tool::Ccache, "ccache", "ccache"),
    (Tool::Sccache, "sccache", "sccache"),
    (Tool::Valgrind, "valgrind", "valgrind"),
    (Tool::LlvmSize, "llvm-size", "LLVM >= 17"),
    (Tool::Size, "size", "binutils"),
    (Tool::LlvmNm, "llvm-nm", "LLVM >= 17"),
    (Tool::Nm, "nm", "binutils"),
    (Tool::LlvmStrip, "llvm-strip", "LLVM >= 17"),
    (Tool::Strip, "strip", "binutils"),
    (Tool::Bloaty, "bloaty", "bloaty"),
    (Tool::Abidiff, "abidiff", "abigail-tools"),
];

impl Tool {
    pub fn all() -> impl Iterator<Item = Tool> {
        TOOLS.iter().map(|&(tool, ..)| tool)
    }

    fn entry(self) -> (&'static str, &'static str) {
        let &(_, program, package) = TOOLS
            .iter()
            .find(|(t, ..)| *t == self)
            .expect("every tool is listed");
        (program, package)
    }

    pub fn program(self) -> &'static str {
        self.entry().0
    }
}

/// One requirement of a subcommand: a tool, any one of several, or any complete toolset.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    One(Tool),
    AnyOf(&'static [Tool]),
    AnySet(&'static [&'static [Tool]]),
}

impl Need {
    /// The missing-tool message, naming the subcommands that need it and how to get it.
    pub fn message(&self, needed_by: &[&str]) -> String {
        let mut packages: Vec<&str> = match self {
            Need::One(t) => vec![t.entry().1],
            Need::AnyOf(ts) => ts.iter().map(|t| t.entry().1).collect(),
            Need::AnySet(sets) => sets
                .iter()
                .filter_map(|s| s.first().map(|t| t.entry().1))
                .collect(),
        };
        packages.dedup();
        let (needed_by, packages) = (needed_by.join(", "), packages.join(" or "));
        format!("{self} not found (needed by: {needed_by}). Install {packages} or {DOCKER_HINT}.")
    }
}

impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Need::One(t) => f.write_str(t.program()),
            Need::AnyOf(ts) => {
                let names: Vec<_> = ts.iter().map(|t| t.program()).collect();
                f.write_str(&names.join(" or "))
            }
            Need::AnySet(sets) => {
                let parts: Vec<String> = sets
                    .iter()
                    .map(|s| {
                        let names: Vec<_> = s.iter().map(|t| t.program()).collect();
                        names.join(" + ")
                    })
                    .collect();
                f.write_str(&parts.join(" or "))
            }
        }
    }
}

const SANITIZER_COMPILERS: &[Tool] = &[Tool::ClangXx, Tool::Gxx];
const SIZE_TOOLS: &[Tool] = &[Tool::LlvmSize, Tool::Size];
const NM_TOOLS: &[Tool] = &[Tool::LlvmNm, Tool::Nm];
const COVERAGE_SETS: &[&[Tool]] = &[
    &[Tool::ClangXx, Tool::LlvmProfdata, Tool::LlvmCov],
    &[Tool::Gxx, Tool::Gcov],
];

pub fn static_needs(tools: &[StaticTool]) -> Vec<Need> {
    let analyzers = tools.iter().map(|t| match t {
        StaticTool::ClangTidy => Need::One(Tool::ClangTidy),
        StaticTool::Cppcheck => Need::One(Tool::Cppcheck),
        StaticTool::GccAnalyzer => Need::One(Tool::Gxx),
        StaticTool::ClangFormat => Need::One(Tool::ClangFormat),
        StaticTool::Iwyu => Need::One(Tool::Iwyu),
        StaticTool::CompilerWarnings => Need::AnyOf(SANITIZER_COMPILERS),
    });
    std::iter::once(Need::One(Tool::Cmake))
        .chain(analyzers)
        .collect()
}

pub fn dynamic_needs(profiles: &[DynamicProfile], custom_targets: bool) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake)];
    if !custom_targets {
        needs.push(Need::One(Tool::Ctest));
    }
    if profiles
        .iter()
        .any(|p| matches!(p, DynamicProfile::AsanUbsan | DynamicProfile::Tsan))
    {
        needs.push(Need::AnyOf(SANITIZER_COMPILERS));
    }
    if profiles.contains(&DynamicProfile::Msan) {
        needs.push(Need::One(Tool::ClangXx));
    }
    if profiles.contains(&DynamicProfile::Valgrind) {
        needs.push(Need::One(Tool::Valgrind));
    }
    if profiles.contains(&DynamicProfile::Coverage) {
        needs.push(Need::AnySet(COVERAGE_SETS));
    }
    needs
}

pub fn bench_needs(skip_build: bool, compare: bool) -> Vec<Need> {
    if skip_build {
        if compare {
            vec![Need::One(Tool::Git)]
        } else {
            Vec::new()
        }
    } else {
        vec![Need::One(Tool::Cmake), Need::One(Tool::Git)]
    }
}

pub fn size_needs(compare: bool) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake), Need::AnyOf(SIZE_TOOLS)];
    if compare {
        needs.push(Need::One(Tool::Git));
    }
    needs
}

pub fn size_tool(probes: &Probes) -> Option<Tool> {
    [Tool::LlvmSize, Tool::Size]
        .into_iter()
        .find(|&t| probes.found(t))
}

pub fn nm_tool(probes: &Probes) -> Option<Tool> {
    [Tool::LlvmNm, Tool::Nm]
        .into_iter()
        .find(|&t| probes.found(t))
}

pub fn strip_tool(probes: &Probes) -> Option<Tool> {
    [Tool::LlvmStrip, Tool::Strip]
        .into_iter()
        .find(|&t| probes.found(t))
}

pub fn abi_needs(compare: bool) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake), Need::AnyOf(NM_TOOLS)];
    if compare {
        needs.push(Need::One(Tool::Git));
    }
    needs
}

pub fn build_time_needs(compare: bool) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake)];
    if compare {
        needs.push(Need::One(Tool::Git));
    }
    needs
}

pub fn mem_needs(compare: bool, custom_targets: bool) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake)];
    if !custom_targets {
        needs.push(Need::One(Tool::Ctest));
    }
    needs.push(Need::One(Tool::Valgrind));
    if compare {
        needs.push(Need::One(Tool::Git));
    }
    needs
}

pub fn has_abidiff(probes: &Probes) -> bool {
    probes.found(Tool::Abidiff)
}

/// Whether a probed program could be started, and the version it reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Missing,
    Found(Option<Version>),
}

/// Runs `program --version`. `None` when the program cannot be started.
fn version_output(runner: &dyn Runner, cwd: &Path, program: &str) -> Result<Option<String>> {
    let cmd = Cmd::new(program, cwd)
        .arg("--version")
        .timeout(PROBE_TIMEOUT);
    match runner.run(&cmd) {
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
            Ok(Some(text.into_owned()))
        }
        Err(Error::Environment(_)) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The status of each probed tool.
#[derive(Debug)]
pub struct Probes(BTreeMap<Tool, Status>);

impl Probes {
    pub fn run(
        runner: &dyn Runner,
        cwd: &Path,
        tools: impl IntoIterator<Item = Tool>,
    ) -> Result<Self> {
        let mut probes = BTreeMap::new();
        for tool in tools {
            if probes.contains_key(&tool) {
                continue;
            }
            let status = match version_output(runner, cwd, tool.program())? {
                Some(text) => Status::Found(Version::parse(&text)),
                None => Status::Missing,
            };
            probes.insert(tool, status);
        }
        Ok(Probes(probes))
    }

    pub fn status(&self, tool: Tool) -> &Status {
        self.0.get(&tool).unwrap_or(&Status::Missing)
    }

    fn found(&self, tool: Tool) -> bool {
        matches!(self.status(tool), Status::Found(_))
    }

    /// The needs that no probed tool satisfies.
    pub fn unmet(&self, needs: &[Need]) -> Vec<Need> {
        let met = |n: &Need| match n {
            Need::One(t) => self.found(*t),
            Need::AnyOf(ts) => ts.iter().any(|&t| self.found(t)),
            Need::AnySet(sets) => sets.iter().any(|s| s.iter().all(|&t| self.found(t))),
        };
        needs.iter().filter(|n| !met(n)).copied().collect()
    }
}

/// Probes all known tools once and fails with exit 3, naming every missing tool, when
/// `subcommand` cannot run (R9). Returns the probes so the subcommand does not re-probe.
pub fn require(
    runner: &dyn Runner,
    cwd: &Path,
    subcommand: &str,
    needs: &[Need],
) -> Result<Probes> {
    let probes = Probes::run(runner, cwd, Tool::all())?;
    let messages: Vec<_> = probes
        .unmet(needs)
        .iter()
        .map(|n| n.message(&[subcommand]))
        .collect();
    if messages.is_empty() {
        Ok(probes)
    } else {
        Err(Error::Environment(messages.join("\n")))
    }
}

/// The CMake generator: the configured one, else Ninja when found, else Unix Makefiles.
/// `None` when a configure preset chooses it.
pub fn generator(cfg: &ProjectConfig, probes: &Probes) -> Option<String> {
    match (&cfg.generator, &cfg.preset) {
        (Some(g), _) => Some(g.clone()),
        (None, Some(_)) => None,
        (None, None) if probes.found(Tool::Ninja) => Some("Ninja".to_owned()),
        (None, None) => Some("Unix Makefiles".to_owned()),
    }
}

/// Required compiler launcher tool when explicitly requested in `temper.toml`.
pub fn launcher_need(cfg: &ProjectConfig) -> Option<Need> {
    match cfg.compiler_launcher {
        CompilerLauncher::Ccache => Some(Need::One(Tool::Ccache)),
        CompilerLauncher::Sccache => Some(Need::One(Tool::Sccache)),
        CompilerLauncher::Auto | CompilerLauncher::None => None,
    }
}

/// Compiler launcher program to pass to CMake (`CMAKE_{C,CXX}_COMPILER_LAUNCHER`).
pub fn compiler_launcher(cfg: &ProjectConfig, probes: &Probes) -> Option<&'static str> {
    match cfg.compiler_launcher {
        CompilerLauncher::None => None,
        CompilerLauncher::Ccache => probes.found(Tool::Ccache).then_some("ccache"),
        CompilerLauncher::Sccache => probes.found(Tool::Sccache).then_some("sccache"),
        CompilerLauncher::Auto => {
            if probes.found(Tool::Ccache) {
                Some("ccache")
            } else if probes.found(Tool::Sccache) {
                Some("sccache")
            } else {
                None
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Gcc,
    Clang,
    Unknown,
}

/// A C or C++ compiler as named by `CC`/`CXX` (or `cc`/`c++`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiler {
    pub program: String,
    pub family: Family,
    pub version: Option<Version>,
}

impl Compiler {
    /// Probes `program`; `None` when it cannot be started.
    pub fn probe(runner: &dyn Runner, cwd: &Path, program: &str) -> Result<Option<Self>> {
        let Some(text) = version_output(runner, cwd, program)? else {
            return Ok(None);
        };
        let family = if text.contains("clang version") {
            Family::Clang
        } else if text.contains("Free Software Foundation") {
            Family::Gcc
        } else {
            Family::Unknown
        };
        let version = Version::parse(&text);
        Ok(Some(Compiler {
            program: program.to_owned(),
            family,
            version,
        }))
    }

    /// True for GCC before 13 and Clang before 17, which lack C++23 support (R7). False when the
    /// version is unknown.
    pub fn lacks_cxx23(&self) -> bool {
        let Some(major) = self.version.as_ref().map(Version::major) else {
            return false;
        };
        match self.family {
            Family::Gcc => major < 13,
            Family::Clang => major < 17,
            Family::Unknown => false,
        }
    }
}

impl fmt::Display for Compiler {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let family = match self.family {
            Family::Gcc => "GCC",
            Family::Clang => "Clang",
            Family::Unknown => "unknown compiler",
        };
        match &self.version {
            Some(v) => write!(f, "{} ({family} {v})", self.program),
            None => write!(f, "{} ({family}, version unknown)", self.program),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output};

    fn fixture(name: &str) -> String {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/versions/");
        std::fs::read_to_string(format!("{dir}{name}")).unwrap()
    }

    // R7: compiler family and the C++23 support threshold.
    #[test]
    fn r7_compiler_family_and_cxx23_support() {
        let cases = [
            (fixture("clang.txt"), Family::Clang, false),
            (fixture("gxx.txt"), Family::Gcc, false),
            (fixture("gxx-12.txt"), Family::Gcc, true),
            (
                "Ubuntu clang version 16.0.6 (15)\n".to_owned(),
                Family::Clang,
                true,
            ),
            (
                "gcc (GCC)\nFree Software Foundation\n".to_owned(),
                Family::Gcc,
                false,
            ),
        ];
        for (text, family, old) in cases {
            let out = Output {
                status: Some(0),
                stdout: text.clone().into_bytes(),
                ..Output::default()
            };
            let fake = FakeRunner::new([Ok(out)]);
            let cc = Compiler::probe(&fake, Path::new("/"), "c++")
                .unwrap()
                .unwrap();
            assert_eq!((cc.family, cc.lacks_cxx23()), (family, old), "{text}");
        }
    }

    #[test]
    fn compiler_launcher_selection() {
        let probes_with = |found: &[Tool]| {
            let mut map = BTreeMap::new();
            for &t in found {
                map.insert(t, Status::Found(None));
            }
            Probes(map)
        };
        let cfg = |launcher| ProjectConfig {
            compiler_launcher: launcher,
            ..ProjectConfig::default()
        };

        let both = probes_with(&[Tool::Ccache, Tool::Sccache]);
        let sccache_only = probes_with(&[Tool::Sccache]);
        let empty = probes_with(&[]);

        assert_eq!(
            compiler_launcher(&cfg(CompilerLauncher::Auto), &both),
            Some("ccache")
        );
        assert_eq!(
            compiler_launcher(&cfg(CompilerLauncher::Auto), &sccache_only),
            Some("sccache")
        );
        assert_eq!(
            compiler_launcher(&cfg(CompilerLauncher::Auto), &empty),
            None
        );
        assert_eq!(compiler_launcher(&cfg(CompilerLauncher::None), &both), None);
        assert_eq!(
            compiler_launcher(&cfg(CompilerLauncher::Sccache), &both),
            Some("sccache")
        );
        assert_eq!(launcher_need(&cfg(CompilerLauncher::Auto)), None);
        assert_eq!(launcher_need(&cfg(CompilerLauncher::None)), None);
        assert_eq!(
            launcher_need(&cfg(CompilerLauncher::Ccache)),
            Some(Need::One(Tool::Ccache))
        );
        assert_eq!(
            launcher_need(&cfg(CompilerLauncher::Sccache)),
            Some(Need::One(Tool::Sccache))
        );
    }
}
