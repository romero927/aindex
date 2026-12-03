//! Queries shared by the CLI and the MCP server, plus their text formatting.

use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::impact::Impacted;
use crate::index::{self, Index, Role, Symbol};
use crate::resolve::{Resolver, split_qualified};

#[derive(Debug, Serialize)]
pub struct Hit {
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub kind: String,
    pub name: String,
    /// For definitions: the enclosing class/type/impl, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
}

impl Hit {
    fn new(path: &str, s: &Symbol) -> Self {
        Hit {
            path: path.to_string(),
            line: s.line,
            col: s.col,
            kind: s.kind.clone(),
            name: s.name.clone(),
            container: s.container.clone(),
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

/// Definitions of `name`, which may be qualified (`Index.build`, `Index::build`).
pub fn defs(idx: &Index, name: &str) -> Vec<Hit> {
    let (container, name) = split_qualified(name);
    idx.symbols()
        .filter(|(_, s)| s.role == Role::Def && s.name == name)
        .filter(|(_, s)| container.is_none() || s.container.as_deref() == container)
        .map(|(p, s)| Hit::new(p, s))
        .collect()
}

/// References to `name`. A qualified name (`Index.build`) keeps only references that may
/// point at that type's member. An unqualified name keeps references that may point at
/// any of its definitions, dropping ones that clearly point elsewhere (`Other::build()`).
pub fn refs(idx: &Index, name: &str) -> Vec<Hit> {
    let (container, name) = split_qualified(name);
    let targets: Vec<Option<&str>> = match container {
        Some(c) => vec![Some(c)],
        None => {
            let mut t: Vec<_> = idx
                .symbols()
                .filter(|(_, s)| s.role == Role::Def && s.name == name)
                .map(|(_, s)| Resolver::target_of(s))
                .collect();
            t.sort();
            t.dedup();
            t
        }
    };
    let resolver = Resolver::new(idx);
    idx.symbols()
        .filter(|(_, s)| s.role == Role::Ref && s.name == name)
        // No known definition (e.g. a library function): nothing to narrow by.
        .filter(|(p, s)| {
            targets.is_empty() || targets.iter().any(|t| resolver.may_target(p, s, *t))
        })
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
            h.path,
            h.line,
            h.col,
            h.kind,
            qualified(h.container.as_deref(), &h.name)
        );
    }
    out
}

pub fn qualified(container: Option<&str>, name: &str) -> String {
    match container {
        Some(c) => format!("{c}.{name}"),
        None => name.to_string(),
    }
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
            qualified(d.container.as_deref(), &d.name),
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
