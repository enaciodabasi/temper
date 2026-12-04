//! `temper doctor` and the tool preflight of every subcommand (R7, R8, R9), run against fake
//! tools on PATH that print real `--version` output from `tests/fixtures/versions/`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/versions");

/// Every program doctor probes, with the fixture (or literal text) its fake prints.
const TOOLS: &[(&str, &str)] = &[
    ("cmake", "@cmake.txt"),
    ("ctest", "ctest version 4.5.1\n"),
    ("ninja", "@ninja.txt"),
    ("clang-tidy", "@clang-tidy.txt"),
    ("clang-format", "@clang-tidy.txt"),
    ("cppcheck", "@cppcheck.txt"),
    ("clang", "@clang.txt"),
    ("clang++", "@clang.txt"),
    ("gcc", "@gxx.txt"),
    ("g++", "@gxx.txt"),
    ("gcov", "@gxx.txt"),
    ("cc", "@gxx.txt"),
    ("c++", "@gxx.txt"),
    ("llvm-profdata", "@llvm-cov.txt"),
    ("llvm-cov", "@llvm-cov.txt"),
    ("git", "git version 2.43.0\n"),
    ("taskset", "@taskset.txt"),
    ("size", "GNU size (GNU Binutils) 2.42\n"),
    ("nm", "GNU nm (GNU Binutils) 2.42\n"),
    ("strip", "GNU strip (GNU Binutils) 2.42\n"),
];

struct Env {
    project: tempfile::TempDir,
    bin: tempfile::TempDir,
}

impl Env {
    /// A CMake project and a PATH holding fakes for `TOOLS`, minus `without`, with `overrides`.
    fn new(without: &[&str], overrides: &[(&str, &str)]) -> Self {
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join("CMakeLists.txt"), "project(p CXX)\n").unwrap();
        let bin = tempfile::tempdir().unwrap();
        for (name, text) in TOOLS {
            if without.contains(name) {
                continue;
            }
            let text = overrides
                .iter()
                .find(|(n, _)| n == name)
                .map_or(*text, |(_, t)| *t);
            fake(bin.path(), name, text);
        }
        Env { project, bin }
    }

    fn root(&self) -> &Path {
        self.project.path()
    }

    fn temper(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_temper"))
            .arg("-C")
            .arg(self.root())
            .args(args)
            .env("PATH", self.bin.path())
            .env_remove("CC")
            .env_remove("CXX")
            .output()
            .expect("failed to start temper")
    }
}

/// Writes an executable that prints `text`, or the fixture file named `@file`.
fn fake(bin: &Path, name: &str, text: &str) {
    let body = match text.strip_prefix('@') {
        Some(file) => fs::read_to_string(PathBuf::from(FIXTURES).join(file)).unwrap(),
        None => text.to_owned(),
    };
    let path = bin.join(name);
    let script = format!("#!/bin/sh\nprintf '%s' '{}'\n", body.replace('\'', r"'\''"));
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn compile_db(root: &Path, std_flag: &str) {
    fs::create_dir_all(root.join("build")).unwrap();
    let db = format!(
        r#"[{{"directory": "{0}/build", "file": "{0}/a.cpp",
             "command": "/usr/bin/c++ -O2 {std_flag} -o a.o -c {0}/a.cpp"}},
            {{"directory": "{0}/build", "file": "{0}/b.cpp",
             "arguments": ["/usr/bin/c++", "-std=gnu++17", "-c", "{0}/b.cpp"]}}]"#,
        root.display()
    );
    fs::write(root.join("build/compile_commands.json"), db).unwrap();
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// True when one line of `out` contains every part, in any order.
fn has_line(out: &str, parts: &[&str]) -> bool {
    out.lines().any(|l| parts.iter().all(|p| l.contains(p)))
}

// AC1 (R7): versions of CMake, compilers and tools, the generator and the C++ standard.
#[test]
fn ac1_r7_reports_project_compilers_tools_and_standard() {
    let env = Env::new(&[], &[]);
    compile_db(env.root(), "-std=c++2b");
    let out = env.temper(&["doctor"]);
    let (stdout, stderr) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{stdout}\n{stderr}");
    let expected: &[&[&str]] = &[
        &["generator", "Ninja"],
        &["c compiler", "cc", "GCC 15.2.0"],
        &["c++ compiler", "c++", "GCC 15.2.0"],
        &["c++ standard", "C++23"],
        &["cmake", "4.5.1"],
        &["ctest", "4.5.1"],
        &["ninja", "1.13.2"],
        &["clang-tidy", "23.1.6"],
        &["cppcheck", "2.22.0"],
        &["clang++", "23.1.6"],
        &["g++", "15.2.0"],
        &["gcov", "15.2.0"],
        &["llvm-profdata", "23.1.6"],
        &["llvm-cov", "23.1.6"],
        &["git", "2.43.0"],
        &["taskset", "2.39.3"],
    ];
    for parts in expected {
        assert!(has_line(&stdout, parts), "missing {parts:?} in:\n{stdout}");
    }
    assert!(
        !stdout.contains("warning") && !stderr.contains("warning"),
        "{stdout}{stderr}"
    );
}

// AC1 (R7): without a compile database the standard is unknown; a configured generator wins.
#[test]
fn ac1_r7_unknown_standard_and_configured_generator() {
    let env = Env::new(&["ninja"], &[]);
    fs::write(
        env.root().join("temper.toml"),
        "[project]\ngenerator = \"Unix Makefiles\"\n",
    )
    .unwrap();
    let out = env.temper(&["doctor"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}{}", text(&out.stderr));
    assert!(
        has_line(&stdout, &["c++ standard", "unknown (run a profile build)"]),
        "{stdout}"
    );
    assert!(
        has_line(&stdout, &["generator", "Unix Makefiles"]),
        "{stdout}"
    );
    assert!(has_line(&stdout, &["ninja", "missing"]), "{stdout}");
}

// AC1 (R7): C++23 with a compiler older than GCC 13 warns.
#[test]
fn ac1_r7_warns_on_cxx23_with_old_compiler() {
    let env = Env::new(&[], &[("c++", "@gxx-12.txt")]);
    compile_db(env.root(), "-std=gnu++23");
    let out = env.temper(&["doctor"]);
    let all = text(&out.stdout) + &text(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{all}");
    assert!(has_line(&all, &["warning", "C++23", "GCC 13"]), "{all}");
}

// AC2 (R8): every subcommand exits 2 when the project root has no CMakeLists.txt.
#[test]
fn ac2_r8_missing_cmakelists_exits_2() {
    for cmd in ["doctor", "static", "dynamic", "bench"] {
        let env = Env::new(&[], &[]);
        fs::remove_file(env.root().join("CMakeLists.txt")).unwrap();
        let out = env.temper(&[cmd]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{cmd}: {stderr}");
        assert!(stderr.contains("CMakeLists.txt"), "{cmd}: {stderr}");
    }
}

// AC3 (R9): a missing tool fails the subcommands that need it, and doctor, with exit 3 and a hint.
#[test]
fn ac3_r9_missing_tool_exits_3_with_hint() {
    let env = Env::new(&["clang-tidy"], &[]);
    for cmd in ["doctor", "static"] {
        let out = env.temper(&[cmd]);
        let stderr = text(&out.stderr);
        assert_eq!(out.status.code(), Some(3), "{cmd}: {stderr}");
        assert!(
            stderr.contains("clang-tidy not found (needed by: static)"),
            "{cmd}: {stderr}"
        );
        assert!(stderr.contains("Docker image"), "{cmd}: {stderr}");
    }
    for cmd in ["dynamic", "bench"] {
        let out = env.temper(&[cmd]);
        assert_eq!(out.status.code(), Some(0), "{cmd}: {}", text(&out.stderr));
    }
}

// AC3 (R9): only enabled analyzers and profiles count, from temper.toml or the command line.
#[test]
fn ac3_r9_requirements_follow_enabled_tools_and_profiles() {
    let env = Env::new(&["clang-tidy", "llvm-cov", "gcov"], &[]);
    fs::write(
        env.root().join("temper.toml"),
        "[static]\ntools = [\"cppcheck\"]\n",
    )
    .unwrap();
    assert_eq!(env.temper(&["doctor"]).status.code(), Some(0));
    assert_eq!(env.temper(&["static"]).status.code(), Some(0));
    let out = env.temper(&["static", "--tools", "clang-tidy"]);
    assert_eq!(out.status.code(), Some(3));
    let out = env.temper(&["dynamic", "--profiles", "coverage"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(text(&out.stderr).contains(
        "clang++ + llvm-profdata + llvm-cov or g++ + gcov not found (needed by: dynamic)"
    ));

    // T14 AC1 (R9): coverage preflight passes with GCC+gcov or Clang+llvm-profdata+llvm-cov,
    // and exits 3 on missing llvm-profdata or mismatched compiler/tool pairs.
    let gcc_only = Env::new(&["clang", "clang++", "llvm-profdata", "llvm-cov"], &[]);
    assert_eq!(
        gcc_only
            .temper(&["dynamic", "--profiles", "coverage"])
            .status
            .code(),
        Some(0)
    );
    let clang_only = Env::new(&["gcc", "g++", "gcov"], &[]);
    assert_eq!(
        clang_only
            .temper(&["dynamic", "--profiles", "coverage"])
            .status
            .code(),
        Some(0)
    );
    let no_profdata = Env::new(&["gcov", "llvm-profdata"], &[]);
    assert_eq!(
        no_profdata
            .temper(&["dynamic", "--profiles", "coverage"])
            .status
            .code(),
        Some(3)
    );
    let mismatched = Env::new(&["g++", "llvm-cov"], &[]);
    assert_eq!(
        mismatched
            .temper(&["dynamic", "--profiles", "coverage"])
            .status
            .code(),
        Some(3)
    );
}

// AC3 (R9): dynamic needs a sanitizer-capable compiler: clang++ or g++.
#[test]
fn ac3_r9_dynamic_needs_a_sanitizer_compiler() {
    let env = Env::new(&["clang++"], &[]);
    assert_eq!(env.temper(&["dynamic"]).status.code(), Some(0));
    let env = Env::new(&["clang++", "g++"], &[]);
    let out = env.temper(&["dynamic"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(text(&out.stderr).contains("clang++ or g++ not found (needed by: dynamic)"));
}

#[test]
fn compiler_launcher_preflight_checks_explicit_tool() {
    let env = Env::new(&[], &[]);
    fs::write(
        env.root().join("temper.toml"),
        "[project]\ncompiler_launcher = \"ccache\"\n",
    )
    .unwrap();
    let out = env.temper(&["doctor"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("ccache not found"),
        "{}",
        text(&out.stderr)
    );
    assert_eq!(env.temper(&["static"]).status.code(), Some(3));

    fake(env.bin.path(), "ccache", "ccache version 4.9.1\n");
    assert_eq!(env.temper(&["doctor"]).status.code(), Some(0));
    assert_eq!(env.temper(&["static"]).status.code(), Some(0));
    let log = fs::read_to_string(env.root().join(".temper/out/commands.log")).unwrap();
    assert!(
        log.contains("-DCMAKE_C_COMPILER_LAUNCHER=ccache")
            && log.contains("-DCMAKE_CXX_COMPILER_LAUNCHER=ccache"),
        "{log}"
    );
}

#[test]
fn iwyu_preflight_requires_tool_when_enabled() {
    let env = Env::new(&[], &[]);
    let out = env.temper(&["static", "--tools", "iwyu"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("include-what-you-use not found (needed by: static)"),
        "{}",
        text(&out.stderr)
    );
    fake(
        env.bin.path(),
        "include-what-you-use",
        "include-what-you-use 0.22\n",
    );
    assert_eq!(
        env.temper(&["static", "--tools", "iwyu"]).status.code(),
        Some(0)
    );
}

#[test]
fn msan_and_valgrind_preflight_checks_tools() {
    let no_clang = Env::new(&["clang++"], &[]);
    let out = no_clang.temper(&["dynamic", "--profiles", "msan"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("clang++ not found (needed by: dynamic)"),
        "{}",
        text(&out.stderr)
    );

    let no_valgrind = Env::new(&[], &[]);
    let out = no_valgrind.temper(&["dynamic", "--profiles", "valgrind"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("valgrind not found (needed by: dynamic)"),
        "{}",
        text(&out.stderr)
    );
    fake(no_valgrind.bin.path(), "valgrind", "valgrind-3.22.0\n");
    assert_eq!(
        no_valgrind
            .temper(&["dynamic", "--profiles", "valgrind"])
            .status
            .code(),
        Some(0)
    );
}

#[test]
fn doctor_and_bench_remote_validation_and_probe() {
    let env = Env::new(&[], &[]);
    // Unknown remote exits 2.
    let out = env.temper(&["doctor", "--remote", "rpi4"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("unknown remote 'rpi4'"));

    let out = env.temper(&["bench", "--remote", "rpi4"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).contains("unknown remote 'rpi4'"));

    // Missing toolchain file exits 3.
    fs::write(
        env.root().join("temper.toml"),
        "[remotes.rpi4]\nhost = \"pi@192.168.1.42\"\ntoolchain_file = \"cmake/missing.cmake\"\n",
    )
    .unwrap();
    let out = env.temper(&["doctor", "--remote", "rpi4"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(
        text(&out.stderr).contains("toolchain file"),
        "{}",
        text(&out.stderr)
    );

    // With toolchain file and fake ssh, doctor probes the remote board and exits 0.
    fs::create_dir_all(env.root().join("cmake")).unwrap();
    fs::write(env.root().join("cmake/missing.cmake"), "# toolchain\n").unwrap();
    let ssh_script = "#!/bin/sh
case \"$*\" in
  *-V*) echo 'OpenSSH_9.6p1' >&2; exit 0 ;;
  *ARCH=*)
    printf 'ARCH=aarch64\\nKERNEL=6.6.28\\nCPUS=4\\nLOADAVG=0.05 0.04 0.01\\nGOVERNOR=performance\\nTASKSET=yes\\nCPU_MODEL=Cortex-A72\\nMAX_FREQ_KHZ=1800000\\nTEMP_MC=49000\\n'
    exit 0 ;;
  *) exit 0 ;;
esac
";
    let ssh_path = env.bin.path().join("ssh");
    fs::write(&ssh_path, ssh_script).unwrap();
    fs::set_permissions(&ssh_path, fs::Permissions::from_mode(0o755)).unwrap();

    let out = env.temper(&["doctor", "--remote", "rpi4"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    assert!(
        stdout.contains("remote:       rpi4 (pi@192.168.1.42)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("arch:       aarch64 (kernel 6.6.28)"),
        "{stdout}"
    );
    assert!(stdout.contains("cpu:        Cortex-A72"), "{stdout}");
    assert!(stdout.contains("taskset:    found"), "{stdout}");
    assert!(stdout.contains("governor:   performance"), "{stdout}");

    // Multi-remote doctor probes every listed remote (skipping built-in `local`).
    fs::write(
        env.root().join("temper.toml"),
        "[remotes.rpi4]\nhost = \"pi@192.168.1.42\"\n[remotes.arm32]\nhost = \"dev@192.168.1.43\"\n",
    )
    .unwrap();
    let out = env.temper(&["doctor", "--remote", "local,rpi4,arm32"]);
    let stdout = text(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "stderr: {}", text(&out.stderr));
    assert!(
        stdout.contains("remote:       rpi4 (pi@192.168.1.42)"),
        "{stdout}"
    );
    assert!(
        stdout.contains("remote:       arm32 (dev@192.168.1.43)"),
        "{stdout}"
    );
}
