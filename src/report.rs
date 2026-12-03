//! `<out>/<command>/report.json` and `report.md`, plus the GitHub step summary (R32, R33).

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use crate::bench::Benchmark;
use crate::bench::compare::BenchVerdict;
use crate::dynamic::coverage::Coverage;
use crate::error::{Error, Result, Verdict};
use crate::findings::{Finding, State, ToolError, level_str};
use crate::sarif::ToolInfo;

pub const SCHEMA_VERSION: u32 = 1;

/// The outcome of one command, as both report files show it.
pub struct Report<'a> {
    pub command: &'a str,
    pub verdict: Verdict,
    pub tools: &'a [ToolInfo],
    pub environment: &'a BTreeMap<String, String>,
    pub findings: &'a [Finding],
    pub tool_errors: &'a [ToolError],
    /// From [`timestamp`]; injected so that tests stay deterministic.
    pub generated_at: &'a str,
    /// Project coverage, when the `coverage` profile ran (R24).
    pub coverage: Option<&'a Coverage>,
    /// Benchmark summaries, from `temper bench` (R29).
    pub benchmarks: Option<&'a [Benchmark]>,
    /// Per-benchmark comparison verdicts, from `temper bench --base` (R27, R31).
    pub comparison: Option<&'a [BenchVerdict]>,
}

impl Report<'_> {
    /// 3 when any tool failed, else the verdict's code (R4, R19).
    pub fn exit_code(&self) -> u8 {
        if self.tool_errors.is_empty() {
            self.verdict.exit_code()
        } else {
            3
        }
    }

    fn verdict_name(&self) -> &'static str {
        match (self.tool_errors.is_empty(), self.verdict) {
            (false, _) => "error",
            (true, Verdict::Pass) => "pass",
            (true, Verdict::GateFailed) => "fail",
        }
    }

    /// New findings first, then by level (most severe first) and location.
    fn sorted(&self) -> Vec<&Finding> {
        let mut findings: Vec<_> = self.findings.iter().collect();
        findings.sort_by_key(|f| {
            (
                f.state,
                Reverse(f.level),
                &f.path,
                f.line,
                f.column,
                &f.tool,
                &f.rule_id,
            )
        });
        findings
    }

    fn counts(&self) -> [(&'static str, usize); 7] {
        let count =
            |pred: &dyn Fn(&Finding) -> bool| self.findings.iter().filter(|f| pred(f)).count();
        [
            ("findings", self.findings.len()),
            ("new", count(&|f| f.state == State::New)),
            ("baselined", count(&|f| f.state == State::Baselined)),
            ("error", count(&|f| level_str(f.level) == "error")),
            ("warning", count(&|f| level_str(f.level) == "warning")),
            ("note", count(&|f| level_str(f.level) == "note")),
            ("tool_errors", self.tool_errors.len()),
        ]
    }

    pub fn json(&self) -> Value {
        let counts: serde_json::Map<String, Value> = self
            .counts()
            .iter()
            .map(|&(k, v)| (k.to_owned(), v.into()))
            .collect();
        let mut json = json!({
            "schema_version": SCHEMA_VERSION,
            "command": self.command,
            "verdict": self.verdict_name(),
            "exit_code": self.exit_code(),
            "generated_at": self.generated_at,
            "tools": self.tools,
            "environment": self.environment,
            "counts": counts,
            "findings": self.sorted(),
            "tool_errors": self.tool_errors,
        });
        if let Some(coverage) = self.coverage {
            json["coverage"] = coverage.json();
        }
        if let Some(benchmarks) = self.benchmarks {
            json["benchmarks"] = benchmarks.iter().map(Benchmark::json).collect();
        }
        if let Some(comparison) = self.comparison {
            json["comparison"] = comparison.iter().map(BenchVerdict::json).collect();
        }
        json
    }

    pub fn markdown(&self) -> String {
        let mut md = format!(
            "# temper {}: {}\n\nExit code {}. Generated {}.\n\n",
            self.command,
            self.verdict_name(),
            self.exit_code(),
            self.generated_at
        );
        let counts = self.counts();
        table(
            &mut md,
            &counts.map(|(k, _)| k),
            [counts.map(|(_, v)| v.to_string()).to_vec()],
        );
        md.push_str("\n## Tools\n\n");
        table(
            &mut md,
            &["Tool", "Version"],
            self.tools
                .iter()
                .map(|t| vec![t.name.clone(), t.version.clone()]),
        );
        md.push_str("\n## Environment\n\n");
        table(
            &mut md,
            &["Key", "Value"],
            self.environment
                .iter()
                .map(|(k, v)| vec![k.clone(), v.clone()]),
        );
        if let Some(c) = self.coverage {
            md.push_str("\n## Coverage\n\n");
            let total = vec![
                "Total".to_owned(),
                c.lines.describe(),
                c.functions.describe(),
            ];
            let files = c
                .files
                .iter()
                .map(|f| vec![f.path.clone(), f.lines.describe(), f.functions.describe()]);
            table(
                &mut md,
                &["File", "Lines", "Functions"],
                std::iter::once(total).chain(files),
            );
        }
        if let Some(benchmarks) = self.benchmarks {
            md.push_str("\n## Benchmarks\n\n");
            let rows = benchmarks.iter().map(|b| {
                vec![
                    b.name.clone(),
                    b.executable.clone(),
                    format!("{:.1} ns", b.median_ns),
                    format!("{:.2}%", b.cv * 100.0),
                    b.repetitions.to_string(),
                ]
            });
            let header = ["Benchmark", "Executable", "Median", "CV", "Repetitions"];
            table(&mut md, &header, rows);
        }
        if let Some(comparison) = self.comparison {
            md.push_str("\n## Benchmark comparison\n\n");
            let fmt_ns = |v: Option<f64>| v.map_or_else(|| "-".into(), |x| format!("{x:.1} ns"));
            let rows = comparison.iter().map(|v| {
                vec![
                    v.benchmark.clone(),
                    v.executable.clone(),
                    fmt_ns(v.median_base),
                    fmt_ns(v.median_head),
                    v.delta_pct
                        .map_or_else(|| "-".into(), |d| format!("{d:+.2}%")),
                    v.p_value.map_or_else(|| "-".into(), |p| format!("{p:.4}")),
                    v.class.as_str().to_owned(),
                ]
            });
            let header = [
                "Benchmark",
                "Executable",
                "Base",
                "Head",
                "Delta",
                "p-value",
                "Class",
            ];
            table(&mut md, &header, rows);
        }
        if !self.findings.is_empty() {
            md.push_str("\n## Findings\n\n");
            let rows = self.sorted().into_iter().map(|f| {
                let state = match f.state {
                    State::New => "new",
                    State::Baselined => "baselined",
                };
                let mut location = f.path.clone();
                for n in [f.line, f.column].into_iter().take_while(|&n| n > 0) {
                    location.push_str(&format!(":{n}"));
                }
                let rule = format!("{}: {}", f.tool, f.rule_id);
                vec![
                    state.into(),
                    level_str(f.level).into(),
                    location,
                    rule,
                    f.message.clone(),
                ]
            });
            table(
                &mut md,
                &["State", "Level", "Location", "Rule", "Message"],
                rows,
            );
        }
        if !self.tool_errors.is_empty() {
            md.push_str("\n## Tool errors\n\n");
            let rows = self
                .tool_errors
                .iter()
                .map(|e| vec![e.tool.clone(), e.path.clone(), e.message.clone()]);
            table(&mut md, &["Tool", "Path", "Message"], rows);
        }
        md
    }

    /// Writes both files under `<out>/<command>/`, then appends `report.md` to `step_summary`.
    pub fn write(&self, out_dir: &Path, step_summary: Option<&Path>) -> Result<()> {
        let dir = out_dir.join(self.command);
        fs::create_dir_all(&dir).map_err(|e| Error::io(&dir, e))?;
        let json = serde_json::to_string_pretty(&self.json()).expect("report serializes") + "\n";
        let md = self.markdown();
        for (name, text) in [("report.json", &json), ("report.md", &md)] {
            let path = dir.join(name);
            fs::write(&path, text).map_err(|e| Error::io(path, e))?;
        }
        if let Some(path) = step_summary {
            OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .and_then(|mut f| write!(f, "\n{md}"))
                .map_err(|e| Error::io(path, e))?;
        }
        Ok(())
    }
}

/// Base environment metadata shared by every subcommand report.
pub fn base_environment() -> BTreeMap<String, String> {
    BTreeMap::from([
        ("os".to_owned(), std::env::consts::OS.to_owned()),
        ("arch".to_owned(), std::env::consts::ARCH.to_owned()),
        ("temper".to_owned(), env!("CARGO_PKG_VERSION").to_owned()),
    ])
}

/// Appends a Markdown table; cell text is escaped so it cannot break the row.
fn table(md: &mut String, header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) {
    // GitHub renders `<...>` as HTML, `\|` as a cell break and `*p` as emphasis: escape them.
    let cell = |s: &str| {
        let mut out = String::with_capacity(s.len());
        for c in s.chars() {
            match c {
                '\\' | '|' | '*' | '_' | '`' | '[' => out.extend(['\\', c]),
                '<' => out.push_str("&lt;"),
                '\r' | '\n' => out.push(' '),
                c => out.push(c),
            }
        }
        out
    };
    md.push_str(&format!(
        "| {} |\n|{}\n",
        header.join(" | "),
        "---|".repeat(header.len())
    ));
    for row in rows {
        let row: Vec<_> = row.iter().map(|c| cell(c)).collect();
        md.push_str(&format!("| {} |\n", row.join(" | ")));
    }
}

/// The file named by `GITHUB_STEP_SUMMARY`, when set (R33).
pub fn step_summary() -> Option<PathBuf> {
    std::env::var_os("GITHUB_STEP_SUMMARY")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `now` as an RFC 3339 UTC timestamp, such as `2026-12-02T13:05:06Z`.
pub fn timestamp(now: SystemTime) -> String {
    let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = ((secs / 86_400) as i64, secs % 86_400);
    // Civil date from days since 1970-01-01, after Howard Hinnant's `civil_from_days`.
    let z = days + 719_468;
    let (era, doe) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::config::Level;
    use crate::findings::tests::raw;
    use crate::findings::{Scope, gate, normalize};

    fn sample(
        dir: &Path,
    ) -> (
        Vec<Finding>,
        Vec<ToolError>,
        Vec<ToolInfo>,
        BTreeMap<String, String>,
    ) {
        let scope = Scope::new(dir, &[], &[]).unwrap();
        let mut input = vec![
            raw(
                "src/b.cpp",
                7,
                "bugprone-use-after-move",
                "'v' used after it was moved",
            ),
            raw(
                "src/a.cpp",
                3,
                "cert-err33-c",
                r"return value | ignored by std::vector<int>::at \",
            ),
            raw("src/a.cpp", 1, "style", "baselined one"),
        ];
        input[0].level = Level::Error;
        input[1].tool = "cppcheck".into();
        let mut findings = normalize(input, &scope);
        findings
            .iter_mut()
            .filter(|f| f.rule_id == "style")
            .for_each(|f| f.state = State::Baselined);
        let errors = vec![ToolError {
            tool: "clang-tidy".into(),
            path: "src/c.cpp".into(),
            message: "crashed (signal 11)".into(),
        }];
        let tools = vec![
            ToolInfo {
                name: "clang-tidy".into(),
                version: "23.1.6".into(),
            },
            ToolInfo {
                name: "cppcheck".into(),
                version: "2.22.0".into(),
            },
        ];
        let env = BTreeMap::from([("os".to_owned(), "linux".to_owned())]);
        (findings, errors, tools, env)
    }

    // R32: both files hold the verdict, counts, tool versions and environment; tool errors force
    // exit 3. R33: report.md is appended to the step summary file.
    #[test]
    fn r32_r33_writes_reports_and_step_summary() {
        let dir = tempfile::tempdir().unwrap();
        let (findings, errors, tools, env) = sample(dir.path());
        let report = Report {
            command: "static",
            verdict: gate(&findings, Level::Warning),
            tools: &tools,
            environment: &env,
            findings: &findings,
            tool_errors: &errors,
            generated_at: "2026-12-02T13:05:06Z",
            coverage: None,
            benchmarks: None,
            comparison: None,
        };
        let summary = dir.path().join("summary.md");
        fs::write(&summary, "previous step\n").unwrap();
        report.write(dir.path(), Some(&summary)).unwrap();

        let json = fs::read_to_string(dir.path().join("static/report.json")).unwrap();
        let md = fs::read_to_string(dir.path().join("static/report.md")).unwrap();
        insta::assert_snapshot!("report_json", json);
        insta::assert_snapshot!("report_md", md);
        assert_eq!(
            fs::read_to_string(&summary).unwrap(),
            format!("previous step\n\n{md}")
        );

        let clean = Report {
            tool_errors: &[],
            ..report
        };
        assert_eq!((clean.verdict_name(), clean.exit_code()), ("fail", 1));
    }

    #[test]
    fn r32_timestamp_is_rfc3339_utc() {
        let cases = [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (1_796_216_706, "2026-12-02T13:05:06Z"),
            (4_107_542_399, "2100-02-28T23:59:59Z"),
        ];
        for (secs, want) in cases {
            assert_eq!(timestamp(UNIX_EPOCH + Duration::from_secs(secs)), want);
        }
    }
}
