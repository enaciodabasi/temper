//! Multiplexed SSH transport for staging and running cross-compiled benchmarks on remote boards.
//!
//! Every local invocation goes through [`crate::exec::Runner`] with an argument vector (never a
//! local shell). Because OpenSSH concatenates remote arguments through the remote login shell,
//! every remote argument is escaped via [`shell_quote`].

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest, Sha256};

use crate::analyzers::failure;
use crate::bench::run::{Invocation, Options as BenchRunOptions};
use crate::config::RemoteConfig;
use crate::error::{Error, Result};
use crate::exec::{Cmd, Output, Runner};

const CONNECT_TIMEOUT: &str = "15";
const CONTROL_PERSIST: &str = "120";
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(10);
const FLOCK_WAIT_SECS: u32 = 300;

/// Quotes one argument for a POSIX shell (used when building the remote command string for `ssh`).
pub fn shell_quote(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'/' | b'.' | b'_' | b'-' | b':' | b'=' | b'+' | b',' | b'@'
                )
        })
    {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Joins an argument vector into a POSIX-shell-safe remote command string.
pub fn shell_join<S: AsRef<str>>(argv: &[S]) -> String {
    argv.iter()
        .map(|a| shell_quote(a.as_ref()))
        .collect::<Vec<_>>()
        .join(" ")
}

/// A live multiplexed SSH session to a remote board.
///
/// Dropping the session cleans up any staged remote run directory and closes the ControlMaster
/// socket, even after `SIGINT` or `SIGTERM`.
pub struct SshSession<'a> {
    runner: &'a dyn Runner,
    host: String,
    remote_root: String,
    ssh_options: Vec<String>,
    cwd: PathBuf,
    control_path: PathBuf,
    remote_run_dir: Option<String>,
}

impl<'a> SshSession<'a> {
    /// Verifies `ssh` is available and opens a multiplexed ControlMaster connection to `remote`.
    pub fn connect(
        runner: &'a dyn Runner,
        remote_name: &str,
        remote: &RemoteConfig,
        cwd: &Path,
    ) -> Result<Self> {
        let probe = runner.run(&Cmd::new("ssh", cwd).arg("-V"))?;
        if !probe.success() {
            return Err(Error::Environment(format!(
                "ssh is not usable: {}",
                failure(&probe)
            )));
        }

        let control_path = control_socket_path(remote_name, &remote.host);
        let session = Self {
            runner,
            host: remote.host.clone(),
            remote_root: remote.remote_dir.trim_end_matches('/').to_owned(),
            ssh_options: remote.ssh_options.clone(),
            cwd: cwd.to_path_buf(),
            control_path,
            remote_run_dir: None,
        };

        let mut cmd = session.base_ssh_cmd();
        cmd = cmd
            .args(["-o", &format!("ControlPersist={CONTROL_PERSIST}")])
            .args(["--", &session.host, "true"]);
        let out = runner.run(&cmd)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "cannot connect to remote '{remote_name}' ({}): {}",
                session.host,
                failure(&out)
            )));
        }
        Ok(session)
    }

    /// Runs a remote command string over the multiplexed SSH connection.
    pub fn exec(&self, remote_cmd: &str) -> Result<Output> {
        let cmd = self.base_ssh_cmd().args(["--", &self.host, remote_cmd]);
        self.runner.run(&cmd)
    }

    /// Creates an isolated per-run directory `<remote_dir>/run-<id>` on the board.
    /// The directory is automatically removed when this session is dropped.
    pub fn prepare_run_dir(&mut self) -> Result<&str> {
        if let Some(ref dir) = self.remote_run_dir {
            return Ok(dir.as_str());
        }
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir = format!("{}/run-{}-{nanos}", self.remote_root, std::process::id());
        let mkdir = shell_join(&["mkdir", "-p", &dir]);
        let out = self.exec(&mkdir)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "cannot create remote staging directory {dir} on {}: {}",
                self.host,
                failure(&out)
            )));
        }
        self.remote_run_dir = Some(dir);
        Ok(self.remote_run_dir.as_deref().expect("just set"))
    }

    /// Copies `local_paths` into `<remote_run_dir>/<subdir>` on the board via `scp` reusing the
    /// ControlMaster socket.
    pub fn stage(&mut self, subdir: &str, local_paths: &[PathBuf]) -> Result<String> {
        let run_dir = self.prepare_run_dir()?.to_owned();
        let dest = format!("{run_dir}/{subdir}");
        let mkdir = shell_join(&["mkdir", "-p", &dest]);
        let out = self.exec(&mkdir)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "cannot create remote directory {dest} on {}: {}",
                self.host,
                failure(&out)
            )));
        }
        if local_paths.is_empty() {
            return Ok(dest);
        }

        let mut cmd = Cmd::new("scp", &self.cwd).args([
            "-r",
            "-p",
            "-q",
            "-o",
            "BatchMode=yes",
            "-o",
            &format!("ConnectTimeout={CONNECT_TIMEOUT}"),
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}", self.control_path.display()),
        ]);
        for opt in &self.ssh_options {
            cmd = cmd.args(["-o", opt]);
        }
        cmd = cmd.arg("--");
        for p in local_paths {
            cmd = cmd.arg(p.to_string_lossy());
        }
        cmd = cmd.arg(format!("{}:{dest}/", self.host));

        let out = self.runner.run(&cmd)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "failed to stage files to {}:{dest}: {}",
                self.host,
                failure(&out)
            )));
        }
        Ok(dest)
    }

    /// Executes a staged Google Benchmark binary on the board and returns its JSON stdout.
    ///
    /// Uses `flock` on `<remote_dir>/temper.lock` when available so concurrent runs on the same
    /// board do not overlap and corrupt measurements.
    pub fn run_bench(
        &self,
        remote_subdir: &str,
        exe_name: &str,
        opts: &BenchRunOptions<'_>,
    ) -> Result<String> {
        let exe_path = format!("{remote_subdir}/{exe_name}");
        let mut argv: Vec<String> = Vec::new();
        if let Some(cpu) = opts.cpu {
            argv.push("taskset".into());
            argv.push("-c".into());
            argv.push(cpu.to_string());
        }
        argv.push(exe_path);
        argv.push(format!("--benchmark_repetitions={}", opts.repetitions));
        argv.push("--benchmark_format=json".into());
        if let Some(filter) = opts.filter {
            argv.push(format!("--benchmark_filter={filter}"));
        }

        let inner = format!(
            "cd {} && LD_LIBRARY_PATH={}:$LD_LIBRARY_PATH {}",
            shell_quote(remote_subdir),
            shell_quote(remote_subdir),
            shell_join(&argv)
        );
        let lock_file = format!("{}/temper.lock", self.remote_root);
        let remote_cmd = format!(
            "if command -v flock >/dev/null 2>&1; then flock -w {FLOCK_WAIT_SECS} {} sh -c {}; else {}; fi",
            shell_quote(&lock_file),
            shell_quote(&inner),
            inner
        );

        let out = self.exec(&remote_cmd)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "remote benchmark executable {exe_name} on {} failed: {}",
                self.host,
                failure(&out)
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Executes a staged benchmark binary with an arbitrary rendered [`Invocation`] (args + env).
    ///
    /// When `remote_out` is `Some(path)`, stdout of the benchmark is discarded and the contents of
    /// `path` are printed and removed once the benchmark exits 0.
    pub fn run_bench_command(
        &self,
        remote_subdir: &str,
        target_name: &str,
        inv: &Invocation,
        remote_out: Option<&str>,
    ) -> Result<String> {
        let mut argv = Vec::with_capacity(1 + inv.args.len());
        argv.push(inv.program.clone());
        argv.extend(inv.args.iter().cloned());

        let mut env_prefix = String::new();
        for (k, v) in &inv.env {
            let _ = write!(&mut env_prefix, " {k}={}", shell_quote(v));
        }

        let cmd_str = shell_join(&argv);
        let inner = match remote_out {
            Some(out_path) => format!(
                "cd {} && LD_LIBRARY_PATH={}:$LD_LIBRARY_PATH{env_prefix} {cmd_str} >/dev/null && cat {} && rm -f {}",
                shell_quote(remote_subdir),
                shell_quote(remote_subdir),
                shell_quote(out_path),
                shell_quote(out_path),
            ),
            None => format!(
                "cd {} && LD_LIBRARY_PATH={}:$LD_LIBRARY_PATH{env_prefix} {cmd_str}",
                shell_quote(remote_subdir),
                shell_quote(remote_subdir),
            ),
        };
        let lock_file = format!("{}/temper.lock", self.remote_root);
        let remote_cmd = format!(
            "if command -v flock >/dev/null 2>&1; then flock -w {FLOCK_WAIT_SECS} {} sh -c {}; else {}; fi",
            shell_quote(&lock_file),
            shell_quote(&inner),
            inner
        );

        let out = self.exec(&remote_cmd)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "remote benchmark executable {target_name} on {} failed: {}",
                self.host,
                failure(&out)
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Runs one test command on the board inside `workdir` with `LD_LIBRARY_PATH` and `env`.
    /// Returns the raw [`Output`] (a non-zero exit code is a test failure, not an SSH error).
    pub fn run_remote_test(
        &self,
        workdir: &str,
        env: &[(String, String)],
        argv: &[String],
        timeout: Duration,
    ) -> Result<Output> {
        let mut prefix = format!(
            "cd {} && LD_LIBRARY_PATH={}:$LD_LIBRARY_PATH",
            shell_quote(workdir),
            shell_quote(workdir)
        );
        for (k, v) in env {
            let _ = write!(&mut prefix, " {k}={}", shell_quote(v));
        }
        let remote_cmd = format!("{prefix} {}", shell_join(argv));
        let cmd = self
            .base_ssh_cmd()
            .args(["--", &self.host, &remote_cmd])
            .timeout(timeout);
        self.runner.run(&cmd)
    }

    /// Pulls a remote file or directory back to `local_dest` via `scp -r -p -q` reusing the
    /// ControlMaster socket.
    pub fn pull(&self, remote_path: &str, local_dest: &Path) -> Result<()> {
        fs::create_dir_all(local_dest).map_err(|e| Error::io(local_dest, e))?;
        let mut cmd = Cmd::new("scp", &self.cwd).args([
            "-r",
            "-p",
            "-q",
            "-o",
            "BatchMode=yes",
            "-o",
            &format!("ConnectTimeout={CONNECT_TIMEOUT}"),
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}", self.control_path.display()),
        ]);
        for opt in &self.ssh_options {
            cmd = cmd.args(["-o", opt]);
        }
        cmd = cmd
            .arg("--")
            .arg(format!("{}:{remote_path}", self.host))
            .arg(local_dest.to_string_lossy());
        let out = self.runner.run(&cmd)?;
        if !out.success() {
            return Err(Error::Environment(format!(
                "failed to pull {}:{remote_path} to {}: {}",
                self.host,
                local_dest.display(),
                failure(&out)
            )));
        }
        Ok(())
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    fn base_ssh_cmd(&self) -> Cmd {
        let mut cmd = Cmd::new("ssh", &self.cwd).args([
            "-o",
            "BatchMode=yes",
            "-o",
            &format!("ConnectTimeout={CONNECT_TIMEOUT}"),
            "-o",
            "ControlMaster=auto",
            "-o",
            &format!("ControlPath={}", self.control_path.display()),
        ]);
        for opt in &self.ssh_options {
            cmd = cmd.args(["-o", opt]);
        }
        cmd
    }
}

impl Drop for SshSession<'_> {
    fn drop(&mut self) {
        if let Some(ref dir) = self.remote_run_dir {
            let rm = shell_join(&["rm", "-rf", dir]);
            let cmd = self
                .base_ssh_cmd()
                .args(["--", &self.host, &rm])
                .timeout(CLEANUP_TIMEOUT)
                .ignore_interrupt();
            let _ = self.runner.run(&cmd);
        }
        let mut exit_cmd = Cmd::new("ssh", &self.cwd).args([
            "-o",
            &format!("ControlPath={}", self.control_path.display()),
            "-O",
            "exit",
        ]);
        for opt in &self.ssh_options {
            exit_cmd = exit_cmd.args(["-o", opt]);
        }
        exit_cmd = exit_cmd
            .args(["--", &self.host])
            .timeout(Duration::from_secs(5))
            .ignore_interrupt();
        let _ = self.runner.run(&exit_cmd);
        let _ = fs::remove_file(&self.control_path);
    }
}

/// Short path under `/tmp` so OpenSSH's 108-byte Unix socket path limit is never exceeded.
fn control_socket_path(remote_name: &str, host: &str) -> PathBuf {
    let mut hasher = Sha256::new();
    hasher.update(remote_name.as_bytes());
    hasher.update(b"\0");
    hasher.update(host.as_bytes());
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(12);
    for b in &digest[..6] {
        let _ = write!(&mut hex, "{b:02x}");
    }
    PathBuf::from(format!("/tmp/temper-ssh-{}-{hex}.sock", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::FakeRunner;

    #[test]
    fn shell_quote_leaves_safe_tokens_unquoted_and_escapes_specials() {
        assert_eq!(shell_quote("/tmp/temper/run-1"), "/tmp/temper/run-1");
        assert_eq!(shell_quote("BM_Sum/64"), "BM_Sum/64");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a b"), "'a b'");
        assert_eq!(shell_quote("it's"), "'it'\\''s'");
        assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    }

    #[test]
    fn control_socket_path_is_well_under_unix_socket_limit() {
        let path = control_socket_path("very-long-board-name-aarch64", "user@192.168.100.200");
        assert!(path.to_string_lossy().len() < 80);
    }

    #[test]
    fn connect_stage_run_and_drop_cleanup() {
        let runner = FakeRunner::new([
            Ok(Output {
                status: Some(0),
                stderr: b"OpenSSH_9.6p1\n".to_vec(),
                ..Default::default()
            }),
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
            // prepare_run_dir mkdir
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
            // stage subdir mkdir
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
            // scp
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
            // run_bench
            Ok(Output {
                status: Some(0),
                stdout: br#"{"benchmarks":[]}"#.to_vec(),
                ..Default::default()
            }),
            // drop: rm -rf
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
            // drop: -O exit
            Ok(Output {
                status: Some(0),
                ..Default::default()
            }),
        ]);
        let cfg = RemoteConfig {
            host: "pi@192.168.1.42".into(),
            preset: None,
            toolchain_file: None,
            cmake_args: vec![],
            remote_dir: "/tmp/temper".into(),
            cpu: Some(2),
            stage_files: vec![],
            ssh_options: vec!["Port=2222".into()],
        };
        let cwd = Path::new("/tmp");
        {
            let mut session = SshSession::connect(&runner, "rpi4", &cfg, cwd).unwrap();
            let dest = session
                .stage("head", &[PathBuf::from("/build/sum_bench")])
                .unwrap();
            assert!(dest.starts_with("/tmp/temper/run-"));
            assert!(dest.ends_with("/head"));
            let json = session
                .run_bench(
                    &dest,
                    "sum_bench",
                    &BenchRunOptions {
                        repetitions: 5,
                        filter: Some("BM_Sum"),
                        cpu: Some(2),
                    },
                )
                .unwrap();
            assert_eq!(json, r#"{"benchmarks":[]}"#);
        }
        let cmds = runner.calls();
        assert_eq!(cmds.len(), 8);
        assert_eq!(cmds[0].program, "ssh");
        assert!(cmds[1].args.iter().any(|a| a == "Port=2222"));
        assert_eq!(cmds[4].program, "scp");
        assert!(cmds[5].args.last().unwrap().contains("taskset -c 2"));
        assert!(
            cmds[5]
                .args
                .last()
                .unwrap()
                .contains("--benchmark_filter=BM_Sum")
        );
        assert!(cmds[6].ignore_interrupt);
        assert!(cmds[6].args.last().unwrap().starts_with("rm -rf "));
        assert!(cmds[7].ignore_interrupt);
        assert!(cmds[7].args.iter().any(|a| a == "exit"));
    }

    #[test]
    fn run_bench_command_handles_env_and_remote_out_file() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let cfg = RemoteConfig {
            host: "pi@board".into(),
            preset: None,
            toolchain_file: None,
            cmake_args: vec![],
            remote_dir: "/tmp/temper".into(),
            cpu: None,
            stage_files: vec![],
            ssh_options: vec![],
        };
        let ok = |stdout: &str| {
            Ok(Output {
                status: Some(0),
                stdout: stdout.as_bytes().to_vec(),
                ..Default::default()
            })
        };
        let runner = FakeRunner::new([
            ok(""),
            ok(""),
            ok(r#"[{"name":"x","time_ns":10.0}]"#),
            ok(""),
        ]);
        {
            let session = SshSession::connect(&runner, "rpi4", &cfg, cwd).unwrap();
            let inv = Invocation {
                program: "/tmp/temper/head/my_bench".into(),
                args: vec!["--out".into(), "/tmp/temper/head/out.json".into()],
                env: vec![("TEMPER_REPETITIONS".into(), "3".into())],
            };
            let out = session
                .run_bench_command(
                    "/tmp/temper/head",
                    "my_bench",
                    &inv,
                    Some("/tmp/temper/head/out.json"),
                )
                .unwrap();
            assert_eq!(out, r#"[{"name":"x","time_ns":10.0}]"#);
        }
        let cmds = runner.calls();
        let bench_cmd = cmds[2].args.last().unwrap();
        assert!(bench_cmd.contains("TEMPER_REPETITIONS=3"), "{bench_cmd}");
        assert!(bench_cmd.contains(">/dev/null && cat"), "{bench_cmd}");
        assert!(bench_cmd.contains("rm -f"), "{bench_cmd}");
    }
}
