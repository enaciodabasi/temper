//! temper: static analysis, sanitizers, coverage and benchmarks for CMake C++ projects.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

pub mod analyzers;
pub mod baseline;
pub mod bench;
pub mod build;
pub mod changed;
pub mod cmd;
pub mod compdb;
pub mod config;
pub mod dynamic;
pub mod error;
pub mod exec;
pub mod findings;
pub mod output;
pub mod project;
pub mod report;
pub mod sarif;
pub mod toolchain;

pub use error::{Error, Result, Verdict};

use config::{DynamicProfile, Level, StaticTool};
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
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Report the project, compilers and tools.
    Doctor,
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
    },
    /// Run benchmarks, optionally comparing against a base revision.
    Bench {
        #[arg(long, value_name = "REF")]
        base: Option<String>,
        #[arg(long, value_name = "REF")]
        head: Option<String>,
        #[arg(long, value_name = "REGEX")]
        filter: Option<String>,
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
    let config = config::load(&cli.root, config_file.as_deref())?;
    let project = Project::find(&cli.root, &config.project)?;
    let out = output::dir(
        &cli.root,
        cli.out.as_ref().map(|p| cli.root.join(p)).as_deref(),
    );
    output::prepare(&out)?;
    let runner = ProcessRunner::new(&out);
    let jobs = cli
        .jobs
        .or_else(|| std::thread::available_parallelism().ok())
        .map_or(1, NonZeroUsize::get);

    match &cli.command {
        Command::Doctor => cmd::doctor::run(&project, &config, &out, &runner),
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
        Command::Dynamic { profiles } => {
            let profiles = pick(profiles, &config.dynamic.profiles);
            let mut needs = toolchain::dynamic_needs(profiles);
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "dynamic", &needs)?;
            cmd::dynamic::run(&project, &config, &probes, &out, &runner, profiles, jobs)
        }
        Command::Bench { base, head, filter } => {
            if base.is_none() && head.is_some() {
                return Err(Error::Usage("--head requires --base".into()));
            }
            let mut needs = toolchain::bench_needs();
            needs.extend(toolchain::launcher_need(&config.project));
            let probes = toolchain::require(&runner, &project.root, "bench", &needs)?;
            let opts = cmd::bench::Options {
                base: base.as_deref(),
                head: head.as_deref(),
                filter: filter.as_deref(),
                jobs,
            };
            cmd::bench::run(&project, &config, &probes, &out, &runner, &opts)
        }
    }
}

/// The command-line selection when given, else the configured one.
fn pick<'a, T>(cli: &'a [T], config: &'a [T]) -> &'a [T] {
    if cli.is_empty() { config } else { cli }
}
