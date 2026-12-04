//! Black-box integration tests for `temper --docker` using a fake `docker` binary on `PATH`.

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// Writes a fake `docker` executable that records its arguments (one per line) to
/// `$FAKE_DOCKER_ARGS`, emits `$FAKE_DOCKER_STDOUT` / `$FAKE_DOCKER_STDERR`, and exits with
/// `$FAKE_DOCKER_EXIT` (default 0).
fn install_fake_docker(bin_dir: &Path) {
    let script = r#"#!/bin/sh
if [ -n "$FAKE_DOCKER_ARGS" ]; then
    : > "$FAKE_DOCKER_ARGS"
    for arg in "$@"; do
        printf '%s\n' "$arg" >> "$FAKE_DOCKER_ARGS"
    done
fi
if [ -n "$FAKE_DOCKER_STDOUT" ]; then
    printf '%s\n' "$FAKE_DOCKER_STDOUT"
fi
if [ -n "$FAKE_DOCKER_STDERR" ]; then
    printf '%s\n' "$FAKE_DOCKER_STDERR" >&2
fi
exit "${FAKE_DOCKER_EXIT:-0}"
"#;
    let path = bin_dir.join("docker");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn run_temper(
    bin_dir: &Path,
    root: &Path,
    args: &[&str],
    envs: &[(&str, &str)],
    args_file: &Path,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_temper"));
    cmd.env("PATH", bin_dir)
        .env_remove("TEMPER_IMAGE")
        .env_remove("GITHUB_STEP_SUMMARY")
        .env("FAKE_DOCKER_ARGS", args_file)
        .arg("-C")
        .arg(root)
        .args(args);
    for (k, v) in envs {
        cmd.env(k, v);
    }
    cmd.output().expect("failed to start temper")
}

fn read_args(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .expect("fake docker did not write args file")
        .lines()
        .map(ToOwned::to_owned)
        .collect()
}

fn has_pair(args: &[String], a: &str, b: &str) -> bool {
    args.windows(2).any(|w| w[0] == a && w[1] == b)
}

#[test]
fn docker_doctor_mounts_ro_work_out_seccomp_uid_and_forwards_stdout() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let args_file = bin.path().join("args.txt");

    let out = run_temper(
        bin.path(),
        proj.path(),
        &["--docker", "doctor"],
        &[("FAKE_DOCKER_STDOUT", "doctor report ok")],
        &args_file,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        "doctor report ok"
    );

    let args = read_args(&args_file);
    let canon_proj = fs::canonicalize(proj.path()).unwrap();
    let canon_out = fs::canonicalize(proj.path().join(".temper/out")).unwrap();
    assert!(has_pair(&args, "run", "--rm"));
    assert!(has_pair(&args, "--security-opt", "seccomp=unconfined"));

    if let Ok(meta) = fs::metadata("/proc/self") {
        let expected_user = format!("{}:{}", meta.uid(), meta.gid());
        assert!(has_pair(&args, "--user", &expected_user));
    }

    assert!(has_pair(
        &args,
        "-v",
        &format!("{}:/work:ro", canon_proj.display())
    ));
    assert!(has_pair(
        &args,
        "-v",
        &format!("{}:/out", canon_out.display())
    ));
    assert!(has_pair(&args, "-w", "/work"));
    assert!(
        !args
            .iter()
            .any(|a| a == "--docker" || a == "--docker-image")
    );

    let tail_start = args.iter().position(|a| a == "temper").unwrap();
    assert_eq!(
        &args[tail_start..],
        &["temper", "temper", "-C", "/work", "--out", "/out", "doctor"]
    );

    // Output directory was prepared on the host with .gitignore and commands.log.
    assert_eq!(
        fs::read_to_string(proj.path().join(".temper/out/.gitignore"))
            .unwrap()
            .trim(),
        "*"
    );
    let log = fs::read_to_string(proj.path().join(".temper/out/commands.log")).unwrap();
    assert!(log.contains("docker run --rm"));
}

#[test]
fn docker_rw_mounts_for_mutating_subcommands() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let canon_proj = fs::canonicalize(proj.path()).unwrap();
    let expected_rw = format!("{}:/work", canon_proj.display());

    for cli_args in [
        vec!["--docker", "init", "--ci"],
        vec!["--docker", "static", "--fix"],
        vec!["--docker", "static", "--update-baseline"],
        vec!["--docker", "bench", "--base", "main"],
    ] {
        let args_file = bin.path().join("args.txt");
        let out = run_temper(bin.path(), proj.path(), &cli_args, &[], &args_file);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{cli_args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let args = read_args(&args_file);
        assert!(
            has_pair(&args, "-v", &expected_rw),
            "{cli_args:?} expected rw mount {expected_rw}, got {args:?}"
        );
    }
}

#[test]
fn docker_image_flag_and_env_override() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let args_file = bin.path().join("args.txt");

    // TEMPER_IMAGE env override.
    let out = run_temper(
        bin.path(),
        proj.path(),
        &["--docker", "doctor"],
        &[("TEMPER_IMAGE", "ghcr.io/example/temper:0.3.0")],
        &args_file,
    );
    assert_eq!(out.status.code(), Some(0));
    let args = read_args(&args_file);
    assert!(has_pair(&args, "ghcr.io/example/temper:0.3.0", "temper"));

    // --docker-image implies --docker and takes precedence over TEMPER_IMAGE.
    let out = run_temper(
        bin.path(),
        proj.path(),
        &["--docker-image", "custom/temper:dev", "doctor"],
        &[("TEMPER_IMAGE", "ghcr.io/example/temper:0.3.0")],
        &args_file,
    );
    assert_eq!(out.status.code(), Some(0));
    let args = read_args(&args_file);
    assert!(has_pair(&args, "custom/temper:dev", "temper"));
}

#[test]
fn docker_external_config_and_custom_out_leave_project_untouched() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let custom_out = elsewhere.path().join("my-out");
    let ext_cfg = elsewhere.path().join("shared.toml");
    fs::write(&ext_cfg, "").unwrap();
    let args_file = bin.path().join("args.txt");

    let out = run_temper(
        bin.path(),
        proj.path(),
        &[
            "--docker",
            "--out",
            custom_out.to_str().unwrap(),
            "--config",
            ext_cfg.to_str().unwrap(),
            "static",
            "--tools",
            "clang-tidy,cppcheck",
        ],
        &[],
        &args_file,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    // Project directory has no `.temper/` created when `--out` points elsewhere.
    assert!(!proj.path().join(".temper").exists());

    let args = read_args(&args_file);
    let canon_cfg = fs::canonicalize(&ext_cfg).unwrap();
    assert!(has_pair(
        &args,
        "-v",
        &format!("{}:/temper-config.toml:ro", canon_cfg.display())
    ));
    assert!(has_pair(&args, "--config", "/temper-config.toml"));
    assert!(has_pair(&args, "--tools", "clang-tidy,cppcheck"));
}

#[test]
fn docker_forwards_exit_codes_and_handles_docker_errors() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let args_file = bin.path().join("args.txt");

    for (docker_exit, expected_exit) in [(1, 1), (2, 2), (3, 3), (125, 3)] {
        let code_str = docker_exit.to_string();
        let out = run_temper(
            bin.path(),
            proj.path(),
            &["--docker", "static"],
            &[
                ("FAKE_DOCKER_EXIT", &code_str),
                ("FAKE_DOCKER_STDERR", "inner error"),
            ],
            &args_file,
        );
        assert_eq!(
            out.status.code(),
            Some(expected_exit),
            "docker_exit={docker_exit}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("inner error"));
        if docker_exit == 125 {
            assert!(stderr.contains("image 'temper'"));
        }
    }

    // Missing docker binary on PATH -> exit 3.
    let empty_bin = tempfile::tempdir().unwrap();
    let out = run_temper(
        empty_bin.path(),
        proj.path(),
        &["--docker", "doctor"],
        &[],
        &args_file,
    );
    assert_eq!(out.status.code(), Some(3));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot start docker"),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn docker_forwards_github_step_summary() {
    let bin = tempfile::tempdir().unwrap();
    install_fake_docker(bin.path());
    let proj = tempfile::tempdir().unwrap();
    let summary = bin.path().join("step_summary.md");
    fs::write(&summary, "").unwrap();
    let args_file = bin.path().join("args.txt");

    let out = run_temper(
        bin.path(),
        proj.path(),
        &["--docker", "doctor"],
        &[("GITHUB_STEP_SUMMARY", summary.to_str().unwrap())],
        &args_file,
    );
    assert_eq!(out.status.code(), Some(0));

    let args = read_args(&args_file);
    let canon_summary: PathBuf = fs::canonicalize(&summary).unwrap();
    assert!(has_pair(
        &args,
        "-v",
        &format!("{}:/tmp/temper-step-summary", canon_summary.display())
    ));
    assert!(has_pair(
        &args,
        "-e",
        "GITHUB_STEP_SUMMARY=/tmp/temper-step-summary"
    ));
}
