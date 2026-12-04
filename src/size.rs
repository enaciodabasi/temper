//! Binary size and bloat measurement, comparison, and gating.
//!
//! Uses `llvm-size` or GNU `size` (`-A` SysV format) for section breakdowns, `llvm-nm` or GNU
//! `nm` (`-C --size-sort --print-size -r`) for demangled symbol attribution, and `llvm-strip` or
//! GNU `strip` for stripped on-disk sizes.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{Value, json};

use crate::analyzers::failure;
use crate::bench::discover::BinaryTarget;
use crate::config::SizeConfig;
use crate::error::{Error, Result, Verdict};
use crate::exec::{Cmd, Runner};
use crate::toolchain::Tool;

/// Non-debug section size breakdown from `size -A` / `llvm-size -A`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sections {
    pub text: u64,
    pub rodata: u64,
    pub data: u64,
    pub bss: u64,
    pub other: u64,
    pub total: u64,
}

impl Sections {
    pub fn json(&self) -> Value {
        json!({
            "text": self.text,
            "rodata": self.rodata,
            "data": self.data,
            "bss": self.bss,
            "other": self.other,
            "total": self.total,
        })
    }
}

/// One symbol's size contribution from `nm -C --size-sort --print-size -r`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: char,
    pub bytes: u64,
    pub is_template: bool,
}

impl SymbolEntry {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "kind": self.kind.to_string(),
            "bytes": self.bytes,
            "is_template": self.is_template,
        })
    }
}

/// Measured size metrics for one built executable or shared library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetSize {
    pub target: String,
    pub kind: String,
    pub artifact: String,
    pub file_bytes: u64,
    pub stripped_bytes: Option<u64>,
    pub sections: Sections,
    pub top_symbols: Vec<SymbolEntry>,
    /// Full symbol map (`name -> (kind, total_bytes)`) for exact `--base` symbol diffs.
    pub all_symbols: BTreeMap<String, (char, u64)>,
}

impl TargetSize {
    /// Primary size used for absolute `max_bytes` gating: stripped on-disk size when available,
    /// otherwise non-debug section total.
    pub fn primary_bytes(&self) -> u64 {
        self.stripped_bytes.unwrap_or(self.sections.total)
    }

    pub fn json(&self) -> Value {
        let mut obj = json!({
            "target": self.target,
            "kind": self.kind,
            "artifact": self.artifact,
            "file_bytes": self.file_bytes,
            "sections": self.sections.json(),
            "top_symbols": self.top_symbols.iter().map(SymbolEntry::json).collect::<Vec<_>>(),
        });
        if let Some(stripped) = self.stripped_bytes {
            obj["stripped_bytes"] = json!(stripped);
        }
        obj
    }
}

/// Per-symbol size change between base and head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolDelta {
    pub name: String,
    pub kind: char,
    pub base_bytes: u64,
    pub head_bytes: u64,
    pub delta_bytes: i64,
    pub is_template: bool,
}

impl SymbolDelta {
    pub fn json(&self) -> Value {
        json!({
            "name": self.name,
            "kind": self.kind.to_string(),
            "base_bytes": self.base_bytes,
            "head_bytes": self.head_bytes,
            "delta_bytes": self.delta_bytes,
            "is_template": self.is_template,
        })
    }
}

/// Comparison verdict for a single binary target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SizeClass {
    Pass,
    Regression,
    Improved,
    Added,
    Removed,
}

impl SizeClass {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "pass",
            Self::Regression => "regression",
            Self::Improved => "improved",
            Self::Added => "added",
            Self::Removed => "removed",
        }
    }
}

/// Per-target comparison between base and head revisions.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetDelta {
    pub target: String,
    pub kind: String,
    pub base_total: Option<u64>,
    pub head_total: Option<u64>,
    pub delta_total: Option<i64>,
    pub delta_pct: Option<f64>,
    pub base_stripped: Option<u64>,
    pub head_stripped: Option<u64>,
    pub delta_stripped: Option<i64>,
    pub base_file: Option<u64>,
    pub head_file: Option<u64>,
    pub delta_file: Option<i64>,
    pub delta_text: Option<i64>,
    pub delta_rodata: Option<i64>,
    pub delta_data: Option<i64>,
    pub delta_bss: Option<i64>,
    pub class: SizeClass,
    pub reasons: Vec<String>,
    pub top_symbol_deltas: Vec<SymbolDelta>,
}

impl TargetDelta {
    pub fn json(&self) -> Value {
        json!({
            "target": self.target,
            "kind": self.kind,
            "base_total": self.base_total,
            "head_total": self.head_total,
            "delta_total": self.delta_total,
            "delta_pct": self.delta_pct,
            "base_stripped": self.base_stripped,
            "head_stripped": self.head_stripped,
            "delta_stripped": self.delta_stripped,
            "base_file": self.base_file,
            "head_file": self.head_file,
            "delta_file": self.delta_file,
            "delta_text": self.delta_text,
            "delta_rodata": self.delta_rodata,
            "delta_data": self.delta_data,
            "delta_bss": self.delta_bss,
            "class": self.class.as_str(),
            "reasons": self.reasons,
            "top_symbol_deltas": self
                .top_symbol_deltas
                .iter()
                .map(SymbolDelta::json)
                .collect::<Vec<_>>(),
        })
    }
}

/// Tools used for measuring one binary.
pub struct Tools {
    pub size: Tool,
    pub nm: Option<Tool>,
    pub strip: Option<Tool>,
}

/// Measures section sizes, file size, optional stripped size, and top symbols for `target`.
pub fn measure_target(
    runner: &dyn Runner,
    cwd: &Path,
    tmp_dir: &Path,
    build_dir: &Path,
    target: &BinaryTarget,
    tools: &Tools,
    top_symbols: usize,
) -> Result<TargetSize> {
    let artifact_path = &target.artifact;
    let file_bytes = fs::metadata(artifact_path)
        .map_err(|e| Error::io(artifact_path, e))?
        .len();

    let size_out = runner.run(
        &Cmd::new(tools.size.program(), cwd)
            .arg("-A")
            .arg(artifact_path.to_string_lossy().into_owned()),
    )?;
    if !size_out.success() {
        return Err(Error::Environment(format!(
            "{} failed on {}: {}",
            tools.size.program(),
            artifact_path.display(),
            failure(&size_out)
        )));
    }
    let sections = parse_size_sysv(&String::from_utf8_lossy(&size_out.stdout));

    let stripped_bytes = match tools.strip {
        Some(strip_tool) => measure_stripped(runner, cwd, tmp_dir, strip_tool, artifact_path)?,
        None => None,
    };

    let all_symbols = match tools.nm {
        Some(nm_tool) => {
            let nm_out = runner.run(&Cmd::new(nm_tool.program(), cwd).args([
                "-C",
                "--size-sort",
                "--print-size",
                "-r",
                &artifact_path.to_string_lossy(),
            ]))?;
            if nm_out.success() {
                parse_nm(&String::from_utf8_lossy(&nm_out.stdout))
            } else {
                // Stripped or symbol-less binaries may return exit 1 ("no symbols").
                BTreeMap::new()
            }
        }
        None => BTreeMap::new(),
    };

    let top = top_entries(&all_symbols, top_symbols);
    let rel_artifact = artifact_path
        .strip_prefix(build_dir)
        .unwrap_or(artifact_path)
        .to_string_lossy()
        .into_owned();

    Ok(TargetSize {
        target: target.name.clone(),
        kind: target.kind.as_str().to_owned(),
        artifact: rel_artifact,
        file_bytes,
        stripped_bytes,
        sections,
        top_symbols: top,
        all_symbols,
    })
}

fn measure_stripped(
    runner: &dyn Runner,
    cwd: &Path,
    tmp_dir: &Path,
    strip_tool: Tool,
    artifact: &Path,
) -> Result<Option<u64>> {
    fs::create_dir_all(tmp_dir).map_err(|e| Error::io(tmp_dir, e))?;
    let name = artifact
        .file_name()
        .map_or_else(|| "binary".to_owned(), |n| n.to_string_lossy().into_owned());
    let stripped_path = tmp_dir.join(format!("{name}.stripped"));
    let _ = fs::remove_file(&stripped_path);
    let out = runner.run(&Cmd::new(strip_tool.program(), cwd).args([
        "-o",
        &stripped_path.to_string_lossy(),
        &artifact.to_string_lossy(),
    ]))?;
    let len = if out.success() {
        fs::metadata(&stripped_path).ok().map(|m| m.len())
    } else {
        None
    };
    let _ = fs::remove_file(&stripped_path);
    Ok(len)
}

/// Parses SysV (`-A`) output from GNU `size` or `llvm-size`, excluding `.debug*` / `.zdebug*`
/// sections so totals reflect loadable/runtime footprint rather than debug info.
pub fn parse_size_sysv(output: &str) -> Sections {
    let mut s = Sections::default();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.ends_with(':')
            || trimmed.starts_with("section ")
            || trimmed.starts_with("section\t")
            || trimmed.starts_with("Total ")
            || trimmed.starts_with("Total\t")
        {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let (Some(name), Some(size_str)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Ok(bytes) = size_str.parse::<u64>() else {
            continue;
        };
        if name.starts_with(".debug") || name.starts_with(".zdebug") {
            continue;
        }
        if name == ".text" || name.starts_with(".text.") {
            s.text += bytes;
        } else if name == ".rodata" || name.starts_with(".rodata.") {
            s.rodata += bytes;
        } else if name == ".data" || name.starts_with(".data.") {
            s.data += bytes;
        } else if name == ".bss" || name.starts_with(".bss.") {
            s.bss += bytes;
        } else {
            s.other += bytes;
        }
    }
    s.total = s.text + s.rodata + s.data + s.bss + s.other;
    s
}

/// Parses `nm -C --size-sort --print-size -r` (or `llvm-nm`) output into a symbol map.
/// Deduplicates exact `(address, name)` aliases (e.g. C++ `D1`/`D2` destructors at the same
/// address) and sums sizes for identically named symbols at distinct addresses.
pub fn parse_nm(output: &str) -> BTreeMap<String, (char, u64)> {
    let mut seen_aliases: BTreeSet<(u64, String)> = BTreeSet::new();
    let mut totals: BTreeMap<String, (char, u64)> = BTreeMap::new();
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Format: <hex_addr> <hex_size> <type_char> <demangled_name...>
        let Some((addr, size, kind, name)) = parse_nm_line(trimmed) else {
            continue;
        };
        if size == 0 || name.is_empty() {
            continue;
        }
        if !seen_aliases.insert((addr, name.to_owned())) {
            continue;
        }
        totals
            .entry(name.to_owned())
            .and_modify(|e| e.1 += size)
            .or_insert((kind, size));
    }
    totals
}

fn parse_nm_line(line: &str) -> Option<(u64, u64, char, &str)> {
    let line = line.trim_start();
    let (addr_s, rest) = split_token(line)?;
    let (size_s, rest) = split_token(rest)?;
    let (kind_s, name) = split_token(rest)?;
    let addr = u64::from_str_radix(addr_s, 16).ok()?;
    let size = u64::from_str_radix(size_s, 16).ok()?;
    let mut chars = kind_s.chars();
    let kind = chars.next()?;
    if chars.next().is_some() {
        return None;
    }
    Some((addr, size, kind, name.trim()))
}

fn split_token(s: &str) -> Option<(&str, &str)> {
    let s = s.trim_start();
    let idx = s.find(char::is_whitespace)?;
    Some((&s[..idx], s[idx..].trim_start()))
}

fn is_template_symbol(name: &str) -> bool {
    name.contains('<') && name.contains('>')
}

fn top_entries(symbols: &BTreeMap<String, (char, u64)>, limit: usize) -> Vec<SymbolEntry> {
    let mut list: Vec<SymbolEntry> = symbols
        .iter()
        .map(|(name, &(kind, bytes))| SymbolEntry {
            name: name.clone(),
            kind,
            bytes,
            is_template: is_template_symbol(name),
        })
        .collect();
    list.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    list.truncate(limit);
    list
}

/// Evaluates absolute `max_bytes` gating for head-only runs.
pub fn gate_head_only(targets: &[TargetSize], cfg: &SizeConfig) -> (Verdict, Vec<String>) {
    let Some(limit) = cfg.max_bytes else {
        return (Verdict::Pass, Vec::new());
    };
    let mut violations = Vec::new();
    for t in targets {
        let primary = t.primary_bytes();
        if primary > limit {
            violations.push(format!(
                "{}: {} B exceeds max_bytes {} B",
                t.target, primary, limit
            ));
        }
    }
    let verdict = if violations.is_empty() {
        Verdict::Pass
    } else {
        Verdict::GateFailed
    };
    (verdict, violations)
}

/// Compares `base` and `head` target measurements and applies `[size]` regression gates.
pub fn compare(
    base: &[TargetSize],
    head: &[TargetSize],
    cfg: &SizeConfig,
) -> (Vec<TargetDelta>, Verdict) {
    let base_map: BTreeMap<&str, &TargetSize> =
        base.iter().map(|t| (t.target.as_str(), t)).collect();
    let head_map: BTreeMap<&str, &TargetSize> =
        head.iter().map(|t| (t.target.as_str(), t)).collect();
    let names: BTreeSet<&str> = base_map
        .keys()
        .copied()
        .chain(head_map.keys().copied())
        .collect();

    let mut deltas = Vec::with_capacity(names.len());
    let mut any_regression = false;

    for name in names {
        let delta = match (base_map.get(name), head_map.get(name)) {
            (Some(b), Some(h)) => {
                let d_total = h.sections.total as i64 - b.sections.total as i64;
                let pct = if b.sections.total > 0 {
                    (d_total as f64 / b.sections.total as f64) * 100.0
                } else if h.sections.total > 0 {
                    100.0
                } else {
                    0.0
                };
                let mut reasons = Vec::new();
                if d_total > 0 && pct > cfg.max_delta_pct {
                    reasons.push(format!(
                        "{pct:+.2}% exceeds max_delta_pct {:.2}%",
                        cfg.max_delta_pct
                    ));
                }
                if let Some(lim) = cfg.max_delta_bytes {
                    if d_total > 0 && d_total as u64 > lim {
                        reasons.push(format!("{d_total:+} B exceeds max_delta_bytes {lim} B"));
                    }
                }
                if let Some(lim) = cfg.max_bytes {
                    let primary = h.primary_bytes();
                    if primary > lim {
                        reasons.push(format!("{primary} B exceeds max_bytes {lim} B"));
                    }
                }
                let class = if !reasons.is_empty() {
                    any_regression = true;
                    SizeClass::Regression
                } else if d_total < 0 && pct.abs() >= 0.1 {
                    SizeClass::Improved
                } else {
                    SizeClass::Pass
                };
                let d_stripped = match (b.stripped_bytes, h.stripped_bytes) {
                    (Some(bs), Some(hs)) => Some(hs as i64 - bs as i64),
                    _ => None,
                };
                TargetDelta {
                    target: name.to_owned(),
                    kind: h.kind.clone(),
                    base_total: Some(b.sections.total),
                    head_total: Some(h.sections.total),
                    delta_total: Some(d_total),
                    delta_pct: Some(pct),
                    base_stripped: b.stripped_bytes,
                    head_stripped: h.stripped_bytes,
                    delta_stripped: d_stripped,
                    base_file: Some(b.file_bytes),
                    head_file: Some(h.file_bytes),
                    delta_file: Some(h.file_bytes as i64 - b.file_bytes as i64),
                    delta_text: Some(h.sections.text as i64 - b.sections.text as i64),
                    delta_rodata: Some(h.sections.rodata as i64 - b.sections.rodata as i64),
                    delta_data: Some(h.sections.data as i64 - b.sections.data as i64),
                    delta_bss: Some(h.sections.bss as i64 - b.sections.bss as i64),
                    class,
                    reasons,
                    top_symbol_deltas: diff_symbols(
                        &b.all_symbols,
                        &h.all_symbols,
                        cfg.top_symbols,
                    ),
                }
            }
            (None, Some(h)) => {
                let mut reasons = Vec::new();
                if let Some(lim) = cfg.max_bytes {
                    let primary = h.primary_bytes();
                    if primary > lim {
                        reasons.push(format!("{primary} B exceeds max_bytes {lim} B"));
                    }
                }
                let class = if !reasons.is_empty() {
                    any_regression = true;
                    SizeClass::Regression
                } else {
                    SizeClass::Added
                };
                TargetDelta {
                    target: name.to_owned(),
                    kind: h.kind.clone(),
                    base_total: None,
                    head_total: Some(h.sections.total),
                    delta_total: None,
                    delta_pct: None,
                    base_stripped: None,
                    head_stripped: h.stripped_bytes,
                    delta_stripped: None,
                    base_file: None,
                    head_file: Some(h.file_bytes),
                    delta_file: None,
                    delta_text: None,
                    delta_rodata: None,
                    delta_data: None,
                    delta_bss: None,
                    class,
                    reasons,
                    top_symbol_deltas: diff_symbols(
                        &BTreeMap::new(),
                        &h.all_symbols,
                        cfg.top_symbols,
                    ),
                }
            }
            (Some(b), None) => TargetDelta {
                target: name.to_owned(),
                kind: b.kind.clone(),
                base_total: Some(b.sections.total),
                head_total: None,
                delta_total: None,
                delta_pct: None,
                base_stripped: b.stripped_bytes,
                head_stripped: None,
                delta_stripped: None,
                base_file: Some(b.file_bytes),
                head_file: None,
                delta_file: None,
                delta_text: None,
                delta_rodata: None,
                delta_data: None,
                delta_bss: None,
                class: SizeClass::Removed,
                reasons: Vec::new(),
                top_symbol_deltas: Vec::new(),
            },
            (None, None) => unreachable!("key came from union"),
        };
        deltas.push(delta);
    }

    let verdict = if any_regression {
        Verdict::GateFailed
    } else {
        Verdict::Pass
    };
    (deltas, verdict)
}

fn diff_symbols(
    base: &BTreeMap<String, (char, u64)>,
    head: &BTreeMap<String, (char, u64)>,
    limit: usize,
) -> Vec<SymbolDelta> {
    let names: BTreeSet<&str> = base
        .keys()
        .map(String::as_str)
        .chain(head.keys().map(String::as_str))
        .collect();
    let mut deltas = Vec::new();
    for name in names {
        let b = base.get(name).copied();
        let h = head.get(name).copied();
        let base_bytes = b.map_or(0, |(_, sz)| sz);
        let head_bytes = h.map_or(0, |(_, sz)| sz);
        let delta_bytes = head_bytes as i64 - base_bytes as i64;
        if delta_bytes == 0 {
            continue;
        }
        let kind = h.or(b).map_or('?', |(k, _)| k);
        deltas.push(SymbolDelta {
            name: name.to_owned(),
            kind,
            base_bytes,
            head_bytes,
            delta_bytes,
            is_template: is_template_symbol(name),
        });
    }
    // Sort by largest absolute change first, preferring growth on ties.
    deltas.sort_by(|a, b| {
        b.delta_bytes
            .unsigned_abs()
            .cmp(&a.delta_bytes.unsigned_abs())
            .then_with(|| b.delta_bytes.cmp(&a.delta_bytes))
            .then_with(|| a.name.cmp(&b.name))
    });
    deltas.truncate(limit);
    deltas
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SIZE_SYSV: &str = r#"
/tmp/t  :
section              size    addr
.interp                28     792
.text                 721    4384
.text.unlikely         40    5105
.rodata                32    8192
.rodata.str1.1         16    8224
.data                  24   16384
.bss                  280   16448
.eh_frame             280    8304
.debug_info         12345       0
.zdebug_line          500       0
Total               14266
"#;

    const SAMPLE_NM: &str = r#"
0000000000001180 0000000000000124 T main
0000000000004040 0000000000000110 B std::cout@GLIBCXX_3.4
00000000000013a0 0000000000000021 W std::_Vector_base<int, std::allocator<int>>::~_Vector_base()
00000000000013a0 0000000000000021 W std::_Vector_base<int, std::allocator<int>>::~_Vector_base()
00000000000013d0 0000000000000021 W std::_Vector_base<double, std::allocator<double>>::~_Vector_base()
0000000000001310 0000000000000000 t register_tm_clones
"#;

    #[test]
    fn parses_sysv_size_and_excludes_debug_sections() {
        let s = parse_size_sysv(SAMPLE_SIZE_SYSV);
        assert_eq!(s.text, 761);
        assert_eq!(s.rodata, 48);
        assert_eq!(s.data, 24);
        assert_eq!(s.bss, 280);
        assert_eq!(s.other, 308); // .interp (28) + .eh_frame (280)
        assert_eq!(s.total, 761 + 48 + 24 + 280 + 308);
    }

    #[test]
    fn parses_nm_deduplicates_aliases_and_flags_templates() {
        let syms = parse_nm(SAMPLE_NM);
        assert_eq!(syms.get("main"), Some(&('T', 0x124)));
        // Alias at same address 0x13a0 is counted once, not twice.
        assert_eq!(
            syms.get("std::_Vector_base<int, std::allocator<int>>::~_Vector_base()"),
            Some(&('W', 0x21))
        );
        // Zero-size symbol is skipped.
        assert!(!syms.contains_key("register_tm_clones"));

        let top = top_entries(&syms, 10);
        assert_eq!(top[0].name, "main");
        assert!(!top[0].is_template);
        let tpl = top
            .iter()
            .find(|e| e.name.contains("_Vector_base<int"))
            .unwrap();
        assert!(tpl.is_template);
    }

    fn make_target(
        name: &str,
        total: u64,
        stripped: Option<u64>,
        syms: &[(&str, u64)],
    ) -> TargetSize {
        let all_symbols: BTreeMap<String, (char, u64)> = syms
            .iter()
            .map(|&(n, sz)| (n.to_owned(), ('T', sz)))
            .collect();
        TargetSize {
            target: name.to_owned(),
            kind: "executable".to_owned(),
            artifact: name.to_owned(),
            file_bytes: total + 1000,
            stripped_bytes: stripped,
            sections: Sections {
                text: total,
                total,
                ..Sections::default()
            },
            top_symbols: top_entries(&all_symbols, 10),
            all_symbols,
        }
    }

    #[test]
    fn compare_gates_pct_bytes_and_absolute_max() {
        let base = vec![make_target("app", 10_000, Some(9_000), &[("main", 200)])];
        let head = vec![make_target(
            "app",
            10_800,
            Some(9_800),
            &[("main", 200), ("foo<int>()", 800)],
        )];

        // +8.0% > default 5.0% -> Regression
        let cfg = SizeConfig::default();
        let (deltas, verdict) = compare(&base, &head, &cfg);
        assert_eq!(verdict, Verdict::GateFailed);
        assert_eq!(deltas[0].class, SizeClass::Regression);
        assert_eq!(deltas[0].delta_total, Some(800));
        assert_eq!(deltas[0].top_symbol_deltas.len(), 1);
        assert_eq!(deltas[0].top_symbol_deltas[0].name, "foo<int>()");
        assert!(deltas[0].top_symbol_deltas[0].is_template);

        // Raising max_delta_pct to 10% passes, unless max_delta_bytes = 500 triggers.
        let cfg_pct = SizeConfig {
            max_delta_pct: 10.0,
            ..SizeConfig::default()
        };
        let (_, v_pass) = compare(&base, &head, &cfg_pct);
        assert_eq!(v_pass, Verdict::Pass);

        let cfg_bytes = SizeConfig {
            max_delta_pct: 10.0,
            max_delta_bytes: Some(500),
            ..SizeConfig::default()
        };
        let (deltas_b, v_fail) = compare(&base, &head, &cfg_bytes);
        assert_eq!(v_fail, Verdict::GateFailed);
        assert!(
            deltas_b[0]
                .reasons
                .iter()
                .any(|r| r.contains("max_delta_bytes"))
        );
    }

    #[test]
    fn head_only_gates_max_bytes() {
        let targets = vec![make_target("app", 20_000, Some(15_000), &[])];
        let cfg_ok = SizeConfig {
            max_bytes: Some(16_000),
            ..SizeConfig::default()
        };
        assert_eq!(gate_head_only(&targets, &cfg_ok).0, Verdict::Pass);

        let cfg_fail = SizeConfig {
            max_bytes: Some(14_000),
            ..SizeConfig::default()
        };
        let (verdict, reasons) = gate_head_only(&targets, &cfg_fail);
        assert_eq!(verdict, Verdict::GateFailed);
        assert_eq!(reasons.len(), 1);
    }
}
