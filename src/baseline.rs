//! `.temper/baseline.json`: fingerprints of accepted findings, so the gate only fails on new
//! ones (R17, R18).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::findings::{Finding, State};

/// Relative to the project root; committed by the user.
pub const FILE: &str = ".temper/baseline.json";
const SCHEMA_VERSION: u32 = 1;

/// Fingerprints per tool, sorted so that the file diffs cleanly.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Baseline {
    schema_version: u32,
    fingerprints: BTreeMap<String, BTreeSet<String>>,
}

impl Baseline {
    /// The baseline of the project at `root`; `None` when there is none. A file that does not
    /// parse is a configuration error (exit 2).
    pub fn load(root: &Path) -> Result<Option<Self>> {
        let path = root.join(FILE);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io(path, e)),
        };
        let baseline: Self = serde_json::from_str(&text)
            .map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
        if baseline.schema_version != SCHEMA_VERSION {
            return Err(Error::Config(format!(
                "{}: unsupported schema_version {}",
                path.display(),
                baseline.schema_version
            )));
        }
        Ok(Some(baseline))
    }

    /// Holds the fingerprint of every finding.
    pub fn from_findings(findings: &[Finding]) -> Self {
        let mut fingerprints: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for f in findings {
            fingerprints
                .entry(f.tool.clone())
                .or_default()
                .insert(f.fingerprint.clone());
        }
        Baseline {
            schema_version: SCHEMA_VERSION,
            fingerprints,
        }
    }

    /// Marks findings whose fingerprint is in the baseline as `Baselined` (R17).
    pub fn apply(&self, findings: &mut [Finding]) {
        for f in findings {
            if self
                .fingerprints
                .get(&f.tool)
                .is_some_and(|fps| fps.contains(&f.fingerprint))
            {
                f.state = State::Baselined;
            }
        }
    }

    /// Writes `<root>/.temper/baseline.json` (R18).
    pub fn write(&self, root: &Path) -> Result<()> {
        let path = root.join(FILE);
        let dir = path.parent().expect("baseline path has a parent");
        fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        let json = serde_json::to_string_pretty(self).expect("baseline serializes") + "\n";
        fs::write(&path, json).map_err(|e| Error::io(path, e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::findings::tests::raw;
    use crate::findings::{Scope, normalize};

    // R18: the written baseline holds every fingerprint, grouped by tool and sorted.
    // R17: loading it back marks those findings as baselined, and a new one stays new.
    #[test]
    fn r17_r18_write_load_and_apply() {
        let root = tempfile::tempdir().unwrap();
        let scope = Scope::new(root.path(), &[], &[]).unwrap();
        let mut input = vec![raw("b.cpp", 2, "r", "m"), raw("a.cpp", 9, "r", "m")];
        input[1].tool = "cppcheck".into();
        let findings = normalize(input, &scope);
        assert_eq!(Baseline::load(root.path()).unwrap(), None);
        Baseline::from_findings(&findings)
            .write(root.path())
            .unwrap();

        let text = fs::read_to_string(root.path().join(FILE)).unwrap();
        let fp = |tool: &str| {
            findings
                .iter()
                .find(|f| f.tool == tool)
                .unwrap()
                .fingerprint
                .clone()
        };
        let want = format!(
            "{{\n  \"schema_version\": 1,\n  \"fingerprints\": {{\n    \"clang-tidy\": [\n      \"{}\"\n    ],\n    \"cppcheck\": [\n      \"{}\"\n    ]\n  }}\n}}\n",
            fp("clang-tidy"),
            fp("cppcheck")
        );
        assert_eq!(text, want);

        let mut current = normalize(
            vec![raw("b.cpp", 2, "r", "m"), raw("b.cpp", 7, "new", "m")],
            &scope,
        );
        Baseline::load(root.path())
            .unwrap()
            .unwrap()
            .apply(&mut current);
        let states: Vec<_> = current
            .iter()
            .map(|f| (f.rule_id.as_str(), f.state))
            .collect();
        assert_eq!(states, [("r", State::Baselined), ("new", State::New)]);
    }

    // R17: a corrupt baseline is a configuration error.
    #[test]
    fn r17_invalid_baseline_exits_2() {
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".temper")).unwrap();
        fs::write(
            root.path().join(FILE),
            "{\"schema_version\": 9, \"fingerprints\": {}}",
        )
        .unwrap();
        assert!(Baseline::load(root.path()).is_err_and(|e| e.exit_code() == 2));
    }
}
