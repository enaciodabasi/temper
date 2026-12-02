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

/// Reads `compile_commands.json`, splitting `command` strings into arguments.
pub fn load(path: &Path) -> Result<Vec<Unit>> {
    let text = fs::read_to_string(path).map_err(|e| Error::io(path, e))?;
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
            let args = match (e.arguments, e.command) {
                (Some(args), _) => args,
                (None, Some(command)) => split(&command),
                (None, None) => {
                    return Err(invalid(format!("no command for {}", e.file.display())));
                }
            };
            let file = normalize(&e.directory.join(&e.file));
            Ok(Unit {
                file,
                directory: e.directory,
                args,
            })
        })
        .collect()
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
}
