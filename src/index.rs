//! Building, saving and loading the symbol index.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tree_sitter_tags::TagsContext;

use crate::lang::{self, Lang};

const INDEX_VERSION: u32 = 4;
pub const INDEX_DIR: &str = ".aindex";

/// The files git would see, less what `.ignore` files leave out: `.gitignore` and `.ignore`
/// are respected inside a git repo or not (a root that is a folder of repos can leave out its
/// scratch folders), as ripgrep and fd do. Hidden files and folders (`.github/`,
/// `.eslint-plugin-local/`) are not skipped, unlike ripgrep's defaults: only `.git` and
/// aindex's own folders are.
pub fn walker(root: &Path) -> ignore::WalkBuilder {
    let mut w = ignore::WalkBuilder::new(root);
    w.hidden(false)
        .ignore(true)
        .require_git(false)
        .filter_entry(|e| {
            let n = e.file_name();
            !(e.file_type().is_some_and(|t| t.is_dir())
                && (n == ".git" || n == INDEX_DIR || n == LEGACY_DIR))
        });
    w
}
/// Where the index lived before the project was renamed from symdex.
const LEGACY_DIR: &str = ".symdex";
const INDEX_FILE: &str = "index.bin";
const MAGIC: &[u8; 8] = b"AINDEX\0\0";

/// Files larger than this are skipped: they are almost always generated (protobuf output,
/// fixtures, bundles), slow to parse, and flood results. Search them with grep.
pub const MAX_FILE_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum Role {
    Def,
    Ref,
    /// An anonymous function passed to a call (`onMount(() => {...})`). Only used to say
    /// which code a reference sits in; never returned as a definition.
    Scope,
}

/// A symbol as extracted from source. The index stores these compactly (see `FileEntry`)
/// and hands them back as borrowed `Sym`s.
#[derive(Debug, Clone)]
pub struct Symbol {
    pub name: String,
    /// Syntax type from the tags query, e.g. "function", "method", "type", "call".
    pub kind: String,
    pub role: Role,
    /// 1-based line of the symbol's name.
    pub line: usize,
    /// 1-based column of the symbol's name.
    pub col: usize,
    /// 1-based line range of the whole tagged node (e.g. the full function body).
    pub start_line: usize,
    pub end_line: usize,
    /// 0-based byte columns where the node starts on `start_line` and ends (exclusive) on
    /// `end_line`, so `impact` can tell apart definitions that share a line.
    pub start_col: usize,
    pub end_col: usize,
    /// Definitions: the class/type/impl this belongs to, e.g. `Index` for `fn build` in
    /// `impl Index`.
    pub container: Option<String>,
    /// References: what the name is accessed through, e.g. `Index` in `Index::build()` or
    /// `self` in `self.run()`. `Some("")` means a complex expression such as `a().b()`.
    pub qualifier: Option<String>,
}

/// A symbol borrowed from the index.
#[derive(Debug, Clone, Copy)]
pub struct Sym<'a> {
    pub name: &'a str,
    pub kind: &'a str,
    pub role: Role,
    pub line: usize,
    pub col: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub start_col: usize,
    pub end_col: usize,
    pub container: Option<&'a str>,
    pub qualifier: Option<&'a str>,
}

const NONE: u32 = u32::MAX;

/// Fixed-size symbol record; strings are ids into the file's string table.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Packed {
    name: u32,
    kind: u32,
    container: u32,
    qualifier: u32,
    line: u32,
    col: u32,
    start_line: u32,
    end_line: u32,
    start_col: u32,
    end_col: u32,
    role: u8,
}
const PACKED_BYTES: usize = 41;

/// One file's symbols. Every name, kind, container and qualifier is stored once in a sorted
/// string table, so a lookup by name can skip the file with one binary search.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FileEntry {
    pub mtime_ns: u128,
    pub size: u64,
    /// Concatenated strings, sorted and unique; `offsets` has one more entry than strings.
    strings: String,
    offsets: Vec<u32>,
    syms: Vec<Packed>,
}

impl FileEntry {
    fn new(mtime_ns: u128, size: u64, symbols: Vec<Symbol>) -> Self {
        let mut table: Vec<&str> = symbols
            .iter()
            .flat_map(|s| {
                [
                    Some(s.name.as_str()),
                    Some(s.kind.as_str()),
                    s.container.as_deref(),
                    s.qualifier.as_deref(),
                ]
            })
            .flatten()
            .collect();
        table.sort_unstable();
        table.dedup();
        let mut strings = String::with_capacity(table.iter().map(|t| t.len()).sum());
        let mut offsets = Vec::with_capacity(table.len() + 1);
        offsets.push(0);
        for t in &table {
            strings.push_str(t);
            offsets.push(strings.len() as u32);
        }
        let id = |t: &str| table.binary_search(&t).expect("interned") as u32;
        let opt = |t: Option<&str>| t.map_or(NONE, id);
        let syms = symbols
            .iter()
            .map(|s| Packed {
                name: id(&s.name),
                kind: id(&s.kind),
                container: opt(s.container.as_deref()),
                qualifier: opt(s.qualifier.as_deref()),
                line: s.line as u32,
                col: s.col as u32,
                start_line: s.start_line as u32,
                end_line: s.end_line as u32,
                start_col: s.start_col as u32,
                end_col: s.end_col as u32,
                role: s.role as u8,
            })
            .collect();
        FileEntry {
            mtime_ns,
            size,
            strings,
            offsets,
            syms,
        }
    }

    fn string(&self, id: u32) -> &str {
        let (a, b) = (self.offsets[id as usize], self.offsets[id as usize + 1]);
        &self.strings[a as usize..b as usize]
    }

    fn id_of(&self, s: &str) -> Option<u32> {
        let (mut lo, mut hi) = (0, self.offsets.len() - 1);
        while lo < hi {
            let mid = (lo + hi) / 2;
            match self.string(mid as u32).cmp(s) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid as u32),
            }
        }
        None
    }

    fn view(&self, p: &Packed) -> Sym<'_> {
        let opt = |id: u32| (id != NONE).then(|| self.string(id));
        Sym {
            name: self.string(p.name),
            kind: self.string(p.kind),
            role: match p.role {
                0 => Role::Def,
                1 => Role::Ref,
                _ => Role::Scope,
            },
            line: p.line as usize,
            col: p.col as usize,
            start_line: p.start_line as usize,
            end_line: p.end_line as usize,
            start_col: p.start_col as usize,
            end_col: p.end_col as usize,
            container: opt(p.container),
            qualifier: opt(p.qualifier),
        }
    }

    pub fn len(&self) -> usize {
        self.syms.len()
    }

    pub fn symbols(&self) -> impl Iterator<Item = Sym<'_>> {
        self.syms.iter().map(|p| self.view(p))
    }

    /// Definitions only, skipping references without decoding them.
    pub fn definitions(&self) -> impl Iterator<Item = Sym<'_>> {
        self.syms
            .iter()
            .filter(|p| p.role == Role::Def as u8)
            .map(|p| self.view(p))
    }

    /// Definitions and anonymous-callback scopes: everything a line can sit "in".
    pub fn scopes(&self) -> impl Iterator<Item = Sym<'_>> {
        self.syms
            .iter()
            .filter(|p| p.role != Role::Ref as u8)
            .map(|p| self.view(p))
    }

    /// Symbols named `name`, without decoding the others.
    pub fn named(&self, name: &str) -> impl Iterator<Item = Sym<'_>> {
        // Most files don't contain the name at all: skip their records entirely.
        let (id, syms) = match self.id_of(name) {
            Some(id) => (id, &self.syms[..]),
            None => (NONE, &[][..]),
        };
        syms.iter()
            .filter(move |p| p.name == id)
            .map(|p| self.view(p))
    }
}

#[derive(Debug)]
pub struct Index {
    /// `lang::fingerprint()` of the build that wrote this index.
    pub fingerprint: u64,
    /// Keys are paths relative to the repo root, with `/` separators. Entries are shared,
    /// so refreshing an index in memory only copies pointers for unchanged files.
    pub files: BTreeMap<String, Arc<FileEntry>>,
}

pub struct BuildStats {
    pub files: usize,
    pub reparsed: usize,
    /// Source files and folders that could not be indexed this time.
    pub problems: Problems,
    /// Files in the previous index that no longer exist (or are no longer indexable).
    pub removed: usize,
    pub symbols: usize,
    pub elapsed_ms: u128,
}

/// What a build had to leave out, so callers (and agents) know where the index has gaps.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Problems {
    /// Source files over `MAX_FILE_BYTES` (usually generated or bundled).
    pub oversized: Vec<String>,
    /// Source files that could not be stat-ed or read.
    pub unreadable: Vec<String>,
    /// Folders (or other walk errors) that could not be listed; their files are missing.
    pub unwalkable: Vec<String>,
}

impl Problems {
    pub fn is_empty(&self) -> bool {
        self.oversized.is_empty() && self.unreadable.is_empty() && self.unwalkable.is_empty()
    }

    fn sort(&mut self) {
        self.oversized.sort();
        self.unreadable.sort();
        self.unwalkable.sort();
    }

    /// One short paragraph for a person or an agent, or `None` when nothing was left out.
    pub fn summary(&self) -> Option<String> {
        if self.is_empty() {
            return None;
        }
        fn some(list: &[String]) -> String {
            const SHOWN: usize = 3;
            let mut s = list
                .iter()
                .take(SHOWN)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if list.len() > SHOWN {
                s.push_str(&format!(", +{} more", list.len() - SHOWN));
            }
            s
        }
        fn files(n: usize) -> String {
            if n == 1 {
                "1 file".into()
            } else {
                format!("{n} files")
            }
        }
        let mut parts = Vec::new();
        if !self.oversized.is_empty() {
            parts.push(format!(
                "{} over {} KiB ({})",
                files(self.oversized.len()),
                MAX_FILE_BYTES / 1024,
                some(&self.oversized)
            ));
        }
        if !self.unreadable.is_empty() {
            parts.push(format!(
                "{} unreadable ({})",
                files(self.unreadable.len()),
                some(&self.unreadable)
            ));
        }
        if !self.unwalkable.is_empty() {
            parts.push(format!(
                "{} that could not be listed ({})",
                match self.unwalkable.len() {
                    1 => "1 folder".to_string(),
                    n => format!("{n} folders"),
                },
                some(&self.unwalkable)
            ));
        }
        Some(format!(
            "not indexed: {}. Symbols in these are invisible to aindex; use grep/Read for them.",
            parts.join("; ")
        ))
    }
}

impl BuildStats {
    /// Whether the index differs from the one it was built from.
    pub fn changed(&self) -> bool {
        self.reparsed > 0 || self.removed > 0
    }
}

impl Index {
    pub fn path(root: &Path) -> PathBuf {
        root.join(INDEX_DIR).join(INDEX_FILE)
    }

    pub fn load(root: &Path) -> Result<Self> {
        let p = Self::path(root);
        let data = fs::read(&p)
            .with_context(|| format!("no index at {} (run `aindex index` first)", p.display()))?;
        let idx = codec::decode(&data).context("index is corrupt or from another version")?;
        anyhow::ensure!(
            idx.fingerprint == lang::fingerprint(),
            "index was built by a different aindex version; re-run `aindex index`"
        );
        Ok(idx)
    }

    pub fn save(&self, root: &Path) -> Result<()> {
        let dir = root.join(INDEX_DIR);
        fs::create_dir_all(&dir)?;
        // Keep the index out of git without touching the repo's own .gitignore.
        let gi = dir.join(".gitignore");
        if !gi.exists() {
            fs::write(&gi, "*\n")?;
        }
        // Unique per process and thread: the CLI and a running server may save at once.
        let tmp = dir.join(format!(
            "{INDEX_FILE}.{}.{:?}.tmp",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::write(&tmp, codec::encode(self))?;
        fs::rename(&tmp, Self::path(root))?;
        // Index format 2 and earlier.
        let _ = fs::remove_file(dir.join("index.json"));
        remove_legacy_dir(root);
        Ok(())
    }

    /// Walk `root` (respecting .gitignore), reuse entries whose mtime and size are unchanged,
    /// and re-parse the rest in parallel.
    pub fn build(root: &Path, previous: Option<&Index>) -> Result<(Self, BuildStats)> {
        let start = Instant::now();
        let empty = BTreeMap::new();
        let prev = previous.map_or(&empty, |i| &i.files);

        let problems = std::sync::Mutex::new(Problems::default());
        // Walk in parallel: on large repos stat-ing every file is most of a no-op refresh.
        let found = std::sync::Mutex::new(Vec::new());
        walker(root).build_parallel().run(|| {
            let (found, problems) = (&found, &problems);
            Box::new(move |e| {
                match e {
                    Ok(e) => {
                        if let Some(c) = candidate(root, e, problems) {
                            lock(found).push(c);
                        }
                    }
                    Err(err) => {
                        lock(problems).unwalkable.push(walk_error(root, &err));
                    }
                }
                ignore::WalkState::Continue
            })
        });
        let candidates = found.into_inner().unwrap_or_else(|e| e.into_inner());

        let (fresh, stale): (Vec<_>, Vec<_>) =
            candidates
                .into_iter()
                .partition(|(rel, _, _, mtime, size)| {
                    prev.get(rel)
                        .is_some_and(|f| f.mtime_ns == *mtime && f.size == *size)
                });

        let reparsed: Vec<(String, Arc<FileEntry>)> = stale
            .into_par_iter()
            .map_init(TagsContext::new, |ctx, (rel, path, lang, mtime, size)| {
                // Unreadable right now: leave it out so the next refresh tries again, rather
                // than caching "no symbols" under metadata that may never change.
                let Ok(src) = fs::read(&path) else {
                    lock(&problems).unreadable.push(rel.clone());
                    return None;
                };
                let symbols = extract_file(ctx, lang, &src);
                Some((rel, Arc::new(FileEntry::new(mtime, size, symbols))))
            })
            .flatten()
            .collect();

        let mut files = BTreeMap::new();
        for (rel, ..) in fresh {
            let entry = prev[&rel].clone();
            files.insert(rel, entry);
        }
        let reparsed_count = reparsed.len();
        files.extend(reparsed);
        let removed = prev.keys().filter(|k| !files.contains_key(*k)).count();

        let mut problems = problems.into_inner().unwrap_or_else(|e| e.into_inner());
        problems.sort();
        let stats = BuildStats {
            files: files.len(),
            reparsed: reparsed_count,
            problems,
            removed,
            symbols: files.values().map(|f| f.len()).sum(),
            elapsed_ms: start.elapsed().as_millis(),
        };
        Ok((
            Index {
                fingerprint: lang::fingerprint(),
                files,
            },
            stats,
        ))
    }

    /// Every symbol with its file, in path order.
    #[cfg(test)]
    pub fn symbols(&self) -> impl Iterator<Item = (&str, Sym<'_>)> {
        self.files
            .iter()
            .flat_map(|(path, f)| f.symbols().map(move |s| (path.as_str(), s)))
    }

    /// Every symbol named `name`, in path order.
    pub fn named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = (&'a str, Sym<'a>)> {
        self.files
            .iter()
            .flat_map(move |(path, f)| f.named(name).map(move |s| (path.as_str(), s)))
    }
}

type Candidate = (String, PathBuf, &'static Lang, u128, u64);

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A walk error as a short message, with paths relative to the root.
fn walk_error(root: &Path, err: &ignore::Error) -> String {
    let prefix = format!("{}/", root.display());
    err.to_string().replace(&prefix, "")
}

/// A file worth indexing: (relative key, path, language, mtime, size).
fn candidate(
    root: &Path,
    e: ignore::DirEntry,
    problems: &std::sync::Mutex<Problems>,
) -> Option<Candidate> {
    if !e.file_type()?.is_file() {
        return None;
    }
    let lang = lang::for_path(e.path())?;
    let shown = || rel_key(root, e.path()).unwrap_or_else(|| e.path().display().to_string());
    let Ok(meta) = e.metadata() else {
        lock(problems).unreadable.push(shown());
        return None;
    };
    if meta.len() > MAX_FILE_BYTES {
        lock(problems).oversized.push(shown());
        return None;
    }
    let mtime = meta
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos();
    let rel = rel_key(root, e.path())?;
    Some((rel, e.into_path(), lang, mtime, meta.len()))
}

/// Extract symbols from a file, handling languages whose code is embedded in markup
/// (Svelte, Vue) by blanking everything outside `<script>` blocks first.
pub(crate) fn extract_file(ctx: &mut TagsContext, lang: &Lang, src: &[u8]) -> Vec<Symbol> {
    if lang.embedded {
        let (masked, ts) = mask_scripts(src);
        return extract(ctx, lang::script_lang(ts), &masked);
    }
    extract(ctx, lang, src)
}

pub(crate) fn extract(ctx: &mut TagsContext, lang: &Lang, src: &[u8]) -> Vec<Symbol> {
    let Ok((tags, _)) = ctx.generate_tags(lang.config(), src, None) else {
        return Vec::new();
    };
    let line_starts = line_starts(src);
    let line_of = |byte: usize| line_starts.partition_point(|&s| s <= byte); // 1-based
    let col_of = |byte: usize, line: usize| byte - line_starts[line - 1];
    let mut syms: Vec<Symbol> = Vec::new();
    for t in tags.filter_map(|t| t.ok()) {
        if t.range.start == usize::MAX {
            continue; // tree-sitter-tags marks ignored tags this way
        }
        let kind = lang.config().syntax_type_name(t.syntax_type_id);
        if kind == "callback" {
            // An anonymous function passed to a call; the "name" is the function itself.
            let (start, end) = (line_of(t.name_range.start), line_of(t.name_range.end - 1));
            if start == end
                || syms
                    .last()
                    .is_some_and(|l| l.role == Role::Scope && l.line == start)
            {
                continue;
            }
            // The callee is the call's text up to its argument list: the earliest `(` that is
            // still open where the function starts (`a(b).then(x, () => ...)` -> `a(b).then`).
            let before = &src[t.range.start..t.name_range.start];
            let mut open = Vec::new();
            for (i, b) in before.iter().enumerate() {
                match b {
                    b'(' => open.push(i),
                    b')' => {
                        open.pop();
                    }
                    _ => {}
                }
            }
            let callee = &before[..open.first().copied().unwrap_or(before.len())];
            let mut name: String = String::from_utf8_lossy(callee).split_whitespace().collect();
            if name.chars().count() > 40 {
                name = format!("{}…", name.chars().take(40).collect::<String>());
            }
            syms.push(Symbol {
                name: format!("{name} callback"),
                kind: kind.to_string(),
                role: Role::Scope,
                line: start,
                col: t.span.start.column + 1,
                start_line: start,
                end_line: end,
                start_col: col_of(t.name_range.start, start),
                end_col: col_of(t.name_range.end, end),
                container: None,
                qualifier: None,
            });
            continue;
        }
        syms.push(Symbol {
            name: String::from_utf8_lossy(&src[t.name_range.clone()]).into_owned(),
            kind: kind.to_string(),
            role: if t.is_definition {
                Role::Def
            } else {
                Role::Ref
            },
            line: t.span.start.row + 1,
            col: t.span.start.column + 1,
            start_line: line_of(t.range.start),
            end_line: line_of(t.range.end.saturating_sub(1).max(t.range.start)),
            start_col: col_of(t.range.start, line_of(t.range.start)),
            end_col: col_of(
                t.range.end.max(t.range.start),
                line_of(t.range.end.saturating_sub(1).max(t.range.start)),
            ),
            container: None,
            // The qualifier for defs (e.g. C++ `Widget::helper`) seeds the container below.
            // A destructured name's receiver is on the other side of `=`: unknown.
            qualifier: if kind == "destructure" {
                Some(crate::resolve::DESTRUCTURED.to_string())
            } else {
                qualifier_before(src, t.name_range.start)
            },
        });
    }
    assign_containers(lang, src, &mut syms);
    crate::infer::receivers(lang.name, src, &mut syms);
    import_aliases(src, &mut syms);
    syms
}

/// JS/TS `import { Header as H2 }`: each use of `H2` in the file is also a reference to
/// `Header`, so `refs Header` finds `<H2 />`.
fn import_aliases(src: &[u8], syms: &mut Vec<Symbol>) {
    if !syms.iter().any(|s| s.kind == "import") {
        return;
    }
    let text = String::from_utf8_lossy(src);
    let mut aliases: Vec<(String, String)> = Vec::new();
    for import in text.split("import").skip(1) {
        let Some(body) = import.split_once('{').and_then(|(_, b)| b.split_once('}')) else {
            continue;
        };
        for part in body.0.split(',') {
            let mut w = part.split_whitespace();
            if let (Some(orig), Some("as"), Some(local), None) =
                (w.next(), w.next(), w.next(), w.next())
                && orig != local
                && orig != "default"
            {
                aliases.push((local.to_string(), orig.to_string()));
            }
        }
    }
    let extra: Vec<Symbol> = syms
        .iter()
        .filter(|s| s.role == Role::Ref && s.kind != "import")
        .filter_map(|s| {
            let (_, orig) = aliases.iter().find(|(local, _)| *local == s.name)?;
            Some(Symbol {
                name: orig.clone(),
                ..s.clone()
            })
        })
        .collect();
    syms.extend(extra);
}

/// Set each definition's container: the innermost enclosing class-like definition, else an
/// explicit qualifier (C++ `Widget::helper`), else the Go receiver or Rust `impl` type.
fn assign_containers(lang: &Lang, src: &[u8], syms: &mut [Symbol]) {
    let lines: Vec<&[u8]> = src.split(|&b| b == b'\n').collect();
    // Sweep definitions outermost-first, keeping a stack of open class-like definitions.
    let mut order: Vec<usize> = (0..syms.len())
        .filter(|&i| syms[i].role == Role::Def)
        .collect();
    order.sort_by_key(|&i| (syms[i].start_line, std::cmp::Reverse(syms[i].end_line)));
    let mut open: Vec<usize> = Vec::new();
    let mut containers: Vec<(usize, Option<String>)> = Vec::with_capacity(order.len());
    for &i in &order {
        let s = &syms[i];
        while open
            .last()
            .is_some_and(|&o| syms[o].end_line < s.start_line)
        {
            open.pop();
        }
        // On one line (`class A { m() {} }`), the member's name comes after the type's.
        let enclosing = open.iter().rev().map(|&o| &syms[o]).find(|o| {
            s.end_line <= o.end_line
                && ((o.start_line, o.end_line) != (s.start_line, s.end_line)
                    || (o.line == s.line && o.col < s.col))
        });
        let container = if let Some(o) = enclosing {
            Some(o.name.clone())
        } else if let Some(q) = s.qualifier.as_deref().filter(|q| !q.is_empty()) {
            Some(q.to_string())
        } else if lang.name == "go" {
            go_receiver(lines.get(s.start_line - 1).copied().unwrap_or_default())
        } else if lang.name == "rust" {
            rust_impl_type(&lines, s.start_line - 1)
        } else {
            None
        };
        containers.push((i, container));
        if is_type_kind(&s.kind) {
            open.push(i);
        }
    }
    for (i, c) in containers {
        syms[i].container = c;
        syms[i].qualifier = None;
    }
}

pub fn is_type_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "interface" | "type" | "struct" | "trait" | "enum" | "implementation"
    )
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

/// What precedes the name at `start`: `Foo::name`, `obj.name`, `p->name`, `a?.name`.
fn qualifier_before(src: &[u8], start: usize) -> Option<String> {
    let mut i = start;
    while i > 0 && src[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let sep = [&b"::"[..], b"->", b"?.", b"."]
        .into_iter()
        .find(|sep| src[..i].ends_with(sep))?;
    i -= sep.len();
    while i > 0 && src[i - 1].is_ascii_whitespace() {
        i -= 1;
    }
    let end = i;
    while i > 0 && is_ident(src[i - 1]) {
        i -= 1;
    }
    if i == end {
        return Some(String::new()); // `a().b`, `x[0].b`, `"s".len`
    }
    Some(String::from_utf8_lossy(&src[i..end]).into_owned())
}

/// `func (s *Server[T]) Name(` -> `Server`.
fn go_receiver(line: &[u8]) -> Option<String> {
    let line = std::str::from_utf8(line).ok()?.trim_start();
    let rest = line.strip_prefix("func")?.trim_start().strip_prefix('(')?;
    let recv = &rest[..rest.find(')')?];
    let ty = recv.split_whitespace().last()?.trim_start_matches('*');
    let ty = ty.split('[').next()?;
    (!ty.is_empty()).then(|| ty.to_string())
}

/// Walk up from line `idx` (0-based) to the nearest less-indented line; if it is an `impl`
/// header, return the implementing type (`impl<T> Trait for Foo<T>` -> `Foo`).
fn rust_impl_type(lines: &[&[u8]], idx: usize) -> Option<String> {
    let indent = |l: &[u8]| l.iter().take_while(|b| **b == b' ' || **b == b'\t').count();
    let own = indent(lines.get(idx)?);
    if own == 0 {
        return None;
    }
    let header = lines[..idx]
        .iter()
        .rev()
        .find(|l| !l.iter().all(|b| b.is_ascii_whitespace()) && indent(l) < own)?;
    let header = std::str::from_utf8(header).ok()?.trim();
    let rest = header
        .strip_prefix("unsafe ")
        .unwrap_or(header)
        .strip_prefix("impl")?;
    // Drop generic parameters right after `impl`.
    let mut rest = rest.trim_start();
    if rest.starts_with('<') {
        let mut depth = 0;
        let end = rest.char_indices().find_map(|(i, c)| {
            match c {
                '<' => depth += 1,
                '>' => depth -= 1,
                _ => {}
            }
            (depth == 0).then_some(i)
        })?;
        rest = rest[end + 1..].trim_start();
    }
    if let Some(pos) = rest.find(" for ") {
        rest = &rest[pos + 5..];
    }
    let path = rest.split(['<', '{', ' ']).next()?;
    let ty = path.rsplit("::").next()?.trim_start_matches(['&', '*']);
    (!ty.is_empty() && ty.bytes().all(is_ident)).then(|| ty.to_string())
}

/// Blank out everything except the contents of `<script>` blocks, keeping newlines so line
/// numbers stay correct. Returns the masked source and whether any block is TypeScript.
fn mask_scripts(src: &[u8]) -> (Vec<u8>, bool) {
    let mut out: Vec<u8> = src
        .iter()
        .map(|&b| if b == b'\n' { b'\n' } else { b' ' })
        .collect();
    let mut ts = false;
    let mut pos = 0;
    while let Some(open) = find(src, b"<script", pos) {
        let Some(tag_end) = find(src, b">", open) else {
            break;
        };
        let attrs = String::from_utf8_lossy(&src[open..tag_end]);
        if attrs.contains("lang=\"ts\"")
            || attrs.contains("lang='ts'")
            || attrs.contains("lang=\"typescript\"")
        {
            ts = true;
        }
        let body = tag_end + 1;
        let close = find(src, b"</script>", body).unwrap_or(src.len());
        out[body..close].copy_from_slice(&src[body..close]);
        pos = close;
    }
    (out, ts)
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?
        .windows(needle.len())
        .position(|w| w == needle)
        .map(|i| i + from)
}

fn line_starts(src: &[u8]) -> Vec<usize> {
    std::iter::once(0)
        .chain(
            src.iter()
                .enumerate()
                .filter(|(_, b)| **b == b'\n')
                .map(|(i, _)| i + 1),
        )
        .collect()
}

/// The nearest directory at or above `start` that is a git repository root or already has
/// a aindex index.
pub fn discover_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| {
            // `index.json`: the format before the binary index; `.symdex`: the folder before
            // the rename. Both still mark an opted-in root.
            d.join(".git").exists()
                || [INDEX_DIR, LEGACY_DIR].iter().any(|n| {
                    let dir = d.join(n);
                    dir.join(INDEX_FILE).exists() || dir.join("index.json").exists()
                })
        })
        .map(Path::to_path_buf)
}

/// Remove the pre-rename `.symdex/` cache once `.aindex/` has replaced it. Only files symdex
/// itself wrote are removed, and the folder only if that leaves it empty.
fn remove_legacy_dir(root: &Path) {
    let dir = root.join(LEGACY_DIR);
    let Ok(entries) = fs::read_dir(&dir) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if matches!(&*name, "index.bin" | "index.json" | ".gitignore") || name.ends_with(".tmp") {
            let _ = fs::remove_file(e.path());
        }
    }
    let _ = fs::remove_dir(&dir);
}

pub fn rel_key(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    Some(
        rel.components()
            .map(|c| c.as_os_str().to_string_lossy())
            .collect::<Vec<_>>()
            .join("/"),
    )
}

/// The on-disk format: a header, then per file its path, metadata, string table and
/// fixed-size symbol records, all little-endian. Decoding is a few bulk copies per file.
mod codec {
    use super::*;

    pub fn encode(idx: &Index) -> Vec<u8> {
        let total: usize = idx
            .files
            .iter()
            .map(|(k, f)| {
                64 + k.len() + f.strings.len() + 4 * f.offsets.len() + PACKED_BYTES * f.syms.len()
            })
            .sum();
        let mut out = Vec::with_capacity(32 + total);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&INDEX_VERSION.to_le_bytes());
        out.extend_from_slice(&idx.fingerprint.to_le_bytes());
        out.extend_from_slice(&(idx.files.len() as u64).to_le_bytes());
        for (path, f) in &idx.files {
            bytes(&mut out, path.as_bytes());
            out.extend_from_slice(&f.mtime_ns.to_le_bytes());
            out.extend_from_slice(&f.size.to_le_bytes());
            bytes(&mut out, f.strings.as_bytes());
            out.extend_from_slice(&(f.offsets.len() as u32).to_le_bytes());
            for o in &f.offsets {
                out.extend_from_slice(&o.to_le_bytes());
            }
            out.extend_from_slice(&(f.syms.len() as u32).to_le_bytes());
            for p in &f.syms {
                for v in [
                    p.name,
                    p.kind,
                    p.container,
                    p.qualifier,
                    p.line,
                    p.col,
                    p.start_line,
                    p.end_line,
                    p.start_col,
                    p.end_col,
                ] {
                    out.extend_from_slice(&v.to_le_bytes());
                }
                out.push(p.role);
            }
        }
        out
    }

    fn bytes(out: &mut Vec<u8>, b: &[u8]) {
        out.extend_from_slice(&(b.len() as u32).to_le_bytes());
        out.extend_from_slice(b);
    }

    struct Reader<'a>(&'a [u8]);

    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Result<&'a [u8]> {
            anyhow::ensure!(self.0.len() >= n, "truncated");
            let (a, b) = self.0.split_at(n);
            self.0 = b;
            Ok(a)
        }
        fn u32(&mut self) -> Result<u32> {
            Ok(u32::from_le_bytes(self.take(4)?.try_into()?))
        }
        fn u64(&mut self) -> Result<u64> {
            Ok(u64::from_le_bytes(self.take(8)?.try_into()?))
        }
        fn u128(&mut self) -> Result<u128> {
            Ok(u128::from_le_bytes(self.take(16)?.try_into()?))
        }
        fn string(&mut self) -> Result<String> {
            let n = self.u32()? as usize;
            Ok(std::str::from_utf8(self.take(n)?)?.to_string())
        }
    }

    pub fn decode(data: &[u8]) -> Result<Index> {
        let mut r = Reader(data);
        anyhow::ensure!(r.take(8)? == MAGIC, "not a aindex index");
        let version = r.u32()?;
        anyhow::ensure!(version == INDEX_VERSION, "index format {version}");
        let fingerprint = r.u64()?;
        let n = r.u64()? as usize;
        let mut files = BTreeMap::new();
        for _ in 0..n {
            let path = r.string()?;
            let mtime_ns = r.u128()?;
            let size = r.u64()?;
            let strings = r.string()?;
            let n_off = r.u32()? as usize;
            let offsets: Vec<u32> = r
                .take(4 * n_off)?
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| u32::from_le_bytes(*c))
                .collect();
            anyhow::ensure!(
                offsets.first() == Some(&0)
                    && offsets.windows(2).all(|w| w[0] <= w[1])
                    && *offsets.last().unwrap() as usize == strings.len()
                    && offsets
                        .iter()
                        .all(|&o| strings.is_char_boundary(o as usize)),
                "bad string table"
            );
            let n_strings = (n_off - 1) as u32;
            let n_syms = r.u32()? as usize;
            let raw = r.take(PACKED_BYTES * n_syms)?;
            let mut syms = Vec::with_capacity(n_syms);
            for c in raw.as_chunks::<PACKED_BYTES>().0 {
                let v = |i: usize| u32::from_le_bytes(c[4 * i..4 * i + 4].try_into().unwrap());
                let p = Packed {
                    name: v(0),
                    kind: v(1),
                    container: v(2),
                    qualifier: v(3),
                    line: v(4),
                    col: v(5),
                    start_line: v(6),
                    end_line: v(7),
                    start_col: v(8),
                    end_col: v(9),
                    role: c[40],
                };
                let ok = |id: u32| id < n_strings;
                let opt = |id: u32| id == NONE || id < n_strings;
                anyhow::ensure!(
                    ok(p.name) && ok(p.kind) && opt(p.container) && opt(p.qualifier) && p.role <= 2,
                    "bad symbol"
                );
                anyhow::ensure!(
                    p.line >= 1 && p.start_line >= 1 && p.start_line <= p.end_line,
                    "bad symbol position"
                );
                syms.push(p);
            }
            let entry = FileEntry {
                mtime_ns,
                size,
                strings,
                offsets,
                syms,
            };
            // Lookups binary-search the table, so it must be strictly sorted.
            anyhow::ensure!(
                (1..n_strings).all(|i| entry.string(i - 1) < entry.string(i)),
                "unsorted string table"
            );
            files.insert(path, Arc::new(entry));
        }
        anyhow::ensure!(r.0.is_empty(), "trailing data");
        Ok(Index { fingerprint, files })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn symbols(ext: &str, src: &str) -> Vec<Symbol> {
        let lang = lang::for_path(Path::new(&format!("x.{ext}"))).unwrap();
        extract(&mut TagsContext::new(), lang, src.as_bytes())
    }

    fn find<'a>(syms: &'a [Symbol], name: &str, role: Role) -> &'a Symbol {
        syms.iter()
            .find(|s| s.name == name && s.role == role)
            .unwrap_or_else(|| panic!("{name} {role:?}"))
    }

    #[test]
    fn go_defs_and_calls() {
        let syms = symbols(
            "go",
            "package main\n\nfunc helper() int {\n\treturn 1\n}\n\nfunc main() {\n\thelper()\n}\n",
        );
        let def = find(&syms, "helper", Role::Def);
        assert_eq!((def.kind.as_str(), def.line, def.col), ("function", 3, 6));
        assert_eq!((def.start_line, def.end_line), (3, 5));
        let call = find(&syms, "helper", Role::Ref);
        assert_eq!((call.kind.as_str(), call.line), ("call", 8));
    }

    #[test]
    fn rust_defs_and_calls() {
        let syms = symbols(
            "rs",
            "struct Point;\n\nfn make() -> Point {\n    Point\n}\n\nfn main() {\n    make();\n}\n",
        );
        assert_eq!(find(&syms, "Point", Role::Def).line, 1);
        let def = find(&syms, "make", Role::Def);
        assert_eq!((def.start_line, def.end_line), (3, 5));
        assert_eq!(find(&syms, "make", Role::Ref).line, 8);
    }

    #[test]
    fn containers_and_qualifiers() {
        let syms = symbols(
            "rs",
            "struct Index;\n\nimpl Index {\n    pub fn build() -> Self {\n        Index\n    }\n}\n\nimpl<T> Clone for Wrap<T> {\n    fn clone(&self) -> Self {\n        Self::build();\n        self.go();\n        x().y();\n        z()\n    }\n}\n",
        );
        let def = |n: &str| {
            syms.iter()
                .find(|s| s.name == n && s.role == Role::Def)
                .unwrap()
        };
        let rf = |n: &str| {
            syms.iter()
                .find(|s| s.name == n && s.role == Role::Ref)
                .unwrap()
        };
        assert_eq!(def("build").container.as_deref(), Some("Index"));
        assert_eq!(def("clone").container.as_deref(), Some("Wrap"));
        assert_eq!(rf("build").qualifier.as_deref(), Some("Self"));
        assert_eq!(rf("go").qualifier.as_deref(), Some("self"));
        assert_eq!(rf("y").qualifier.as_deref(), Some(""));
        assert_eq!(rf("z").qualifier, None);

        let go = symbols(
            "go",
            "package a\n\nfunc (s *Server[T]) Run() {}\n\nfunc main() { pkg.Do(); s.Run() }\n",
        );
        let run = go
            .iter()
            .find(|s| s.name == "Run" && s.role == Role::Def)
            .unwrap();
        assert_eq!(run.container.as_deref(), Some("Server"));
        let call = go.iter().find(|s| s.name == "Do").unwrap();
        assert_eq!(call.qualifier.as_deref(), Some("pkg"));

        let cpp = symbols(
            "cpp",
            "void Widget::draw() {\n}\nclass B {\n  void f();\n};\n",
        );
        let draw = cpp.iter().find(|s| s.name == "draw").unwrap();
        assert_eq!(draw.container.as_deref(), Some("Widget"));
        let f = cpp.iter().find(|s| s.name == "f").unwrap();
        assert_eq!(f.container.as_deref(), Some("B"));
    }

    #[test]
    fn anonymous_callbacks_are_scopes() {
        let syms = symbols(
            "js",
            "onMount(() => {\n  start();\n});\napp.get('/', function (req) {\n  go();\n});\nxs.map((x) => x);\n",
        );
        let scopes: Vec<_> = syms
            .iter()
            .filter(|s| s.role == Role::Scope)
            .map(|s| (s.name.as_str(), s.start_line, s.end_line))
            .collect();
        assert_eq!(
            scopes,
            [("onMount callback", 1, 3), ("app.get callback", 4, 6)]
        );
        // Codex review: the scope is the function, not every argument of the call.
        let syms = symbols(
            "js",
            "register(\n  buildOptions(),\n  () => {\n    run();\n  },\n  function () {\n    stop();\n  }\n);\n",
        );
        let scopes: Vec<_> = syms
            .iter()
            .filter(|s| s.role == Role::Scope)
            .map(|s| (s.name.as_str(), s.start_line, s.end_line))
            .collect();
        assert_eq!(
            scopes,
            [("register callback", 3, 5), ("register callback", 6, 8)]
        );
        let go = symbols(
            "go",
            "package a\n\nfunc T(t *testing.T) {\n\tt.Run(\"x\", func(t *testing.T) {\n\t\thelper()\n\t})\n}\n",
        );
        assert!(
            go.iter()
                .any(|s| s.role == Role::Scope && s.name == "t.Run callback")
        );
    }

    #[test]
    fn svelte_script_blocks() {
        let lang = lang::for_path(Path::new("App.svelte")).unwrap();
        let src = "<script lang=\"ts\">\n  function helper(a: number) {\n    return a;\n  }\n  helper(1);\n</script>\n\n<button on:click={() => helper(2)}>x</button>\n";
        let syms = extract_file(&mut TagsContext::new(), lang, src.as_bytes());
        assert!(!syms.iter().any(|s| s.role == Role::Scope)); // the handler is on one line
        let def = find(&syms, "helper", Role::Def);
        assert_eq!((def.line, def.start_line, def.end_line), (2, 2, 4));
        assert_eq!(find(&syms, "helper", Role::Ref).line, 5);
    }

    #[test]
    fn incremental_build_reuses_unchanged_files() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.go"), "package a\nfunc A() {}\n").unwrap();
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "not code").unwrap();

        let (idx, stats) = Index::build(dir.path(), None).unwrap();
        assert_eq!((stats.files, stats.reparsed), (2, 2));
        idx.save(dir.path()).unwrap();

        let (_, stats) = Index::build(dir.path(), Some(&Index::load(dir.path()).unwrap())).unwrap();
        assert_eq!(stats.reparsed, 0);

        fs::write(dir.path().join("b.rs"), "fn b() {}\nfn c() {}\n").unwrap();
        let (idx, stats) =
            Index::build(dir.path(), Some(&Index::load(dir.path()).unwrap())).unwrap();
        assert_eq!(stats.reparsed, 1);
        assert!(idx.symbols().any(|(p, s)| p == "b.rs" && s.name == "c"));

        // An index written by a build with different extraction rules is rebuilt from scratch.
        let mut idx = Index::load(dir.path()).unwrap();
        idx.fingerprint ^= 1;
        idx.save(dir.path()).unwrap();
        assert!(Index::load(dir.path()).is_err());
    }

    #[test]
    fn codec_round_trips_and_rejects_corruption() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(
            dir.path().join("a.rs"),
            "struct S;
impl S {
    fn f(&self) {
        self.g();
        crate::h();
    }
}
",
        )
        .unwrap();
        fs::write(
            dir.path().join("b.go"),
            "package b
func B() { B() }
",
        )
        .unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let bytes = codec::encode(&idx);
        let back = codec::decode(&bytes).unwrap();
        let all = |i: &Index| -> Vec<String> {
            i.symbols()
                .map(|(p, s)| {
                    format!(
                        "{p} {} {:?} {} {} {}:{} {}-{} {:?} {:?}",
                        s.name,
                        s.role,
                        s.kind,
                        p.len(),
                        s.line,
                        s.col,
                        s.start_line,
                        s.end_line,
                        s.container,
                        s.qualifier
                    )
                })
                .collect()
        };
        assert_eq!(all(&idx), all(&back));
        assert!(all(&idx).len() > 5);
        // Truncated or trailing data is an error, never a panic or a partial index.
        for cut in [0, 8, bytes.len() / 2, bytes.len() - 1] {
            assert!(codec::decode(&bytes[..cut]).is_err(), "cut at {cut}");
        }
        let mut extra = bytes.clone();
        extra.push(0);
        assert!(codec::decode(&extra).is_err());
    }

    /// Codex review: a corrupt index must be rejected, not panic later in a query.
    #[test]
    fn decode_rejects_impossible_symbols() {
        let syms = symbols("rs", "fn a() {}\nfn b() {\n    a();\n}\n");
        let corruptions: [fn(&mut FileEntry); 4] = [
            |f| f.syms[0].line = 0,
            |f| (f.syms[0].start_line, f.syms[0].end_line) = (9, 2),
            |f| f.syms[0].start_line = 0,
            // Swap two names so the table is no longer sorted.
            |f| {
                let (a, b) = (f.string(0).to_string(), f.string(1).to_string());
                f.strings = format!("{b}{a}{}", &f.strings[a.len() + b.len()..]);
                f.offsets[1] = b.len() as u32;
            },
        ];
        let good = Index {
            fingerprint: 1,
            files: [(
                "a.rs".to_string(),
                Arc::new(FileEntry::new(1, 2, syms.clone())),
            )]
            .into(),
        };
        codec::decode(&codec::encode(&good)).unwrap();
        for (i, corrupt) in corruptions.into_iter().enumerate() {
            let mut f = FileEntry::new(1, 2, syms.clone());
            corrupt(&mut f);
            let idx = Index {
                fingerprint: 1,
                files: [("a.rs".to_string(), Arc::new(f))].into(),
            };
            assert!(
                codec::decode(&codec::encode(&idx)).is_err(),
                "corruption {i}"
            );
        }
    }

    /// Codex review: a file that can't be read must not be cached as having no symbols.
    #[cfg(unix)]
    #[test]
    fn unreadable_files_are_retried() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("a.go");
        fs::write(&f, "package a\nfunc A() {}\n").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read(&f).is_ok() {
            return; // running as root
        }
        let (idx, stats) = Index::build(dir.path(), None).unwrap();
        assert_eq!(stats.problems.unreadable, ["a.go"]);
        fs::set_permissions(&f, fs::Permissions::from_mode(0o644)).unwrap();
        let (idx, stats) = Index::build(dir.path(), Some(&idx)).unwrap();
        assert!(idx.symbols().any(|(_, s)| s.name == "A"));
        assert!(stats.problems.is_empty());
    }

    /// A folder that can't be listed is reported, not silently dropped.
    #[cfg(unix)]
    #[test]
    fn unlistable_folders_are_reported() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("locked");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("a.go"), "package a\nfunc A() {}\n").unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o000)).unwrap();
        let readable = fs::read_dir(&sub).is_ok();
        let (_, stats) = Index::build(dir.path(), None).unwrap();
        fs::set_permissions(&sub, fs::Permissions::from_mode(0o755)).unwrap();
        if readable {
            return; // running as root
        }
        assert_eq!(stats.problems.unwalkable.len(), 1, "{:?}", stats.problems);
        let note = stats.problems.summary().unwrap();
        assert!(
            note.contains("locked") && !note.contains(&*dir.path().to_string_lossy()),
            "{note}"
        );
    }

    /// An index from before the binary format still marks a (non-git) root.
    #[test]
    fn legacy_index_marks_root() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".aindex")).unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(dir.path().join(".aindex/index.json"), "{}").unwrap();
        assert_eq!(
            discover_root(&dir.path().join("sub")).as_deref(),
            Some(dir.path())
        );
    }

    /// A `.symdex/` cache from before the rename marks the root, then is replaced.
    #[test]
    fn pre_rename_cache_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(".symdex");
        fs::create_dir_all(&old).unwrap();
        fs::create_dir_all(dir.path().join("sub")).unwrap();
        fs::write(old.join("index.bin"), "old").unwrap();
        fs::write(old.join(".gitignore"), "*\n").unwrap();
        assert_eq!(
            discover_root(&dir.path().join("sub")).as_deref(),
            Some(dir.path())
        );
        fs::write(dir.path().join("a.go"), "package a\nfunc A() {}\n").unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        idx.save(dir.path()).unwrap();
        assert!(!old.exists());
        assert!(Index::path(dir.path()).exists());
    }

    #[test]
    fn oversized_files_are_skipped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("small.js"), "function a() {}\n").unwrap();
        let big = "function b() {}\n".repeat(MAX_FILE_BYTES as usize / 16 + 1);
        fs::write(dir.path().join("bundle.js"), big).unwrap();
        let (idx, stats) = Index::build(dir.path(), None).unwrap();
        assert_eq!(stats.files, 1);
        assert_eq!(stats.problems.oversized, ["bundle.js"]);
        let note = stats.problems.summary().unwrap();
        assert!(note.contains("1 file over 1024 KiB (bundle.js)"), "{note}");
        assert!(idx.files.contains_key("small.js"));
    }
}
