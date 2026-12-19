//! `tman`: a task ledger that agents write to from the command line and
//! humans inspect in a desktop window, and a queue that runs commands in the
//! background. See `tman guide` for the protocol.

mod cli;
mod config;
mod format;
mod gui;
mod jobs;
mod mcp;
mod model;
mod scan;
mod store;

use clap::Parser as _;
use std::process::ExitCode;

fn main() -> ExitCode {
    let cli = cli::Cli::parse();
    match cli::run(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            for cause in error.chain().skip(1) {
                eprintln!("  caused by: {cause}");
            }
            ExitCode::FAILURE
        }
    }
}
