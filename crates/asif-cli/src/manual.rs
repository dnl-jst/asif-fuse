//! Man pages and shell completions, generated from the command line definition for the packages.

use std::fs;
use std::path::Path;
use std::process::ExitCode;

use clap_complete::Shell;

use crate::util::{Failure, Result};

/// The hidden command that writes them: `asif __generate-docs DIR`.
pub const COMMAND: &str = "__generate-docs";

/// Write `DIR/man/asif.1`, one page per visible command, and the completions for bash, zsh and
/// fish in `DIR/completions`. Commands for internal use are left out of both.
pub fn run(cli: &clap::Command, dir: &Path) -> Result<ExitCode> {
    let mut cli = without_hidden_commands(cli);
    let man = dir.join("man");
    create_dir(&man)?;
    clap_mangen::generate_to(cli.clone(), &man).map_err(|e| Failure::at(&man, e))?;

    let completions = dir.join("completions");
    create_dir(&completions)?;
    for shell in [Shell::Bash, Shell::Zsh, Shell::Fish] {
        clap_complete::generate_to(shell, &mut cli, "asif", &completions)
            .map_err(|e| Failure::at(&completions, e))?;
    }
    Ok(ExitCode::SUCCESS)
}

/// The command line with only its visible commands: the completions would offer hidden ones too.
/// The top level has no arguments of its own besides `--help` and `--version`.
fn without_hidden_commands(cli: &clap::Command) -> clap::Command {
    let visible = cli.get_subcommands().filter(|c| !c.is_hide_set()).cloned();
    clap::Command::new("asif")
        .version(env!("CARGO_PKG_VERSION"))
        .about(cli.get_about().cloned().unwrap_or_default())
        .subcommand_required(true)
        .subcommands(visible)
}

fn create_dir(dir: &Path) -> Result<()> {
    fs::create_dir_all(dir).map_err(|e| Failure::at(dir, e))
}
