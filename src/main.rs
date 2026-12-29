use std::io::Write;
use std::process::ExitCode;

use clap::Parser;
use korg::cli::{Cli, execute};

fn main() -> ExitCode {
    match execute(Cli::parse()) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(std::io::stderr().lock(), "error: {err:#}");
            ExitCode::from(2)
        }
    }
}
