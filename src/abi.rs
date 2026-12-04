//! Shared-library ABI and exported symbol inspection, diffing, and gating.
//!
//! Uses `llvm-nm` or GNU `nm` (`-D --defined-only --print-size`) to inspect exported dynamic
//! symbols (mangled identity paired with demangled display name) and optionally `abidiff`
//! (`libabigail`) for DWARF type/layout ABI checks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use globset::{Glob, GlobSet, GlobSetBuilder};
use serde_json::{Value, json};

use crate::analyzers::failure;
use crate::bench::discover::BinaryTarget;
use crate::config::AbiConfig;
use crate::error::{Error, Result, Verdict};
use crate::exec::{Cmd, Runner};
use crate::toolchain::Tool;

/// Standard linker-generated ELF boilerplate symbols excluded from ABI diffs.
const BOILERPLATE_SYMBOLS: &[&str] = &["_init", "_fini", "_edata", "_end", "__bss_start"];

/// One exported dynamic symbol from a shared library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportedSymbol {
    pub mangled: String,
    pub demangled: String,
    pub kind: char,
    pub size: Option<u64>,
}

impl ExportedSymbol {
    pub fn json(&self) -> Value {
        json!({
            "mangled": self.mangled,
            "demangled": self.demangled,
            "kind": self.kind.to_string(),
            "size": self.size,
        })
    }
}

/// Exported symbol inventory for one shared-library target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryAbi {
    pub target: String,
    pub artifact: String,
    pub artifact_path: PathBuf,
    pub symbols: Vec<ExportedSymbol>,
}

impl LibraryAbi {
    pub fn json(&self) -> Value {
        json!({
            "target": self.target,
            "artifact": self.artifact,
            "exported_count": self.symbols.len(),
            "symbols": self.symbols.iter().map(ExportedSymbol::json).collect::<Vec<_>>(),
        })
    }
}

/// One symbol-level difference between base and head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolDiff {
    pub mangled: String,
    pub demangled: String,
    pub kind: char,
    pub detail: String,
}

impl SymbolDiff {
    pub fn json(&self) -> Value {
        json!({
            "mangled": self.mangled,
            "demangled": self.demangled,
            "kind": self.kind.to_string(),
            "detail": self.detail,
        })
    }
}

/// Overall ABI classification for one shared library.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AbiClass {
    Unchanged,
    Compatible,
    Breaking,
    Added,
    Removed,
}

impl AbiClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unchanged => "unchanged",
            Self::Compatible => "compatible",
            Self::Breaking => "breaking",
            Self::Added => "added",
            Self::Removed => "removed",
        }
    }
}

/// Outcome of an optional `abidiff` invocation on a pair of shared libraries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AbidiffOutcome {
    Unchanged,
    Compatible(String),
    Breaking(String),
}

/// Per-library ABI comparison between base and head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryDiff {
    pub target: String,
    pub base_count: Option<usize>,
    pub head_count: Option<usize>,
    pub removed: Vec<SymbolDiff>,
    pub changed: Vec<SymbolDiff>,
    pub added: Vec<SymbolDiff>,
    pub abidiff_summary: Option<String>,
    pub class: AbiClass,
    pub reasons: Vec<String>,
}

impl LibraryDiff {
    pub fn json(&self) -> Value {
        json!({
            "target": self.target,
            "base_exported": self.base_count,
            "head_exported": self.head_count,
            "removed": self.removed.iter().map(SymbolDiff::json).collect::<Vec<_>>(),
            "changed": self.changed.iter().map(SymbolDiff::json).collect::<Vec<_>>(),
            "added": self.added.iter().map(SymbolDiff::json).collect::<Vec<_>>(),
            "abidiff_summary": self.abidiff_summary,
            "class": self.class.as_str(),
            "reasons": self.reasons,
        })
    }
}

/// Inspects the exported dynamic symbols of one shared library using `nm -D --defined-only`.
pub fn inspect_library(
    runner: &dyn Runner,
    cwd: &Path,
    build_dir: &Path,
    target: &BinaryTarget,
    nm_tool: Tool,
) -> Result<LibraryAbi> {
    let path_str = target.artifact.to_string_lossy().into_owned();
    let mangled_out = runner.run(&Cmd::new(nm_tool.program(), cwd).args([
        "-D",
        "--defined-only",
        "--print-size",
        &path_str,
    ]))?;
    if !mangled_out.success() {
        return Err(Error::Environment(format!(
            "{} -D failed on {}: {}",
            nm_tool.program(),
            target.artifact.display(),
            failure(&mangled_out)
        )));
    }
    let demangled_out = runner.run(&Cmd::new(nm_tool.program(), cwd).args([
        "-D",
        "--defined-only",
        "--print-size",
        "-C",
        &path_str,
    ]))?;
    let demangled_text = if demangled_out.success() {
        String::from_utf8_lossy(&demangled_out.stdout).into_owned()
    } else {
        String::new()
    };

    let symbols = parse_nm_dynamic(
        &String::from_utf8_lossy(&mangled_out.stdout),
        &demangled_text,
    );
    let rel = target
        .artifact
        .strip_prefix(build_dir)
        .unwrap_or(&target.artifact)
        .to_string_lossy()
        .into_owned();
    Ok(LibraryAbi {
        target: target.name.clone(),
        artifact: rel,
        artifact_path: target.artifact.clone(),
        symbols,
    })
}

/// Runs `abidiff` on `(base_so, head_so)` and interprets its libabigail exit-code bitmask:
/// `0` unchanged, bit 0/1 (`& 3`) error, bit 2 (`& 4`) ABI change, bit 3 (`& 8`) incompatible.
pub fn run_abidiff(
    runner: &dyn Runner,
    cwd: &Path,
    base_so: &Path,
    head_so: &Path,
) -> Result<AbidiffOutcome> {
    let out = runner.run(&Cmd::new("abidiff", cwd).args([
        "--no-show-locs",
        &base_so.to_string_lossy(),
        &head_so.to_string_lossy(),
    ]))?;
    let code = out.status.unwrap_or(1);
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let err_text = String::from_utf8_lossy(&out.stderr).trim().to_owned();
    classify_abidiff(code, &text, &err_text)
}

fn classify_abidiff(code: i32, stdout: &str, stderr: &str) -> Result<AbidiffOutcome> {
    if code == 0 {
        return Ok(AbidiffOutcome::Unchanged);
    }
    if (code & 3) != 0 {
        let msg = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "abidiff failed"
        };
        return Err(Error::Environment(format!(
            "abidiff exited with {code}: {msg}"
        )));
    }
    let summary = summarize_abidiff(stdout);
    if (code & 8) != 0 {
        Ok(AbidiffOutcome::Breaking(summary))
    } else if (code & 4) != 0 {
        Ok(AbidiffOutcome::Compatible(summary))
    } else {
        Ok(AbidiffOutcome::Unchanged)
    }
}

fn summarize_abidiff(stdout: &str) -> String {
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(20)
        .collect();
    lines.join("\n")
}

/// Parses `nm -D --defined-only --print-size` output, optionally paired line-for-line with `-C`
/// demangled output. Handles both 4-token (`addr size kind name`) and 3-token (`addr kind name`)
/// lines.
pub fn parse_nm_dynamic(mangled_out: &str, demangled_out: &str) -> Vec<ExportedSymbol> {
    let mangled_rows: Vec<_> = mangled_out.lines().filter_map(parse_nm_row).collect();
    let demangled_rows: Vec<_> = demangled_out.lines().filter_map(parse_nm_row).collect();
    let pair_demangled = mangled_rows.len() == demangled_rows.len();

    let mut by_mangled: BTreeMap<String, ExportedSymbol> = BTreeMap::new();
    for (idx, (kind, size, mangled)) in mangled_rows.into_iter().enumerate() {
        if BOILERPLATE_SYMBOLS.contains(&mangled) {
            continue;
        }
        let demangled = if pair_demangled {
            demangled_rows[idx].2.to_owned()
        } else {
            mangled.to_owned()
        };
        by_mangled
            .entry(mangled.to_owned())
            .or_insert(ExportedSymbol {
                mangled: mangled.to_owned(),
                demangled,
                kind,
                size,
            });
    }
    by_mangled.into_values().collect()
}

fn parse_nm_row(line: &str) -> Option<(char, Option<u64>, &str)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (tok1, rest) = split_token(line)?;
    // Must start with a hex address.
    u64::from_str_radix(tok1, 16).ok()?;
    let (tok2, rest2) = split_token(rest)?;
    if let Some(kind) = single_ascii_alpha(tok2) {
        // 3-token form: <addr> <kind> <name>
        let name = rest2.trim();
        if name.is_empty() {
            return None;
        }
        return Some((kind, None, name));
    }
    // 4-token form: <addr> <hex_size> <kind> <name>
    let size = u64::from_str_radix(tok2, 16).ok()?;
    let (tok3, rest3) = split_token(rest2)?;
    let kind = single_ascii_alpha(tok3)?;
    let name = rest3.trim();
    if name.is_empty() {
        return None;
    }
    Some((kind, Some(size), name))
}

fn single_ascii_alpha(s: &str) -> Option<char> {
    let mut chars = s.chars();
    let c = chars.next()?;
    if chars.next().is_none() && c.is_ascii_alphabetic() {
        Some(c)
    } else {
        None
    }
}

fn split_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let idx = s.find(char::is_whitespace)?;
    Some((&s[..idx], s[idx..].trim_start()))
}

/// True for data/object/vtable/typeinfo symbols whose byte size is part of the ABI.
fn is_data_object_kind(kind: char) -> bool {
    matches!(kind.to_ascii_uppercase(), 'D' | 'B' | 'R' | 'V' | 'G' | 'S')
}

/// Coarse symbol category: code vs data/object. Switching between them breaks ABI.
fn kind_category(kind: char) -> u8 {
    match kind.to_ascii_uppercase() {
        'T' | 'W' | 'I' => 0,                   // code
        'D' | 'B' | 'R' | 'V' | 'G' | 'S' => 1, // data / vtable / typeinfo
        _ => 2,
    }
}

fn build_ignore_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pat in patterns {
        let glob = Glob::new(pat)
            .map_err(|e| Error::Config(format!("abi.ignore_symbols: invalid glob '{pat}': {e}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|e| Error::Config(format!("abi.ignore_symbols: {e}")))
}

/// Compares `base` and `head` shared-library inventories (plus optional `abidiff` outcomes) and
/// applies `[abi]` gating rules.
pub fn compare(
    base: &[LibraryAbi],
    head: &[LibraryAbi],
    cfg: &AbiConfig,
    abidiff: &BTreeMap<String, AbidiffOutcome>,
) -> Result<(Vec<LibraryDiff>, Verdict)> {
    let ignore = build_ignore_set(&cfg.ignore_symbols)?;
    let base_map: BTreeMap<&str, &LibraryAbi> =
        base.iter().map(|l| (l.target.as_str(), l)).collect();
    let head_map: BTreeMap<&str, &LibraryAbi> =
        head.iter().map(|l| (l.target.as_str(), l)).collect();
    let names: BTreeSet<&str> = base_map
        .keys()
        .copied()
        .chain(head_map.keys().copied())
        .collect();

    let mut diffs = Vec::with_capacity(names.len());
    let mut any_breaking = false;

    for name in names {
        let diff = match (base_map.get(name), head_map.get(name)) {
            (Some(b), Some(h)) => {
                let b_syms = filter_syms(b, &ignore);
                let h_syms = filter_syms(h, &ignore);
                let mut removed = Vec::new();
                let mut changed = Vec::new();
                let mut added = Vec::new();

                for (&mangled, bs) in &b_syms {
                    match h_syms.get(mangled) {
                        None => removed.push(SymbolDiff {
                            mangled: bs.mangled.clone(),
                            demangled: bs.demangled.clone(),
                            kind: bs.kind,
                            detail: "exported symbol removed".to_owned(),
                        }),
                        Some(hs) => {
                            if kind_category(bs.kind) != kind_category(hs.kind) {
                                changed.push(SymbolDiff {
                                    mangled: bs.mangled.clone(),
                                    demangled: bs.demangled.clone(),
                                    kind: hs.kind,
                                    detail: format!(
                                        "symbol type changed: {} -> {}",
                                        bs.kind, hs.kind
                                    ),
                                });
                            } else if is_data_object_kind(bs.kind) && is_data_object_kind(hs.kind) {
                                if let (Some(b_sz), Some(h_sz)) = (bs.size, hs.size) {
                                    if b_sz != h_sz {
                                        changed.push(SymbolDiff {
                                            mangled: bs.mangled.clone(),
                                            demangled: bs.demangled.clone(),
                                            kind: hs.kind,
                                            detail: format!(
                                                "object size changed: {b_sz} B -> {h_sz} B"
                                            ),
                                        });
                                    }
                                }
                            }
                        }
                    }
                }
                for (&mangled, hs) in &h_syms {
                    if !b_syms.contains_key(mangled) {
                        added.push(SymbolDiff {
                            mangled: hs.mangled.clone(),
                            demangled: hs.demangled.clone(),
                            kind: hs.kind,
                            detail: "exported symbol added".to_owned(),
                        });
                    }
                }

                let mut reasons = Vec::new();
                if !removed.is_empty() {
                    reasons.push(format!("{} exported symbol(s) removed", removed.len()));
                }
                if !changed.is_empty() {
                    reasons.push(format!("{} exported symbol(s) changed", changed.len()));
                }
                if cfg.fail_on_added && !added.is_empty() {
                    reasons.push(format!(
                        "{} exported symbol(s) added (fail_on_added = true)",
                        added.len()
                    ));
                }

                let mut abidiff_summary = None;
                let mut abidiff_compatible = false;
                if let Some(outcome) = abidiff.get(name) {
                    match outcome {
                        AbidiffOutcome::Unchanged => {}
                        AbidiffOutcome::Compatible(s) => {
                            abidiff_compatible = true;
                            if !s.is_empty() {
                                abidiff_summary = Some(s.clone());
                            }
                        }
                        AbidiffOutcome::Breaking(s) => {
                            reasons.push("abidiff reported incompatible ABI changes".to_owned());
                            if !s.is_empty() {
                                abidiff_summary = Some(s.clone());
                            }
                        }
                    }
                }

                let class = if !reasons.is_empty() {
                    any_breaking = true;
                    AbiClass::Breaking
                } else if !added.is_empty() || abidiff_compatible {
                    AbiClass::Compatible
                } else {
                    AbiClass::Unchanged
                };

                LibraryDiff {
                    target: name.to_owned(),
                    base_count: Some(b_syms.len()),
                    head_count: Some(h_syms.len()),
                    removed,
                    changed,
                    added,
                    abidiff_summary,
                    class,
                    reasons,
                }
            }
            (Some(b), None) => {
                any_breaking = true;
                let b_syms = filter_syms(b, &ignore);
                LibraryDiff {
                    target: name.to_owned(),
                    base_count: Some(b_syms.len()),
                    head_count: None,
                    removed: Vec::new(),
                    changed: Vec::new(),
                    added: Vec::new(),
                    abidiff_summary: None,
                    class: AbiClass::Removed,
                    reasons: vec!["shared library removed".to_owned()],
                }
            }
            (None, Some(h)) => {
                let h_syms = filter_syms(h, &ignore);
                LibraryDiff {
                    target: name.to_owned(),
                    base_count: None,
                    head_count: Some(h_syms.len()),
                    removed: Vec::new(),
                    changed: Vec::new(),
                    added: Vec::new(),
                    abidiff_summary: None,
                    class: AbiClass::Added,
                    reasons: Vec::new(),
                }
            }
            (None, None) => unreachable!("key came from union"),
        };
        diffs.push(diff);
    }

    let verdict = if any_breaking {
        Verdict::GateFailed
    } else {
        Verdict::Pass
    };
    Ok((diffs, verdict))
}

fn filter_syms<'a>(lib: &'a LibraryAbi, ignore: &GlobSet) -> BTreeMap<&'a str, &'a ExportedSymbol> {
    lib.symbols
        .iter()
        .filter(|s| !ignore.is_match(&s.mangled) && !ignore.is_match(&s.demangled))
        .map(|s| (s.mangled.as_str(), s))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANGLED: &str = "\
0000000000004018 0000000000000004 D _ZN3api10global_valE
0000000000001140 0000000000000008 T _ZN3api3addEii
0000000000003dd8 0000000000000028 V _ZTVN3api6WidgetE
0000000000004020 B _end
";

    const DEMANGLED: &str = "\
0000000000004018 0000000000000004 D api::global_val
0000000000001140 0000000000000008 T api::add(int, int)
0000000000003dd8 0000000000000028 V vtable for api::Widget
0000000000004020 B _end
";

    #[test]
    fn parses_nm_dynamic_and_skips_boilerplate() {
        let syms = parse_nm_dynamic(MANGLED, DEMANGLED);
        assert_eq!(syms.len(), 3);
        assert_eq!(syms[0].mangled, "_ZN3api10global_valE");
        assert_eq!(syms[0].demangled, "api::global_val");
        assert_eq!(syms[0].size, Some(4));
        assert_eq!(syms[1].mangled, "_ZN3api3addEii");
        assert_eq!(syms[1].demangled, "api::add(int, int)");
        assert_eq!(syms[2].mangled, "_ZTVN3api6WidgetE");
        assert_eq!(syms[2].size, Some(0x28));
    }

    fn lib(target: &str, syms: Vec<ExportedSymbol>) -> LibraryAbi {
        LibraryAbi {
            target: target.to_owned(),
            artifact: format!("lib{target}.so"),
            artifact_path: PathBuf::from(format!("/b/lib{target}.so")),
            symbols: syms,
        }
    }

    fn sym(mangled: &str, demangled: &str, kind: char, size: Option<u64>) -> ExportedSymbol {
        ExportedSymbol {
            mangled: mangled.to_owned(),
            demangled: demangled.to_owned(),
            kind,
            size,
        }
    }

    #[test]
    fn compare_detects_removed_and_vtable_size_break_but_ignores_code_size() {
        let base = vec![lib(
            "core",
            vec![
                sym("_ZN3api3addEii", "api::add(int, int)", 'T', Some(8)),
                sym("_ZTVN3api6WidgetE", "vtable for api::Widget", 'V', Some(40)),
            ],
        )];

        // Changing function body size (8 -> 32) is NOT an ABI break.
        let head_ok = vec![lib(
            "core",
            vec![
                sym("_ZN3api3addEii", "api::add(int, int)", 'T', Some(32)),
                sym("_ZTVN3api6WidgetE", "vtable for api::Widget", 'V', Some(40)),
                sym("_ZN3api3subEii", "api::sub(int, int)", 'T', Some(8)),
            ],
        )];
        let (diffs, verdict) =
            compare(&base, &head_ok, &AbiConfig::default(), &BTreeMap::new()).unwrap();
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(diffs[0].class, AbiClass::Compatible);
        assert_eq!(diffs[0].added.len(), 1);

        // Strict fail_on_added fails when a symbol is added.
        let strict = AbiConfig {
            fail_on_added: true,
            ..AbiConfig::default()
        };
        let (diffs_strict, verdict_strict) =
            compare(&base, &head_ok, &strict, &BTreeMap::new()).unwrap();
        assert_eq!(verdict_strict, Verdict::GateFailed);
        assert_eq!(diffs_strict[0].class, AbiClass::Breaking);

        // Vtable size growth (40 -> 48) and removed symbol are breaking.
        let head_break = vec![lib(
            "core",
            vec![
                sym("_ZN3api3addEil", "api::add(int, long)", 'T', Some(8)),
                sym("_ZTVN3api6WidgetE", "vtable for api::Widget", 'V', Some(48)),
            ],
        )];
        let (diffs_b, verdict_b) =
            compare(&base, &head_break, &AbiConfig::default(), &BTreeMap::new()).unwrap();
        assert_eq!(verdict_b, Verdict::GateFailed);
        assert_eq!(diffs_b[0].class, AbiClass::Breaking);
        assert_eq!(diffs_b[0].removed.len(), 1);
        assert_eq!(diffs_b[0].changed.len(), 1);
    }

    #[test]
    fn ignore_symbols_globs_filter_mangled_and_demangled() {
        let base = vec![lib(
            "core",
            vec![sym(
                "_ZN3api6detail6helperEv",
                "api::detail::helper()",
                'T',
                Some(16),
            )],
        )];
        let head = vec![lib("core", vec![])];
        let cfg = AbiConfig {
            ignore_symbols: vec!["api::detail::*".into()],
            ..AbiConfig::default()
        };
        let (diffs, verdict) = compare(&base, &head, &cfg, &BTreeMap::new()).unwrap();
        assert_eq!(verdict, Verdict::Pass);
        assert_eq!(diffs[0].class, AbiClass::Unchanged);
    }

    #[test]
    fn classifies_abidiff_exit_bitmask() {
        assert_eq!(
            classify_abidiff(0, "", "").unwrap(),
            AbidiffOutcome::Unchanged
        );
        assert!(matches!(
            classify_abidiff(4, "1 added function\n", "").unwrap(),
            AbidiffOutcome::Compatible(_)
        ));
        assert!(matches!(
            classify_abidiff(12, "1 removed function\n", "").unwrap(),
            AbidiffOutcome::Breaking(_)
        ));
        assert_eq!(
            classify_abidiff(1, "", "bad elf").unwrap_err().exit_code(),
            3
        );
    }
}
