//! Tool discovery, version parsing and the per-subcommand requirement table (R7, R9).

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;

use crate::config::{DynamicProfile, ProjectConfig, StaticTool};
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
    Cppcheck,
    Clang,
    ClangXx,
    Gcc,
    Gxx,
    LlvmProfdata,
    LlvmCov,
    Git,
    Taskset,
}

impl Tool {
    pub const ALL: [Tool; 13] = [
        Tool::Cmake,
        Tool::Ctest,
        Tool::Ninja,
        Tool::ClangTidy,
        Tool::Cppcheck,
        Tool::Clang,
        Tool::ClangXx,
        Tool::Gcc,
        Tool::Gxx,
        Tool::LlvmProfdata,
        Tool::LlvmCov,
        Tool::Git,
        Tool::Taskset,
    ];

    pub fn program(self) -> &'static str {
        match self {
            Tool::Cmake => "cmake",
            Tool::Ctest => "ctest",
            Tool::Ninja => "ninja",
            Tool::ClangTidy => "clang-tidy",
            Tool::Cppcheck => "cppcheck",
            Tool::Clang => "clang",
            Tool::ClangXx => "clang++",
            Tool::Gcc => "gcc",
            Tool::Gxx => "g++",
            Tool::LlvmProfdata => "llvm-profdata",
            Tool::LlvmCov => "llvm-cov",
            Tool::Git => "git",
            Tool::Taskset => "taskset",
        }
    }

    /// What to install to get this tool.
    fn package(self) -> &'static str {
        match self {
            Tool::Cmake | Tool::Ctest => "CMake >= 3.20",
            Tool::Ninja => "Ninja",
            Tool::ClangTidy | Tool::Clang | Tool::ClangXx | Tool::LlvmProfdata | Tool::LlvmCov => {
                "LLVM >= 17"
            }
            Tool::Cppcheck => "cppcheck",
            Tool::Gcc | Tool::Gxx => "GCC >= 13",
            Tool::Git => "git",
            Tool::Taskset => "util-linux",
        }
    }
}

/// One requirement of a subcommand: a tool, or any one of several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    One(Tool),
    AnyOf(&'static [Tool]),
}

impl Need {
    fn tools(&self) -> &[Tool] {
        match self {
            Need::One(t) => std::slice::from_ref(t),
            Need::AnyOf(ts) => ts,
        }
    }

    /// The missing-tool message, naming the subcommands that need it and how to get it.
    pub fn message(&self, needed_by: &[&str]) -> String {
        let names: Vec<_> = self.tools().iter().map(|t| t.program()).collect();
        let mut packages: Vec<_> = self.tools().iter().map(|t| t.package()).collect();
        packages.dedup();
        format!(
            "{} not found (needed by: {}). Install {} or {DOCKER_HINT}.",
            names.join(" or "),
            needed_by.join(", "),
            packages.join(" or ")
        )
    }
}

impl fmt::Display for Need {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<_> = self.tools().iter().map(|t| t.program()).collect();
        f.write_str(&names.join(" or "))
    }
}

const SANITIZER_COMPILERS: &[Tool] = &[Tool::ClangXx, Tool::Gxx];

pub fn static_needs(tools: &[StaticTool]) -> Vec<Need> {
    let analyzers = tools.iter().map(|t| match t {
        StaticTool::ClangTidy => Need::One(Tool::ClangTidy),
        StaticTool::Cppcheck => Need::One(Tool::Cppcheck),
        StaticTool::GccAnalyzer => Need::One(Tool::Gxx),
    });
    std::iter::once(Need::One(Tool::Cmake))
        .chain(analyzers)
        .collect()
}

pub fn dynamic_needs(profiles: &[DynamicProfile]) -> Vec<Need> {
    let mut needs = vec![Need::One(Tool::Cmake), Need::One(Tool::Ctest)];
    if profiles.iter().any(|p| *p != DynamicProfile::Coverage) {
        needs.push(Need::AnyOf(SANITIZER_COMPILERS));
    }
    if profiles.contains(&DynamicProfile::Coverage) {
        let coverage = [
            Tool::Clang,
            Tool::ClangXx,
            Tool::LlvmProfdata,
            Tool::LlvmCov,
        ];
        needs.extend(coverage.map(Need::One));
    }
    needs
}

pub fn bench_needs() -> Vec<Need> {
    vec![Need::One(Tool::Cmake), Need::One(Tool::Git)]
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
#[derive(Debug, Default)]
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
        let met = |n: &Need| n.tools().iter().any(|&t| self.found(t));
        needs.iter().filter(|n| !met(n)).copied().collect()
    }
}

/// Fails with exit 3, naming every missing tool, when `subcommand` cannot run (R9).
pub fn require(runner: &dyn Runner, cwd: &Path, subcommand: &str, needs: &[Need]) -> Result<()> {
    let probes = Probes::run(runner, cwd, needs.iter().flat_map(|n| n.tools().to_vec()))?;
    let messages: Vec<_> = probes
        .unmet(needs)
        .iter()
        .map(|n| n.message(&[subcommand]))
        .collect();
    if messages.is_empty() {
        Ok(())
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

    /// True for GCC before 13 and Clang before 17, which lack C++23 support (R7).
    pub fn lacks_cxx23(&self) -> bool {
        let major = self.version.as_ref().map_or(0, Version::major);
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

    // R7: versions parse from real `--version` output.
    #[test]
    fn r7_parses_real_version_output() {
        let cases = [
            ("clang.txt", "23.1.6"),
            ("clang-tidy.txt", "23.1.6"),
            ("llvm-cov.txt", "23.1.6"),
            ("gxx.txt", "15.2.0"),
            ("gxx-12.txt", "12.3.0"),
            ("cmake.txt", "4.5.1"),
            ("cppcheck.txt", "2.22.0"),
            ("ninja.txt", "1.13.2"),
            ("taskset.txt", "2.39.3"),
        ];
        for (file, want) in cases {
            let got = Version::parse(&fixture(file)).map(|v| v.to_string());
            assert_eq!(got.as_deref(), Some(want), "{file}");
        }
    }

    // R7: compiler family and the C++23 support threshold.
    #[test]
    fn r7_compiler_family_and_cxx23_support() {
        let cases = [
            ("clang.txt", Family::Clang, false),
            ("gxx.txt", Family::Gcc, false),
            ("gxx-12.txt", Family::Gcc, true),
        ];
        for (file, family, old) in cases {
            let out = Output {
                status: Some(0),
                stdout: fixture(file).into_bytes(),
                ..Output::default()
            };
            let fake = FakeRunner::new([Ok(out)]);
            let cc = Compiler::probe(&fake, Path::new("/"), "c++")
                .unwrap()
                .unwrap();
            assert_eq!((cc.family, cc.lacks_cxx23()), (family, old), "{file}");
        }
    }
}
