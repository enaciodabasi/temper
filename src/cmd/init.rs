//! `temper init`: inspects the CMake project and available tools to scaffold `temper.toml`
//! (and optionally a starter GitHub Actions workflow).

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::config;
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::Project;
use crate::toolchain::{Probes, Status, Tool};

/// Common third-party directory names excluded from static analysis and coverage when present.
const VENDOR_DIRS: &[&str] = &["third_party", "external", "vendor", "deps", "_deps"];

const INIT_TOOLS: &[Tool] = &[
    Tool::ClangTidy,
    Tool::Cppcheck,
    Tool::ClangFormat,
    Tool::Gcov,
    Tool::LlvmCov,
    Tool::Ccache,
    Tool::Sccache,
];

pub struct Options<'a> {
    /// Target path for `temper.toml` (defaults to `<project.root>/temper.toml`).
    pub config_path: Option<&'a Path>,
    /// Overwrite existing files.
    pub force: bool,
    /// Also write `.github/workflows/temper.yml`.
    pub ci: bool,
}

#[derive(Debug, Default)]
struct Detection {
    presets: Vec<String>,
    excludes: Vec<String>,
    static_tools: Vec<&'static str>,
    dynamic_profiles: Vec<&'static str>,
    has_tests: bool,
    has_benchmarks: bool,
    has_clang_format_file: bool,
}

pub fn run(project: &Project, runner: &dyn Runner, opts: &Options<'_>) -> Result<Verdict> {
    let config_path = opts
        .config_path
        .map_or_else(|| project.root.join(config::FILE_NAME), Path::to_path_buf);
    let ci_path = project.root.join(".github/workflows/temper.yml");

    if !opts.force && config_path.exists() {
        return Err(Error::Usage(format!(
            "{} already exists; pass --force to overwrite",
            config_path.display()
        )));
    }
    if opts.ci && !opts.force && ci_path.exists() {
        return Err(Error::Usage(format!(
            "{} already exists; pass --force to overwrite",
            ci_path.display()
        )));
    }

    let probes = Probes::run(runner, &project.root, INIT_TOOLS.iter().copied())?;
    let detected = inspect(project, &probes);

    let toml_body = render_config(&detected);
    write_file(&config_path, &toml_body)?;
    println!("created {}", config_path.display());

    if opts.ci {
        let ci_body = render_ci(&detected);
        write_file(&ci_path, &ci_body)?;
        println!("created {}", ci_path.display());
    }

    Ok(Verdict::Pass)
}

fn write_file(path: &Path, contents: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| Error::io(parent, e))?;
        }
    }
    fs::write(path, contents).map_err(|e| Error::io(path, e))
}

fn inspect(project: &Project, probes: &Probes) -> Detection {
    let presets = discover_presets(&project.root);
    let excludes: Vec<String> = VENDOR_DIRS
        .iter()
        .filter(|dir| project.root.join(dir).is_dir())
        .map(|dir| format!("{dir}/**"))
        .collect();

    let has_clang_format_file = project.root.join(".clang-format").is_file()
        || project.root.join("_clang-format").is_file();

    let mut static_tools = vec!["clang-tidy", "cppcheck"];
    if has_clang_format_file && is_found(probes, Tool::ClangFormat) {
        static_tools.push("clang-format");
    }

    let mut dynamic_profiles = vec!["asan-ubsan", "tsan"];
    if is_found(probes, Tool::Gcov) || is_found(probes, Tool::LlvmCov) {
        dynamic_profiles.push("coverage");
    }

    let cmake = fs::read_to_string(project.source_dir.join("CMakeLists.txt")).unwrap_or_default();
    let cmake_lower = cmake.to_ascii_lowercase();
    let has_tests = [
        "enable_testing",
        "add_test",
        "gtest",
        "catch2",
        "doctest",
        "ctest",
    ]
    .iter()
    .any(|needle| cmake_lower.contains(needle));
    let has_benchmarks = [
        "benchmark::benchmark",
        "find_package(benchmark",
        "google/benchmark",
    ]
    .iter()
    .any(|needle| cmake_lower.contains(needle));

    Detection {
        presets,
        excludes,
        static_tools,
        dynamic_profiles,
        has_tests,
        has_benchmarks,
        has_clang_format_file,
    }
}

fn is_found(probes: &Probes, tool: Tool) -> bool {
    matches!(probes.status(tool), Status::Found(_))
}

/// Extracts non-hidden `configurePresets` names from `CMakePresets.json` and
/// `CMakeUserPresets.json` if present.
fn discover_presets(root: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for file in ["CMakePresets.json", "CMakeUserPresets.json"] {
        let Ok(text) = fs::read_to_string(root.join(file)) else {
            continue;
        };
        let Ok(json) = serde_json::from_str::<Value>(&text) else {
            continue;
        };
        let Some(presets) = json.get("configurePresets").and_then(Value::as_array) else {
            continue;
        };
        for preset in presets {
            if preset.get("hidden").and_then(Value::as_bool) == Some(true) {
                continue;
            }
            if let Some(name) = preset.get("name").and_then(Value::as_str) {
                if !names.iter().any(|existing| existing == name) {
                    names.push(name.to_owned());
                }
            }
        }
    }
    names
}

fn render_config(d: &Detection) -> String {
    let mut out = String::new();
    out.push_str("# temper configuration — generated by `temper init`\n");
    out.push_str("# Every key is optional; see `temper --help` and README.md for all options.\n\n");

    out.push_str("[project]\n");
    if let Some(first) = d.presets.first() {
        let all = d.presets.join(", ");
        out.push_str(&format!(
            "# Detected CMake configure presets: {all}\n# preset = \"{}\"\n",
            escape_toml(first)
        ));
    } else {
        out.push_str("# preset = \"\"\n");
    }
    out.push_str("# toolchain_file = \"\"\n");
    out.push_str("cmake_args = []\n");
    out.push_str("compiler_launcher = \"auto\"\n\n");

    out.push_str("[static]\n");
    out.push_str(&format!("tools = {}\n", format_str_array(&d.static_tools)));
    if !d.has_clang_format_file {
        out.push_str(
            "# Also available: \"clang-format\", \"iwyu\", \"gcc-analyzer\", \"compiler-warnings\"\n",
        );
    }
    out.push_str(&format!("exclude = {}\n", format_owned_array(&d.excludes)));
    out.push_str("fail_on = \"warning\"\n\n");

    out.push_str("[dynamic]\n");
    if !d.has_tests {
        out.push_str("# Note: no CTest directives detected in top-level CMakeLists.txt\n");
    }
    out.push_str(&format!(
        "profiles = {}\n",
        format_str_array(&d.dynamic_profiles)
    ));
    out.push_str(&format!("exclude = {}\n", format_owned_array(&d.excludes)));
    out.push_str("test_timeout_s = 300\n");
    out.push_str("# min_line_coverage = 80.0\n\n");

    out.push_str("[bench]\n");
    if d.has_benchmarks {
        out.push_str("# Google Benchmark detected; targets are auto-discovered when empty.\n");
    }
    out.push_str("targets = []\n");
    out.push_str("repetitions = 10\n");
    out.push_str("rounds = 3\n");
    out.push_str("alpha = 0.05\n");
    out.push_str("threshold_pct = 5.0\n");

    out
}

fn render_ci(d: &Detection) -> String {
    let bench_flag = if d.has_benchmarks { " --bench" } else { "" };
    format!(
        r#"name: temper

on:
  push:
    branches: [main]
  pull_request:

jobs:
  quality:
    runs-on: ubuntu-latest
    container:
      image: temper:latest
      options: --security-opt seccomp=unconfined
    steps:
      - uses: actions/checkout@v4
        with:
          fetch-depth: 0
      - run: temper doctor
      - run: temper check{bench_flag}
      - uses: github/codeql-action/upload-sarif@v3
        if: always()
        with:
          sarif_file: .temper/out/static/findings.sarif
          category: temper-static
      - uses: github/codeql-action/upload-sarif@v3
        if: always()
        with:
          sarif_file: .temper/out/dynamic/findings.sarif
          category: temper-dynamic
"#
    )
}

fn escape_toml(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn format_str_array(items: &[&str]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_toml(s)))
        .collect();
    format!("[{}]", inner.join(", "))
}

fn format_owned_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", escape_toml(s)))
        .collect();
    format!("[{}]", inner.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output as RunOutput};

    fn found_runner() -> FakeRunner {
        // INIT_TOOLS has 7 tools; return found with a version for each.
        let outputs = (0..INIT_TOOLS.len()).map(|_| {
            Ok(RunOutput {
                status: Some(0),
                stdout: b"tool version 1.0.0\n".to_vec(),
                ..RunOutput::default()
            })
        });
        FakeRunner::new(outputs)
    }

    fn make_project() -> (tempfile::TempDir, Project) {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("CMakeLists.txt"),
            "cmake_minimum_required(VERSION 3.20)\nproject(demo)\nenable_testing()\n",
        )
        .unwrap();
        let proj = Project::find(dir.path(), &config::ProjectConfig::default()).unwrap();
        (dir, proj)
    }

    #[test]
    fn generated_config_parses_with_strict_schema() {
        let (dir, project) = make_project();
        fs::create_dir(dir.path().join("third_party")).unwrap();
        fs::write(dir.path().join(".clang-format"), "BasedOnStyle: LLVM\n").unwrap();
        fs::write(
            dir.path().join("CMakePresets.json"),
            r#"{"configurePresets":[{"name":"base","hidden":true},{"name":"dev"}]}"#,
        )
        .unwrap();

        let runner = found_runner();
        let verdict = run(
            &project,
            &runner,
            &Options {
                config_path: None,
                force: false,
                ci: false,
            },
        )
        .unwrap();
        assert_eq!(verdict, Verdict::Pass);

        let text = fs::read_to_string(dir.path().join("temper.toml")).unwrap();
        let parsed = config::load(dir.path(), None).unwrap();
        assert_eq!(
            parsed.static_.tools,
            vec![
                config::StaticTool::ClangTidy,
                config::StaticTool::Cppcheck,
                config::StaticTool::ClangFormat,
            ]
        );
        assert_eq!(parsed.static_.exclude, vec!["third_party/**"]);
        assert_eq!(parsed.dynamic.exclude, vec!["third_party/**"]);
        assert!(
            parsed
                .dynamic
                .profiles
                .contains(&config::DynamicProfile::Coverage)
        );
        assert!(text.contains("# preset = \"dev\""));
        assert!(!text.contains("\"base\""));
    }

    #[test]
    fn refuses_to_overwrite_without_force_and_overwrites_with_force() {
        let (dir, project) = make_project();
        fs::write(dir.path().join("temper.toml"), "# existing\n").unwrap();

        let runner = found_runner();
        let err = run(
            &project,
            &runner,
            &Options {
                config_path: None,
                force: false,
                ci: false,
            },
        )
        .unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert_eq!(
            fs::read_to_string(dir.path().join("temper.toml")).unwrap(),
            "# existing\n"
        );

        let runner = found_runner();
        let verdict = run(
            &project,
            &runner,
            &Options {
                config_path: None,
                force: true,
                ci: true,
            },
        )
        .unwrap();
        assert_eq!(verdict, Verdict::Pass);
        assert!(dir.path().join(".github/workflows/temper.yml").is_file());
        config::load(dir.path(), None).unwrap();
    }
}
