//! SARIF 2.1.0 output, one run per tool (R15).

use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::error::{Error, Result};
use crate::findings::{Finding, State, level_str};

/// A tool that ran, with the version it reported.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolInfo {
    pub name: String,
    pub version: String,
}

/// The SARIF log for `tools`, each with its own run even when it found nothing. Every finding
/// must come from one of `tools`; a finding from an unlisted tool would be left out.
pub fn log(tools: &[ToolInfo], findings: &[Finding], source_root: &Path) -> Value {
    let root_uri = format!(
        "file://{}/",
        encode(&source_root.to_string_lossy()).trim_end_matches('/')
    );
    debug_assert!(
        findings
            .iter()
            .all(|f| tools.iter().any(|t| t.name == f.tool))
    );
    let runs: Vec<Value> = tools
        .iter()
        .map(|tool| {
            let results: Vec<Value> = findings
                .iter()
                .filter(|f| f.tool == tool.name)
                .map(result)
                .collect();
            json!({
                "tool": {"driver": {"name": tool.name, "version": tool.version}},
                "originalUriBaseIds": {"SRCROOT": {"uri": root_uri}},
                "results": results,
            })
        })
        .collect();
    json!({
        "$schema": "https://docs.oasis-open.org/sarif/sarif/v2.1.0/errata01/os/schemas/sarif-schema-2.1.0.json",
        "version": "2.1.0",
        "runs": runs,
    })
}

fn result(f: &Finding) -> Value {
    // A finding outside the project (a sanitizer report with no project frame) keeps its
    // absolute path, which takes a file URI rather than a base id.
    let artifact = if f.path.starts_with('/') {
        json!({"uri": format!("file://{}", encode(&f.path))})
    } else {
        json!({"uri": encode(&f.path), "uriBaseId": "SRCROOT"})
    };
    let mut location = json!({ "artifactLocation": artifact });
    if f.line > 0 {
        let mut region = json!({"startLine": f.line});
        if f.column > 0 {
            region["startColumn"] = f.column.into();
        }
        location["region"] = region;
    }
    let baseline_state = match f.state {
        State::New => "new",
        State::Baselined => "unchanged",
    };
    json!({
        "ruleId": f.rule_id,
        "level": level_str(f.level),
        "message": {"text": f.message},
        "locations": [{"physicalLocation": location}],
        "partialFingerprints": {"temper/v1": f.fingerprint},
        "baselineState": baseline_state,
    })
}

/// Writes the SARIF log to `path`.
pub fn write(
    path: &Path,
    tools: &[ToolInfo],
    findings: &[Finding],
    source_root: &Path,
) -> Result<()> {
    let text =
        serde_json::to_string_pretty(&log(tools, findings, source_root)).expect("SARIF serializes");
    fs::write(path, text + "\n").map_err(|e| Error::io(path, e))
}

/// Percent-encodes everything but unreserved characters and `/`, for URIs built from paths.
fn encode(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::findings::tests::raw;
    use crate::findings::{Scope, normalize};

    // R15: findings become a schema-valid SARIF 2.1.0 log with one run per tool.
    #[test]
    fn r15_sarif_is_valid_with_one_run_per_tool() {
        let root = Path::new("/work/my project");
        let scope = Scope::new(root, &[], &[]).unwrap();
        let mut input = vec![
            raw("src/a b.cpp", 3, "bugprone-x", "use | of \"x\""),
            raw("src/c.cpp", 0, "file-rule", "m"),
        ];
        input[1].column = 0;
        let mut findings = normalize(input, &scope);
        findings[1].state = State::Baselined;
        let mut external = findings[1].clone();
        external.path = "/usr/include/c++/15/bits/invoke.h".into();
        findings.push(external);
        let tools = [
            ToolInfo {
                name: "clang-tidy".into(),
                version: "23.1.6".into(),
            },
            ToolInfo {
                name: "cppcheck".into(),
                version: "2.22.0".into(),
            },
        ];
        let log = log(&tools, &findings, root);

        let schema_path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/sarif-2.1.0-schema.json"
        );
        let schema: Value =
            serde_json::from_str(&fs::read_to_string(schema_path).unwrap()).unwrap();
        if let Err(e) = jsonschema::validate(&schema, &log) {
            panic!("invalid SARIF at {}: {e}", e.instance_path());
        }
        let runs = log["runs"].as_array().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[1]["results"].as_array().unwrap().len(), 0);
        let first = &runs[0]["results"][0];
        assert_eq!(
            first["locations"][0]["physicalLocation"]["artifactLocation"]["uri"],
            "src/a%20b.cpp"
        );
        assert_eq!(
            first["partialFingerprints"]["temper/v1"],
            findings[0].fingerprint.as_str()
        );
        assert_eq!(runs[0]["results"][1]["baselineState"], "unchanged");
        let outside =
            &runs[0]["results"][2]["locations"][0]["physicalLocation"]["artifactLocation"];
        assert_eq!(
            *outside,
            json!({"uri": "file:///usr/include/c%2B%2B/15/bits/invoke.h"})
        );
        assert_eq!(
            runs[0]["originalUriBaseIds"]["SRCROOT"]["uri"],
            "file:///work/my%20project/"
        );
    }
}
