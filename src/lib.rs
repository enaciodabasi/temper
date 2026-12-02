//! temper: static analysis, sanitizers, coverage and benchmarks for CMake C++ projects.

use std::num::NonZeroUsize;
use std::path::PathBuf;

use clap::{Parser, Subcommand};

pub mod config;
pub mod error;
pub mod exec;
pub mod output;

pub use error::{Error, Result, Verdict};

use config::{DynamicProfile, Level, StaticTool};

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

/// Runs one subcommand. The subcommands are stubs for now: they load the configuration,
/// create the output directory and pass.
pub fn run(cli: &Cli) -> Result<Verdict> {
    if !cli.root.is_dir() {
        return Err(Error::Usage(format!(
            "project root {} is not a directory",
            cli.root.display()
        )));
    }
    // Relative --config and --out paths resolve against -C DIR, as with git -C and make -C.
    let config_file = cli.config.as_ref().map(|p| cli.root.join(p));
    let _config = config::load(&cli.root, config_file.as_deref())?;
    let out = cli.out.as_ref().map(|p| cli.root.join(p));
    output::prepare(&output::dir(&cli.root, out.as_deref()))?;
    Ok(Verdict::Pass)
}
