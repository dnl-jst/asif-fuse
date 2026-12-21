//! `asif`: command line tool for Apple Sparse Image Format disk images.
#![forbid(unsafe_code)]

mod check;
mod info;
mod to_raw;
mod util;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use util::{Failure, print_error};

#[derive(Parser)]
#[command(
    name = "asif",
    version,
    about = "Tools for Apple Sparse Image Format (ASIF) disk images",
    // A missing command is a usage error with one clear line, not a help page.
    arg_required_else_help = false
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show size, geometry and chunk counters of an image
    Info {
        /// The ASIF image
        image: PathBuf,
    },
    /// Check the complete structure of an image and list every problem
    Check {
        /// The ASIF image
        image: PathBuf,
    },
    /// Convert an image to a sparse raw disk image
    ToRaw {
        /// The ASIF image to read
        source: PathBuf,
        /// The raw file to create
        target: PathBuf,
        /// Replace the target if it already exists
        #[arg(long)]
        force: bool,
    },
}

fn main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(e) if e.use_stderr() => {
            let text = e.render().to_string();
            print_error(text.strip_prefix("error: ").unwrap_or(&text).trim_end());
            return ExitCode::from(2);
        }
        // --help and --version
        Err(e) => {
            return match e.print() {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => ExitCode::from(1),
            };
        }
    };
    let result = match &cli.command {
        Command::Info { image } => info::run(image),
        Command::Check { image } => check::run(image),
        Command::ToRaw {
            source,
            target,
            force,
        } => to_raw::run(source, target, *force),
    };
    match result {
        Ok(code) => code,
        Err(Failure::BrokenPipe) => ExitCode::from(1),
        Err(Failure::Message(m)) => {
            print_error(&m);
            ExitCode::from(1)
        }
    }
}
