//! `aindex impact`: which definitions a git diff touched, and who references them.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process::Command;

use anyhow::{Context, Result, bail};
use serde::Serialize;

use crate::index::{Index, Role, Sym};
use crate::query::{Hit, Resolve, is_js, qualified, scope_refs};
use crate::resolve::{Resolver, Targets};

#[derive(Debug, Serialize)]
pub struct Caller {
    pub path: String,
    pub line: usize,
    /// The definition the reference sits inside, if any.
    pub within: Option<String>,
    /// Whether the diff also touched this line.
    pub changed: bool,
    /// False when the reference was kept only because its receiver's type is unknown
    /// (`x.error()` for a method on an object literal): shown with a `?`.
    pub resolved: bool,
}

#[derive(Debug, Serialize)]
pub struct Impacted {
    pub path: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    pub kind: String,
    pub line: usize,
    /// What binding the references to this definition dropped (JS/TS), as in `refs FILE:NAME`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub callers: Vec<Caller>,
    /// With [`collapse_unresolved`]: the `?` references, by file, instead of in `callers`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unresolved: Vec<Unresolved>,
}

/// The unresolved (`?`) references in one file, collapsed out of [`Impacted::callers`].
#[derive(Debug, Serialize)]
pub struct Unresolved {
    pub path: String,
    pub lines: Vec<usize>,
    /// How many of `lines` the diff also touched.
    #[serde(skip)]
    pub changed: usize,
}

impl Impacted {
    /// All references, listed or collapsed.
    pub fn refs(&self) -> usize {
        self.callers.len() + self.unresolved.iter().map(|u| u.lines.len()).sum::<usize>()
    }

    /// References the diff did not touch.
    pub fn not_in_diff(&self) -> usize {
        self.callers.iter().filter(|c| !c.changed).count()
            + self
                .unresolved
                .iter()
                .map(|u| u.lines.len() - u.changed)
                .sum::<usize>()
    }
}

/// Moves each definition's unresolved (`?`) callers into per-file counts, keeping resolved
/// ones listed: for a common method name they are most of the output.
pub fn collapse_unresolved(report: &mut [Impacted]) {
    for d in report {
        let (keep, unsure): (Vec<_>, Vec<_>) = std::mem::take(&mut d.callers)
            .into_iter()
            .partition(|c| c.resolved);
        d.callers = keep;
        for c in unsure {
            match d.unresolved.last_mut().filter(|u| u.path == c.path) {
                Some(u) => {
                    u.lines.push(c.line);
                    u.changed += c.changed as usize;
                }
                None => d.unresolved.push(Unresolved {
                    path: c.path,
                    lines: vec![c.line],
                    changed: c.changed as usize,
                }),
            }
        }
    }
}

/// What a diff changed in one file (working-tree line numbers).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct FileChanges {
    pub lines: BTreeSet<usize>,
    /// For a line that replaced exactly one old line, the byte range `[a, b)` of it that
    /// differs (empty for a pure deletion inside the line). Lines without an entry changed
    /// whole.
    pub cols: BTreeMap<usize, (usize, usize)>,
}

impl FileChanges {
    /// Whether the diff touched the definition's own span, not just a line it shares.
    pub fn touches(&self, def: &Sym) -> bool {
        self.lines.range(def.start_line..=def.end_line).any(|&l| {
            let Some(&(a, b)) = self.cols.get(&l) else {
                return true;
            };
            let lo = if l == def.start_line {
                def.start_col
            } else {
                0
            };
            let hi = if l == def.end_line {
                def.end_col
            } else {
                usize::MAX
            };
            if a == b {
                lo <= a && a <= hi
            } else {
                a < hi && lo < b
            }
        })
    }
}

pub type Changes = BTreeMap<String, FileChanges>;

/// What changed per file since `rev`, from `git diff -U0 <rev>` run in `root`.
pub fn changed_lines(root: &Path, rev: &str) -> Result<Changes> {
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
        let err = String::from_utf8_lossy(&out.stderr);
        // Not a repo: git prints its whole `--no-index` usage text. Keep the first line.
        let first = err
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("")
            .trim();
        bail!("git diff failed in {}: {first}", root.display());
    }
    Ok(parse_diff(&String::from_utf8_lossy(&out.stdout)))
}

/// Whether `dir` is inside a git work tree.
fn in_git_repo(dir: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Git repos under `dir` (not descending into one once found), as paths relative to `dir`.
fn find_repos(dir: &Path, rel: &str, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<_> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .collect();
    subdirs.sort_by_key(|e| e.file_name());
    for e in subdirs {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') || name == "node_modules" {
            continue;
        }
        let sub = if rel.is_empty() {
            name.to_string()
        } else {
            format!("{rel}/{name}")
        };
        if e.path().join(".git").exists() {
            out.push(sub);
        } else {
            find_repos(&e.path(), &sub, out);
        }
    }
}

/// [`changed_lines`] for `root`, which may be a folder of git repos rather than one: then each
/// repo under it (or only `repo`, a path relative to `root`) is diffed and its paths prefixed
/// with the repo's folder. Also returns notes on repos that could not be diffed.
pub fn workspace_changes(
    root: &Path,
    rev: &str,
    repo: Option<&str>,
) -> Result<(Changes, Vec<String>)> {
    let prefixed = |rel: &str| -> Result<Changes> {
        let dir = if rel.is_empty() {
            root.to_path_buf()
        } else {
            root.join(rel)
        };
        let changes = changed_lines(&dir, rev)?;
        Ok(if rel.is_empty() {
            changes
        } else {
            changes
                .into_iter()
                .map(|(p, c)| (format!("{rel}/{p}"), c))
                .collect()
        })
    };
    if let Some(repo) = repo {
        let rel = repo.trim_start_matches("./").trim_end_matches('/');
        if !root.join(rel).is_dir() {
            bail!("no folder {rel} under {}", root.display());
        }
        return Ok((prefixed(if rel == "." { "" } else { rel })?, Vec::new()));
    }
    if in_git_repo(root) {
        return Ok((changed_lines(root, rev)?, Vec::new()));
    }
    let mut repos = Vec::new();
    find_repos(root, "", &mut repos);
    if repos.is_empty() {
        bail!("{} is not a git repository and holds none", root.display());
    }
    let (mut all, mut notes) = (Changes::new(), Vec::new());
    for rel in &repos {
        match prefixed(rel) {
            Ok(c) => all.extend(c),
            Err(e) => notes.push(format!("skipped {rel}: {e}")),
        }
    }
    if notes.len() == repos.len() {
        bail!(
            "no repo under {} could be diffed:\n{}",
            root.display(),
            notes.join("\n")
        );
    }
    Ok((all, notes))
}

/// The byte range of `new` that differs from `old`, after their common prefix and suffix.
fn changed_span(old: &str, new: &str) -> (usize, usize) {
    let (o, n) = (old.as_bytes(), new.as_bytes());
    let pre = o.iter().zip(n).take_while(|(a, b)| a == b).count();
    let max_suf = o.len().min(n.len()) - pre;
    let suf = o
        .iter()
        .rev()
        .zip(n.iter().rev())
        .take(max_suf)
        .take_while(|(a, b)| a == b)
        .count();
    (pre, n.len() - suf)
}

fn parse_diff(diff: &str) -> Changes {
    let mut map = Changes::new();
    let mut current: Option<String> = None;
    let mut prev = "";
    // Lines still to read in the current hunk: removed, added; and its new start line.
    let (mut old_left, mut new_left, mut new_start) = (0usize, 0usize, 0usize);
    let mut old: Vec<&str> = Vec::new();
    let mut new: Vec<&str> = Vec::new();
    let flush = |map: &mut Changes,
                 path: &Option<String>,
                 old: &mut Vec<&str>,
                 new: &mut Vec<&str>,
                 start: usize| {
        if let Some(path) = path
            && old.len() == new.len()
        {
            let f = map.entry(path.clone()).or_default();
            for (i, (o, n)) in old.iter().zip(new.iter()).enumerate() {
                f.cols.insert(start + i, changed_span(o, n));
            }
        }
        old.clear();
        new.clear();
    };
    for line in diff.lines() {
        if old_left + new_left > 0 {
            if let Some(l) = line.strip_prefix('-').filter(|_| old_left > 0) {
                old.push(l);
                old_left -= 1;
            } else if let Some(l) = line.strip_prefix('+').filter(|_| new_left > 0) {
                new.push(l);
                new_left -= 1;
            }
            // `\ No newline at end of file` and anything unexpected: skip.
            if old_left + new_left == 0 {
                flush(&mut map, &current, &mut old, &mut new, new_start);
            }
            prev = line;
            continue;
        }
        let after_old_header = std::mem::replace(&mut prev, line).starts_with("--- ");
        if let Some(p) = line.strip_prefix("+++ ").filter(|_| after_old_header) {
            current = p.strip_prefix("b/").map(str::to_string); // None for /dev/null (deleted file)
        } else if let Some(hunk) = line.strip_prefix("@@ ") {
            // "@@ -a,b +c,d @@"
            let range = |sign: char| -> (usize, usize) {
                let Some(t) = hunk.split_whitespace().find(|t| t.starts_with(sign)) else {
                    return (0, 0);
                };
                let mut parts = t[1..].split(',');
                let start = parts.next().and_then(|s| s.parse().ok()).unwrap_or(0);
                let count = parts.next().and_then(|s| s.parse().ok()).unwrap_or(1);
                (start, count)
            };
            let ((_, old_count), (start, count)) = (range('-'), range('+'));
            (old_left, new_left, new_start) = (old_count, count, start);
            if let Some(path) = &current {
                let lines = &mut map.entry(path.clone()).or_default().lines;
                if count == 0 {
                    // Pure deletion: mark the line it was removed after (git reports start = line before).
                    lines.insert(start.max(1));
                } else {
                    lines.extend(start..start + count);
                }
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

pub fn impact(idx: &Index, root: &Path, changed: &Changes) -> Vec<Impacted> {
    let resolver = Resolver::new(idx);
    let resolve = Resolve::new(idx, root);
    let mut result = Vec::new();
    for (path, changes) in changed {
        let Some(file) = idx.files.get(path) else {
            continue;
        };
        for def in file.symbols().filter(|s| s.role == Role::Def) {
            if !changes.touches(&def) {
                continue;
            }
            let target = Resolver::target_of(&def);
            let mut targets = Targets::default();
            targets.add(target);
            if target.is_none() {
                targets.add_home(path);
            }
            let mut hits: Vec<Hit> = idx
                .named(def.name)
                .filter(|(_, s)| s.role == Role::Ref)
                .filter(|(p, s)| resolver.may_target(p, s, target))
                // Skip references inside the changed definition itself (recursion, self-mentions).
                .filter(|(p, s)| {
                    !(*p == path && def.start_line <= s.line && s.line <= def.end_line)
                })
                .map(|(p, s)| Hit::reference(p, &s, Some(resolver.resolves(p, &s, &targets))))
                .collect();
            // A free JS/TS definition: keep what `refs FILE:NAME` keeps.
            let note = (def.container.is_none() && is_js(path))
                .then(|| scope_refs(idx, &resolve, def.name, Some(path), &mut hits))
                .flatten();
            let callers = hits
                .into_iter()
                .map(|h| Caller {
                    within: enclosing_def(idx, &h.path, h.line)
                        .map(|d| qualified(d.container, d.name)),
                    changed: changed
                        .get(&h.path)
                        .is_some_and(|c| c.lines.contains(&h.line)),
                    resolved: h.resolved != Some(false),
                    line: h.line,
                    path: h.path,
                })
                .collect();
            result.push(Impacted {
                path: path.clone(),
                name: def.name.to_string(),
                container: def.container.map(str::to_string),
                kind: def.kind.to_string(),
                line: def.line,
                note,
                callers,
                unresolved: Vec::new(),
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
            m["a.go"].lines.iter().copied().collect::<Vec<_>>(),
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
        assert_eq!(
            m["a.c"].lines.iter().copied().collect::<Vec<_>>(),
            vec![2, 3, 10]
        );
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
