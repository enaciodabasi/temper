//! Runs CTest with sanitizer options and reads which tests failed (R20, R21, R22, R23).

use std::collections::BTreeMap;
use std::path::Path;

use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use serde_json::Value;

use crate::config::DynamicConfig;
use crate::exec::Cmd;

/// The JUnit file CTest writes into the profile's log directory.
pub const JUNIT: &str = "junit.xml";

/// Sanitizer option variables and the options temper sets in each. Every test halts on its
/// first error and logs to `<log_dir>/<name>.<executable>.<pid>`; UBSan's summary names the
/// check, which gives the rule id.
const OPTIONS: [(&str, &str); 3] = [
    (
        "ASAN_OPTIONS",
        "halt_on_error=1:abort_on_error=1:detect_leaks=1:log_exe_name=1",
    ),
    (
        "UBSAN_OPTIONS",
        "halt_on_error=1:print_stacktrace=1:report_error_type=1:log_exe_name=1",
    ),
    (
        "TSAN_OPTIONS",
        "halt_on_error=1:second_deadlock_stack=1:log_exe_name=1",
    ),
];

/// The prefixes of the report files the sanitizers write.
pub const LOG_PREFIXES: [&str; 3] = ["asan.", "ubsan.", "tsan."];

/// `user` options with temper's appended; a user value for a key temper sets is dropped.
pub fn merge_options(user: Option<&str>, ours: &str) -> String {
    let ours: Vec<&str> = ours.split(':').collect();
    let key = |o: &str| o.split('=').next().unwrap_or_default().to_owned();
    let keys: Vec<String> = ours.iter().map(|o| key(o)).collect();
    let kept = user
        .into_iter()
        .flat_map(|u| u.split(':'))
        .filter(|o| !o.is_empty() && !keys.contains(&key(o)));
    kept.chain(ours.iter().copied())
        .collect::<Vec<_>>()
        .join(":")
}

/// The CTest run of one profile's build, with sanitizer options when `sanitize` is set.
pub fn command(
    build: &Path,
    log_dir: &Path,
    cfg: &DynamicConfig,
    jobs: usize,
    sanitize: bool,
) -> Cmd {
    // --test-dir names the build; the log directory always exists, the build may not yet.
    let mut cmd = Cmd::new("ctest", log_dir).args([
        "--test-dir".into(),
        build.to_string_lossy().into_owned(),
        "--output-on-failure".into(),
        "--no-tests=error".into(),
        "-j".into(),
        jobs.to_string(),
        "--timeout".into(),
        cfg.test_timeout_s.to_string(),
        "--output-junit".into(),
        log_dir.join(JUNIT).to_string_lossy().into_owned(),
    ]);
    cmd = cmd.args(&cfg.ctest_args);
    if sanitize {
        for (var, options) in OPTIONS {
            let name = var.split('_').next().unwrap_or_default().to_lowercase();
            let ours = format!("{options}:log_path={}", log_dir.join(name).display());
            cmd = cmd.env(
                var,
                merge_options(std::env::var(var).ok().as_deref(), &ours),
            );
        }
    }
    cmd
}

/// Whether CTest's output says it found no tests (R23).
pub fn no_tests(output: &str) -> bool {
    output.contains("No tests were found")
}

/// The failed tests in CTest's JUnit output, with CTest's failure message.
pub fn failed_tests(junit: &str) -> Result<Vec<(String, String)>, quick_xml::Error> {
    let mut reader = Reader::from_str(junit);
    let mut failed = Vec::new();
    let mut current: Option<String> = None;
    loop {
        match reader.read_event()? {
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == "testcase" => {
                let attr = |n| {
                    e.try_get_attribute(n).ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    })
                };
                current = attr("name").filter(|_| attr("status").as_deref() == Some("fail"));
            }
            Event::Start(e) | Event::Empty(e) if e.name().as_ref() == "failure" => {
                if let Some(name) = current.take() {
                    let message = e.try_get_attribute("message").ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    });
                    failed.push((name, message.unwrap_or_else(|| "Failed".into())));
                }
            }
            Event::End(e) if e.name().as_ref() == "testcase" => {
                // A failed test without a <failure> element.
                failed.extend(current.take().map(|name| (name, "Failed".to_owned())));
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(failed)
}

/// Each test's executable file name, from `ctest --show-only=json-v1`.
pub fn executables(show_only: &str) -> BTreeMap<String, String> {
    let json: Value = serde_json::from_str(show_only).unwrap_or_default();
    let tests = json["tests"].as_array().into_iter().flatten();
    tests
        .filter_map(|t| {
            let program = Path::new(t["command"][0].as_str()?)
                .file_name()?
                .to_string_lossy()
                .into_owned();
            Some((t["name"].as_str()?.to_owned(), program))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // R21: temper's options replace the user's for the same key; other user options stay.
    #[test]
    fn r21_merges_user_sanitizer_options() {
        let ours = "halt_on_error=1:log_path=/o/asan";
        assert_eq!(merge_options(None, ours), ours);
        assert_eq!(
            merge_options(Some("halt_on_error=0:suppressions=/s.supp:"), ours),
            "suppressions=/s.supp:halt_on_error=1:log_path=/o/asan"
        );
    }

    // R20, R21: CTest runs the build's tests with the configured timeout and arguments, JUnit
    // output, and sanitizer logs in the profile's log directory.
    #[test]
    fn r20_r21_ctest_command() {
        let cfg = DynamicConfig {
            ctest_args: vec!["-L".into(), "unit".into()],
            ..DynamicConfig::default()
        };
        let cmd = command(
            Path::new("/o/build/tsan"),
            Path::new("/o/logs/tsan"),
            &cfg,
            4,
            true,
        );
        let line = cmd.args.join(" ");
        assert_eq!(
            line,
            "--test-dir /o/build/tsan --output-on-failure --no-tests=error -j 4 --timeout 300 \
             --output-junit /o/logs/tsan/junit.xml -L unit"
        );
        let tsan = cmd.env.iter().find(|(k, _)| k == "TSAN_OPTIONS").unwrap();
        assert!(
            tsan.1.ends_with(
                "halt_on_error=1:second_deadlock_stack=1:log_exe_name=1:log_path=/o/logs/tsan/tsan"
            ),
            "{}",
            tsan.1
        );
        assert!(
            command(Path::new("/b"), Path::new("/l"), &cfg, 1, false)
                .env
                .is_empty()
        );
    }

    // R22: failed tests come from the JUnit file; passed ones do not.
    #[test]
    fn r22_reads_failed_tests_from_junit() {
        let junit = r#"<testsuite tests="3" failures="2">
            <testcase name="use_after_free" status="fail"><failure message="Failed"/><system-out></system-out></testcase>
            <testcase name="overflow" status="run"><system-out></system-out></testcase>
            <testcase name="slow" status="fail"><failure message="Timeout"/></testcase>
        </testsuite>"#;
        assert_eq!(
            failed_tests(junit).unwrap(),
            [
                ("use_after_free".into(), "Failed".into()),
                ("slow".into(), "Timeout".into())
            ]
        );
    }

    // R22: tests map to their executable's file name, which names the sanitizer log.
    #[test]
    fn r22_maps_tests_to_executables() {
        let json = r#"{"kind": "ctestInfo", "tests": [
            {"name": "race", "command": ["/b/race_test", "--fast"]},
            {"name": "no_command"}]}"#;
        assert_eq!(
            executables(json),
            BTreeMap::from([("race".into(), "race_test".into())])
        );
        assert!(no_tests("Test project /b\nNo tests were found!!!\n"));
    }
}
