//! Per-profile configure and build of the fixture projects (R10, R11). Needs CMake and a
//! compiler; skips with a message when they are absent.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use temper::build::{self, Profile};
use temper::config::ProjectConfig;
use temper::exec::ProcessRunner;
use temper::project::Project;
use temper::toolchain::{Probes, Tool};

const PROJECTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/projects");

fn have(programs: &[&str]) -> bool {
    let ok = programs
        .iter()
        .all(|p| Command::new(p).arg("--version").output().is_ok());
    if !ok {
        eprintln!("skipped: needs {}", programs.join(", "));
    }
    ok
}

fn prepare(
    src: &Path,
    cfg: &ProjectConfig,
    out: &Path,
    profile: Profile,
) -> temper::Result<PathBuf> {
    let project = Project::find(src, cfg)?;
    let runner = ProcessRunner::new(out);
    let probes = Probes::run(&runner, src, Tool::all())?;
    let ctx = build::Ctx {
        runner: &runner,
        project: &project,
        config: cfg,
        probes: &probes,
        out,
        jobs: 4,
    };
    build::prepare(&ctx, profile)
}

fn cache(dir: &Path) -> String {
    fs::read_to_string(dir.join("CMakeCache.txt")).unwrap()
}

// AC1 (R10): each profile configures and builds in <out>/build/<profile>, with a compile
// database and the profile's flags in the cache.
#[test]
fn ac1_r10_each_profile_builds_in_its_own_dir() {
    if !have(&["cmake", "clang++", "g++"]) {
        return;
    }
    let src = Path::new(PROJECTS).join("clean");
    let out = tempfile::tempdir().unwrap();
    let cfg = ProjectConfig::default();
    for profile in Profile::ALL {
        let dir = prepare(&src, &cfg, out.path(), profile)
            .unwrap_or_else(|e| panic!("{}: {e}", profile.name()));
        assert_eq!(dir, out.path().join("build").join(profile.name()));
        assert!(
            dir.join("compile_commands.json").is_file(),
            "{}",
            profile.name()
        );
        assert!(
            dir.join("clean_test").is_file(),
            "{}: test not built",
            profile.name()
        );
        let cache = cache(&dir);
        let export =
            |l: &str| l.starts_with("CMAKE_EXPORT_COMPILE_COMMANDS:") && l.ends_with("=ON");
        assert!(cache.lines().any(export), "{}", profile.name());
        let ok = match profile {
            Profile::Static => true,
            Profile::AsanUbsan => cache.contains("-fsanitize=address,undefined"),
            Profile::Tsan => cache.contains("-fsanitize=thread"),
            Profile::Msan => cache.contains("-fsanitize=memory"),
            Profile::Valgrind => cache.contains("-fno-omit-frame-pointer"),
            Profile::Coverage => {
                cache.contains("--coverage") || cache.contains("-fcoverage-mapping")
            }
            Profile::Bench | Profile::Size | Profile::BuildTime => {
                cache.contains("CMAKE_BUILD_TYPE:STRING=Release")
            }
            Profile::Abi | Profile::Mem => cache.contains("CMAKE_BUILD_TYPE:STRING=RelWithDebInfo"),
        };
        assert!(ok, "{}: expected profile flags in cache", profile.name());
        let log = out
            .path()
            .join("logs")
            .join(profile.name())
            .join("build.log");
        assert!(log.is_file(), "{}", profile.name());
    }
}

// AC1 (R10): project.preset, project.toolchain_file and project.cmake_args reach CMake.
#[test]
fn ac1_r10_passes_preset_toolchain_file_and_cmake_args() {
    if !have(&["cmake", "g++"]) {
        return;
    }
    let src = tempfile::tempdir().unwrap();
    for file in ["CMakeLists.txt", "clean.cpp", "clean_test.cpp"] {
        fs::copy(
            Path::new(PROJECTS).join("clean").join(file),
            src.path().join(file),
        )
        .unwrap();
    }
    let presets = r#"{"version": 3, "configurePresets": [
        {"name": "dev", "cacheVariables": {"TEMPER_PRESET": "from-preset"}}]}"#;
    fs::write(src.path().join("CMakePresets.json"), presets).unwrap();
    fs::write(
        src.path().join("toolchain.cmake"),
        "set(TEMPER_TOOLCHAIN from-toolchain CACHE STRING \"\")\n",
    )
    .unwrap();
    let cfg = ProjectConfig {
        preset: Some("dev".into()),
        toolchain_file: Some("toolchain.cmake".into()),
        cmake_args: vec!["-DTEMPER_ARG=from-args".into()],
        ..ProjectConfig::default()
    };
    let out = tempfile::tempdir().unwrap();
    let dir = prepare(src.path(), &cfg, out.path(), Profile::Static).unwrap();
    let cache = cache(&dir);
    for marker in ["from-preset", "from-toolchain", "from-args"] {
        assert!(cache.contains(marker), "{marker} not in cache");
    }
}

// AC2 (R11): a project that overwrites CMAKE_CXX_FLAGS fails with exit 3 and names the unit;
// a profile without injected flags still passes.
#[test]
fn ac2_r11_overwritten_flags_exit_3_listing_units() {
    if !have(&["cmake", "clang++", "g++"]) {
        return;
    }
    let src = Path::new(PROJECTS).join("flag_override");
    let cfg = ProjectConfig::default();
    let out = tempfile::tempdir().unwrap();
    let err = prepare(&src, &cfg, out.path(), Profile::AsanUbsan).unwrap_err();
    let msg = err.to_string();
    assert_eq!(err.exit_code(), 3, "{msg}");
    assert!(
        msg.contains("main.cpp") && msg.contains("CMAKE_CXX_FLAGS"),
        "{msg}"
    );
    prepare(&src, &cfg, out.path(), Profile::Static).unwrap();
}
