//! `temper doctor`: reports the project, compilers and tools, and fails when an enabled
//! subcommand lacks a tool (R7, R9).

use std::path::Path;

use crate::config::{Config, RemoteConfig};
use crate::error::{Error, Result, Verdict};
use crate::exec::Runner;
use crate::project::{CxxStandard, Project};
use crate::remote::{SshSession, probe_remote};
use crate::toolchain::{self, Compiler, Need, Probes, Status, Tool};

pub fn run(
    project: &Project,
    config: &Config,
    out_dir: &Path,
    runner: &dyn Runner,
    remotes: &[(&str, &RemoteConfig)],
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
                | Tool::LlvmNm
                | Tool::Nm
                | Tool::LlvmStrip
                | Tool::Strip
                | Tool::Bloaty
                | Tool::Abidiff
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
            with_launcher(toolchain::dynamic_needs(
                &config.dynamic.profiles,
                !config.dynamic.target.is_empty(),
            )),
        ),
        (
            "bench",
            if config.bench.skip_build {
                toolchain::bench_needs(true, false)
            } else {
                with_launcher(toolchain::bench_needs(false, false))
            },
        ),
        ("size", with_launcher(toolchain::size_needs(false))),
        ("abi", with_launcher(toolchain::abi_needs(false))),
        ("build-time", toolchain::build_time_needs(false)),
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
    let mem_missing = probes.unmet(&toolchain::mem_needs(
        false,
        !config.dynamic.target.is_empty(),
    ));
    let mem_state = if mem_missing.is_empty() {
        "ok".to_owned()
    } else {
        let names: Vec<_> = mem_missing.iter().map(Need::to_string).collect();
        format!("missing {} (optional)", names.join(", "))
    };
    println!("{:<13} {mem_state}", "mem:");

    if let (Some((std, _)), Some(cxx)) = (&standard, &cxx) {
        if *std >= CxxStandard::CXX23 && cxx.lacks_cxx23() {
            eprintln!(
                "warning: the project uses {std}, which needs GCC 13 or Clang 17 or newer; {cxx}"
            );
        }
    }
    for &(remote_name, remote_cfg) in remotes {
        check_remote(project, config, runner, remote_name, remote_cfg)?;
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

fn check_remote(
    project: &Project,
    config: &Config,
    runner: &dyn Runner,
    name: &str,
    remote: &RemoteConfig,
) -> Result<()> {
    let eff_project = config.project.for_remote(remote);
    if let Some(tc) = &eff_project.toolchain_file {
        let resolved = if tc.is_absolute() {
            tc.clone()
        } else {
            project.root.join(tc)
        };
        if !resolved.is_file() {
            return Err(Error::Environment(format!(
                "remote '{name}': toolchain file {} not found",
                resolved.display()
            )));
        }
    }
    let session = SshSession::connect(runner, name, remote, &project.root)?;
    let cpu = remote.cpu.or(config.bench.cpu);
    let info = probe_remote(&session, cpu)?;

    println!("remote:       {name} ({})", remote.host);
    println!("  arch:       {} (kernel {})", info.arch, info.kernel);
    if let Some(model) = &info.cpu_model {
        println!("  cpu:        {model}");
    }
    if let Some(mhz) = info.thermal.max_freq_mhz {
        println!("  max freq:   {mhz:.0} MHz");
    }
    if let Some(temp) = info.thermal.max_temp_c {
        println!("  temp:       {temp:.1} °C");
    }
    println!(
        "  taskset:    {}",
        if info.has_taskset {
            "found"
        } else {
            "missing (optional)"
        }
    );
    let gov = if info.noise.governors.is_empty() {
        "unknown".to_owned()
    } else {
        info.noise.governors.join(", ")
    };
    println!("  governor:   {gov}");
    if let Some(tc) = &eff_project.toolchain_file {
        println!("  toolchain:  {}", tc.display());
    }
    for warning in info.noise.warnings() {
        eprintln!("warning: remote '{name}': {warning}");
    }
    Ok(())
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
