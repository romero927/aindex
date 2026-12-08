mod impact;
mod index;
mod infer;
mod lang;
mod mcp;
mod query;
mod resolve;
mod text;

use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;

use index::Index;

/// Fast, tree-sitter based symbol index: definitions, references and diff impact.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// Repository root to index and query [default: the enclosing git repository, or the
    /// current directory].
    #[arg(long, global = true)]
    root: Option<PathBuf>,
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
    /// Where is NAME referenced? A `?` after the kind marks a reference kept only because its
    /// receiver's type is unknown (`db.update()` for `Service.update`).
    Refs {
        name: String,
        /// Drop the references marked `?`. Stricter, but misses calls through variables
        /// whose type aindex can't infer.
        #[arg(long)]
        resolved_only: bool,
        /// One line per file with just the line numbers: for "where and how many".
        #[arg(long)]
        brief: bool,
    },
    /// List the definitions in FILE.
    Outline { file: PathBuf },
    /// Definitions changed since REV, and who references them.
    Impact {
        #[arg(default_value = "HEAD")]
        rev: String,
        /// When the root is a folder of git repos: diff only this one (a path under the
        /// root). By default every repo under it is diffed.
        #[arg(long)]
        repo: Option<String>,
        /// List only resolved references; count the unresolved (`?`) ones per file in a note
        /// (`unresolved` in --json).
        #[arg(long)]
        collapse_unresolved: bool,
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
    let (root, found) = match &cli.root {
        Some(r) => (
            r.canonicalize()
                .with_context(|| format!("bad --root {}", r.display()))?,
            true,
        ),
        None => {
            let cwd = std::env::current_dir()?;
            match index::discover_root(&cwd) {
                Some(r) => (r, true),
                None => (cwd, false),
            }
        }
    };

    if let Cmd::Serve = cli.cmd {
        // Agents start the server wherever they were launched, which may be a home directory.
        // Never crawl that: only serve a git repository, an already-indexed directory, or an
        // explicit --root.
        return mcp::serve(root, found);
    }

    if !found && !matches!(cli.cmd, Cmd::Index { .. }) {
        anyhow::bail!(
            "{} is not inside a git repository; run `aindex index` here to index it anyway, \
             or pass --root",
            root.display()
        );
    }

    match cli.cmd {
        Cmd::Index { full } => {
            let prev = if full { None } else { Index::load(&root).ok() };
            let prev_missing = prev.is_none();
            let (idx, stats) = Index::build(&root, prev.as_ref())?;
            if stats.changed() || prev_missing {
                idx.save(&root)?;
            }
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "files": stats.files, "reparsed": stats.reparsed,
                        "skipped": stats.problems.oversized.len(), "problems": stats.problems,
                        "symbols": stats.symbols, "elapsed_ms": stats.elapsed_ms,
                    })
                );
            } else {
                println!(
                    "indexed {} files ({} re-parsed), {} symbols in {} ms",
                    stats.files, stats.reparsed, stats.symbols, stats.elapsed_ms
                );
                if let Some(note) = stats.problems.summary() {
                    println!("{note}");
                }
            }
        }
        Cmd::Def { name } => {
            let (idx, problems) = query::fresh_index(&root)?;
            let mut hits = query::defs(&idx, &name);
            query::annotate(&idx, &root, &mut hits);
            print_hits(cli.json, &hits, &problems)?;
        }
        Cmd::Refs {
            name,
            resolved_only,
            brief,
        } => {
            let (idx, problems) = query::fresh_index(&root)?;
            let (mut hits, scope_note) = query::find_refs(&idx, &root, &name);
            if let Some(n) = &scope_note {
                eprintln!("note: {n}");
            }
            if resolved_only {
                hits.retain(|h| h.resolved != Some(false));
            }
            if !brief || cli.json {
                query::annotate(&idx, &root, &mut hits);
            }
            if cli.json {
                return print_json(&hits);
            }
            if hits.is_empty() && scope_note.is_none() {
                print_hits(false, &hits, &problems)?;
            }
            print!("{}", query::format_refs(&hits, &name, brief));
        }
        Cmd::Outline { file } => {
            let (idx, problems) = query::fresh_index(&root)?;
            let mut hits = query::outline(&idx, &root, &file)?;
            query::annotate(&idx, &root, &mut hits);
            print_hits(cli.json, &hits, &problems)?;
        }
        Cmd::Impact {
            rev,
            repo,
            collapse_unresolved,
        } => {
            let (idx, problems) = query::fresh_index(&root)?;
            if let Some(note) = problems.summary() {
                eprintln!("note: {note}");
            }
            let (changed, notes) = impact::workspace_changes(&root, &rev, repo.as_deref())?;
            for n in &notes {
                eprintln!("note: {n}");
            }
            let mut report = impact::impact(&idx, &root, &changed);
            if collapse_unresolved {
                impact::collapse_unresolved(&mut report);
            }
            if cli.json {
                print_json(&report)?;
            } else {
                print!("{}", query::format_impact(&report, &rev));
            }
        }
        Cmd::Serve => unreachable!(),
    }
    Ok(())
}

fn print_hits(json: bool, hits: &[query::Hit], problems: &index::Problems) -> Result<()> {
    if json {
        return print_json(hits);
    }
    if hits.is_empty() {
        eprintln!("no matches in indexed source files (try grep for anything aindex doesn't see)");
        if let Some(note) = problems.summary() {
            eprintln!("note: {note}");
        }
    }
    print!("{}", query::format_hits(hits));
    Ok(())
}

fn print_json<T: Serialize + ?Sized>(value: &T) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}
