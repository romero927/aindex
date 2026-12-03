//! `symdex impact`: which definitions a git diff touched, and who references them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::index::{Index, Role, Sym};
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
        // Unquoted paths, so files like `café.rs` aren't dropped; fixed `a/` `b/` prefixes.
        .args(["-c", "core.quotePath=false", "diff", "-U0", "--no-color"])
        .args([
            "--src-prefix=a/",
            "--dst-prefix=b/",
            "--relative",
            rev,
            "--",
        ])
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
    let mut prev = "";
    for line in diff.lines() {
        let after_old_header = std::mem::replace(&mut prev, line).starts_with("--- ");
        // A `+++` header always follows `---`; an added line `++ x` also starts with `+++ `.
        if let Some(p) = line.strip_prefix("+++ ").filter(|_| after_old_header) {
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
pub fn enclosing_def<'a>(idx: &'a Index, path: &str, line: usize) -> Option<Sym<'a>> {
    idx.files
        .get(path)?
        .scopes()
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
        for def in file.symbols().filter(|s| s.role == Role::Def) {
            if !lines.range(def.start_line..=def.end_line).next().is_some() {
                continue;
            }
            let target = Resolver::target_of(&def);
            let callers = idx
                .named(def.name)
                .filter(|(_, s)| s.role == Role::Ref)
                .filter(|(p, s)| resolver.may_target(p, s, target))
                // Skip references inside the changed definition itself (recursion, self-mentions).
                .filter(|(p, s)| {
                    !(*p == path && def.start_line <= s.line && s.line <= def.end_line)
                })
                .map(|(p, s)| Caller {
                    path: p.to_string(),
                    line: s.line,
                    within: enclosing_def(idx, p, s.line).map(|d| qualified(d.container, d.name)),
                    changed: changed.get(p).is_some_and(|l| l.contains(&s.line)),
                })
                .collect();
            result.push(Impacted {
                path: path.clone(),
                name: def.name.to_string(),
                container: def.container.map(str::to_string),
                kind: def.kind.to_string(),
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

    /// Codex review: an added line `++ x` shows as `+++ x` under -U0 and must not switch files.
    #[test]
    fn added_line_that_looks_like_a_header() {
        let diff = "\
diff --git a/a.c b/a.c
--- a/a.c
+++ b/a.c
@@ -1,0 +2,2 @@
+++ x;
+y;
@@ -9 +10 @@
-a
+b
";
        let m = parse_diff(diff);
        assert_eq!(m["a.c"].iter().copied().collect::<Vec<_>>(), vec![2, 3, 10]);
    }

    /// Codex review: git quotes non-ASCII paths by default, which hid their changes.
    #[test]
    fn non_ascii_paths() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let git = |args: &[&str]| {
            assert!(
                Command::new("git")
                    .arg("-C")
                    .arg(p)
                    .args(args)
                    .status()
                    .unwrap()
                    .success()
            );
        };
        git(&["init", "-q"]);
        std::fs::write(p.join("café.rs"), "fn a() {}\n").unwrap();
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "i",
        ]);
        std::fs::write(p.join("café.rs"), "fn a() {}\nfn b() {}\n").unwrap();
        let m = changed_lines(p, "HEAD").unwrap();
        assert_eq!(m.keys().collect::<Vec<_>>(), ["café.rs"]);
    }
}
