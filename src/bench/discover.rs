//! Finds the benchmark executables of a build through the CMake File API (R25): a stateless
//! `codemodel-v2` query written before configure, and the reply CMake writes during it.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::error::{Error, Result};

/// A Google Benchmark library on a link line: a built or installed archive or shared object, or
/// `-l`.
static BENCHMARK_LIB: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(^|/)libbenchmark(_main)?\.(a|so|dylib)(\.|$)|^-lbenchmark(_main)?$")
        .expect("valid regex")
});

/// Asks CMake for the code model of `build`, so the next configure writes a reply.
pub fn write_query(build: &Path) -> Result<()> {
    let query = build.join(".cmake/api/v1/query");
    fs::create_dir_all(&query).map_err(|e| Error::io(&query, e))?;
    let file = query.join("codemodel-v2");
    fs::write(&file, "").map_err(|e| Error::io(&file, e))
}

/// An executable target of the code model.
#[derive(Debug, PartialEq)]
pub struct Target {
    pub name: String,
    /// Absolute path of the built executable.
    pub artifact: PathBuf,
    pub links_benchmark: bool,
}

/// Kind of binary target discovered from the CMake File API.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetKind {
    Executable,
    SharedLibrary,
}

impl TargetKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Executable => "executable",
            Self::SharedLibrary => "shared-library",
        }
    }
}

/// An executable or shared-library target discovered from the CMake File API.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryTarget {
    pub name: String,
    pub kind: TargetKind,
    pub artifact: PathBuf,
}

/// Discovers executable and (optionally) shared-library targets built in `build`.
/// When `targets` is non-empty, selects only those targets by CMake name and returns an exit-2
/// config error if any requested target is missing.
pub fn binary_targets(
    build: &Path,
    targets: &[String],
    include_shared_libs: bool,
) -> Result<Vec<BinaryTarget>> {
    let reply = build.join(".cmake/api/v1/reply");
    let all = read_binary_reply(&reply, build)?;
    if targets.is_empty() {
        let mut found: Vec<_> = all
            .into_iter()
            .filter(|t| {
                (t.kind == TargetKind::Executable || include_shared_libs) && t.artifact.is_file()
            })
            .collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(found);
    }
    targets
        .iter()
        .map(|name| {
            all.iter()
                .find(|t| &t.name == name)
                .cloned()
                .ok_or_else(|| {
                    Error::Config(format!(
                        "size.targets: the project has no executable or shared-library target named '{name}'"
                    ))
                })
        })
        .collect()
}

/// Discovers shared-library targets built in `build`.
/// When `targets` is non-empty, selects only those shared-library targets by CMake name and
/// returns an exit-2 config error if any requested target is missing.
pub fn shared_library_targets(build: &Path, targets: &[String]) -> Result<Vec<BinaryTarget>> {
    let reply = build.join(".cmake/api/v1/reply");
    let all: Vec<BinaryTarget> = read_binary_reply(&reply, build)?
        .into_iter()
        .filter(|t| t.kind == TargetKind::SharedLibrary)
        .collect();
    if targets.is_empty() {
        let mut found: Vec<_> = all.into_iter().filter(|t| t.artifact.is_file()).collect();
        found.sort_by(|a, b| a.name.cmp(&b.name));
        return Ok(found);
    }
    targets
        .iter()
        .map(|name| {
            all.iter()
                .find(|t| &t.name == name)
                .cloned()
                .ok_or_else(|| {
                    Error::Config(format!(
                        "abi.targets: the project has no shared-library target named '{name}'"
                    ))
                })
        })
        .collect()
}

fn read_binary_reply(reply: &Path, build: &Path) -> Result<Vec<BinaryTarget>> {
    let Ok(entries) = fs::read_dir(reply) else {
        return Ok(Vec::new());
    };
    let Some(index) = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("index-") && n.ends_with(".json"))
        .max()
    else {
        return Ok(Vec::new());
    };
    let read = |name: &str| -> Result<Value> {
        let path = reply.join(name);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        serde_json::from_str(&text).map_err(|e| {
            Error::Environment(format!(
                "unreadable CMake File API reply {}: {e}",
                path.display()
            ))
        })
    };
    let index = read(&index)?;
    let Some(codemodel) = index["reply"]["codemodel-v2"]["jsonFile"].as_str() else {
        return Ok(Vec::new());
    };
    let codemodel = read(codemodel)?;
    let mut found = Vec::new();
    let refs = codemodel["configurations"][0]["targets"].as_array();
    for file in refs
        .into_iter()
        .flatten()
        .filter_map(|t| t["jsonFile"].as_str())
    {
        let target = read(file)?;
        let kind = match target["type"].as_str() {
            Some("EXECUTABLE") => TargetKind::Executable,
            Some("SHARED_LIBRARY") => TargetKind::SharedLibrary,
            _ => continue,
        };
        let artifact = target["artifacts"][0]["path"].as_str();
        let (Some(name), Some(artifact)) = (target["name"].as_str(), artifact) else {
            continue;
        };
        found.push(BinaryTarget {
            name: name.to_owned(),
            kind,
            artifact: build.join(artifact),
        });
    }
    Ok(found)
}

/// The executables to run: those named in `targets`, or, when it is empty, every executable that
/// links Google Benchmark. No reply (CMake did not run the query) means no executables.
pub fn executables(build: &Path, targets: &[String]) -> Result<Vec<PathBuf>> {
    if targets.is_empty() {
        let found = read_reply(&build.join(".cmake/api/v1/reply"), build)?;
        return Ok(found
            .into_iter()
            .filter(|t| t.links_benchmark)
            .map(|t| t.artifact)
            .collect());
    }
    resolve_executables(build, targets, "bench.targets")
}

/// Resolves explicit CMake executable target names from the File API reply, labeling any missing
/// target with `config_key` (e.g. `"bench.targets"` or `"[[dynamic.target]]"`).
pub fn resolve_executables(
    build: &Path,
    targets: &[String],
    config_key: &str,
) -> Result<Vec<PathBuf>> {
    let found = read_reply(&build.join(".cmake/api/v1/reply"), build)?;
    targets
        .iter()
        .map(|name| {
            found
                .iter()
                .find(|t| &t.name == name)
                .map(|t| t.artifact.clone())
                .ok_or_else(|| {
                    Error::Config(format!(
                        "{config_key}: the project has no executable target named '{name}'"
                    ))
                })
        })
        .collect()
}

/// Shared library artifacts built in `build` (used to stage runtime dependencies on remotes).
/// No reply means no shared libraries.
pub fn shared_libraries(build: &Path) -> Result<Vec<PathBuf>> {
    let reply = build.join(".cmake/api/v1/reply");
    let Ok(entries) = fs::read_dir(&reply) else {
        return Ok(Vec::new());
    };
    let Some(index) = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("index-") && n.ends_with(".json"))
        .max()
    else {
        return Ok(Vec::new());
    };
    let read = |name: &str| -> Result<Value> {
        let path = reply.join(name);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        serde_json::from_str(&text).map_err(|e| {
            Error::Environment(format!(
                "unreadable CMake File API reply {}: {e}",
                path.display()
            ))
        })
    };
    let index = read(&index)?;
    let Some(codemodel) = index["reply"]["codemodel-v2"]["jsonFile"].as_str() else {
        return Ok(Vec::new());
    };
    let codemodel = read(codemodel)?;
    let mut libs = Vec::new();
    let refs = codemodel["configurations"][0]["targets"].as_array();
    for file in refs
        .into_iter()
        .flatten()
        .filter_map(|t| t["jsonFile"].as_str())
    {
        let target = read(file)?;
        if target["type"] != "SHARED_LIBRARY" {
            continue;
        }
        for artifact in target["artifacts"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|a| a["path"].as_str())
        {
            let path = build.join(artifact);
            if path.exists() {
                libs.push(path);
            }
        }
    }
    Ok(libs)
}

/// The executable targets in the newest reply in `reply`, in code model order.
pub fn read_reply(reply: &Path, build: &Path) -> Result<Vec<Target>> {
    let Ok(entries) = fs::read_dir(reply) else {
        return Ok(Vec::new());
    };
    let index = entries
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("index-") && n.ends_with(".json"))
        .max();
    let Some(index) = index else {
        return Ok(Vec::new());
    };
    let read = |name: &str| -> Result<Value> {
        let path = reply.join(name);
        let text = fs::read_to_string(&path).map_err(|e| Error::io(&path, e))?;
        serde_json::from_str(&text).map_err(|e| {
            Error::Environment(format!(
                "unreadable CMake File API reply {}: {e}",
                path.display()
            ))
        })
    };
    let index = read(&index)?;
    let Some(codemodel) = index["reply"]["codemodel-v2"]["jsonFile"].as_str() else {
        return Ok(Vec::new());
    };
    let codemodel = read(codemodel)?;
    let mut found = Vec::new();
    let refs = codemodel["configurations"][0]["targets"].as_array();
    for file in refs
        .into_iter()
        .flatten()
        .filter_map(|t| t["jsonFile"].as_str())
    {
        let target = read(file)?;
        let artifact = target["artifacts"][0]["path"].as_str();
        let (Some(name), Some(artifact)) = (target["name"].as_str(), artifact) else {
            continue;
        };
        if target["type"] != "EXECUTABLE" {
            continue;
        }
        found.push(Target {
            name: name.to_owned(),
            artifact: build.join(artifact),
            links_benchmark: links_benchmark(&target),
        });
    }
    Ok(found)
}

/// Whether a target depends on the `benchmark` or `benchmark_main` target of the build, or names
/// an installed Google Benchmark library on its link line.
fn links_benchmark(target: &Value) -> bool {
    let dependencies = target["dependencies"].as_array();
    let dependency = dependencies.into_iter().flatten().any(|d| {
        let id = d["id"].as_str().unwrap_or("");
        matches!(id.split("::@").next(), Some("benchmark" | "benchmark_main"))
    });
    let fragments = target["link"]["commandFragments"].as_array();
    let library = fragments.into_iter().flatten().any(|f| {
        f["role"] == "libraries" && BENCHMARK_LIB.is_match(f["fragment"].as_str().unwrap_or(""))
    });
    dependency || library
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const REPLY: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/bench/reply");

    // R25: the reply lists the executables; only the one linking Google Benchmark is a benchmark.
    #[test]
    fn r25_finds_executables_that_link_benchmark() {
        let targets = read_reply(Path::new(REPLY), Path::new("/b")).unwrap();
        let got: Vec<_> = targets
            .iter()
            .map(|t| {
                (
                    t.name.as_str(),
                    t.artifact.to_str().unwrap(),
                    t.links_benchmark,
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("sum_bench", "/b/sum_bench", true),
                ("tool", "/b/tool", false)
            ]
        );
        assert!(
            read_reply(Path::new("/no/reply"), Path::new("/b"))
                .unwrap()
                .is_empty()
        );
    }

    // R25: an installed library on the link line counts too.
    #[test]
    fn r25_installed_library_counts() {
        let target = |fragment: &str| json!({"link": {"commandFragments": [{"fragment": fragment, "role": "libraries"}]}});
        for yes in [
            "/usr/lib/libbenchmark.a",
            "/opt/lib/libbenchmark_main.so.1",
            "-lbenchmark",
        ] {
            assert!(links_benchmark(&target(yes)), "{yes}");
        }
        for no in ["/usr/lib/libbenchmarkx.a", "-lgtest", "libmybenchmark.a"] {
            assert!(!links_benchmark(&target(no)), "{no}");
        }
    }

    // R25: bench.targets picks executables by name; an unknown name is a config error.
    #[test]
    fn r25_configured_targets() {
        let dir = tempfile::tempdir().unwrap();
        let reply = dir.path().join(".cmake/api/v1/reply");
        fs::create_dir_all(&reply).unwrap();
        for entry in fs::read_dir(REPLY).unwrap().flatten() {
            fs::copy(entry.path(), reply.join(entry.file_name())).unwrap();
        }
        let build = dir.path();
        assert_eq!(executables(build, &[]).unwrap(), [build.join("sum_bench")]);
        assert_eq!(
            executables(build, &["tool".into()]).unwrap(),
            [build.join("tool")]
        );
        let err = executables(build, &["nope".into()]).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        write_query(build).unwrap();
        assert!(build.join(".cmake/api/v1/query/codemodel-v2").is_file());
    }
}
