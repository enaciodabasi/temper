//! `temper doctor`: reports the project, compilers and tools, and fails when an enabled
//! subcommand lacks a tool (R7, R9).

use std::path::Path;

use crate::config::Config;
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::{CxxStandard, Project};
use crate::toolchain::{self, Compiler, Need, Probes, Status, Tool};

pub fn run(
    project: &Project,
    config: &Config,
    out_dir: &Path,
    runner: &dyn Runner,
) -> Result<Verdict> {
    let cwd = &project.root;
    let probes = Probes::run(runner, cwd, Tool::all())?;
    let generator = toolchain::generator(&config.project, &probes);
    let preset = config.project.preset.as_deref().unwrap_or_default();
    let cc = compiler(runner, cwd, "CC", "cc")?;
    let cxx = compiler(runner, cwd, "CXX", "c++")?;
    let standard = project.cxx_standard(out_dir);

    println!("project:      {}", project.source_dir.display());
    println!(
        "generator:    {}",
        generator.unwrap_or_else(|| format!("from preset {preset}"))
    );
    println!("c compiler:   {}", describe(&cc));
    println!("c++ compiler: {}", describe(&cxx));
    match &standard {
        Some((std, db)) => println!("c++ standard: {std} (from {})", db.display()),
        None => println!("c++ standard: unknown (run a profile build)"),
    }
    println!("tools:");
    for tool in Tool::all() {
        let state = match probes.status(tool) {
            Status::Found(Some(v)) => v.to_string(),
            Status::Found(None) => "found, version unknown".to_owned(),
            Status::Missing => "missing".to_owned(),
        };
        let optional = if matches!(
            tool,
            Tool::Taskset
                | Tool::Ccache
                | Tool::Sccache
                | Tool::ClangFormat
                | Tool::Iwyu
                | Tool::Valgrind
        ) {
            " (optional)"
        } else {
            ""
        };
        println!("  {:<20} {state}{optional}", tool.program());
    }

    let launcher = toolchain::launcher_need(&config.project);
    let with_launcher = |mut needs: Vec<Need>| {
        needs.extend(launcher);
        needs
    };
    let subcommands = [
        (
            "static",
            with_launcher(toolchain::static_needs(&config.static_.tools)),
        ),
        (
            "dynamic",
            with_launcher(toolchain::dynamic_needs(&config.dynamic.profiles)),
        ),
        ("bench", with_launcher(toolchain::bench_needs())),
    ];
    // Each unmet need, with every subcommand that has it, in first-seen order.
    let mut unmet: Vec<(Need, Vec<&str>)> = Vec::new();
    for (name, needs) in &subcommands {
        let missing = probes.unmet(needs);
        let state = if missing.is_empty() {
            "ok".to_owned()
        } else {
            let names: Vec<_> = missing.iter().map(Need::to_string).collect();
            format!("missing {}", names.join(", "))
        };
        println!("{:<13} {state}", format!("{name}:"));
        for need in missing {
            match unmet.iter_mut().find(|(n, _)| *n == need) {
                Some((_, users)) => users.push(name),
                None => unmet.push((need, vec![name])),
            }
        }
    }

    if let (Some((std, _)), Some(cxx)) = (&standard, &cxx) {
        if *std >= CxxStandard::CXX23 && cxx.lacks_cxx23() {
            eprintln!(
                "warning: the project uses {std}, which needs GCC 13 or Clang 17 or newer; {cxx}"
            );
        }
    }
    if unmet.is_empty() {
        return Ok(Verdict::Pass);
    }
    let messages: Vec<_> = unmet
        .iter()
        .map(|(need, users)| need.message(users))
        .collect();
    Err(Error::Environment(messages.join("\n")))
}

/// The compiler named by `var`, else `default`.
fn compiler(runner: &dyn Runner, cwd: &Path, var: &str, default: &str) -> Result<Option<Compiler>> {
    let program = std::env::var(var).unwrap_or_else(|_| default.to_owned());
    Compiler::probe(runner, cwd, &program)
}

fn describe(compiler: &Option<Compiler>) -> String {
    compiler
        .as_ref()
        .map_or_else(|| "missing".to_owned(), Compiler::to_string)
}
