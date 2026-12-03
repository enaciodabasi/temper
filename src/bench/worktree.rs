//! Temporary detached git worktrees with RAII cleanup (R2, R26).

use std::fs;
use std::path::{Path, PathBuf};

use crate::analyzers::failure;
use crate::error::{Error, Result};
use crate::exec::{Cmd, Runner};

/// A detached git worktree under `<out>/worktrees/` that removes itself on drop.
pub struct Worktree<'a> {
    repo: PathBuf,
    path: PathBuf,
    runner: &'a dyn Runner,
}

impl<'a> Worktree<'a> {
    /// Checks out `rev` into a detached worktree under `<out>/worktrees/<label>-<sha>`.
    /// Initializes submodules if `.gitmodules` is present.
    pub fn create(
        runner: &'a dyn Runner,
        repo: &Path,
        out: &Path,
        rev: &str,
        label: &str,
    ) -> Result<Self> {
        let sha = resolve_ref(runner, repo, rev)?;
        let short = &sha[..sha.len().min(12)];
        let dir = out.join("worktrees");
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let path = dir.join(format!("{label}-{short}"));
        if path.exists() {
            let _ = runner.run(
                &Cmd::new("git", repo)
                    .args(["worktree", "remove", "--force", &path.to_string_lossy()])
                    .ignore_interrupt(),
            );
            let _ = fs::remove_dir_all(&path);
        }
        // Create the guard before `worktree add` so Drop cleans up even if SIGINT or an error
        // interrupts git mid-checkout.
        let wt = Self {
            repo: repo.to_path_buf(),
            path,
            runner,
        };
        let add = runner.run(&Cmd::new("git", repo).args([
            "worktree",
            "add",
            "--detach",
            &wt.path.to_string_lossy(),
            &sha,
        ]))?;
        if !add.success() {
            return Err(Error::Environment(format!(
                "git worktree add failed for '{rev}': {}",
                failure(&add)
            )));
        }
        if wt.path.join(".gitmodules").exists() {
            let sub = runner.run(&Cmd::new("git", &wt.path).args([
                "submodule",
                "update",
                "--init",
                "--recursive",
            ]))?;
            if !sub.success() {
                return Err(Error::Environment(format!(
                    "git submodule update failed for '{rev}': {}",
                    failure(&sub)
                )));
            }
        }
        Ok(wt)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy().into_owned();
        let _ = self.runner.run(
            &Cmd::new("git", &self.repo)
                .args(["worktree", "remove", "--force", &path])
                .ignore_interrupt(),
        );
        let _ = self.runner.run(
            &Cmd::new("git", &self.repo)
                .args(["worktree", "prune"])
                .ignore_interrupt(),
        );
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Resolves a git ref to its full commit SHA.
pub fn resolve_ref(runner: &dyn Runner, repo: &Path, rev: &str) -> Result<String> {
    let out = runner.run(&Cmd::new("git", repo).args([
        "rev-parse",
        "--verify",
        "--end-of-options",
        &format!("{rev}^{{commit}}"),
    ]))?;
    if !out.success() {
        return Err(Error::Environment(format!(
            "cannot resolve git ref '{rev}': {}",
            failure(&out)
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// True when the working tree has uncommitted changes outside `.temper/`.
pub fn is_dirty(runner: &dyn Runner, repo: &Path) -> Result<bool> {
    let out = runner.run(&Cmd::new("git", repo).args(["status", "--porcelain"]))?;
    if !out.success() {
        return Err(Error::Environment(format!(
            "git status failed: {}",
            failure(&out)
        )));
    }
    let dirty = String::from_utf8_lossy(&out.stdout).lines().any(|line| {
        let path = line.get(3..).unwrap_or(line).trim();
        !path.is_empty() && path != ".temper" && !path.starts_with(".temper/")
    });
    Ok(dirty)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::{FakeRunner, Output};

    fn ok(stdout: &str) -> Result<Output> {
        Ok(Output {
            status: Some(0),
            stdout: stdout.as_bytes().to_vec(),
            ..Output::default()
        })
    }

    // AC2 (R26): creates detached worktree and removes + prunes on drop.
    #[test]
    fn ac2_r26_worktree_lifecycle_and_drop() {
        let dir = tempfile::tempdir().unwrap();
        let runner = FakeRunner::new([
            ok("abcdef1234567890abcdef1234567890abcdef12\n"),
            ok(""),
            ok(""),
            ok(""),
        ]);
        {
            let wt = Worktree::create(&runner, dir.path(), dir.path(), "HEAD~1", "base").unwrap();
            assert!(wt.path().ends_with("worktrees/base-abcdef123456"));
        }
        let cmds = runner.calls();
        assert_eq!(cmds.len(), 4);
        assert_eq!(
            cmds[0].args,
            [
                "rev-parse",
                "--verify",
                "--end-of-options",
                "HEAD~1^{commit}"
            ]
        );
        assert_eq!(cmds[1].args[..3], ["worktree", "add", "--detach"]);
        assert_eq!(cmds[2].args[..3], ["worktree", "remove", "--force"]);
        assert!(cmds[2].ignore_interrupt);
        assert_eq!(cmds[3].args, ["worktree", "prune"]);
        assert!(cmds[3].ignore_interrupt);
    }

    // AC6: interrupting `git worktree add` still triggers Drop cleanup.
    #[test]
    fn ac6_worktree_cleans_up_if_add_is_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let runner = FakeRunner::new([
            ok("abcdef1234567890abcdef1234567890abcdef12\n"),
            Err(Error::Interrupted(130)),
            ok(""),
            ok(""),
        ]);
        let err = Worktree::create(&runner, dir.path(), dir.path(), "HEAD", "base")
            .err()
            .expect("must fail with Interrupted");
        assert_eq!(err.exit_code(), 130);
        let cmds = runner.calls();
        assert_eq!(cmds.len(), 4);
        assert_eq!(cmds[2].args[..3], ["worktree", "remove", "--force"]);
        assert_eq!(cmds[3].args, ["worktree", "prune"]);
    }

    // AC2 (R26): dirty check ignores .temper/ and flags real changes.
    #[test]
    fn ac2_dirty_ignores_temper_dir() {
        let dir = tempfile::tempdir().unwrap();
        let clean = FakeRunner::new([ok("?? .temper/\n")]);
        assert!(!is_dirty(&clean, dir.path()).unwrap());
        let dirty = FakeRunner::new([ok("?? .temper/\n M src/main.cpp\n")]);
        assert!(is_dirty(&dirty, dir.path()).unwrap());
    }
}
