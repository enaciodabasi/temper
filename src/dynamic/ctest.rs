//! Runs CTest with sanitizer options and reads which tests failed (R20, R21, R22, R23).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use serde_json::Value;

use crate::config::DynamicConfig;
use crate::error::{Error, Result};
use crate::exec::Cmd;

/// The JUnit file CTest writes into the profile's log directory.
pub const JUNIT: &str = "junit.xml";

/// Sanitizer option variables and the options temper sets in each. Every test halts on its
/// first error and logs to `<log_dir>/<name>.<executable>.<pid>`; UBSan's summary names the
/// check, which gives the rule id.
const OPTIONS: [(&str, &str); 4] = [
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
    ("MSAN_OPTIONS", "halt_on_error=1:exit_code=1:log_exe_name=1"),
];

/// The prefixes of the report files the sanitizers write.
pub const LOG_PREFIXES: [&str; 4] = ["asan.", "ubsan.", "tsan.", "msan."];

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

/// Resolved absolute suppression file paths keyed by sanitizer env var (`LSAN_OPTIONS`,
/// `TSAN_OPTIONS`, `UBSAN_OPTIONS`). Fails with exit 2 if a configured file does not exist.
pub fn resolve_suppressions(
    project_root: &Path,
    cfg: &DynamicConfig,
) -> Result<BTreeMap<&'static str, PathBuf>> {
    let mut resolved = BTreeMap::new();
    for (var, opt) in [
        ("LSAN_OPTIONS", &cfg.lsan_suppressions),
        ("TSAN_OPTIONS", &cfg.tsan_suppressions),
        ("UBSAN_OPTIONS", &cfg.ubsan_suppressions),
    ] {
        let Some(rel) = opt else {
            continue;
        };
        let path = if rel.is_absolute() {
            rel.clone()
        } else {
            project_root.join(rel)
        };
        if !path.is_file() {
            return Err(Error::Config(format!(
                "suppression file not found: {}",
                rel.display()
            )));
        }
        let abs = fs::canonicalize(&path).map_err(|e| Error::io(&path, e))?;
        resolved.insert(var, abs);
    }
    Ok(resolved)
}

/// Builds the sanitizer environment variables (`ASAN_OPTIONS`, `UBSAN_OPTIONS`, `TSAN_OPTIONS`,
/// `MSAN_OPTIONS`, `LSAN_OPTIONS`) targeting `log_dir` with optional suppression paths.
pub fn sanitizer_env(
    log_dir: &str,
    suppressions: &BTreeMap<&'static str, String>,
) -> Vec<(String, String)> {
    let dir = log_dir.trim_end_matches('/');
    let mut vars = Vec::new();
    for (var, options) in OPTIONS {
        let name = var.split('_').next().unwrap_or_default().to_lowercase();
        let mut ours = format!("{options}:log_path={dir}/{name}");
        if let Some(supp) = suppressions.get(var) {
            ours.push_str(&format!(":suppressions={supp}"));
        }
        vars.push((
            var.to_owned(),
            merge_options(std::env::var(var).ok().as_deref(), &ours),
        ));
    }
    if let Some(supp) = suppressions.get("LSAN_OPTIONS") {
        let ours = format!("suppressions={supp}");
        vars.push((
            "LSAN_OPTIONS".to_owned(),
            merge_options(std::env::var("LSAN_OPTIONS").ok().as_deref(), &ours),
        ));
    }
    vars
}

/// The CTest run of one profile's build, with sanitizer options when `sanitize` is set.
pub fn command(
    build: &Path,
    log_dir: &Path,
    cfg: &DynamicConfig,
    suppressions: &BTreeMap<&'static str, PathBuf>,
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
        let supp_strs: BTreeMap<&'static str, String> = suppressions
            .iter()
            .map(|(&k, v)| (k, v.to_string_lossy().into_owned()))
            .collect();
        for (var, val) in sanitizer_env(&log_dir.to_string_lossy(), &supp_strs) {
            cmd = cmd.env(var, val);
        }
    }
    cmd
}

/// Whether CTest's output says it found no tests (R23).
pub fn no_tests(output: &str) -> bool {
    output.contains("No tests were found")
}

/// One failed `<testcase>` from CTest's JUnit XML, with its failure message and `<system-out>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedTest {
    pub name: String,
    pub message: String,
    pub output: String,
}

/// The failed tests in JUnit XML (CTest, GoogleTest, or Catch2), with failure message and
/// `<system-out>` / `<failure>` text.
pub fn failed_tests(junit: &str) -> std::result::Result<Vec<FailedTest>, quick_xml::Error> {
    let mut reader = Reader::from_str(junit);
    let mut failed = Vec::new();
    let mut current: Option<(FailedTest, bool)> = None;
    let mut in_sysout = false;
    let mut in_failure = false;
    let mut failure_text = String::new();
    loop {
        match reader.read_event()? {
            Event::Start(e) if e.name().as_ref() == "testcase" => {
                let attr = |n| {
                    e.try_get_attribute(n).ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    })
                };
                let is_fail = attr("status").as_deref() == Some("fail");
                let classname = attr("classname").filter(|c| !c.is_empty());
                current = attr("name").map(|name| {
                    let full_name = match classname {
                        Some(cls) if cls != name => format!("{cls}.{name}"),
                        _ => name,
                    };
                    (
                        FailedTest {
                            name: full_name,
                            message: "Failed".into(),
                            output: String::new(),
                        },
                        is_fail,
                    )
                });
                failure_text.clear();
            }
            Event::Empty(e) if e.name().as_ref() == "testcase" => {
                let attr = |n| {
                    e.try_get_attribute(n).ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    })
                };
                if attr("status").as_deref() == Some("fail") {
                    if let Some(name) = attr("name") {
                        failed.push(FailedTest {
                            name,
                            message: "Failed".into(),
                            output: String::new(),
                        });
                    }
                }
            }
            Event::Start(e) if matches!(e.name().as_ref(), "failure" | "error") => {
                if let Some((test, is_fail)) = current.as_mut() {
                    *is_fail = true;
                    in_failure = true;
                    failure_text.clear();
                    if let Some(msg) = e.try_get_attribute("message").ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    }) {
                        if !msg.trim().is_empty() {
                            test.message = msg;
                        }
                    }
                }
            }
            Event::Empty(e) if matches!(e.name().as_ref(), "failure" | "error") => {
                if let Some((test, is_fail)) = current.as_mut() {
                    *is_fail = true;
                    if let Some(msg) = e.try_get_attribute("message").ok().flatten().and_then(|a| {
                        a.normalized_value(XmlVersion::Implicit1_0)
                            .ok()
                            .map(|v| v.into_owned())
                    }) {
                        if !msg.trim().is_empty() {
                            test.message = msg;
                        }
                    }
                }
            }
            Event::Start(e) if e.name().as_ref() == "system-out" && current.is_some() => {
                in_sysout = true;
            }
            Event::Text(e) if in_sysout => {
                if let Some((test, _)) = current.as_mut() {
                    test.output.push_str(e.as_ref());
                }
            }
            Event::CData(e) if in_sysout => {
                if let Some((test, _)) = current.as_mut() {
                    test.output.push_str(e.as_ref());
                }
            }
            Event::GeneralRef(e) if in_sysout => {
                if let Some((test, _)) = current.as_mut() {
                    test.output.push_str(decode_entity(e.as_ref()));
                }
            }
            Event::Text(e) if in_failure => {
                failure_text.push_str(e.as_ref());
            }
            Event::CData(e) if in_failure => {
                failure_text.push_str(e.as_ref());
            }
            Event::GeneralRef(e) if in_failure => {
                failure_text.push_str(decode_entity(e.as_ref()));
            }
            Event::End(e) if e.name().as_ref() == "system-out" => {
                in_sysout = false;
            }
            Event::End(e) if matches!(e.name().as_ref(), "failure" | "error") => {
                in_failure = false;
                if let Some((test, _)) = current.as_mut() {
                    let trimmed = failure_text.trim();
                    if test.message == "Failed" && !trimmed.is_empty() {
                        test.message = trimmed.lines().next().unwrap_or("Failed").to_owned();
                    }
                    if test.output.is_empty() && !trimmed.is_empty() {
                        test.output.push_str(trimmed);
                    }
                }
                failure_text.clear();
            }
            Event::End(e) if e.name().as_ref() == "testcase" => {
                in_sysout = false;
                in_failure = false;
                if let Some((test, true)) = current.take() {
                    failed.push(test);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    Ok(failed)
}

fn decode_entity(ent: &str) -> &'static str {
    match ent {
        "lt" => "<",
        "gt" => ">",
        "amp" => "&",
        "quot" => "\"",
        "apos" => "'",
        _ => "",
    }
}

/// Each test's executable, from `ctest --show-only=json-v1`.
pub fn executables(show_only: &str) -> BTreeMap<String, PathBuf> {
    let json: Value = serde_json::from_str(show_only).unwrap_or_default();
    let tests = json["tests"].as_array().into_iter().flatten();
    tests
        .filter_map(|t| {
            let program = PathBuf::from(t["command"][0].as_str()?);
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
            &BTreeMap::new(),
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
            command(
                Path::new("/b"),
                Path::new("/l"),
                &cfg,
                &BTreeMap::new(),
                1,
                false,
            )
            .env
            .is_empty()
        );
    }

    // R22: failed tests come from the JUnit file; passed ones do not.
    #[test]
    fn r22_reads_failed_tests_from_junit() {
        let junit = r#"<testsuite tests="3" failures="2">
            <testcase name="use_after_free" status="fail"><failure message="Failed"/><system-out>err &lt;1&gt;</system-out></testcase>
            <testcase name="overflow" status="run"><system-out></system-out></testcase>
            <testcase name="slow" status="fail"><failure message="Timeout"/></testcase>
        </testsuite>"#;
        assert_eq!(
            failed_tests(junit).unwrap(),
            [
                FailedTest {
                    name: "use_after_free".into(),
                    message: "Failed".into(),
                    output: "err <1>".into(),
                },
                FailedTest {
                    name: "slow".into(),
                    message: "Timeout".into(),
                    output: String::new(),
                },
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
            BTreeMap::from([("race".into(), "/b/race_test".into())])
        );
        assert!(no_tests("Test project /b\nNo tests were found!!!\n"));
    }

    // T15 AC2, AC3: suppression files resolve to absolute paths, inject into *_OPTIONS, and
    // fail with exit 2 when missing.
    #[test]
    fn t15_ac2_ac3_resolves_and_injects_suppressions() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for f in ["lsan.supp", "tsan.supp", "ubsan.supp"] {
            fs::write(root.join(f), "").unwrap();
        }
        let cfg = DynamicConfig {
            lsan_suppressions: Some("lsan.supp".into()),
            tsan_suppressions: Some("tsan.supp".into()),
            ubsan_suppressions: Some("ubsan.supp".into()),
            ..DynamicConfig::default()
        };
        let supps = resolve_suppressions(root, &cfg).unwrap();
        let cmd = command(Path::new("/b"), Path::new("/l"), &cfg, &supps, 2, true);
        for (var, file) in [
            ("LSAN_OPTIONS", "lsan.supp"),
            ("TSAN_OPTIONS", "tsan.supp"),
            ("UBSAN_OPTIONS", "ubsan.supp"),
        ] {
            let val = cmd.env.iter().find(|(k, _)| k == var).unwrap();
            assert!(
                val.1.contains(&format!(
                    "suppressions={}",
                    fs::canonicalize(root.join(file)).unwrap().display()
                )),
                "{var}={}",
                val.1
            );
        }

        let bad = DynamicConfig {
            tsan_suppressions: Some("no_such.supp".into()),
            ..DynamicConfig::default()
        };
        let err = resolve_suppressions(root, &bad).unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("no_such.supp"), "{err}");
    }

    #[test]
    fn parses_gtest_and_catch2_junit_failures() {
        let gtest_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites tests="2" failures="1" name="AllTests">
  <testsuite name="MathTest" tests="2" failures="1">
    <testcase name="Passes" status="run" result="completed" time="0.001" classname="MathTest" />
    <testcase name="Fails" status="run" result="completed" time="0.001" classname="MathTest">
      <failure message="math_test.cpp:10&#x0A;Expected: 4" type=""><![CDATA[math_test.cpp:10
Expected: 4]]></failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let failed = failed_tests(gtest_xml).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "MathTest.Fails");
        assert!(failed[0].message.contains("math_test.cpp:10"));
        assert!(failed[0].output.contains("Expected: 4"));

        let catch2_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<testsuites>
  <testsuite name="catch_test" errors="0" failures="1" tests="2">
    <testcase classname="catch_test.global" name="passes" time="0.0001"/>
    <testcase classname="catch_test.global" name="fails check" time="0.0001">
      <failure message="1 == 2" type="REQUIRE">
file.cpp:12
      </failure>
    </testcase>
  </testsuite>
</testsuites>"#;
        let failed = failed_tests(catch2_xml).unwrap();
        assert_eq!(failed.len(), 1);
        assert_eq!(failed[0].name, "catch_test.global.fails check");
        assert_eq!(failed[0].message, "1 == 2");
        assert!(failed[0].output.contains("file.cpp:12"));
    }
}
