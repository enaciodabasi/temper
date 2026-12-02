use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let cli = temper::Cli::parse();
    match temper::run(&cli) {
        Ok(verdict) => ExitCode::from(verdict.exit_code()),
        Err(err) => {
            eprintln!("temper: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}
