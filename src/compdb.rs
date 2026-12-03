//! Compile database loading and filtering to the project's own translation units (R11).

use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

use crate::error::{Error, Result};

#[derive(Deserialize)]
struct Entry {
    directory: PathBuf,
    file: PathBuf,
    arguments: Option<Vec<String>>,
    command: Option<String>,
}

/// One translation unit: its absolute source path and its compiler argument vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unit {
    pub file: PathBuf,
    pub directory: PathBuf,
    pub args: Vec<String>,
}

/// Reads `compile_commands.json`, splitting `command` strings into arguments. CMake writes no
/// file for a project without targets, so a missing file means no units.
pub fn load(path: &Path) -> Result<Vec<Unit>> {
    let text = match fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        r => r.map_err(|e| Error::io(path, e))?,
    };
    let invalid = |why: String| {
        Error::Environment(format!(
            "{}: invalid compile database: {why}",
            path.display()
        ))
    };
    let entries: Vec<Entry> = serde_json::from_str(&text).map_err(|e| invalid(e.to_string()))?;
    entries
        .into_iter()
        .map(|e| {
            let mut args = match (e.arguments, e.command) {
                (Some(args), _) => args,
                (None, Some(command)) => split(&command),
                (None, None) => {
                    return Err(invalid(format!("no command for {}", e.file.display())));
                }
            };
            strip_launcher(&mut args);
            let file = normalize(&e.directory.join(&e.file));
            Ok(Unit {
                file,
                directory: e.directory,
                args,
            })
        })
        .collect()
}

/// Drops a leading `ccache` or `sccache` compiler launcher wrapper so compiler probing and static
/// analyzers see the real compiler driver as `args[0]`.
fn strip_launcher(args: &mut Vec<String>) {
    if args.len() >= 2 {
        let is_launcher = Path::new(&args[0])
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| matches!(name, "ccache" | "sccache"));
        if is_launcher {
            args.remove(0);
        }
    }
}

/// The units whose source lies under `source_root` and outside every directory in `exclude`.
pub fn project_units(units: Vec<Unit>, source_root: &Path, exclude: &[&Path]) -> Vec<Unit> {
    units
        .into_iter()
        .filter(|u| {
            u.file.starts_with(source_root) && !exclude.iter().any(|d| u.file.starts_with(d))
        })
        .collect()
}

/// Removes `.` and resolves `..` without touching the file system.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Splits a command line the way a POSIX shell would, without expanding anything.
fn split(command: &str) -> Vec<String> {
    let (mut args, mut current, mut in_arg, mut quote) = (Vec::new(), String::new(), false, None);
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"') | None, '\\') => {
                current.extend(chars.next());
                in_arg = true;
            }
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_arg = true;
            }
            (None, c) if c.is_whitespace() => {
                if in_arg {
                    args.push(std::mem::take(&mut current));
                    in_arg = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_arg = true;
            }
        }
    }
    if in_arg {
        args.push(current);
    }
    args
}

/// GCC-only flags that clang rejects. A trailing `*` matches any suffix.
const CLANG_REJECTS: &[&str] = &[
    "-fno-semantic-interposition",
    "-fanalyzer",
    "-fconcepts-diagnostics-depth=*",
    "-fno-tree-*",
];

fn clang_rejects(arg: &str) -> bool {
    CLANG_REJECTS.iter().any(|p| match p.strip_suffix('*') {
        Some(prefix) => arg.starts_with(prefix),
        None => arg == *p,
    })
}

/// The units with the flags that clang-based tools reject removed (R13).
pub fn for_clang(units: &[Unit]) -> Vec<Unit> {
    let keep = |a: &&String| !clang_rejects(a);
    units
        .iter()
        .map(|u| Unit {
            args: u.args.iter().filter(keep).cloned().collect(),
            ..u.clone()
        })
        .collect()
}

/// Writes `units` as `<dir>/compile_commands.json`, using argument vectors.
pub fn write(units: &[Unit], dir: &Path) -> Result<PathBuf> {
    let entries: Vec<_> = units
        .iter()
        .map(|u| serde_json::json!({"directory": u.directory, "file": u.file, "arguments": u.args}))
        .collect();
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let path = dir.join("compile_commands.json");
    let text = serde_json::to_string_pretty(&entries).expect("compile database serializes");
    fs::write(&path, text).map_err(|e| Error::io(&path, e))?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    // R11: CMake writes `command` strings with quoted, escaped defines; flags must survive as
    // tokens.
    #[test]
    fn r11_splits_command_strings() {
        let cases: [(&str, &[&str]); 4] = [
            ("c++  -O1 -g -c a.cpp", &["c++", "-O1", "-g", "-c", "a.cpp"]),
            (
                r#"c++ "-DMSG=\"hi there\"" -c a.cpp"#,
                &["c++", r#"-DMSG="hi there""#, "-c", "a.cpp"],
            ),
            (
                r#"c++ "-I/path with space" 'x\y' """#,
                &["c++", "-I/path with space", r"x\y", ""],
            ),
            (r"c++ a\ b.cpp", &["c++", "a b.cpp"]),
        ];
        for (command, want) in cases {
            assert_eq!(split(command), want, "{command}");
        }
    }

    // R11: only units under the source root and outside build directories count.
    #[test]
    fn r11_keeps_only_project_units() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("compile_commands.json");
        let text = r#"[
            {"directory": "/src/build", "file": "../a.cpp", "arguments": ["c++", "-c", "../a.cpp"]},
            {"directory": "/src/build", "file": "gen.cpp", "command": "c++ -c gen.cpp"},
            {"directory": "/src", "file": "/usr/include/x.cpp", "command": "c++ -c x.cpp"}
        ]"#;
        fs::write(&db, text).unwrap();
        let units = project_units(
            load(&db).unwrap(),
            Path::new("/src"),
            &[Path::new("/src/build")],
        );
        let files: Vec<_> = units.iter().map(|u| u.file.as_path()).collect();
        assert_eq!(files, [Path::new("/src/a.cpp")]);
    }

    // R13: every denylisted GCC-only flag is dropped for clang; other flags stay.
    #[test]
    fn r13_clang_rewrite_drops_each_denylisted_flag() {
        let dropped = [
            "-fno-semantic-interposition",
            "-fanalyzer",
            "-fconcepts-diagnostics-depth=2",
            "-fno-tree-vectorize",
        ];
        let kept = [
            "c++",
            "-O2",
            "-Wno-maybe-uninitialized",
            "-fno-exceptions",
            "-c",
            "a.cpp",
        ];
        for flag in dropped {
            let unit = Unit {
                file: "/p/a.cpp".into(),
                directory: "/p".into(),
                args: kept.iter().chain([&flag]).map(|s| s.to_string()).collect(),
            };
            assert_eq!(for_clang(&[unit])[0].args, kept, "{flag}");
        }
    }

    // A project without targets has no compile database: that is zero units, not an error.
    #[test]
    fn missing_database_is_no_units() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(load(&dir.path().join("compile_commands.json")).unwrap(), []);
    }

    #[test]
    fn strips_leading_compiler_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("compile_commands.json");
        let text = r#"[
            {"directory": "/src/b", "file": "../a.cpp", "arguments": ["/usr/bin/ccache", "/usr/bin/c++", "-O2", "-c", "../a.cpp"]},
            {"directory": "/src/b", "file": "../b.cpp", "command": "sccache clang++ -g -c ../b.cpp"},
            {"directory": "/src/b", "file": "../c.cpp", "arguments": ["/usr/bin/c++", "-c", "../c.cpp"]}
        ]"#;
        fs::write(&db, text).unwrap();
        let units = load(&db).unwrap();
        assert_eq!(units[0].args[0], "/usr/bin/c++");
        assert_eq!(units[1].args[0], "clang++");
        assert_eq!(units[2].args[0], "/usr/bin/c++");
    }
}
