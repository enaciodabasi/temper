use std::process::ExitCode;

use clap::Parser;

fn main() -> ExitCode {
    let (sigint, sigterm) = temper::exec::signal_flags();
    for (sig, code, flag) in [
        (signal_hook::consts::SIGINT, 130, sigint),
        (signal_hook::consts::SIGTERM, 143, sigterm),
    ] {
        let _ = signal_hook::flag::register_conditional_shutdown(sig, code, flag.clone());
        let _ = signal_hook::flag::register(sig, flag);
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
