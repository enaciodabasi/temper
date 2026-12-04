//! `temper static`: builds the `static` profile, runs the analyzers over the project units,
//! and gates on new findings (R12, R13, R15, R17, R18, R19, R32, R33).

use std::fs;
use std::path::Path;

use crate::analyzers::{self, Ctx};
use crate::baseline::Baseline;
use crate::build::{self, Profile};
use crate::changed;
use crate::cmd;
use crate::compdb;
use crate::config::{Config, Level, StaticTool};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::findings::{self, Scope};
use crate::project::Project;
use crate::sarif::ToolInfo;
use crate::toolchain::{Probes, Status};

pub struct Options<'a> {
    pub tools: &'a [StaticTool],
    pub update_baseline: bool,
    pub fail_on: Option<Level>,
    pub changed_since: Option<&'a str>,
    pub fix: bool,
    pub jobs: usize,
}

pub fn run(
    project: &Project,
    config: &Config,
    probes: &Probes,
    out: &Path,
    runner: &(dyn Runner + Sync),
    opts: &Options,
) -> Result<Verdict> {
    let changed = opts
        .changed_since
        .map(|since| changed::changed_files(runner, &project.root, since))
        .transpose()?;

    let canonical = |p: &Path| fs::canonicalize(p).map_err(|e| Error::io(p, e));
    let (source, out) = (canonical(&project.source_dir)?, canonical(out)?);
    let dir = out.join("static");
    let scope = Scope::new(&source, &[&out], &config.static_.exclude)?;

    let (units, build_dir) = if let Some(files) = &changed {
        let since = opts.changed_since.expect("changed implies changed_since");
        if files.is_empty() {
            eprintln!("temper: note: no project translation units changed since {since}");
            (Vec::new(), None)
        } else {
            let build_ctx = build::Ctx {
                runner,
                project,
                config: &config.project,
                probes,
                out: &out,
                jobs: opts.jobs,
            };
            let build_dir = build::prepare(&build_ctx, Profile::Static)?;
            let all = compdb::load(&build_dir.join("compile_commands.json"))?;
            let project_units: Vec<_> = compdb::project_units(all, &source, &[&out])
                .into_iter()
                .filter(|u| scope.relative(&u.file).is_some())
                .collect();
            let filtered = changed::filter_units(runner, &build_dir, project_units, files);
            if filtered.fell_back_to_all {
                eprintln!(
                    "temper: note: header changed since {since} without Ninja deps; analyzing all units"
                );
            }
            if filtered.units.is_empty() {
                eprintln!("temper: note: no project translation units changed since {since}");
            }
            (filtered.units, Some(build_dir))
        }
    } else {
        let build_ctx = build::Ctx {
            runner,
            project,
            config: &config.project,
            probes,
            out: &out,
            jobs: opts.jobs,
        };
        let build_dir = build::prepare(&build_ctx, Profile::Static)?;
        let units = compdb::load(&build_dir.join("compile_commands.json"))?;
        // Excluded units are not analyzed at all, so their failures cannot fail the run.
        let units: Vec<_> = compdb::project_units(units, &source, &[&out])
            .into_iter()
            .filter(|u| scope.relative(&u.file).is_some())
            .collect();
        if units.is_empty() {
            eprintln!("temper: note: no project translation units in the compile database");
        }
        (units, Some(build_dir))
    };
    let db_dir = dir.join("compdb-clang");
    compdb::write(&compdb::for_clang(&units), &db_dir)?;

    let clang_tidy_version = match probes.status(crate::toolchain::Tool::ClangTidy) {
        Status::Found(Some(v)) => Some(v.to_string()),
        _ => None,
    };
    let ctx = Ctx {
        runner,
        source: &source,
        out: &out,
        db_dir: &db_dir,
        build_dir: build_dir.as_deref(),
        clang_tidy_version: clang_tidy_version.as_deref(),
        units: &units,
        jobs: opts.jobs,
        config: &config.static_,
        fix: opts.fix,
    };
    let (mut raw, mut tool_errors, mut tools) = (Vec::new(), Vec::new(), Vec::new());
    for &tool in opts.tools {
        let Some(analyzer) = analyzers::analyzer(tool) else {
            eprintln!("temper: note: {tool:?} is not supported by temper static yet; skipped");
            continue;
        };
        let mut skipped = None;
        let mut detected_version = None;
        if !units.is_empty() {
            let output = analyzer.run(&ctx)?;
            raw.extend(output.findings);
            tool_errors.extend(output.errors);
            skipped = output.skipped;
            detected_version = output.version;
        }
        // A skipped analyzer shows why in place of its version.
        let version =
            skipped
                .or(detected_version)
                .unwrap_or_else(|| match probes.status(analyzer.tool()) {
                    Status::Found(Some(v)) => v.to_string(),
                    _ => "unknown".to_owned(),
                });
        tools.push(ToolInfo {
            name: analyzer.name().into(),
            version,
        });
    }

    let mut findings = findings::normalize(raw, &scope);
    // A baseline from a run where a tool failed would silently drop that tool's findings.
    let update = opts.update_baseline && tool_errors.is_empty();
    let baseline = if update {
        let baseline = Baseline::from_findings(&findings);
        baseline.write(&project.root)?;
        Some(baseline)
    } else {
        Baseline::load(&project.root)?
    };
    if let Some(baseline) = &baseline {
        baseline.apply(&mut findings);
    }
    let verdict = if update {
        Verdict::Pass
    } else {
        findings::gate(&findings, opts.fail_on.unwrap_or(config.static_.fail_on))
    };

    cmd::write_findings_report(
        "static",
        &out,
        &source,
        verdict,
        &tools,
        &findings,
        &tool_errors,
        None,
    )?;
    let new = findings
        .iter()
        .filter(|f| f.state == findings::State::New)
        .count();
    eprintln!(
        "temper static: {} findings ({new} new); report in {}",
        findings.len(),
        dir.join("report.md").display()
    );

    if tool_errors.is_empty() {
        Ok(verdict)
    } else {
        let skipped = if opts.update_baseline {
            "; baseline not updated"
        } else {
            ""
        };
        Err(Error::Environment(format!(
            "{} analyzer run(s) failed{skipped}; see {}",
            tool_errors.len(),
            dir.join("report.md").display()
        )))
    }
}
