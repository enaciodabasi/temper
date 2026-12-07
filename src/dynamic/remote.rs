//! Remote SSH execution for `temper dynamic --remote <NAME>`.
//!
//! Discovers test cases locally via `ctest --show-only=json-v1`, stages cross-compiled test
//! binaries, in-tree shared libraries, suppression files, and optional `stage_files` onto the
//! board, runs each test over multiplexed SSH, and pulls sanitizer logs / Valgrind XML /
//! coverage artifacts (`.profraw`, `.gcda`) back for local parsing, SARIF, and gating.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::bench::discover;
use crate::config::{DynamicConfig, DynamicProfile, RemoteConfig};
use crate::dynamic::ctest::{self, FailedTest};
use crate::dynamic::sanitizer_log::Report;
use crate::dynamic::valgrind::{self, TestCase};
use crate::error::{Error, Result};
use crate::exec::{self, Cmd, Runner};
use crate::remote::{SshSession, shell_join};
use crate::toolchain::Family;

/// Result of running one dynamic profile's tests on a remote board.
pub struct RemoteRunOutcome {
    pub failed: Vec<FailedTest>,
    pub executables: BTreeMap<String, PathBuf>,
    /// Extra sanitizer or Valgrind reports parsed from pulled XML (non-empty for Valgrind).
    pub xml_reports: Vec<(String, Report)>,
}

/// Discovers CTest cases locally, stages artifacts onto `session`, executes tests on the board,
/// and pulls logs/coverage artifacts back to `log_dir` / `build`.
#[allow(clippy::too_many_arguments)]
pub fn run_profile(
    runner: &dyn Runner,
    session: &mut SshSession<'_>,
    remote_name: &str,
    remote_cfg: &RemoteConfig,
    project_root: &Path,
    build: &Path,
    log_dir: &Path,
    profile: DynamicProfile,
    family: Option<Family>,
    cfg: &DynamicConfig,
    suppressions: &BTreeMap<&'static str, PathBuf>,
    valgrind_supp: Option<&Path>,
) -> Result<Option<RemoteRunOutcome>> {
    let profile_name = crate::dynamic::build_profile(profile).name();
    let tests = if !cfg.target.is_empty() {
        crate::dynamic::targets::resolve_test_cases(build, &cfg.target)?
    } else {
        let show = Cmd::new("ctest", log_dir).args([
            "--test-dir".into(),
            build.to_string_lossy().into_owned(),
            "--show-only=json-v1".into(),
        ]);
        let show_out = runner.run(&show)?;
        let stdout = String::from_utf8_lossy(&show_out.stdout);
        let Some(tests) = valgrind::parse_ctest_json(&stdout, build) else {
            // Fake ctest in it_doctor produces no JSON.
            return Ok(None);
        };
        if tests.is_empty() {
            return Err(Error::Environment(format!(
                "CTest found no tests in {} for the {profile_name} profile; temper dynamic needs tests added with add_test()",
                build.display()
            )));
        }
        tests
    };

    // Collect local executables to stage and map test name -> local executable path.
    let mut executables = BTreeMap::new();
    let mut staged_bins: BTreeMap<PathBuf, String> = BTreeMap::new();
    let mut to_stage: Vec<PathBuf> = Vec::new();
    let mut seen_paths: BTreeSet<PathBuf> = BTreeSet::new();

    for tc in &tests {
        let exe_path = PathBuf::from(&tc.command[0]);
        executables.insert(tc.name.clone(), exe_path.clone());
        if exe_path.starts_with(build) && exe_path.is_file() {
            let basename = exe_path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| tc.name.clone());
            staged_bins.insert(exe_path.clone(), basename);
            if seen_paths.insert(exe_path.clone()) {
                to_stage.push(exe_path);
            }
        }
    }

    // Stage in-tree shared libraries discovered via File API.
    for lib in discover::shared_libraries(build)? {
        if seen_paths.insert(lib.clone()) {
            to_stage.push(lib);
        }
    }

    // Stage extra runtime fixtures configured on the remote.
    for extra in &remote_cfg.stage_files {
        let resolved = if extra.is_absolute() {
            extra.clone()
        } else {
            project_root.join(extra)
        };
        if !resolved.exists() {
            return Err(Error::Environment(format!(
                "remote '{remote_name}': stage_files entry {} not found",
                resolved.display()
            )));
        }
        if seen_paths.insert(resolved.clone()) {
            to_stage.push(resolved);
        }
    }

    // Stage suppression files and record their remote paths.
    let mut supp_basenames: BTreeMap<&'static str, String> = BTreeMap::new();
    for (&var, path) in suppressions {
        let base = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| format!("{var}.supp"));
        supp_basenames.insert(var, base);
        if seen_paths.insert(path.clone()) {
            to_stage.push(path.clone());
        }
    }
    let vg_supp_base = valgrind_supp.map(|p| {
        let base = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "valgrind.supp".to_owned());
        if seen_paths.insert(p.to_path_buf()) {
            to_stage.push(p.to_path_buf());
        }
        base
    });

    let remote_dir = session.stage(profile_name, &to_stage)?;
    let remote_logs = format!("{remote_dir}/logs");
    let remote_profraw = format!("{remote_dir}/profraw");
    let remote_gcda = format!("{remote_dir}/gcda");

    let mut mkdirs = vec!["mkdir", "-p", &remote_logs];
    if profile == DynamicProfile::Coverage && family == Some(Family::Clang) {
        mkdirs.push(&remote_profraw);
    }
    if profile == DynamicProfile::Coverage && family == Some(Family::Gcc) {
        mkdirs.push(&remote_gcda);
    }
    let mk = session.exec(&shell_join(&mkdirs))?;
    if !mk.success() {
        return Err(Error::Environment(format!(
            "cannot create remote log directories on {}: {}",
            session.host(),
            crate::analyzers::failure(&mk)
        )));
    }

    let remote_supps: BTreeMap<&'static str, String> = supp_basenames
        .into_iter()
        .map(|(k, base)| (k, format!("{remote_dir}/{base}")))
        .collect();
    let is_sanitize = matches!(
        profile,
        DynamicProfile::AsanUbsan | DynamicProfile::Tsan | DynamicProfile::Msan
    );
    let base_env = if is_sanitize {
        ctest::sanitizer_env(&remote_logs, &remote_supps)
    } else {
        Vec::new()
    };

    let timeout = Duration::from_secs(u64::from(cfg.test_timeout_s.get()));
    let mut failed = Vec::new();
    let mut vg_xml_files: Vec<(String, String)> = Vec::new();

    for (idx, tc) in tests.iter().enumerate() {
        if let Some(err) = exec::interrupted_error() {
            return Err(err);
        }
        let staged_argv = rewrite_command(tc, &staged_bins, &remote_dir);
        let mut env = base_env.clone();
        env.extend(tc.env.iter().cloned());
        if profile == DynamicProfile::Coverage {
            match family {
                Some(Family::Clang) => {
                    env.push((
                        "LLVM_PROFILE_FILE".into(),
                        format!("{remote_profraw}/%p-%m.profraw"),
                    ));
                }
                Some(Family::Gcc) => {
                    env.push(("GCOV_PREFIX".into(), remote_gcda.clone()));
                    env.push(("GCOV_PREFIX_STRIP".into(), "0".into()));
                }
                _ => {}
            }
        }

        let argv = if profile == DynamicProfile::Valgrind {
            let xml_name = format!("vg-{idx}.xml");
            let xml_remote = format!("{remote_logs}/{xml_name}");
            let exe_name = Path::new(&tc.command[0])
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| tc.name.clone());
            vg_xml_files.push((exe_name, xml_name));

            let mut vg = vec![
                "valgrind".to_owned(),
                "--tool=memcheck".to_owned(),
                "--xml=yes".to_owned(),
                format!("--xml-file={xml_remote}"),
                "--leak-check=full".to_owned(),
            ];
            if let Some(ref base) = vg_supp_base {
                vg.push(format!("--suppressions={remote_dir}/{base}"));
            }
            vg.extend(cfg.valgrind_args.iter().cloned());
            vg.extend(staged_argv);
            vg
        } else {
            staged_argv
        };

        let out = session.run_remote_test(&remote_dir, &env, &argv, timeout)?;
        if !out.success() {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            let message = if out.timed_out {
                format!(
                    "timed out after {}s on {}",
                    cfg.test_timeout_s,
                    session.host()
                )
            } else {
                match out.status {
                    Some(code) => format!("exited with code {code} on {}", session.host()),
                    None => format!("terminated by signal on {}", session.host()),
                }
            };
            failed.push(FailedTest {
                name: tc.name.clone(),
                message,
                output: combined,
            });
        }
    }

    // Pull sanitizer / Valgrind logs back into local log_dir.
    pull_into_dir(session, &remote_logs, log_dir)?;

    let mut xml_reports = Vec::new();
    if profile == DynamicProfile::Valgrind {
        for (exe_name, xml_name) in vg_xml_files {
            let local_xml = log_dir.join(&xml_name);
            if let Ok(text) = fs::read_to_string(&local_xml) {
                if let Ok(parsed) = valgrind::parse_xml(&text) {
                    for r in parsed {
                        xml_reports.push((exe_name.clone(), r));
                    }
                }
            }
        }
    }

    // Pull coverage artifacts back to local paths expected by coverage::collect / collect_gcov.
    if profile == DynamicProfile::Coverage {
        match family {
            Some(Family::Clang) => {
                let local_profraw = log_dir.join("profraw");
                fs::create_dir_all(&local_profraw).map_err(|e| Error::io(&local_profraw, e))?;
                pull_into_dir(session, &remote_profraw, &local_profraw)?;
            }
            Some(Family::Gcc) => {
                let staging_gcda = log_dir.join("remote-gcda");
                if staging_gcda.exists() {
                    let _ = fs::remove_dir_all(&staging_gcda);
                }
                pull_into_dir(session, &remote_gcda, &staging_gcda)?;
                overlay_gcda(&staging_gcda, build)?;
            }
            _ => {}
        }
    }

    Ok(Some(RemoteRunOutcome {
        failed,
        executables,
        xml_reports,
    }))
}

fn rewrite_command(
    tc: &TestCase,
    staged_bins: &BTreeMap<PathBuf, String>,
    remote_dir: &str,
) -> Vec<String> {
    let mut argv = tc.command.clone();
    let exe_path = PathBuf::from(&argv[0]);
    if let Some(base) = staged_bins.get(&exe_path) {
        argv[0] = format!("{remote_dir}/{base}");
    }
    argv
}

/// Pulls a remote directory via `scp -r` into a temp staging dir and moves its entries directly
/// into `dest_dir` (since `scp -r host:/a/logs local_dir` creates `local_dir/logs/...`).
fn pull_into_dir(session: &SshSession<'_>, remote_dir: &str, dest_dir: &Path) -> Result<()> {
    let tmp = dest_dir.join(".remote-pull");
    if tmp.exists() {
        let _ = fs::remove_dir_all(&tmp);
    }
    session.pull(remote_dir, &tmp)?;
    let leaf = remote_dir.rsplit('/').next().unwrap_or("");
    let pulled_root = tmp.join(leaf);
    let src = if pulled_root.is_dir() {
        pulled_root
    } else {
        tmp.clone()
    };
    if let Ok(entries) = fs::read_dir(&src) {
        for entry in entries.flatten() {
            let target = dest_dir.join(entry.file_name());
            if target.exists() {
                let _ = if target.is_dir() {
                    fs::remove_dir_all(&target)
                } else {
                    fs::remove_file(&target)
                };
            }
            let _ = fs::rename(entry.path(), &target);
        }
    }
    let _ = fs::remove_dir_all(&tmp);
    Ok(())
}

/// Copies pulled `.gcda` files (written under `GCOV_PREFIX=<remote>/gcda/<abs_build_path>/...`)
/// into their matching locations inside `build`.
fn overlay_gcda(pulled_root: &Path, build: &Path) -> Result<()> {
    let rel_build = build.strip_prefix("/").unwrap_or(build);
    let source_tree = pulled_root.join(rel_build);
    if !source_tree.is_dir() {
        return Ok(());
    }
    copy_gcda_recursive(&source_tree, build)
}

fn copy_gcda_recursive(src: &Path, dst: &Path) -> Result<()> {
    for entry in fs::read_dir(src).map_err(|e| Error::io(src, e))? {
        let entry = entry.map_err(|e| Error::io(src, e))?;
        let path = entry.path();
        let target = dst.join(entry.file_name());
        if path.is_dir() {
            fs::create_dir_all(&target).map_err(|e| Error::io(&target, e))?;
            copy_gcda_recursive(&path, &target)?;
        } else if path.extension().is_some_and(|e| e == "gcda") {
            fs::copy(&path, &target).map_err(|e| Error::io(&target, e))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrite_command_maps_staged_binary_and_keeps_system_command() {
        let mut staged = BTreeMap::new();
        staged.insert(PathBuf::from("/build/my_test"), "my_test".to_owned());

        let tc_staged = TestCase {
            name: "t1".into(),
            command: vec!["/build/my_test".into(), "--gtest_filter=A".into()],
            cwd: PathBuf::from("/build"),
            env: vec![],
        };
        assert_eq!(
            rewrite_command(&tc_staged, &staged, "/tmp/temper/run-1/asan-ubsan"),
            vec!["/tmp/temper/run-1/asan-ubsan/my_test", "--gtest_filter=A"]
        );

        let tc_sys = TestCase {
            name: "t2".into(),
            command: vec!["/usr/bin/cmake".into(), "-E".into(), "true".into()],
            cwd: PathBuf::from("/build"),
            env: vec![],
        };
        assert_eq!(
            rewrite_command(&tc_sys, &staged, "/tmp/temper/run-1/asan-ubsan"),
            vec!["/usr/bin/cmake", "-E", "true"]
        );
    }

    #[test]
    fn overlay_gcda_places_files_into_matching_build_tree() {
        let tmp = tempfile::tempdir().unwrap();
        let build = tmp.path().join("build");
        fs::create_dir_all(build.join("CMakeFiles/app.dir")).unwrap();

        let pulled = tmp.path().join("pulled");
        let mirrored = pulled
            .join(build.strip_prefix("/").unwrap_or(&build))
            .join("CMakeFiles/app.dir");
        fs::create_dir_all(&mirrored).unwrap();
        fs::write(mirrored.join("main.cpp.gcda"), b"gcda-data").unwrap();

        overlay_gcda(&pulled, &build).unwrap();
        assert_eq!(
            fs::read(build.join("CMakeFiles/app.dir/main.cpp.gcda")).unwrap(),
            b"gcda-data"
        );
    }
}
