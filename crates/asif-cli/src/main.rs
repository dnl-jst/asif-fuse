//! `asif`: command line tool for Apple Sparse Image Format disk images.
#![forbid(unsafe_code)]

mod attach;
mod check;
mod create;
mod from_raw;
mod fs;
mod gpt;
mod info;
mod manual;
mod mount;
mod mounts;
mod output;
mod passphrase;
mod serve;
mod state;
mod system;
mod to_raw;
mod util;
mod volume;

#[cfg(test)]
#[path = "../../asif/tests/common/mod.rs"]
mod common;
#[cfg(test)]
mod testing;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};

use passphrase::PassphraseArgs;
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
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// The ASIF image
        image: PathBuf,
    },
    /// Check the complete structure of an image and list every problem
    Check {
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// The ASIF image
        image: PathBuf,
    },
    /// Convert an image to a sparse raw disk image
    ///
    /// For an encrypted image, the raw file holds the decrypted content: anyone who can read it
    /// can read the data without the passphrase.
    ToRaw {
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// The ASIF image to read
        source: PathBuf,
        /// The raw file to create
        target: PathBuf,
        /// Replace the target if it already exists
        ///
        /// If asif is killed while it replaces the target, a file .asif-new-* left next to it can
        /// hold the old file.
        #[arg(long)]
        force: bool,
    },
    /// Create a new image, empty or with an APFS volume
    ///
    /// With --encrypt, the image is encrypted with a passphrase (AES-256, as `diskutil image
    /// create blank --encrypt` makes it), which is asked for twice on the terminal.
    #[command(mut_arg("stdin_passphrase", |a| a.requires("encrypt")))]
    Create {
        /// Encrypt the image with a new passphrase; macOS asks for it when the image is opened
        #[arg(long)]
        encrypt: bool,
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// Size in bytes; k, m, g or t behind the number stand for powers of 1024
        #[arg(long = "size", value_name = "SIZE", value_parser = create::parse_size)]
        sectors: u64,
        /// Partition the image and create an APFS volume called NAME (needs mkfs.apfs from
        /// apfsprogs)
        #[arg(long = "apfs", value_name = "NAME", value_parser = create::parse_volume_name)]
        volume: Option<String>,
        /// Replace the image if it already exists
        ///
        /// If asif is killed while it replaces the image, a file .asif-new-* left next to it can
        /// hold the old file.
        #[arg(long)]
        force: bool,
        /// The ASIF image to create
        image: PathBuf,
    },
    /// Convert a raw disk image or a block device to a new image; zeros take no room in it
    ///
    /// With --encrypt, the image is encrypted with a passphrase (AES-256, as `diskutil image
    /// create blank --encrypt` makes it), which is asked for twice on the terminal.
    #[command(mut_arg("stdin_passphrase", |a| a.requires("encrypt")))]
    FromRaw {
        /// Encrypt the image with a new passphrase; macOS asks for it when the image is opened
        #[arg(long)]
        encrypt: bool,
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// The raw file or block device to read
        source: PathBuf,
        /// The ASIF image to create
        image: PathBuf,
        /// Replace the image if it already exists
        ///
        /// If asif is killed while it replaces the image, a file .asif-new-* left next to it can
        /// hold the old file.
        #[arg(long)]
        force: bool,
    },
    /// Show the content of an image as the file DIR/disk.raw, read-only by default
    Attach {
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// Allow changes to the image. EXPERIMENTAL: can damage it, so keep a backup copy
        #[arg(long = serve::WRITE_FLAG)]
        writable: bool,
        /// Stay in the foreground until interrupted or unmounted
        #[arg(long)]
        foreground: bool,
        /// The ASIF image
        image: PathBuf,
        /// An existing, empty directory
        dir: PathBuf,
    },
    /// Mount the APFS file system in an image, read-only by default (needs root)
    Mount {
        #[command(flatten)]
        passphrase: PassphraseArgs,
        /// Allow changes to the files. EXPERIMENTAL: can damage the image, so keep a backup copy.
        /// Needs the kernel module linux-apfs-rw
        #[arg(long = serve::WRITE_FLAG)]
        writable: bool,
        /// Number of the partition, if the image does not have exactly one with APFS
        #[arg(long, value_name = "N")]
        partition: Option<u32>,
        /// Number of the volume in the APFS container
        #[arg(long, value_name = "N", default_value_t = 0)]
        volume: u32,
        /// Keep the stored owners instead of assigning all files to the user of sudo
        #[arg(long)]
        keep_owner: bool,
        /// The ASIF image
        image: PathBuf,
        /// An existing, empty directory
        dir: PathBuf,
    },
    /// Undo `attach` or `mount` and stop the server
    Unmount {
        /// The directory that was passed to `attach` or `mount`
        dir: PathBuf,
    },
    /// The background process of `attach` and `mount`
    #[command(name = serve::COMMAND, hide = true)]
    Serve {
        #[arg(long = serve::WRITE_FLAG)]
        writable: bool,
        #[arg(long = serve::FILE_SYSTEM_FLAG, requires = "writable")]
        file_system: bool,
        #[arg(long = serve::KEYS_FLAG)]
        keys_on_stdin: bool,
        image: PathBuf,
        dir: PathBuf,
    },
    /// Accesses a file system that may not answer; exits with the error number
    #[command(name = mounts::PROBE_COMMAND, hide = true)]
    Probe {
        /// Save the changes to the file PATH, if it is on this device (MAJOR:MINOR)
        #[arg(long, value_name = "DEVICE")]
        save: Option<String>,
        path: PathBuf,
    },
    /// Writes the man pages and shell completions into DIR, for the packages
    #[command(name = manual::COMMAND, hide = true)]
    GenerateDocs { dir: PathBuf },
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
        Command::Info { passphrase, image } => info::run(image, passphrase.source()),
        Command::Check { passphrase, image } => check::run(image, passphrase.source()),
        Command::ToRaw {
            passphrase,
            source,
            target,
            force,
        } => to_raw::run(source, target, *force, passphrase.source()),
        Command::Create {
            passphrase,
            encrypt,
            sectors,
            volume,
            force,
            image,
        } => create::run(
            *sectors,
            volume.as_deref(),
            image,
            *force,
            encrypt.then(|| passphrase.source()),
        ),
        Command::FromRaw {
            passphrase,
            encrypt,
            source,
            image,
            force,
        } => from_raw::run(source, image, *force, encrypt.then(|| passphrase.source())),
        Command::Attach {
            passphrase,
            writable,
            foreground,
            image,
            dir,
        } => attach::attach(image, dir, *foreground, *writable, passphrase.source()),
        Command::Mount {
            passphrase,
            writable,
            partition,
            volume,
            keep_owner,
            image,
            dir,
        } => mount::mount(
            image,
            dir,
            *writable,
            *partition,
            *volume,
            *keep_owner,
            passphrase.source(),
        ),
        Command::Unmount { dir } => attach::unmount(dir),
        Command::Serve {
            writable,
            file_system,
            keys_on_stdin,
            image,
            dir,
        } => {
            let access = match (writable, file_system) {
                (false, _) => fs::Access::ReadOnly,
                (true, false) => fs::Access::Programs,
                (true, true) => fs::Access::FileSystem,
            };
            serve::run_background(image, dir, access, *keys_on_stdin)
        }
        Command::Probe { save, path } => Ok(mounts::probe(path, save.as_deref())),
        Command::GenerateDocs { dir } => manual::run(&Cli::command(), dir),
    };
    match result {
        Ok(code) => code,
        Err(Failure::BrokenPipe) => ExitCode::from(1),
        Err(e @ Failure::Interrupted) => {
            print_error(&e.to_string());
            ExitCode::from(130)
        }
        Err(e) => {
            print_error(&e.to_string());
            ExitCode::from(1)
        }
    }
}
