use std::{path::PathBuf, time::Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use imessage_md::{export, guard::refuse_git, snapshot};

#[derive(Parser)]
#[command(
    version,
    about = "Export macOS Messages history to Markdown for Obsidian"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Copy chat.db, attachments and the AddressBook databases into a snapshot directory.
    Snapshot {
        /// Snapshot directory (must be outside any git work tree).
        #[arg(long)]
        out: PathBuf,
        /// Messages directory to read; defaults to ~/Library/Messages.
        #[arg(long)]
        messages: Option<PathBuf>,
        /// AddressBook directory to read; defaults to ~/Library/Application Support/AddressBook.
        #[arg(long)]
        address_book: Option<PathBuf>,
    },
    /// Write Markdown conversations from a snapshot into a vault directory.
    Export {
        /// Snapshot directory written by `snapshot`.
        #[arg(long)]
        snapshot: PathBuf,
        /// Vault directory (must be outside any git work tree).
        #[arg(long)]
        out: PathBuf,
        /// Render times in UTC instead of the local time zone.
        #[arg(long)]
        utc: bool,
    },
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::Snapshot {
            out,
            messages,
            address_book,
        } => {
            refuse_git(&out, "snapshot --out")?;
            let messages = match messages {
                Some(m) => m,
                None => home()?.join("Library/Messages"),
            };
            let address_book = match address_book {
                Some(a) => a,
                None => home()?.join("Library/Application Support/AddressBook"),
            };
            let start = Instant::now();
            let s = snapshot::snapshot(&messages, &address_book, &out)?;
            println!("databases copied:  {}", s.databases);
            println!(
                "files:             {} copied ({} bytes), {} unchanged",
                s.files.copied, s.files.bytes, s.files.skipped
            );
            println!("elapsed:           {:.1?}", start.elapsed());
        }
        Command::Export { snapshot, out, utc } => {
            refuse_git(&snapshot, "export --snapshot")?;
            refuse_git(&out, "export --out")?;
            let zone = if utc {
                export::Zone::Utc
            } else {
                export::Zone::Local
            };
            let start = Instant::now();
            let s = export::export(&snapshot, &out, zone)?;
            println!("{s}");
            println!("elapsed:                {:.1?}", start.elapsed());
        }
    }
    Ok(())
}
