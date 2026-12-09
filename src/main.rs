mod cli;
mod core;
mod domain;
mod mcp;
mod platform;

use clap::Parser;

fn main() -> std::process::ExitCode {
    match cli::Cli::parse().run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("wxkit: {error:#}");
            std::process::ExitCode::FAILURE
        }
    }
}
