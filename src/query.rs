//! Queries shared by the CLI and the MCP server, plus their text formatting.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::impact::Impacted;
use crate::index::{self, Index, Role, Symbol};

#[derive(Debug, Serialize)]
pub struct Hit {
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub kind: String,
    pub name: String,
}

impl Hit {
    fn new(path: &str, s: &Symbol) -> Self {
        Hit {
            path: path.to_string(),
            line: s.line,
            col: s.col,
            kind: s.kind.clone(),
            name: s.name.clone(),
        }
    }
}

/// Load the index and incrementally refresh it, so queries never see stale results.
pub fn fresh_index(root: &Path) -> Result<Index> {
    let prev = Index::load(root).ok();
    let had_index = prev.is_some();
    let (idx, stats) = Index::build(root, prev)?;
    if stats.reparsed > 0 || !had_index {
        idx.save(root)?;
    }
    Ok(idx)
}

pub fn defs(idx: &Index, name: &str) -> Vec<Hit> {
    by_role(idx, name, Role::Def)
}

pub fn refs(idx: &Index, name: &str) -> Vec<Hit> {
    by_role(idx, name, Role::Ref)
}

fn by_role(idx: &Index, name: &str, role: Role) -> Vec<Hit> {
    idx.symbols()
        .filter(|(_, s)| s.role == role && s.name == name)
        .map(|(p, s)| Hit::new(p, s))
        .collect()
}

/// Definitions in `file`, which may be absolute or relative to the current directory.
pub fn outline(idx: &Index, root: &Path, file: &Path) -> Result<Vec<Hit>> {
    let abs = if file.is_absolute() {
        file.to_path_buf()
    } else {
        std::path::absolute(file)?
    };
    // Accept paths relative to the root too (what an MCP client will usually send).
    let key = index::rel_key(root, &abs)
        .filter(|k| idx.files.contains_key(k))
        .or_else(|| {
            let k = index::rel_key(root, &root.join(file))?;
            idx.files.contains_key(&k).then_some(k)
        })
        .with_context(|| format!("{} is not indexed", file.display()))?;
    Ok(idx.files[&key]
        .symbols
        .iter()
        .filter(|s| s.role == Role::Def)
        .map(|s| Hit::new(&key, s))
        .collect())
}

pub fn format_hits(hits: &[Hit]) -> String {
    let mut out = String::new();
    for h in hits {
        let _ = writeln!(
            out,
            "{}:{}:{}  {}  {}",
            h.path, h.line, h.col, h.kind, h.name
        );
    }
    out
}

pub fn format_impact(report: &[Impacted], rev: &str) -> String {
    if report.is_empty() {
        return format!("no indexed definitions changed since {rev}\n");
    }
    let mut out = String::new();
    for d in report {
        let untouched = d.callers.iter().filter(|c| !c.changed).count();
        let _ = writeln!(
            out,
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
            let _ = writeln!(out, "    {}:{}  in {within}{mark}", c.path, c.line);
        }
    }
    out
}
