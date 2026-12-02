//! Build profiles: configure and build into `<out>/build/<profile>` with injected flags, and
//! check that the flags reached every project translation unit (R10, R11).

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::compdb;
use crate::config::ProjectConfig;
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};
use crate::project::Project;
use crate::toolchain::{self, Probes, Status, Tool};

/// Lines of CMake output shown when configure or build fails.
const TAIL_LINES: usize = 40;
/// Units listed when flags are missing.
const LISTED_UNITS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Static,
    AsanUbsan,
    Tsan,
    Coverage,
    Bench,
}

impl Profile {
    pub const ALL: [Profile; 5] = [
        Profile::Static,
        Profile::AsanUbsan,
        Profile::Tsan,
        Profile::Coverage,
        Profile::Bench,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Profile::Static => "static",
            Profile::AsanUbsan => "asan-ubsan",
            Profile::Tsan => "tsan",
            Profile::Coverage => "coverage",
            Profile::Bench => "bench",
        }
    }

    fn build_type(self) -> &'static str {
        match self {
            Profile::Bench => "Release",
            _ => "Debug",
        }
    }

    /// Flags injected into `CMAKE_C_FLAGS` and `CMAKE_CXX_FLAGS`; every unit must carry them.
    pub fn flags(self) -> &'static [&'static str] {
        match self {
            Profile::Static => &[],
            Profile::AsanUbsan => &[
                "-fsanitize=address,undefined",
                "-fno-omit-frame-pointer",
                "-g",
                "-O1",
            ],
            Profile::Tsan => &["-fsanitize=thread", "-g", "-O1"],
            Profile::Coverage => &[
                "-fprofile-instr-generate",
                "-fcoverage-mapping",
                "-O0",
                "-g",
            ],
            Profile::Bench => &["-g"],
        }
    }

    fn link_flags(self) -> &'static [&'static str] {
        match self {
            Profile::AsanUbsan => &["-fsanitize=address,undefined"],
            Profile::Tsan => &["-fsanitize=thread"],
            Profile::Coverage => &["-fprofile-instr-generate"],
            Profile::Static | Profile::Bench => &[],
        }
    }

    /// The C and C++ compilers to force: clang first, GCC as the sanitizer fallback, and the
    /// project's own choice for `static` and `bench`.
    fn compilers(self, probes: &Probes) -> Result<Option<[&'static str; 2]>> {
        let found = |tools: [Tool; 2]| {
            tools
                .iter()
                .all(|&t| matches!(probes.status(t), Status::Found(_)))
        };
        let clang = found([Tool::Clang, Tool::ClangXx]);
        let gcc = found([Tool::Gcc, Tool::Gxx]);
        match self {
            Profile::Static | Profile::Bench => Ok(None),
            Profile::Coverage if clang => Ok(Some(["clang", "clang++"])),
            Profile::AsanUbsan | Profile::Tsan if clang => Ok(Some(["clang", "clang++"])),
            Profile::AsanUbsan | Profile::Tsan if gcc => Ok(Some(["gcc", "g++"])),
            Profile::Coverage => Err(Error::Environment(
                "the coverage profile needs clang and clang++. Install LLVM >= 17 or use the temper Docker image (docker/Dockerfile).".into(),
            )),
            Profile::AsanUbsan | Profile::Tsan => Err(Error::Environment(format!(
                "the {self} profile needs clang/clang++ or gcc/g++. Install LLVM >= 17 or GCC >= 13, or use the temper Docker image (docker/Dockerfile)."
            ))),
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// What a build needs from the command that runs it.
pub struct Ctx<'a> {
    pub runner: &'a dyn Runner,
    pub project: &'a Project,
    pub config: &'a ProjectConfig,
    pub probes: &'a Probes,
    pub out: &'a Path,
    pub jobs: usize,
}

/// Configures `profile`, checks its flags in the compile database, builds it, and returns the
/// build directory. Fails with exit 3 on a configure or build error or on missing flags.
pub fn prepare(ctx: &Ctx, profile: Profile) -> Result<PathBuf> {
    let canonical = |p: &Path| fs::canonicalize(p).map_err(|e| Error::io(p, e));
    let (root, source, out) = (
        canonical(&ctx.project.root)?,
        canonical(&ctx.project.source_dir)?,
        canonical(ctx.out)?,
    );
    let dir = out.join("build").join(profile.name());
    let log = out.join("logs").join(profile.name()).join("build.log");
    fs::create_dir_all(log.parent().expect("log has a parent")).map_err(|e| Error::io(&log, e))?;
    fs::write(&log, "").map_err(|e| Error::io(&log, e))?;

    let cfg = ctx.config;
    let mut configure =
        Cmd::new("cmake", &root).args(["-S".into(), path(&source), "-B".into(), path(&dir)]);
    if let Some(generator) = toolchain::generator(cfg, ctx.probes) {
        configure = configure.args(["-G", &generator]);
    }
    if let Some(preset) = &cfg.preset {
        configure = configure.arg(format!("--preset={preset}"));
    }
    if let Some(file) = &cfg.toolchain_file {
        configure = configure.arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", path(&root.join(file))));
    }
    configure = configure.args(cfg.cmake_args.iter().cloned());
    if let Some([cc, cxx]) = profile.compilers(ctx.probes)? {
        configure = configure.args([
            format!("-DCMAKE_C_COMPILER={cc}"),
            format!("-DCMAKE_CXX_COMPILER={cxx}"),
        ]);
    }
    configure = configure.args([
        "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".to_owned(),
        format!("-DCMAKE_BUILD_TYPE={}", profile.build_type()),
    ]);
    if !profile.flags().is_empty() {
        let (flags, link) = (profile.flags().join(" "), profile.link_flags().join(" "));
        configure = configure.args([
            format!("-DCMAKE_C_FLAGS={flags}"),
            format!("-DCMAKE_CXX_FLAGS={flags}"),
            format!("-DCMAKE_EXE_LINKER_FLAGS={link}"),
            format!("-DCMAKE_SHARED_LINKER_FLAGS={link}"),
        ]);
    }
    step(ctx.runner, &configure, &log, "configure", profile)?;

    let units = compdb::load(&dir.join("compile_commands.json"))?;
    check_flags(
        &compdb::project_units(units, &source, &[&out]),
        &source,
        profile,
    )?;

    let build = Cmd::new("cmake", &root).args([
        "--build".into(),
        path(&dir),
        "-j".into(),
        ctx.jobs.to_string(),
    ]);
    step(ctx.runner, &build, &log, "build", profile)?;
    Ok(dir)
}

fn path(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}

/// Runs one CMake step, appends its output to `log`, and on failure shows the last lines.
fn step(runner: &dyn Runner, cmd: &Cmd, log: &Path, what: &str, profile: Profile) -> Result<()> {
    let out = runner.run(cmd)?;
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    OpenOptions::new()
        .append(true)
        .open(log)
        .and_then(|mut f| write!(f, "$ {}\n{text}", cmd.display()))
        .map_err(|e| Error::io(log, e))?;
    if out.success() {
        return Ok(());
    }
    let lines: Vec<_> = text.lines().collect();
    let tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    let status = out
        .status
        .map_or_else(|| "a signal".to_owned(), |c| format!("exit {c}"));
    Err(Error::Environment(format!(
        "CMake {what} failed for the {profile} profile ({status}):\n{tail}\nFull log: {}",
        log.display()
    )))
}

/// Fails when a project unit lacks any of the profile's flags (R11).
fn check_flags(units: &[compdb::Unit], source: &Path, profile: Profile) -> Result<()> {
    let flags = profile.flags();
    let lacking: Vec<_> = units
        .iter()
        .filter(|u| !flags.iter().all(|f| u.args.iter().any(|a| a == f)))
        .map(|u| {
            u.file
                .strip_prefix(source)
                .unwrap_or(&u.file)
                .display()
                .to_string()
        })
        .collect();
    if lacking.is_empty() {
        return Ok(());
    }
    let mut list = lacking
        .iter()
        .take(LISTED_UNITS)
        .map(|f| format!("  {f}"))
        .collect::<Vec<_>>();
    if lacking.len() > LISTED_UNITS {
        list.push(format!("  ... and {} more", lacking.len() - LISTED_UNITS));
    }
    Err(Error::Environment(format!(
        "{} of {} translation units lack the {profile} flags `{}`:\n{}\n\
         The project may overwrite CMAKE_CXX_FLAGS or CMAKE_C_FLAGS; append to them instead.",
        lacking.len(),
        units.len(),
        flags.join(" "),
        list.join("\n")
    )))
}
