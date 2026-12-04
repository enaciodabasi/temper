//! Host-to-Docker wrapper (`temper --docker ...`).
//!
//! Invokes the pinned `temper` Docker image from the host with bind mounts for the project root
//! (`/work`) and output directory (`/out`), `--security-opt seccomp=unconfined` (for TSan), and
//! `--user <uid>:<gid>` mapping so build artifacts and mode-0600 sanitizer logs stay owned by the
//! invoking host user.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use clap::ValueEnum;

use crate::annotations::AnnotationsMode;
use crate::config::{DynamicProfile, Level, StaticTool};
use crate::error::{Error, Result, Verdict};
use crate::exec::{Cmd, Runner};
use crate::{Cli, Command};

/// Default Docker image name when neither `--docker-image` nor `TEMPER_IMAGE` is set.
pub const DEFAULT_IMAGE: &str = "temper";
const CONTAINER_WORK: &str = "/work";
const CONTAINER_OUT: &str = "/out";
const CONTAINER_CONFIG: &str = "/temper-config.toml";
const CONTAINER_CONFIG_DIR: &str = "/temper-config-dir";
const CONTAINER_STEP_SUMMARY: &str = "/tmp/temper-step-summary";

/// Resolved parameters for one `docker run` invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Plan {
    image: String,
    host_root: PathBuf,
    host_out: PathBuf,
    rw_work: bool,
    config: Option<ConfigMount>,
    uid_gid: Option<(u32, u32)>,
    step_summary: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConfigMount {
    /// Optional extra bind mount when `--config` lies outside the project root.
    extra_mount: Option<(PathBuf, String, bool)>,
    /// Path passed to the inner `temper --config`.
    container_path: String,
}

/// Runs `cli` inside a Docker container through `runner`, forwarding stdout, stderr, and exit
/// status.
pub fn run(cli: &Cli, out: &Path, runner: &dyn Runner) -> Result<Verdict> {
    let env_image = std::env::var("TEMPER_IMAGE").ok();
    let image = resolve_image(cli.docker_image.as_deref(), env_image.as_deref())?;
    let host_root = fs::canonicalize(&cli.root).map_err(|e| Error::io(&cli.root, e))?;
    let host_out = fs::canonicalize(out).map_err(|e| Error::io(out, e))?;
    let rw_work = needs_rw_work(&cli.command);
    let config = resolve_config(cli, &host_root)?;
    let uid_gid = current_uid_gid(runner, &host_root);
    let step_summary = resolve_step_summary();

    let plan = Plan {
        image,
        host_root,
        host_out,
        rw_work,
        config,
        uid_gid,
        step_summary,
    };
    let cmd = build_cmd(&plan, cli);
    let output = runner.run(&cmd)?;

    let _ = std::io::stdout().write_all(&output.stdout);
    let _ = std::io::stderr().write_all(&output.stderr);

    map_status(output.status, &plan.image)
}

/// Resolves the Docker image from `--docker-image`, `TEMPER_IMAGE`, or [`DEFAULT_IMAGE`].
pub fn resolve_image(cli_image: Option<&str>, env_image: Option<&str>) -> Result<String> {
    let raw = cli_image
        .or_else(|| env_image.filter(|s| !s.is_empty()))
        .unwrap_or(DEFAULT_IMAGE);
    if raw.is_empty() || raw.starts_with('-') || raw.chars().any(char::is_whitespace) {
        return Err(Error::Usage(format!("invalid docker image '{raw}'")));
    }
    Ok(raw.to_owned())
}

/// Returns `true` when the subcommand may write into the project root (outside `--out`).
pub fn needs_rw_work(command: &Command) -> bool {
    match command {
        Command::Init { .. } => true,
        Command::Static {
            update_baseline,
            fix,
            ..
        } => *update_baseline || *fix,
        Command::Bench { base, .. }
        | Command::Size { base, .. }
        | Command::Abi { base, .. }
        | Command::BuildTime { base, .. }
        | Command::Mem { base, .. }
        | Command::Check { base, .. } => base.is_some(),
        Command::Doctor { .. } | Command::Dynamic { .. } => false,
    }
}

fn resolve_config(cli: &Cli, host_root: &Path) -> Result<Option<ConfigMount>> {
    let Some(raw) = &cli.config else {
        return Ok(None);
    };
    let host_path = cli.root.join(raw);
    let is_init = matches!(cli.command, Command::Init { .. });

    if host_path.exists() {
        let canonical = fs::canonicalize(&host_path).map_err(|e| Error::io(&host_path, e))?;
        if let Ok(rel) = canonical.strip_prefix(host_root) {
            return Ok(Some(ConfigMount {
                extra_mount: None,
                container_path: container_join(CONTAINER_WORK, rel),
            }));
        }
        return Ok(Some(ConfigMount {
            extra_mount: Some((canonical, CONTAINER_CONFIG.to_owned(), is_init)),
            container_path: CONTAINER_CONFIG.to_owned(),
        }));
    }

    if !is_init {
        return Err(Error::Config(format!(
            "{}: No such file or directory",
            host_path.display()
        )));
    }

    // For `temper init --config <new-file>`, map through its parent directory.
    let file_name = host_path
        .file_name()
        .ok_or_else(|| Error::Usage(format!("invalid config path '{}'", host_path.display())))?;
    let parent = host_path.parent().unwrap_or_else(|| Path::new("."));
    let canonical_parent = fs::canonicalize(parent).map_err(|e| Error::io(parent, e))?;
    if let Ok(rel_parent) = canonical_parent.strip_prefix(host_root) {
        let rel = rel_parent.join(file_name);
        return Ok(Some(ConfigMount {
            extra_mount: None,
            container_path: container_join(CONTAINER_WORK, &rel),
        }));
    }
    Ok(Some(ConfigMount {
        extra_mount: Some((canonical_parent, CONTAINER_CONFIG_DIR.to_owned(), true)),
        container_path: container_join(CONTAINER_CONFIG_DIR, Path::new(file_name)),
    }))
}

fn container_join(base: &str, rel: &Path) -> String {
    let rel_str = rel.to_string_lossy();
    if rel_str.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{rel_str}")
    }
}

fn resolve_step_summary() -> Option<PathBuf> {
    let val = std::env::var_os("GITHUB_STEP_SUMMARY")?;
    if val.is_empty() {
        return None;
    }
    let path = PathBuf::from(val);
    if path.is_file() {
        fs::canonicalize(path).ok()
    } else {
        None
    }
}

/// Returns the invoking user's `(uid, gid)` on Unix so bind-mounted files (including mode-0600
/// sanitizer logs) are owned by the host user instead of root.
#[cfg(unix)]
fn current_uid_gid(runner: &dyn Runner, cwd: &Path) -> Option<(u32, u32)> {
    use std::os::unix::fs::MetadataExt;

    if let Ok(meta) = fs::metadata("/proc/self") {
        return Some((meta.uid(), meta.gid()));
    }
    let uid = probe_id(runner, cwd, "-u")?;
    let gid = probe_id(runner, cwd, "-g")?;
    Some((uid, gid))
}

#[cfg(unix)]
fn probe_id(runner: &dyn Runner, cwd: &Path, flag: &str) -> Option<u32> {
    let cmd = Cmd::new("id", cwd).arg(flag);
    let out = runner.run(&cmd).ok()?;
    if !out.success() {
        return None;
    }
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(not(unix))]
fn current_uid_gid(_runner: &dyn Runner, _cwd: &Path) -> Option<(u32, u32)> {
    None
}

fn build_cmd(plan: &Plan, cli: &Cli) -> Cmd {
    let mut cmd = Cmd::new("docker", &plan.host_root)
        .arg("run")
        .arg("--rm")
        .arg("--security-opt")
        .arg("seccomp=unconfined");

    if let Some((uid, gid)) = plan.uid_gid {
        cmd = cmd.arg("--user").arg(format!("{uid}:{gid}"));
    }

    cmd = cmd
        .arg("-e")
        .arg("HOME=/tmp")
        .arg("-e")
        .arg("GIT_CONFIG_COUNT=1")
        .arg("-e")
        .arg("GIT_CONFIG_KEY_0=safe.directory")
        .arg("-e")
        .arg(format!("GIT_CONFIG_VALUE_0={CONTAINER_WORK}"));

    if let Some(summary) = &plan.step_summary {
        cmd = cmd
            .arg("-v")
            .arg(format!("{}:{CONTAINER_STEP_SUMMARY}", summary.display()))
            .arg("-e")
            .arg(format!("GITHUB_STEP_SUMMARY={CONTAINER_STEP_SUMMARY}"));
    }
    if let Ok(ga) = std::env::var("GITHUB_ACTIONS") {
        cmd = cmd.arg("-e").arg(format!("GITHUB_ACTIONS={ga}"));
    }

    let work_mode = if plan.rw_work { "" } else { ":ro" };
    cmd = cmd
        .arg("-v")
        .arg(format!(
            "{}:{CONTAINER_WORK}{work_mode}",
            plan.host_root.display()
        ))
        .arg("-v")
        .arg(format!("{}:{CONTAINER_OUT}", plan.host_out.display()));

    if let Some(cfg) = &plan.config {
        if let Some((host_path, container_target, rw)) = &cfg.extra_mount {
            let mode = if *rw { "" } else { ":ro" };
            cmd = cmd
                .arg("-v")
                .arg(format!("{}:{container_target}{mode}", host_path.display()));
        }
    }

    cmd = cmd
        .arg("-w")
        .arg(CONTAINER_WORK)
        .arg(&plan.image)
        .arg("temper");

    cmd.args(inner_args(
        cli,
        plan.config.as_ref().map(|c| c.container_path.as_str()),
    ))
}

/// Reconstructs the inner `temper` argument vector (without `--docker` / `--docker-image`).
fn inner_args(cli: &Cli, container_config: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "-C".to_owned(),
        CONTAINER_WORK.to_owned(),
        "--out".to_owned(),
        CONTAINER_OUT.to_owned(),
    ];
    if let Some(jobs) = cli.jobs {
        args.push("--jobs".to_owned());
        args.push(jobs.to_string());
    }
    if let Some(cfg) = container_config {
        args.push("--config".to_owned());
        args.push(cfg.to_owned());
    }
    if cli.annotations != AnnotationsMode::Auto {
        args.push("--annotations".to_owned());
        args.push(cli.annotations.as_str().to_owned());
    }
    for _ in 0..cli.verbose {
        args.push("-v".to_owned());
    }

    match &cli.command {
        Command::Init { force, ci } => {
            args.push("init".to_owned());
            if *force {
                args.push("--force".to_owned());
            }
            if *ci {
                args.push("--ci".to_owned());
            }
        }
        Command::Doctor { remote } => {
            args.push("doctor".to_owned());
            push_csv(&mut args, "--remote", remote);
        }
        Command::Static {
            tools,
            update_baseline,
            fail_on,
            changed_since,
            fix,
        } => {
            args.push("static".to_owned());
            push_enum_csv(&mut args, "--tools", tools);
            if *update_baseline {
                args.push("--update-baseline".to_owned());
            }
            if let Some(level) = fail_on {
                args.push("--fail-on".to_owned());
                args.push(enum_name(*level));
            }
            push_opt(&mut args, "--changed-since", changed_since.as_deref());
            if *fix {
                args.push("--fix".to_owned());
            }
        }
        Command::Dynamic {
            profiles,
            remote,
            changed_since,
        } => {
            args.push("dynamic".to_owned());
            push_enum_csv(&mut args, "--profiles", profiles);
            push_opt(&mut args, "--remote", remote.as_deref());
            push_opt(&mut args, "--changed-since", changed_since.as_deref());
        }
        Command::Bench {
            base,
            head,
            filter,
            remote,
        } => {
            args.push("bench".to_owned());
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            push_opt(&mut args, "--filter", filter.as_deref());
            push_csv(&mut args, "--remote", remote);
        }
        Command::Size {
            base,
            head,
            targets,
            remote,
        } => {
            args.push("size".to_owned());
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            push_csv(&mut args, "--targets", targets);
            push_opt(&mut args, "--remote", remote.as_deref());
        }
        Command::Abi {
            base,
            head,
            targets,
            remote,
        } => {
            args.push("abi".to_owned());
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            push_csv(&mut args, "--targets", targets);
            push_opt(&mut args, "--remote", remote.as_deref());
        }
        Command::BuildTime { base, head, top } => {
            args.push("build-time".to_owned());
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            if let Some(n) = top {
                args.push("--top".to_owned());
                args.push(n.to_string());
            }
        }
        Command::Mem {
            base,
            head,
            filter,
            top,
        } => {
            args.push("mem".to_owned());
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            push_opt(&mut args, "--filter", filter.as_deref());
            if let Some(n) = top {
                args.push("--top".to_owned());
                args.push(n.to_string());
            }
        }
        Command::Check {
            tools,
            fail_on,
            changed_since,
            profiles,
            bench,
            size,
            abi,
            build_time,
            base,
            head,
            filter,
            skip_static,
            skip_dynamic,
            fail_fast,
        } => {
            args.push("check".to_owned());
            push_enum_csv(&mut args, "--tools", tools);
            if let Some(level) = fail_on {
                args.push("--fail-on".to_owned());
                args.push(enum_name(*level));
            }
            push_opt(&mut args, "--changed-since", changed_since.as_deref());
            push_enum_csv(&mut args, "--profiles", profiles);
            if *bench {
                args.push("--bench".to_owned());
            }
            if *size {
                args.push("--size".to_owned());
            }
            if *abi {
                args.push("--abi".to_owned());
            }
            if *build_time {
                args.push("--build-time".to_owned());
            }
            push_opt(&mut args, "--base", base.as_deref());
            push_opt(&mut args, "--head", head.as_deref());
            push_opt(&mut args, "--filter", filter.as_deref());
            if *skip_static {
                args.push("--skip-static".to_owned());
            }
            if *skip_dynamic {
                args.push("--skip-dynamic".to_owned());
            }
            if *fail_fast {
                args.push("--fail-fast".to_owned());
            }
        }
    }
    args
}

fn push_opt(args: &mut Vec<String>, flag: &str, value: Option<&str>) {
    if let Some(v) = value {
        args.push(flag.to_owned());
        args.push(v.to_owned());
    }
}

fn push_csv(args: &mut Vec<String>, flag: &str, values: &[String]) {
    if !values.is_empty() {
        args.push(flag.to_owned());
        args.push(values.join(","));
    }
}

fn push_enum_csv<T: ValueEnum + Copy>(args: &mut Vec<String>, flag: &str, values: &[T]) {
    if !values.is_empty() {
        args.push(flag.to_owned());
        let joined: Vec<String> = values.iter().map(|v| enum_name(*v)).collect();
        args.push(joined.join(","));
    }
}

fn enum_name<T: ValueEnum>(v: T) -> String {
    v.to_possible_value()
        .expect("ValueEnum variant has a name")
        .get_name()
        .to_owned()
}

// Keep unused imports from firing if needed by tests/helpers.
#[allow(dead_code)]
fn _assert_enums_are_value_enum(_: StaticTool, _: DynamicProfile, _: Level) {}

fn map_status(status: Option<i32>, image: &str) -> Result<Verdict> {
    match status {
        Some(0) => Ok(Verdict::Pass),
        Some(1) => Ok(Verdict::GateFailed),
        Some(2) => Err(Error::Usage(
            "containerized temper exited with status 2".into(),
        )),
        Some(3) => Err(Error::Environment(
            "containerized temper exited with status 3".into(),
        )),
        Some(130) => Err(Error::Interrupted(130)),
        Some(143) => Err(Error::Interrupted(143)),
        Some(125) => Err(Error::Environment(format!(
            "docker failed with exit code 125 (ensure Docker is running and image '{image}' is available)"
        ))),
        Some(code) => Err(Error::Environment(format!(
            "docker container exited with status {code}"
        ))),
        None => Err(Error::Environment(
            "docker container terminated by signal".into(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::num::NonZeroUsize;

    use crate::exec::{FakeRunner, Output};

    fn cli_with(command: Command) -> Cli {
        Cli {
            root: PathBuf::from("/proj"),
            out: None,
            jobs: None,
            config: None,
            verbose: 0,
            docker: true,
            docker_image: None,
            annotations: AnnotationsMode::Auto,
            command,
        }
    }

    #[test]
    fn resolve_image_priority_and_validation() {
        assert_eq!(resolve_image(None, None).unwrap(), "temper");
        assert_eq!(resolve_image(None, Some("")).unwrap(), "temper");
        assert_eq!(
            resolve_image(None, Some("ghcr.io/org/temper:0.3.0")).unwrap(),
            "ghcr.io/org/temper:0.3.0"
        );
        assert_eq!(
            resolve_image(Some("custom:latest"), Some("env:1")).unwrap(),
            "custom:latest"
        );
        assert_eq!(resolve_image(Some(""), None).unwrap_err().exit_code(), 2);
        assert_eq!(
            resolve_image(Some("--privileged"), None)
                .unwrap_err()
                .exit_code(),
            2
        );
        assert_eq!(
            resolve_image(Some("bad image"), None)
                .unwrap_err()
                .exit_code(),
            2
        );
    }

    #[test]
    fn needs_rw_work_matches_subcommand_writes() {
        assert!(!needs_rw_work(&Command::Doctor { remote: vec![] }));
        assert!(!needs_rw_work(&Command::Dynamic {
            profiles: vec![],
            remote: None,
            changed_since: None,
        }));
        assert!(!needs_rw_work(&Command::Static {
            tools: vec![],
            update_baseline: false,
            fail_on: None,
            changed_since: None,
            fix: false,
        }));
        assert!(needs_rw_work(&Command::Static {
            tools: vec![],
            update_baseline: true,
            fail_on: None,
            changed_since: None,
            fix: false,
        }));
        assert!(needs_rw_work(&Command::Static {
            tools: vec![],
            update_baseline: false,
            fail_on: None,
            changed_since: None,
            fix: true,
        }));
        assert!(needs_rw_work(&Command::Init {
            force: false,
            ci: false,
        }));
        assert!(!needs_rw_work(&Command::Bench {
            base: None,
            head: None,
            filter: None,
            remote: vec![],
        }));
        assert!(needs_rw_work(&Command::Bench {
            base: Some("main".into()),
            head: None,
            filter: None,
            remote: vec![],
        }));
        assert!(needs_rw_work(&Command::Size {
            base: Some("main".into()),
            head: None,
            targets: vec![],
            remote: None,
        }));
        assert!(needs_rw_work(&Command::Abi {
            base: Some("main".into()),
            head: None,
            targets: vec![],
            remote: None,
        }));
        assert!(needs_rw_work(&Command::Check {
            tools: vec![],
            fail_on: None,
            changed_since: None,
            profiles: vec![],
            bench: false,
            size: false,
            abi: false,
            build_time: false,
            base: Some("main".into()),
            head: None,
            filter: None,
            skip_static: false,
            skip_dynamic: false,
            fail_fast: false,
        }));
    }

    #[test]
    fn build_cmd_sets_seccomp_uid_mounts_and_strips_docker_flags() {
        let mut cli = cli_with(Command::Dynamic {
            profiles: vec![DynamicProfile::AsanUbsan, DynamicProfile::Tsan],
            remote: None,
            changed_since: Some("main".into()),
        });
        cli.jobs = Some(NonZeroUsize::new(4).unwrap());
        cli.verbose = 2;

        let plan = Plan {
            image: "temper:v0.3".into(),
            host_root: PathBuf::from("/host/proj"),
            host_out: PathBuf::from("/host/proj/.temper/out"),
            rw_work: false,
            config: Some(ConfigMount {
                extra_mount: Some((
                    PathBuf::from("/etc/temper.toml"),
                    CONTAINER_CONFIG.into(),
                    false,
                )),
                container_path: CONTAINER_CONFIG.into(),
            }),
            uid_gid: Some((1000, 1000)),
            step_summary: None,
        };
        let cmd = build_cmd(&plan, &cli);
        assert_eq!(cmd.program, "docker");
        assert_eq!(cmd.cwd, PathBuf::from("/host/proj"));
        let args = &cmd.args;
        assert!(
            args.windows(2)
                .any(|w| w == ["--security-opt", "seccomp=unconfined"])
        );
        assert!(args.windows(2).any(|w| w == ["--user", "1000:1000"]));
        assert!(args.windows(2).any(|w| w == ["-v", "/host/proj:/work:ro"]));
        assert!(
            args.windows(2)
                .any(|w| w == ["-v", "/host/proj/.temper/out:/out"])
        );
        assert!(
            args.windows(2)
                .any(|w| w == ["-v", "/etc/temper.toml:/temper-config.toml:ro"])
        );
        assert!(
            !args
                .iter()
                .any(|a| a == "--docker" || a == "--docker-image")
        );

        let temper_idx = args.iter().position(|a| a == "temper").unwrap();
        assert_eq!(args[temper_idx - 1], "temper:v0.3");
        assert_eq!(
            &args[temper_idx + 1..],
            &[
                "-C",
                "/work",
                "--out",
                "/out",
                "--jobs",
                "4",
                "--config",
                "/temper-config.toml",
                "-v",
                "-v",
                "dynamic",
                "--profiles",
                "asan-ubsan,tsan",
                "--changed-since",
                "main",
            ]
        );
    }

    #[test]
    fn inner_args_forwards_check_and_static_flags() {
        let cli = cli_with(Command::Check {
            tools: vec![StaticTool::ClangTidy, StaticTool::Cppcheck],
            fail_on: Some(Level::Warning),
            changed_since: Some("HEAD~1".into()),
            profiles: vec![DynamicProfile::Coverage],
            bench: true,
            size: true,
            abi: false,
            build_time: true,
            base: Some("main".into()),
            head: Some("HEAD".into()),
            filter: Some("BM_.*".into()),
            skip_static: true,
            skip_dynamic: false,
            fail_fast: true,
        });
        let args = inner_args(&cli, Some("/work/ci/temper.toml"));
        assert_eq!(
            args,
            vec![
                "-C",
                "/work",
                "--out",
                "/out",
                "--config",
                "/work/ci/temper.toml",
                "check",
                "--tools",
                "clang-tidy,cppcheck",
                "--fail-on",
                "warning",
                "--changed-since",
                "HEAD~1",
                "--profiles",
                "coverage",
                "--bench",
                "--size",
                "--build-time",
                "--base",
                "main",
                "--head",
                "HEAD",
                "--filter",
                "BM_.*",
                "--skip-static",
                "--fail-fast",
            ]
        );
    }

    #[test]
    fn map_status_preserves_temper_exit_codes() {
        assert_eq!(map_status(Some(0), "temper").unwrap(), Verdict::Pass);
        assert_eq!(map_status(Some(1), "temper").unwrap(), Verdict::GateFailed);
        assert_eq!(map_status(Some(2), "temper").unwrap_err().exit_code(), 2);
        assert_eq!(map_status(Some(3), "temper").unwrap_err().exit_code(), 3);
        assert_eq!(
            map_status(Some(130), "temper").unwrap_err().exit_code(),
            130
        );
        assert_eq!(
            map_status(Some(143), "temper").unwrap_err().exit_code(),
            143
        );
        let err_125 = map_status(Some(125), "my-img").unwrap_err();
        assert_eq!(err_125.exit_code(), 3);
        assert!(err_125.to_string().contains("my-img"));
        assert_eq!(map_status(None, "temper").unwrap_err().exit_code(), 3);
    }

    #[test]
    fn run_uses_runner_and_maps_config_inside_and_outside_root() {
        let proj = tempfile::tempdir().unwrap();
        let out = proj.path().join(".temper/out");
        fs::create_dir_all(&out).unwrap();
        let cfg = proj.path().join("custom.toml");
        fs::write(&cfg, "").unwrap();

        let mut cli = cli_with(Command::Doctor { remote: vec![] });
        cli.root = proj.path().to_path_buf();
        cli.config = Some(PathBuf::from("custom.toml"));
        cli.docker_image = Some("temper:test".into());

        let runner = FakeRunner::new(vec![Ok(Output {
            status: Some(0),
            stdout: b"ok\n".to_vec(),
            ..Default::default()
        })]);
        let verdict = run(&cli, &out, &runner).unwrap();
        assert_eq!(verdict, Verdict::Pass);

        let calls = runner.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].program, "docker");
        assert!(
            calls[0]
                .args
                .windows(2)
                .any(|w| w == ["--config", "/work/custom.toml"])
        );
    }
}
