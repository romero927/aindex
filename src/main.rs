mod impact;
mod index;
mod lang;
mod mcp;
mod query;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use index::Index;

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
    /// Run as an MCP server over stdio, exposing the queries above as tools.
    Serve,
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
            let idx = query::fresh_index(&root)?;
            print_hits(cli.json, &query::defs(&idx, &name))?;
        }
        Cmd::Refs { name } => {
            let idx = query::fresh_index(&root)?;
            print_hits(cli.json, &query::refs(&idx, &name))?;
        }
        Cmd::Outline { file } => {
            let idx = query::fresh_index(&root)?;
            print_hits(cli.json, &query::outline(&idx, &root, &file)?)?;
        }
        Cmd::Impact { rev } => {
            let idx = query::fresh_index(&root)?;
            let changed = impact::changed_lines(&root, &rev)?;
            let report = impact::impact(&idx, &changed);
            if cli.json {
                print_json(&report)?;
            } else {
                print!("{}", query::format_impact(&report, &rev));
            }
        }
        Cmd::Serve => mcp::serve(root)?,
    }
    Ok(())
}

fn print_hits(json: bool, hits: &[query::Hit]) -> Result<()> {
    if json {
        return print_json(hits);
    }
    if hits.is_empty() {
        eprintln!("no matches");
    }
    print!("{}", query::format_hits(hits));
    Ok(())
}

fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
