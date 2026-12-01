use std::{collections::BTreeSet, fs, path::PathBuf, time::Instant};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

use imessage_md::{
    classify,
    contacts::Contacts,
    export,
    guard::refuse_git,
    labels::{LABELS_FILE, Labels, UNDECIDED, canon},
    review, snapshot,
};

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
        /// Categories to move under _filtered/<category>/ (comma-separated), using the labels file.
        #[arg(long, value_delimiter = ',')]
        hide: Vec<String>,
        /// Labels file; defaults to <snapshot>/imessage-md-labels.tsv.
        #[arg(long)]
        labels: Option<PathBuf>,
    },
    /// Label each conversation personal, automated, marketing, spam, wrong_number or undecided.
    Classify {
        #[arg(long)]
        snapshot: PathBuf,
        /// Labels file; defaults to <snapshot>/imessage-md-labels.tsv.
        #[arg(long)]
        labels: Option<PathBuf>,
        /// Vault whose state file names the folders; without it, names are those of a fresh export.
        #[arg(long)]
        vault: Option<PathBuf>,
        /// Ask the local decide model (`soh local decide`) about rule-undecided conversations.
        #[arg(long)]
        model: bool,
        /// Ask the model about at most this many conversations.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Review labels by hand and measure the rule and model tiers.
    Labels {
        #[command(subcommand)]
        command: LabelsCommand,
    },
}

#[derive(Subcommand)]
enum LabelsCommand {
    /// Write <vault>/_review/labels.md, a stratified sample to label by hand.
    Sheet {
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        vault: PathBuf,
        #[arg(long)]
        labels: Option<PathBuf>,
        /// Lines in the sheet.
        #[arg(long, default_value_t = 100)]
        n: usize,
    },
    /// Import the sheet's human:: answers and report precision and recall.
    Eval {
        #[arg(long)]
        snapshot: PathBuf,
        #[arg(long)]
        vault: PathBuf,
        #[arg(long)]
        labels: Option<PathBuf>,
        /// List the model categories whose precision is at least this.
        #[arg(long)]
        threshold: Option<f64>,
        /// Fewest model answers a category needs before it can clear the threshold.
        #[arg(long, default_value_t = 5)]
        min_n: usize,
        /// Mark exactly the clearing categories as trusted in the labels file.
        #[arg(long, requires = "threshold")]
        write_trusted: bool,
    },
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .context("HOME is not set")
}

fn labels_path(snapshot: &std::path::Path, labels: Option<PathBuf>) -> Result<PathBuf> {
    let p = labels.unwrap_or_else(|| snapshot.join(LABELS_FILE));
    refuse_git(&p, "--labels")?;
    Ok(p)
}

fn import_sheet(labels: &mut Labels, vault: &std::path::Path) -> Result<()> {
    let path = review::sheet_path(vault);
    let Ok(text) = fs::read_to_string(&path) else {
        return Ok(());
    };
    let r = review::import(labels, &text);
    println!(
        "sheet:          {} human labels read, {} for unknown conversations",
        r.imported, r.unknown_keys
    );
    if !r.bad_lines.is_empty() {
        let lines: Vec<String> = r.bad_lines.iter().map(usize::to_string).collect();
        eprintln!(
            "warning: unknown category on sheet lines {}",
            lines.join(", ")
        );
    }
    Ok(())
}

fn print_counts(labels: &Labels) {
    let mut by: std::collections::BTreeMap<(&str, String), usize> = Default::default();
    for r in labels.rows.values() {
        let (cat, source, _) = labels.resolve(r);
        *by.entry((cat, source)).or_default() += 1;
    }
    println!("labels now:");
    for ((cat, source), n) in by {
        println!("  {cat:<13} {source:<18} {n}");
    }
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
        Command::Export {
            snapshot,
            out,
            utc,
            hide,
            labels,
        } => {
            refuse_git(&snapshot, "export --snapshot")?;
            refuse_git(&out, "export --out")?;
            let zone = if utc {
                export::Zone::Utc
            } else {
                export::Zone::Local
            };
            let mut hidden = BTreeSet::new();
            for h in &hide {
                match canon(h) {
                    Some(c) if c != "personal" && c != UNDECIDED => {
                        hidden.insert(c.to_string());
                    }
                    Some(c) => bail!(
                        "--hide {c}: only automated, marketing, spam and wrong_number can be hidden"
                    ),
                    None => bail!("--hide: unknown category {h:?}"),
                }
            }
            let filter = if hidden.is_empty() {
                None
            } else {
                let path = labels_path(&snapshot, labels)?;
                if !path.is_file() {
                    bail!(
                        "--hide needs a labels file; run `imessage-md classify` first ({} not found)",
                        path.display()
                    );
                }
                Some(export::Filter {
                    hide: hidden,
                    labels: Labels::load(&path)?,
                })
            };
            let start = Instant::now();
            let contacts = Contacts::load_snapshot(&snapshot)?;
            let s = export::export_with(&snapshot, &out, zone, &contacts, filter.as_ref())?;
            println!("{s}");
            println!("elapsed:                {:.1?}", start.elapsed());
        }
        Command::Classify {
            snapshot,
            labels,
            vault,
            model,
            limit,
        } => {
            refuse_git(&snapshot, "classify --snapshot")?;
            let path = labels_path(&snapshot, labels)?;
            let start = Instant::now();
            let contacts = Contacts::load_snapshot(&snapshot)?;
            let convs = export::conversations(&snapshot, vault.as_deref(), &contacts)?;
            let mut l = Labels::load(&path)?;
            let s = classify::classify(&convs, &contacts, &mut l);
            l.save(&path)?;
            print!("{s}");
            println!("rules took:     {:.1?}", start.elapsed());
            if model {
                let soh = std::env::var("IMESSAGE_MD_SOH").unwrap_or_else(|_| "soh".into());
                let run = classify::model_tier(&convs, &contacts, &mut l, &soh, limit, |l| {
                    l.save(&path)
                })?;
                print!("{run}");
                if run.refused.is_some() {
                    println!(
                        "rerun later: imessage-md classify --snapshot {} --model",
                        snapshot.display()
                    );
                }
            }
            print_counts(&l);
            println!("labels file:    {}", path.display());
        }
        Command::Labels { command } => match command {
            LabelsCommand::Sheet {
                snapshot,
                vault,
                labels,
                n,
            } => {
                refuse_git(&vault, "labels --vault")?;
                let path = labels_path(&snapshot, labels)?;
                let mut l = Labels::load(&path)?;
                if l.rows.is_empty() {
                    bail!(
                        "no labels in {}; run `imessage-md classify` first",
                        path.display()
                    );
                }
                import_sheet(&mut l, &vault)?;
                l.save(&path)?;
                let s = review::sheet(&l, &vault, n)?;
                println!(
                    "review sheet:   {} ({} lines from {} strata)",
                    s.path.display(),
                    s.lines,
                    s.strata
                );
            }
            LabelsCommand::Eval {
                snapshot,
                vault,
                labels,
                threshold,
                min_n,
                write_trusted,
            } => {
                refuse_git(&vault, "labels --vault")?;
                let path = labels_path(&snapshot, labels)?;
                let mut l = Labels::load(&path)?;
                import_sheet(&mut l, &vault)?;
                let e = review::eval(&l);
                println!("{e}");
                if let Some(t) = threshold {
                    let clear = review::clearing(&e, t, min_n);
                    let names: Vec<&str> = clear.iter().map(String::as_str).collect();
                    println!(
                        "model categories at precision >= {t} (n >= {min_n}): {}",
                        if names.is_empty() {
                            "none".to_string()
                        } else {
                            names.join(", ")
                        }
                    );
                    if write_trusted {
                        l.trusted = clear;
                        println!("trusted written; run classify again to apply");
                    }
                }
                l.save(&path)?;
            }
        },
    }
    Ok(())
}
