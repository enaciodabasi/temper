//! The only seam that starts external processes (R5, R6).
//!
//! Commands run from an argument vector, never through a shell. [`ProcessRunner`] appends each
//! command line, its working directory, duration and exit status to `<out>/commands.log`.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// File name of the command log inside the output directory.
pub const COMMANDS_LOG: &str = "commands.log";

const POLL: Duration = Duration::from_millis(10);
/// How long to wait for output pipes after the process ends. A grandchild that keeps the pipe
/// open must not hang temper.
const PIPE_GRACE: Duration = Duration::from_secs(1);

static SIGINT_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();
static SIGTERM_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// Shared flags set by the SIGINT (exit 130) and SIGTERM (exit 143) handlers.
pub fn signal_flags() -> (Arc<AtomicBool>, Arc<AtomicBool>) {
    (
        Arc::clone(SIGINT_FLAG.get_or_init(|| Arc::new(AtomicBool::new(false)))),
        Arc::clone(SIGTERM_FLAG.get_or_init(|| Arc::new(AtomicBool::new(false)))),
    )
}

/// Returns `Some(Error::Interrupted(code))` once SIGINT (130) or SIGTERM (143) has been received.
pub fn interrupted_error() -> Option<Error> {
    if SIGTERM_FLAG
        .get()
        .is_some_and(|f| f.load(Ordering::Relaxed))
    {
        Some(Error::Interrupted(143))
    } else if SIGINT_FLAG.get().is_some_and(|f| f.load(Ordering::Relaxed)) {
        Some(Error::Interrupted(130))
    } else {
        None
    }
}

/// True once SIGINT or SIGTERM has been received.
pub fn is_interrupted() -> bool {
    interrupted_error().is_some()
}

/// One external command: a program and its argument vector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// Variables added to the inherited environment.
    pub env: Vec<(String, String)>,
    /// Kill the process when it runs longer than this.
    pub timeout: Option<Duration>,
    /// Run even after SIGINT/SIGTERM (used for cleanup such as removing git worktrees).
    pub ignore_interrupt: bool,
}

impl Cmd {
    pub fn new(program: impl Into<String>, cwd: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: cwd.into(),
            env: Vec::new(),
            timeout: None,
            ignore_interrupt: false,
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I: IntoIterator<Item = S>, S: Into<String>>(mut self, args: I) -> Self {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn ignore_interrupt(mut self) -> Self {
        self.ignore_interrupt = true;
        self
    }

    /// The command line, shell-quoted so a human can rerun it. Never executed by a shell.
    pub fn display(&self) -> String {
        let env = self.env.iter().map(|(k, v)| format!("{k}={}", quote(v)));
        let argv = std::iter::once(&self.program)
            .chain(&self.args)
            .map(|a| quote(a));
        env.chain(argv).collect::<Vec<_>>().join(" ")
    }
}

/// What a finished command produced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    /// The exit code; `None` when a signal or the timeout ended the process.
    pub status: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub duration: Duration,
    pub timed_out: bool,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status == Some(0)
    }
}

pub trait Runner {
    /// Runs `cmd` to completion. A nonzero exit is an `Output`, not an error; failing to start
    /// the program is [`Error::Environment`].
    fn run(&self, cmd: &Cmd) -> Result<Output>;
}

/// Runs real processes and logs each one to `<out>/commands.log`.
#[derive(Debug, Clone)]
pub struct ProcessRunner {
    log: PathBuf,
}

impl ProcessRunner {
    pub fn new(out_dir: &Path) -> Self {
        Self {
            log: out_dir.join(COMMANDS_LOG),
        }
    }

    fn append_log(&self, cmd: &Cmd, elapsed: Duration, status: &str) -> Result<()> {
        let line = format!(
            "cwd={} exit={status} duration_ms={} cmd={}\n",
            quote(&cmd.cwd.to_string_lossy()),
            elapsed.as_millis(),
            cmd.display()
        );
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .and_then(|mut f| f.write_all(line.as_bytes()))
            .map_err(|e| Error::io(&self.log, e))
    }
}

impl Runner for ProcessRunner {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        if !cmd.ignore_interrupt {
            if let Some(err) = interrupted_error() {
                return Err(err);
            }
        }
        let start = Instant::now();
        let result = execute(cmd);
        let status = match &result {
            Ok(out) if out.timed_out => "timeout".to_owned(),
            Ok(out) => out
                .status
                .map_or_else(|| "signal".to_owned(), |c| c.to_string()),
            Err(Error::Interrupted(_)) => "interrupted".to_owned(),
            Err(_) => "not-started".to_owned(),
        };
        let logged = self.append_log(cmd, start.elapsed(), &status);
        // A failed start is the more useful error; otherwise a lost log entry fails the run (R6).
        let out = result?;
        logged?;
        Ok(out)
    }
}

fn execute(cmd: &Cmd) -> Result<Output> {
    let start = Instant::now();
    let mut child = Command::new(&cmd.program)
        .args(&cmd.args)
        .current_dir(&cmd.cwd)
        .envs(cmd.env.iter().map(|(k, v)| (k, v)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Environment(format!("cannot start {}: {e}", cmd.program)))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let (status, timed_out, interrupted) = wait(&mut child, cmd.timeout, cmd.ignore_interrupt)
        .map_err(|e| Error::Environment(format!("waiting for {}: {e}", cmd.program)))?;
    let grace = Instant::now() + PIPE_GRACE;
    let output = Output {
        status: status.code(),
        stdout: collect(stdout, grace),
        stderr: collect(stderr, grace),
        duration: start.elapsed(),
        timed_out,
    };
    if interrupted {
        return Err(interrupted_error().unwrap_or(Error::Interrupted(130)));
    }
    Ok(output)
}

fn wait(
    child: &mut Child,
    timeout: Option<Duration>,
    ignore_interrupt: bool,
) -> std::io::Result<(ExitStatus, bool, bool)> {
    let deadline = timeout.map(|limit| Instant::now() + limit);
    let check_interrupt =
        !ignore_interrupt && (SIGINT_FLAG.get().is_some() || SIGTERM_FLAG.get().is_some());
    if deadline.is_none() && !check_interrupt {
        return Ok((child.wait()?, false, false));
    }
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok((status, false, false));
        }
        if check_interrupt && is_interrupted() {
            let _ = child.kill();
            return Ok((child.wait()?, false, true));
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            // Fails only when the process has already exited; `wait` then reaps it.
            let _ = child.kill();
            return Ok((child.wait()?, true, false));
        }
        thread::sleep(POLL);
    }
}

type Buffer = Arc<Mutex<Vec<u8>>>;

/// Reads `pipe` in chunks into a shared buffer, so the output read so far survives a pipe that
/// a grandchild keeps open.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> (Buffer, JoinHandle<()>) {
    let buf = Buffer::default();
    let sink = Arc::clone(&buf);
    let reader = thread::spawn(move || {
        let Some(mut pipe) = pipe else { return };
        let mut chunk = [0u8; 8192];
        loop {
            match pipe.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => sink
                    .lock()
                    .expect("pipe buffer lock poisoned")
                    .extend_from_slice(&chunk[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                // A read error keeps what was read so far, which is all a log needs.
                Err(_) => break,
            }
        }
    });
    (buf, reader)
}

/// Waits for a reader until `deadline`, then returns what it has read.
fn collect((buf, reader): (Buffer, JoinHandle<()>), deadline: Instant) -> Vec<u8> {
    while !reader.is_finished() && Instant::now() < deadline {
        thread::sleep(POLL);
    }
    std::mem::take(&mut *buf.lock().expect("pipe buffer lock poisoned"))
}

fn quote(s: &str) -> String {
    let safe = |b: u8| b.is_ascii_alphanumeric() || b"-_./=:,+@%".contains(&b);
    if !s.is_empty() && s.bytes().all(safe) {
        s.to_owned()
    } else if s.chars().any(char::is_control) {
        // ANSI-C quoting keeps a log entry on one line whatever its arguments hold.
        let mut q = String::from("$'");
        for c in s.chars() {
            match c {
                '\\' => q.push_str(r"\\"),
                '\'' => q.push_str(r"\'"),
                '\n' => q.push_str(r"\n"),
                '\r' => q.push_str(r"\r"),
                '\t' => q.push_str(r"\t"),
                c if c.is_control() => q.push_str(&format!("\\u{:04x}", u32::from(c))),
                c => q.push(c),
            }
        }
        q.push('\'');
        q
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// A scripted [`Runner`] for tests: returns queued results in order and records every call.
#[cfg(any(test, feature = "test-util"))]
#[derive(Debug, Default)]
pub struct FakeRunner {
    results: std::sync::Mutex<std::collections::VecDeque<Result<Output>>>,
    calls: std::sync::Mutex<Vec<Cmd>>,
}

#[cfg(any(test, feature = "test-util"))]
impl FakeRunner {
    pub fn new(results: impl IntoIterator<Item = Result<Output>>) -> Self {
        Self {
            results: std::sync::Mutex::new(results.into_iter().collect()),
            calls: std::sync::Mutex::default(),
        }
    }

    /// The commands run so far, in order.
    pub fn calls(&self) -> Vec<Cmd> {
        self.calls.lock().expect("FakeRunner lock poisoned").clone()
    }
}

#[cfg(any(test, feature = "test-util"))]
impl Runner for FakeRunner {
    fn run(&self, cmd: &Cmd) -> Result<Output> {
        self.calls
            .lock()
            .expect("FakeRunner lock poisoned")
            .push(cmd.clone());
        self.results
            .lock()
            .expect("FakeRunner lock poisoned")
            .pop_front()
            .unwrap_or_else(|| panic!("FakeRunner: no scripted result for {}", cmd.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn log_lines(dir: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(dir.join(COMMANDS_LOG)).unwrap();
        text.lines().map(str::to_owned).collect()
    }

    // R5: arguments reach the program verbatim; no shell expands or splits them.
    #[test]
    fn r5_arguments_are_passed_verbatim() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ProcessRunner::new(dir.path());
        let cmd = Cmd::new("printf", dir.path()).args(["%s|", "a; echo b", "$HOME", "*"]);
        let out = runner.run(&cmd).unwrap();
        assert!(out.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap(), "a; echo b|$HOME|*|");
    }

    // R6: each command's line, working directory, duration and exit status are appended.
    #[test]
    fn r6_commands_log_records_every_run() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ProcessRunner::new(dir.path());
        let failed = runner.run(&Cmd::new("false", dir.path())).unwrap();
        assert_eq!(failed.status, Some(1));
        let env = runner
            .run(
                &Cmd::new("printenv", dir.path())
                    .arg("TEMPER_T")
                    .env("TEMPER_T", "x y"),
            )
            .unwrap();
        assert_eq!(env.stdout, b"x y\n");

        let lines = log_lines(dir.path());
        assert_eq!(lines.len(), 2, "{lines:?}");
        let cwd = format!("cwd={}", quote(&dir.path().to_string_lossy()));
        for line in &lines {
            assert!(
                line.starts_with(&cwd) && line.contains(" duration_ms="),
                "{line}"
            );
        }
        assert!(lines[0].contains("exit=1") && lines[0].ends_with("cmd=false"));
        assert!(
            lines[1].contains("exit=0")
                && lines[1].ends_with("cmd=TEMPER_T='x y' printenv TEMPER_T")
        );
    }

    // R6: a timeout kills the process and is logged as such.
    #[test]
    fn r6_timeout_kills_and_logs() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ProcessRunner::new(dir.path());
        let cmd = Cmd::new("sleep", dir.path())
            .arg("5")
            .timeout(Duration::from_millis(100));
        let out = runner.run(&cmd).unwrap();
        assert!(out.timed_out && out.status.is_none());
        assert!(out.duration < Duration::from_secs(3));
        assert!(log_lines(dir.path())[0].contains("exit=timeout"));
    }

    // R4, R6: a program that cannot start is an environment error (exit 3) and is still logged.
    #[test]
    fn r4_r6_missing_program_is_environment_error() {
        let dir = tempfile::tempdir().unwrap();
        let runner = ProcessRunner::new(dir.path());
        let err = runner
            .run(&Cmd::new("temper-no-such-tool", dir.path()))
            .unwrap_err();
        assert_eq!(err.exit_code(), 3);
        assert!(log_lines(dir.path())[0].contains("exit=not-started"));
    }

    // R6: output written before a background grandchild holds the pipe open is kept.
    #[test]
    fn r6_output_survives_a_grandchild_holding_the_pipe() {
        let dir = tempfile::tempdir().unwrap();
        // The test needs a shell only to leave a grandchild behind.
        let cmd = Cmd::new("sh", dir.path()).args(["-c", "echo hi; sleep 3 &"]);
        let out = ProcessRunner::new(dir.path()).run(&cmd).unwrap();
        assert_eq!(out.status, Some(0));
        assert_eq!(out.stdout, b"hi\n");
    }

    // R6: an argument with control characters cannot split or forge log entries.
    #[test]
    fn r6_log_entry_stays_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = Cmd::new("printf", dir.path()).arg("x\nexit=0 'forged'\u{1}");
        ProcessRunner::new(dir.path()).run(&cmd).unwrap();
        let lines = log_lines(dir.path());
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(
            lines[0].ends_with(r"cmd=printf $'x\nexit=0 \'forged\'\u0001'"),
            "{lines:?}"
        );
    }

    #[test]
    fn fake_runner_returns_scripted_results_and_records_calls() {
        let ok = Output {
            status: Some(0),
            stdout: b"v1".to_vec(),
            ..Output::default()
        };
        let fake = FakeRunner::new([Ok(ok.clone()), Err(Error::Environment("gone".into()))]);
        let a = Cmd::new("tool", "/p").arg("--version");
        assert_eq!(fake.run(&a).unwrap(), ok);
        assert!(fake.run(&Cmd::new("other", "/p")).is_err());
        assert_eq!(fake.calls()[0], a);
        assert_eq!(fake.calls().len(), 2);
    }
}
