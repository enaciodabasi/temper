//! temper: static analysis, sanitizers, coverage and benchmarks for CMake C++ projects.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

pub mod abi;
pub mod analyzers;
pub mod annotations;
pub mod baseline;
pub mod bench;
pub mod build;
pub mod build_time;
pub mod changed;
pub mod cmd;
pub mod compdb;
pub mod config;
pub mod docker;
pub mod dynamic;
pub mod error;
pub mod exec;
pub mod findings;
pub mod mem;
pub mod output;
pub mod project;
pub mod remote;
pub mod report;
pub mod sarif;
pub mod size;
pub mod toolchain;

pub use error::{Error, Result, Verdict};

use annotations::AnnotationsMode;
use config::{CheckStage, DynamicProfile, Level, StaticTool};
use exec::ProcessRunner;
use project::Project;

#[derive(Debug, Parser)]
#[command(name = "temper", version, about)]
pub struct Cli {
    /// Project root.
    #[arg(short = 'C', global = true, value_name = "DIR", default_value = ".")]
    pub root: PathBuf,
    /// Output directory [default: <DIR>/.temper/out].
    #[arg(long, global = true, value_name = "DIR")]
    pub out: Option<PathBuf>,
    /// Parallel jobs [default: number of CPUs].
    #[arg(long, global = true, value_name = "N")]
    pub jobs: Option<NonZeroUsize>,
    /// Configuration file [default: <DIR>/temper.toml].
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,
    /// More output; repeat for more.
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    pub verbose: u8,
    /// Run inside the pinned temper Docker image with bind mounts and UID mapping.
    #[arg(long, global = true)]
    pub docker: bool,
    /// Docker image to use (implies --docker) [env: TEMPER_IMAGE, default: temper].
    #[arg(long, global = true, value_name = "IMAGE")]
    pub docker_image: Option<String>,
    /// GitHub Actions inline PR annotations (auto: when GITHUB_ACTIONS=true, github, none).
    #[arg(long, global = true, value_enum, default_value_t = AnnotationsMode::Auto)]
    pub annotations: AnnotationsMode,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Scaffold temper.toml (and optionally a starter CI workflow) for a CMake project.
    Init {
        /// Overwrite existing files.
        #[arg(long)]
        force: bool,
        /// Also write .github/workflows/temper.yml.
        #[arg(long)]
        ci: bool,
    },
    /// Report the project, compilers and tools.
    Doctor {
        /// Also probe one or more named [remotes.<NAME>] SSH boards (comma-separated).
        #[arg(long, value_delimiter = ',', value_name = "NAME")]
        remote: Vec<String>,
    },
    /// Run static analyzers and gate on new findings.
    Static {
        #[arg(long, value_delimiter = ',')]
        tools: Vec<StaticTool>,
        #[arg(long)]
        update_baseline: bool,
        #[arg(long)]
        fail_on: Option<Level>,
        /// Analyze only translation units changed since REF (and those including changed headers).
        #[arg(long, value_name = "REF")]
        changed_since: Option<String>,
        /// Apply automatic fixes in place (supported by clang-format and clang-tidy).
        #[arg(long)]
        fix: bool,
    },
    /// Run the test suite under sanitizer and coverage profiles.
    Dynamic {
        #[arg(long, value_delimiter = ',')]
        profiles: Vec<DynamicProfile>,
        /// Cross-compile locally and execute tests on a named [remotes.<NAME>] SSH board.
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
        /// Compute and gate diff line coverage on lines changed since REF.
        #[arg(long, value_name = "REF")]
        changed_since: Option<String>,
    },
    /// Run benchmarks, optionally comparing against a base revision.
    Bench {
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        #[arg(long, value_name = "REGEX")]
        filter: Option<String>,
        /// Run on one or more targets (comma-separated [remotes.<NAME>] entries and/or `local`).
        #[arg(long, value_delimiter = ',', value_name = "NAME")]
        remote: Vec<String>,
    },
    /// Measure binary sizes and optionally gate regressions against a base revision.
    Size {
        /// Base git revision to compare against.
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Head git revision to compare (requires --base; defaults to working tree).
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// Specific CMake target(s) to measure (overrides [size].targets).
        #[arg(long, value_delimiter = ',', value_name = "TARGET")]
        targets: Vec<String>,
        /// Cross-compile using a named [remotes.<NAME>] toolchain configuration.
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
    },
    /// Inspect exported shared-library symbols and gate ABI breaks against a base revision.
    Abi {
        /// Base git revision to compare against.
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Head git revision to compare (requires --base; defaults to working tree).
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// Specific shared-library CMake target(s) to check (overrides [abi].targets).
        #[arg(long, value_delimiter = ',', value_name = "TARGET")]
        targets: Vec<String>,
        /// Cross-compile using a named [remotes.<NAME>] toolchain configuration.
        #[arg(long, value_name = "NAME")]
        remote: Option<String>,
    },
    /// Profile compile times via .ninja_log and Clang -ftime-trace, optionally gating regressions.
    BuildTime {
        /// Base git revision to compare against.
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Head git revision to compare (requires --base; defaults to working tree).
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// Number of slowest translation units, headers, and templates to report (overrides [build_time].top).
        #[arg(long, value_name = "N")]
        top: Option<usize>,
    },
    /// Measure runtime heap memory and allocations via Valgrind DHAT, optionally gating regressions.
    Mem {
        /// Base git revision to compare against.
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Head git revision to compare (requires --base; defaults to working tree).
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// Only run CTest test names matching this regex.
        #[arg(long, value_name = "REGEX")]
        filter: Option<String>,
        /// Number of top allocation sites to report per test (overrides [mem].top_sites).
        #[arg(long, value_name = "N")]
        top: Option<usize>,
    },
    /// Run quality gates (static, dynamic, and optional size/abi/build-time/bench) in one command.
    Check {
        /// Static analyzers to run (overrides [static].tools).
        #[arg(long, value_delimiter = ',')]
        tools: Vec<StaticTool>,
        /// Minimum finding level that fails the static gate.
        #[arg(long)]
        fail_on: Option<Level>,
        /// Analyze only translation units changed since REF in the static stage.
        #[arg(long, value_name = "REF")]
        changed_since: Option<String>,
        /// Dynamic profiles to run (overrides [dynamic].profiles).
        #[arg(long, value_delimiter = ',')]
        profiles: Vec<DynamicProfile>,
        /// Also run the bench stage.
        #[arg(long)]
        bench: bool,
        /// Also run the size stage.
        #[arg(long)]
        size: bool,
        /// Also run the abi stage.
        #[arg(long)]
        abi: bool,
        /// Also run the build-time stage.
        #[arg(long)]
        build_time: bool,
        /// Base git revision for comparison stages (bench/size/abi/build-time; implies --bench if no other comparison stage is enabled).
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        /// Head git revision for comparison stages (requires --base).
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        /// Regex filter for Google Benchmark names.
        #[arg(long, value_name = "REGEX")]
        filter: Option<String>,
        /// Skip the static analysis stage.
        #[arg(long)]
        skip_static: bool,
        /// Skip the dynamic analysis stage.
        #[arg(long)]
        skip_dynamic: bool,
        /// Stop after the first failing or erroring stage.
        #[arg(long)]
        fail_fast: bool,
    },
}

/// Runs one subcommand. Every subcommand first checks for `CMakeLists.txt` (R8) and the tools it
/// needs (R9).
pub fn run(cli: &Cli) -> Result<Verdict> {
    if !cli.root.is_dir() {
        return Err(Error::Usage(format!(
            "project root {} is not a directory",
            cli.root.display()
        )));
    }
    // Relative --config and --out paths resolve against -C DIR, as with git -C and make -C.
    let config_file = cli.config.as_ref().map(|p| cli.root.join(p));
    let out = output::dir(
        &cli.root,
        cli.out.as_ref().map(|p| cli.root.join(p)).as_deref(),
    );
    if cli.docker || cli.docker_image.is_some() {
        output::prepare(&out)?;
        let runner = ProcessRunner::new(&out);
        return docker::run(cli, &out, &runner);
    }
    if let Command::Init { force, ci } = &cli.command {
        let project = Project::find(&cli.root, &config::ProjectConfig::default())?;
        output::prepare(&out)?;
        let runner = ProcessRunner::new(&out);
        let opts = cmd::init::Options {
            config_path: config_file.as_deref(),
            force: *force,
            ci: *ci,
        };
        return cmd::init::run(&project, &runner, &opts);
    }

    let config = config::load(&cli.root, config_file.as_deref())?;
    let project = Project::find(&cli.root, &config.project)?;
    annotations::set_mode(cli.annotations);
    annotations::set_path_prefix(&project.root, &project.source_dir);
    output::prepare(&out)?;
    let runner = ProcessRunner::new(&out);
    let jobs = cli
        .jobs
        .or_else(|| std::thread::available_parallelism().ok())
        .map_or(1, NonZeroUsize::get);

    match &cli.command {
        Command::Init { .. } => unreachable!("handled above"),
        Command::Doctor { remote } => {
            let remotes = resolve_doctor_remotes(&config, remote)?;
            cmd::doctor::run(&project, &config, &out, &runner, &remotes)
        }
        Command::Static {
            tools,
            update_baseline,
            fail_on,
            changed_since,
            fix,
        } => {
            if *update_baseline && changed_since.is_some() {
                return Err(Error::Usage(
                    "--changed-since cannot be combined with --update-baseline".into(),
                ));
            }
            let tools = pick(tools, &config.static_.tools);
            let mut needs = toolchain::static_needs(tools);
            needs.extend(toolchain::launcher_need(&config.project));
            if changed_since.is_some() {
                needs.push(toolchain::Need::One(toolchain::Tool::Git));
            }
            let probes = toolchain::require(&runner, &project.root, "static", &needs)?;
            let opts = cmd::r#static::Options {
                tools,
                update_baseline: *update_baseline,
                fail_on: *fail_on,
                changed_since: changed_since.as_deref(),
                fix: *fix,
                jobs,
            };
            cmd::r#static::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::Dynamic {
            profiles,
            remote,
            changed_since,
        } => {
            let remote_ref = match remote.as_deref() {
                Some(name) => Some((name, config.remote(name)?)),
                None => None,
            };
            let profiles = pick(profiles, &config.dynamic.profiles);
            let mut needs = toolchain::dynamic_needs(profiles, !config.dynamic.target.is_empty());
            if changed_since.is_some() {
                needs.push(toolchain::Need::One(toolchain::Tool::Git));
            }
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "dynamic", &needs)?;
            cmd::dynamic::run(
                &project,
                &config,
                &probes,
                &out,
                &runner,
                profiles,
                remote_ref,
                changed_since.as_deref(),
                jobs,
            )
        }
        Command::Bench {
            base,
            head,
            filter,
            remote,
        } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let targets = resolve_bench_targets(&config, remote)?;
            let mut needs = toolchain::bench_needs(config.bench.skip_build, base.is_some());
            if !config.bench.skip_build {
                needs.extend(toolchain::launcher_need(&config.project));
            }
            let probes = toolchain::require(&runner, &project.root, "bench", &needs)?;
            let opts = cmd::bench::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                filter: filter.as_deref(),
                targets: &targets,
                jobs,
            };
            cmd::bench::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::Size {
            base,
            head,
            targets,
            remote,
        } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let remote_ref = match remote.as_deref() {
                Some(name) => Some((name, config.remote(name)?)),
                None => None,
            };
            let targets = pick(targets, &config.size.targets);
            let mut needs = toolchain::size_needs(base.is_some());
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "size", &needs)?;
            let opts = cmd::size::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                targets,
                remote: remote_ref,
                jobs,
            };
            cmd::size::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::Abi {
            base,
            head,
            targets,
            remote,
        } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let remote_ref = match remote.as_deref() {
                Some(name) => Some((name, config.remote(name)?)),
                None => None,
            };
            let targets = pick(targets, &config.abi.targets);
            let mut needs = toolchain::abi_needs(base.is_some());
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "abi", &needs)?;
            let opts = cmd::abi::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                targets,
                remote: remote_ref,
                jobs,
            };
            cmd::abi::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::BuildTime { base, head, top } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let needs = toolchain::build_time_needs(base.is_some());
            let probes = toolchain::require(&runner, &project.root, "build-time", &needs)?;
            let opts = cmd::build_time::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                top: *top,
                jobs,
            };
            cmd::build_time::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::Mem {
            base,
            head,
            filter,
            top,
        } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let needs = toolchain::mem_needs(base.is_some(), !config.dynamic.target.is_empty());
            let probes = toolchain::require(&runner, &project.root, "mem", &needs)?;
            let opts = cmd::mem::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                filter: filter.as_deref(),
                top: *top,
                jobs,
            };
            cmd::mem::run(&project, &config, &probes, &out, &runner, &opts)
        }
        Command::Check {
            tools,
            fail_on,
            changed_since,
            profiles,
            bench,
            size,
            abi,
            build_time,
            base,
            head,
            filter,
            skip_static,
            skip_dynamic,
            fail_fast,
        } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let cfg_stages = &config.check.stages;
            let run_static = cfg_stages.contains(&CheckStage::Static) && !*skip_static;
            let run_dynamic = cfg_stages.contains(&CheckStage::Dynamic) && !*skip_dynamic;
            let run_size = *size || cfg_stages.contains(&CheckStage::Size);
            let run_abi = *abi || cfg_stages.contains(&CheckStage::Abi);
            let run_build_time = *build_time || cfg_stages.contains(&CheckStage::BuildTime);
            let has_other_compare = run_size || run_abi || run_build_time;
            let run_bench = *bench
                || cfg_stages.contains(&CheckStage::Bench)
                || (base.is_some() && !has_other_compare);
            if !run_static && !run_dynamic && !run_size && !run_abi && !run_build_time && !run_bench
            {
                return Err(Error::Usage(
                    "nothing to run: all check stages were skipped".into(),
                ));
            }
            let tools = pick(tools, &config.static_.tools);
            let profiles = pick(profiles, &config.dynamic.profiles);
            let mut needs = Vec::new();
            if run_static {
                needs.extend(toolchain::static_needs(tools));
                if changed_since.is_some() {
                    needs.push(toolchain::Need::One(toolchain::Tool::Git));
                }
            }
            if run_dynamic {
                needs.extend(toolchain::dynamic_needs(
                    profiles,
                    !config.dynamic.target.is_empty(),
                ));
                if changed_since.is_some() {
                    needs.push(toolchain::Need::One(toolchain::Tool::Git));
                }
            }
            if run_size {
                needs.extend(toolchain::size_needs(base.is_some()));
            }
            if run_abi {
                needs.extend(toolchain::abi_needs(base.is_some()));
            }
            if run_build_time {
                needs.extend(toolchain::build_time_needs(base.is_some()));
            }
            if run_bench {
                needs.extend(toolchain::bench_needs(
                    config.bench.skip_build,
                    base.is_some(),
                ));
            }
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "check", &needs)?;
            let opts = cmd::check::Options {
                tools,
                fail_on: *fail_on,
                changed_since: changed_since.as_deref(),
                profiles,
                run_static,
                run_dynamic,
                run_size,
                run_abi,
                run_build_time,
                run_bench,
                base: base.as_deref(),
                head: head.as_deref(),
                filter: filter.as_deref(),
                fail_fast: *fail_fast || config.check.fail_fast,
                jobs,
            };
            cmd::check::run(&project, &config, &probes, &out, &runner, &opts)
        }
    }
}

/// The command-line selection when given, else the configured one.
fn pick<'a, T>(cli: &'a [T], config: &'a [T]) -> &'a [T] {
    if cli.is_empty() { config } else { cli }
}

fn resolve_doctor_remotes<'a>(
    config: &'a config::Config,
    names: &'a [String],
) -> Result<Vec<(&'a str, &'a config::RemoteConfig)>> {
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for name in names {
        if name == "local" || seen.contains(&name.as_str()) {
            continue;
        }
        seen.push(name.as_str());
        out.push((name.as_str(), config.remote(name)?));
    }
    Ok(out)
}

fn resolve_bench_targets<'a>(
    config: &'a config::Config,
    names: &'a [String],
) -> Result<Vec<cmd::bench::TargetSpec<'a>>> {
    if names.is_empty() {
        return Ok(vec![cmd::bench::TargetSpec::Local]);
    }
    let mut out = Vec::new();
    let mut seen = Vec::new();
    for name in names {
        if seen.contains(&name.as_str()) {
            continue;
        }
        seen.push(name.as_str());
        if name == "local" {
            out.push(cmd::bench::TargetSpec::Local);
        } else {
            out.push(cmd::bench::TargetSpec::Remote(
                name.as_str(),
                config.remote(name)?,
            ));
        }
    }
    Ok(out)
}
