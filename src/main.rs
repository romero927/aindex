mod impact;
mod index;
mod lang;

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use index::{Index, Role};

/// Fast, tree-sitter based symbol index: definitions, references and diff impact.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Repository root to index and query.
    #[arg(long, global = true, default_value = ".")]
    root: PathBuf,
    /// Print JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Build or refresh the index (only changed files are re-parsed).
    Index {
        /// Ignore the existing index and re-parse everything.
        #[arg(long)]
        full: bool,
    },
    /// Where is NAME defined?
    Def { name: String },
    /// Where is NAME referenced?
    Refs { name: String },
    /// List the definitions in FILE.
    Outline { file: PathBuf },
    /// Definitions changed since REV, and who references them.
    Impact {
        #[arg(default_value = "HEAD")]
        rev: String,
    },
}

#[derive(Serialize)]
struct Hit<'a> {
    path: &'a str,
    line: usize,
    col: usize,
    kind: &'a str,
    name: &'a str,
}

fn main() -> Result<()> {
    // Exit quietly when piped into `head` etc. instead of panicking on a closed stdout.
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let cli = Cli::parse();
    let root = cli
        .root
        .canonicalize()
        .with_context(|| format!("bad --root {}", cli.root.display()))?;

    match cli.cmd {
        Cmd::Index { full } => {
            let prev = if full { None } else { Index::load(&root).ok() };
            let (idx, stats) = Index::build(&root, prev)?;
            idx.save(&root)?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "files": stats.files, "reparsed": stats.reparsed,
                        "symbols": stats.symbols, "elapsed_ms": stats.elapsed_ms,
                    })
                );
            } else {
                println!(
                    "indexed {} files ({} re-parsed), {} symbols in {} ms",
                    stats.files, stats.reparsed, stats.symbols, stats.elapsed_ms
                );
            }
        }
        Cmd::Def { name } => {
            let idx = fresh_index(&root)?;
            print_hits(
                cli.json,
                hits(&idx, |s| s.role == Role::Def && s.name == name),
            );
        }
        Cmd::Refs { name } => {
            let idx = fresh_index(&root)?;
            print_hits(
                cli.json,
                hits(&idx, |s| s.role == Role::Ref && s.name == name),
            );
        }
        Cmd::Outline { file } => {
            let idx = fresh_index(&root)?;
            let abs = std::path::absolute(&file)?;
            let key = index::rel_key(&root, &abs).context("file is outside --root")?;
            let entry = idx
                .files
                .get(&key)
                .with_context(|| format!("{key} is not indexed"))?;
            let defs = entry
                .symbols
                .iter()
                .filter(|s| s.role == Role::Def)
                .map(|s| Hit {
                    path: &key,
                    line: s.line,
                    col: s.col,
                    kind: &s.kind,
                    name: &s.name,
                })
                .collect();
            print_hits(cli.json, defs);
        }
        Cmd::Impact { rev } => {
            let idx = fresh_index(&root)?;
            let changed = impact::changed_lines(&root, &rev)?;
            let report = impact::impact(&idx, &changed);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if report.is_empty() {
                println!("no indexed definitions changed since {rev}");
            } else {
                for d in &report {
                    let untouched = d.callers.iter().filter(|c| !c.changed).count();
                    println!(
                        "{}:{}  {} {}  ({} refs, {} not in diff)",
                        d.path,
                        d.line,
                        d.kind,
                        d.name,
                        d.callers.len(),
                        untouched
                    );
                    for c in &d.callers {
                        let within = c.within.as_deref().unwrap_or("<top level>");
                        let mark = if c.changed { " (changed)" } else { "" };
                        println!("    {}:{}  in {within}{mark}", c.path, c.line);
                    }
                }
            }
        }
    }
    Ok(())
}

/// Load the index and incrementally refresh it, so queries never see stale results.
fn fresh_index(root: &Path) -> Result<Index> {
    let prev = Index::load(root).ok();
    let (idx, stats) = Index::build(root, prev)?;
    if stats.reparsed > 0 || !Index::path(root).exists() {
        idx.save(root)?;
    }
    Ok(idx)
}

fn hits<'a>(idx: &'a Index, pred: impl Fn(&index::Symbol) -> bool) -> Vec<Hit<'a>> {
    idx.symbols()
        .filter(|(_, s)| pred(s))
        .map(|(path, s)| Hit {
            path,
            line: s.line,
            col: s.col,
            kind: &s.kind,
            name: &s.name,
        })
        .collect()
}

fn print_hits(json: bool, hits: Vec<Hit>) {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&hits).expect("serializable")
        );
        return;
    }
    if hits.is_empty() {
        eprintln!("no matches");
    }
    for h in hits {
        println!("{}:{}:{}  {}  {}", h.path, h.line, h.col, h.kind, h.name);
    }
}
