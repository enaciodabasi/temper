//! The output directory (R2, R34).

use std::fs;
use std::path::{Path, PathBuf};

use crate::error::{Error, Result};

/// Default output directory, relative to the project root.
pub const DEFAULT_DIR: &str = ".temper/out";

/// Returns `out` when given, else `<root>/.temper/out`.
pub fn dir(root: &Path, out: Option<&Path>) -> PathBuf {
    out.map_or_else(|| root.join(DEFAULT_DIR), Path::to_path_buf)
}

/// Creates `dir` with a `.gitignore` that ignores everything in it.
pub fn prepare(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    let gitignore = dir.join(".gitignore");
    if !gitignore.exists() {
        fs::write(&gitignore, "*\n").map_err(|e| Error::io(gitignore, e))?;
    }
    Ok(())
}
