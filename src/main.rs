use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let flag = temper::exec::interrupt_flag();
    let _ = signal_hook::flag::register(signal_hook::consts::SIGINT, flag.clone());
    let _ = signal_hook::flag::register(signal_hook::consts::SIGTERM, flag);
    let cli = temper::Cli::parse();
    match temper::run(&cli) {
        Ok(verdict) => ExitCode::from(verdict.exit_code()),
        Err(err) => {
            eprintln!("temper: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}
