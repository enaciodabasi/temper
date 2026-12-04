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
use crate::toolchain::{self, Compiler, Family, Probes};

/// Lines of CMake output shown when configure or build fails.
const TAIL_LINES: usize = 40;
/// Units listed when flags are missing.
const LISTED_UNITS: usize = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Static,
    AsanUbsan,
    Tsan,
    Msan,
    Valgrind,
    Coverage,
    Bench,
    Size,
    Abi,
    BuildTime,
    Mem,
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
            Profile::Msan => "msan",
            Profile::Valgrind => "valgrind",
            Profile::Coverage => "coverage",
            Profile::Bench => "bench",
            Profile::Size => "size",
            Profile::Abi => "abi",
            Profile::BuildTime => "build-time",
            Profile::Mem => "mem",
        }
    }

    fn build_type(self) -> &'static str {
        match self {
            Profile::Bench | Profile::Size | Profile::BuildTime => "Release",
            Profile::Abi | Profile::Mem => "RelWithDebInfo",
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
            Profile::Msan => &[
                "-fsanitize=memory",
                "-fsanitize-memory-track-origins=2",
                "-fno-omit-frame-pointer",
                "-g",
                "-O1",
            ],
            Profile::Valgrind => &["-fno-omit-frame-pointer", "-g", "-O1"],
            Profile::Coverage => &[
                "-fprofile-instr-generate",
                "-fcoverage-mapping",
                "-O0",
                "-g",
            ],
            Profile::Bench => &["-g"],
            Profile::Size | Profile::Abi | Profile::BuildTime | Profile::Mem => &[],
        }
    }

    fn link_flags(self) -> &'static [&'static str] {
        match self {
            Profile::AsanUbsan => &["-fsanitize=address,undefined"],
            Profile::Tsan => &["-fsanitize=thread"],
            Profile::Msan => &["-fsanitize=memory"],
            Profile::Coverage => &["-fprofile-instr-generate"],
            Profile::Static
            | Profile::Valgrind
            | Profile::Bench
            | Profile::Size
            | Profile::Abi
            | Profile::BuildTime
            | Profile::Mem => &[],
        }
    }

    fn coverage_flags(family: Family) -> (&'static [&'static str], &'static [&'static str]) {
        match family {
            Family::Gcc => (&["--coverage", "-O0", "-g"], &["--coverage"]),
            Family::Clang => (
                &[
                    "-fprofile-instr-generate",
                    "-fcoverage-mapping",
                    "-O0",
                    "-g",
                ],
                &["-fprofile-instr-generate"],
            ),
            Family::Unknown => (&[], &[]),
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

    let configure_cmd = |flags: &[&str], link: &[&str]| {
        let mut cmd =
            Cmd::new("cmake", &root).args(["-S".into(), path(&source), "-B".into(), path(&dir)]);
        if let Some(generator) = toolchain::generator(ctx.config, ctx.probes) {
            cmd = cmd.args(["-G", &generator]);
        }
        if let Some(preset) = &ctx.config.preset {
            cmd = cmd.arg(format!("--preset={preset}"));
        }
        if let Some(file) = &ctx.config.toolchain_file {
            cmd = cmd.arg(format!("-DCMAKE_TOOLCHAIN_FILE={}", path(&root.join(file))));
        }
        if let Some(launcher) = toolchain::compiler_launcher(ctx.config, ctx.probes) {
            cmd = cmd.args([
                format!("-DCMAKE_C_COMPILER_LAUNCHER={launcher}"),
                format!("-DCMAKE_CXX_COMPILER_LAUNCHER={launcher}"),
            ]);
        }
        cmd = cmd.args(ctx.config.cmake_args.iter().cloned());
        cmd = cmd.args([
            "-DCMAKE_EXPORT_COMPILE_COMMANDS=ON".to_owned(),
            format!("-DCMAKE_BUILD_TYPE={}", profile.build_type()),
        ]);
        if !flags.is_empty() {
            let (flags, link) = (flags.join(" "), link.join(" "));
            cmd = cmd.args([
                format!("-DCMAKE_C_FLAGS={flags}"),
                format!("-DCMAKE_CXX_FLAGS={flags}"),
                format!("-DCMAKE_EXE_LINKER_FLAGS={link}"),
                format!("-DCMAKE_SHARED_LINKER_FLAGS={link}"),
            ]);
        }
        cmd
    };

    let flags = if profile == Profile::Coverage {
        // Probe configure first so coverage flags match the project's actual compiler (GCC vs Clang).
        step(
            ctx.runner,
            &configure_cmd(&[], &[]),
            &log,
            "configure",
            profile,
        )?;
        match detect_family(ctx.runner, &root, &dir)? {
            Some(family @ (Family::Gcc | Family::Clang)) => {
                let (flags, link) = Profile::coverage_flags(family);
                step(
                    ctx.runner,
                    &configure_cmd(flags, link),
                    &log,
                    "configure",
                    profile,
                )?;
                flags
            }
            // Unknown compiler (skipped by dynamic::run) or fake cmake in it_doctor.
            Some(Family::Unknown) | None => return Ok(dir),
        }
    } else if profile == Profile::Msan {
        // MSan is Clang-only; probe first so non-Clang projects skip cleanly without failing CMake.
        step(
            ctx.runner,
            &configure_cmd(&[], &[]),
            &log,
            "configure",
            profile,
        )?;
        match detect_family(ctx.runner, &root, &dir)? {
            Some(Family::Clang) => {
                let (flags, link) = (profile.flags(), profile.link_flags());
                step(
                    ctx.runner,
                    &configure_cmd(flags, link),
                    &log,
                    "configure",
                    profile,
                )?;
                flags
            }
            Some(Family::Gcc | Family::Unknown) | None => return Ok(dir),
        }
    } else if profile == Profile::BuildTime {
        // Probe configure first so `-ftime-trace` is injected only on Clang.
        step(
            ctx.runner,
            &configure_cmd(&[], &[]),
            &log,
            "configure",
            profile,
        )?;
        match detect_family(ctx.runner, &root, &dir)? {
            Some(Family::Clang) => {
                let flags: &[&str] = &["-ftime-trace"];
                step(
                    ctx.runner,
                    &configure_cmd(flags, &[]),
                    &log,
                    "configure",
                    profile,
                )?;
                flags
            }
            Some(Family::Gcc | Family::Unknown) => &[],
            None => return Ok(dir),
        }
    } else {
        let (flags, link) = (profile.flags(), profile.link_flags());
        step(
            ctx.runner,
            &configure_cmd(flags, link),
            &log,
            "configure",
            profile,
        )?;
        flags
    };

    let units = compdb::load(&dir.join("compile_commands.json"))?;
    check_flags(
        &compdb::project_units(units, &source, &[&out]),
        &source,
        profile,
        flags,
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

/// Detects the compiler family from a configured build directory (`compile_commands.json` or
/// `CMakeCache.txt`). Returns `None` when neither names a compiler (e.g. fake cmake in tests).
fn detect_family(runner: &dyn Runner, cwd: &Path, build_dir: &Path) -> Result<Option<Family>> {
    let units = compdb::load(&build_dir.join("compile_commands.json"))?;
    let program = units
        .iter()
        .find_map(|u| u.args.first().cloned())
        .or_else(|| cache_compiler(build_dir));
    let Some(program) = program else {
        return Ok(None);
    };
    Ok(Some(
        Compiler::probe(runner, cwd, &program)?.map_or(Family::Unknown, |c| c.family),
    ))
}

fn cache_compiler(build_dir: &Path) -> Option<String> {
    let cache = fs::read_to_string(build_dir.join("CMakeCache.txt")).ok()?;
    for key in ["CMAKE_CXX_COMPILER:FILEPATH=", "CMAKE_C_COMPILER:FILEPATH="] {
        if let Some(val) = cache.lines().find_map(|l| l.strip_prefix(key)) {
            let val = val.trim();
            if !val.is_empty() && !val.ends_with("-NOTFOUND") {
                return Some(val.to_owned());
            }
        }
    }
    None
}

/// Fails when a project unit lacks any of the profile's flags (R11).
fn check_flags(
    units: &[compdb::Unit],
    source: &Path,
    profile: Profile,
    flags: &[&str],
) -> Result<()> {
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
