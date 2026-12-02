use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let flag = temper::exec::interrupt_flag();
    for sig in [signal_hook::consts::SIGINT, signal_hook::consts::SIGTERM] {
        let _ = signal_hook::flag::register_conditional_shutdown(sig, 130, flag.clone());
        let _ = signal_hook::flag::register(sig, flag.clone());
    }
    let cli = temper::Cli::parse();
    match temper::run(&cli) {
        Ok(verdict) => ExitCode::from(verdict.exit_code()),
        Err(err) => {
            eprintln!("temper: {err}");
            ExitCode::from(err.exit_code())
        }
    }
}
