//! `symdex impact`: which definitions a git diff touched, and who references them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::index::{Index, Role, Symbol};
use crate::query::qualified;
use crate::resolve::Resolver;

#[derive(Debug, Serialize)]
pub struct Caller {
    pub path: String,
    pub line: usize,
    /// The definition the reference sits inside, if any.
    pub within: Option<String>,
    /// Whether the diff also touched this line.
    pub changed: bool,
}

#[derive(Debug, Serialize)]
pub struct Impacted {
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub kind: String,
    pub line: usize,
    pub callers: Vec<Caller>,
}

/// Changed line numbers (in the working-tree version) per file, from `git diff -U0 <rev>`.
pub fn changed_lines(root: &Path, rev: &str) -> Result<BTreeMap<String, BTreeSet<usize>>> {
    let out = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["diff", "-U0", "--no-color", "--relative", rev, "--"])
        .output()
        .context("failed to run git")?;
    if !out.status.success() {
        bail!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(parse_diff(&String::from_utf8_lossy(&out.stdout)))
}

fn parse_diff(diff: &str) -> BTreeMap<String, BTreeSet<usize>> {
    let mut map: BTreeMap<String, BTreeSet<usize>> = BTreeMap::new();
    let mut current: Option<String> = None;
    for line in diff.lines() {
        if let Some(p) = line.strip_prefix("+++ ") {
            current = p.strip_prefix("b/").map(str::to_string); // None for /dev/null (deleted file)
        } else if let (Some(hunk), Some(path)) = (line.strip_prefix("@@ "), &current) {
            // "@@ -a,b +c,d @@" — we want the "+c,d" part.
            let Some(new) = hunk.split_whitespace().find(|t| t.starts_with('+')) else {
                continue;
            };
            let mut parts = new[1..].split(',');
            let start: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
            let count: usize = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
            let lines = map.entry(path.clone()).or_default();
            if count == 0 {
                // Pure deletion: mark the line it was removed after (git reports start = line before).
                lines.insert(start.max(1));
            } else {
                lines.extend(start..start + count);
            }
        }
    }
    map
}

/// The innermost definition in `path` whose span contains `line`.
pub fn enclosing_def<'a>(idx: &'a Index, path: &str, line: usize) -> Option<&'a Symbol> {
    idx.files
        .get(path)?
        .symbols
        .iter()
        .filter(|s| matches!(s.role, Role::Def | Role::Scope))
        .filter(|s| s.start_line <= line && line <= s.end_line)
        .min_by_key(|s| s.end_line - s.start_line)
}

pub fn impact(idx: &Index, changed: &BTreeMap<String, BTreeSet<usize>>) -> Vec<Impacted> {
    let resolver = Resolver::new(idx);
    let mut result = Vec::new();
    for (path, lines) in changed {
        let Some(file) = idx.files.get(path) else {
            continue;
        };
        for def in file.symbols.iter().filter(|s| s.role == Role::Def) {
            if !lines.range(def.start_line..=def.end_line).next().is_some() {
                continue;
            }
            let target = Resolver::target_of(def);
            let callers = idx
                .symbols()
                .filter(|(_, s)| s.role == Role::Ref && s.name == def.name)
                .filter(|(p, s)| resolver.may_target(p, s, target))
                // Skip references inside the changed definition itself (recursion, self-mentions).
                .filter(|(p, s)| {
                    !(*p == path && def.start_line <= s.line && s.line <= def.end_line)
                })
                .map(|(p, s)| Caller {
                    path: p.to_string(),
                    line: s.line,
                    within: enclosing_def(idx, p, s.line)
                        .map(|d| qualified(d.container.as_deref(), &d.name)),
                    changed: changed.get(p).is_some_and(|l| l.contains(&s.line)),
                })
                .collect();
            result.push(Impacted {
                path: path.clone(),
                name: def.name.clone(),
                container: def.container.clone(),
                kind: def.kind.clone(),
                line: def.line,
                callers,
            });
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hunks() {
        let diff = "\
diff --git a/a.go b/a.go
--- a/a.go
+++ b/a.go
@@ -3,0 +4,2 @@ func x() {
+a
+b
@@ -10 +12 @@
-old
+new
@@ -20,3 +21,0 @@
diff --git a/gone.go b/gone.go
--- a/gone.go
+++ /dev/null
@@ -1,5 +0,0 @@
";
        let m = parse_diff(diff);
        assert_eq!(
            m["a.go"].iter().copied().collect::<Vec<_>>(),
            vec![4, 5, 12, 21]
        );
        assert!(!m.contains_key("gone.go"));
    }
}
