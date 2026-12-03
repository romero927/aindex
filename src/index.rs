//! Building, saving and loading the symbol index.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Instant, UNIX_EPOCH};

use anyhow::{Context, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use tree_sitter_tags::TagsContext;

use crate::lang::{self, Lang};

const INDEX_VERSION: u32 = 2;
pub const INDEX_DIR: &str = ".symdex";
const INDEX_FILE: &str = "index.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Def,
    Ref,
    /// An anonymous function passed to a call (`onMount(() => {...})`). Only used to say
    /// which code a reference sits in; never returned as a definition.
    Scope,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
    /// Definitions: the class/type/impl this belongs to, e.g. `Index` for `impl Index { fn build }`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// References: what the name is accessed through, e.g. `Index` in `Index::build()` or
    /// `self` in `self.run()`. `Some("")` means a complex expression such as `a().b()`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualifier: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub lang: String,
    pub mtime_ns: u128,
    pub size: u64,
    pub symbols: Vec<Symbol>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Index {
    pub version: u32,
    /// `lang::fingerprint()` of the build that wrote this index.
    #[serde(default)]
    pub fingerprint: u64,
    /// Keys are paths relative to the repo root, with `/` separators.
    pub files: BTreeMap<String, FileEntry>,
}

pub struct BuildStats {
    pub files: usize,
    pub reparsed: usize,
    pub symbols: usize,
    pub elapsed_ms: u128,
}

impl Index {
    pub fn path(root: &Path) -> PathBuf {
        root.join(INDEX_DIR).join(INDEX_FILE)
    }

    pub fn load(root: &Path) -> Result<Self> {
        let p = Self::path(root);
        let data = fs::read(&p)
            .with_context(|| format!("no index at {} (run `symdex index` first)", p.display()))?;
        let idx: Index =
            serde_json::from_slice(&data).context("index is corrupt; re-run `symdex index`")?;
        anyhow::ensure!(
            idx.version == INDEX_VERSION,
            "index format changed; re-run `symdex index`"
        );
        anyhow::ensure!(
            idx.fingerprint == lang::fingerprint(),
            "index was built by a different symdex version; re-run `symdex index`"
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
        let tmp = dir.join(format!("{INDEX_FILE}.tmp"));
        fs::write(&tmp, serde_json::to_vec(self)?)?;
        fs::rename(&tmp, Self::path(root))?;
        Ok(())
    }

    /// Walk `root` (respecting .gitignore), reuse entries whose mtime and size are unchanged,
    /// and re-parse the rest in parallel.
    pub fn build(root: &Path, previous: Option<Index>) -> Result<(Self, BuildStats)> {
        let start = Instant::now();
        let mut prev = previous.map(|i| i.files).unwrap_or_default();

        let candidates: Vec<(String, PathBuf, &'static Lang, u128, u64)> =
            ignore::WalkBuilder::new(root)
                .build()
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .filter_map(|e| {
                    let lang = lang::for_path(e.path())?;
                    let meta = e.metadata().ok()?;
                    let mtime = meta
                        .modified()
                        .ok()?
                        .duration_since(UNIX_EPOCH)
                        .ok()?
                        .as_nanos();
                    let rel = rel_key(root, e.path())?;
                    Some((rel, e.into_path(), lang, mtime, meta.len()))
                })
                .collect();

        let (fresh, stale): (Vec<_>, Vec<_>) =
            candidates
                .into_iter()
                .partition(|(rel, _, _, mtime, size)| {
                    prev.get(rel)
                        .is_some_and(|f| f.mtime_ns == *mtime && f.size == *size)
                });

        let reparsed: Vec<(String, FileEntry)> = stale
            .into_par_iter()
            .map_init(TagsContext::new, |ctx, (rel, path, lang, mtime, size)| {
                let symbols = match fs::read(&path) {
                    Ok(src) => extract_file(ctx, lang, &src),
                    Err(_) => Vec::new(),
                };
                (
                    rel,
                    FileEntry {
                        lang: lang.name.to_string(),
                        mtime_ns: mtime,
                        size,
                        symbols,
                    },
                )
            })
            .collect();

        let mut files = BTreeMap::new();
        for (rel, ..) in fresh {
            let entry = prev.remove(&rel).expect("partitioned on presence");
            files.insert(rel, entry);
        }
        let reparsed_count = reparsed.len();
        files.extend(reparsed);

        let stats = BuildStats {
            files: files.len(),
            reparsed: reparsed_count,
            symbols: files.values().map(|f| f.symbols.len()).sum(),
            elapsed_ms: start.elapsed().as_millis(),
        };
        Ok((
            Index {
                version: INDEX_VERSION,
                fingerprint: lang::fingerprint(),
                files,
            },
            stats,
        ))
    }

    /// Every symbol with its file, in path order.
    pub fn symbols(&self) -> impl Iterator<Item = (&str, &Symbol)> {
        self.files
            .iter()
            .flat_map(|(path, f)| f.symbols.iter().map(move |s| (path.as_str(), s)))
    }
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
    let mut syms: Vec<Symbol> = tags
        .filter_map(|t| t.ok())
        .filter(|t| t.range.start != usize::MAX) // tree-sitter-tags marks ignored tags this way
        .map(|t| Symbol {
            name: String::from_utf8_lossy(&src[t.name_range.clone()]).into_owned(),
            kind: lang.config().syntax_type_name(t.syntax_type_id).to_string(),
            role: if t.is_definition {
                Role::Def
            } else {
                Role::Ref
            },
            line: t.span.start.row + 1,
            col: t.span.start.column + 1,
            start_line: line_of(t.range.start),
            end_line: line_of(t.range.end.saturating_sub(1).max(t.range.start)),
            container: None,
            // The qualifier for defs (e.g. C++ `Widget::helper`) seeds the container below.
            qualifier: qualifier_before(src, t.name_range.start),
        })
        .collect();

    let lines: Vec<&[u8]> = src.split(|&b| b == b'\n').collect();
    let containers: Vec<Option<String>> = syms
        .iter()
        .map(|s| {
            if s.role != Role::Def {
                return None;
            }
            // 1. Innermost enclosing class-like definition (class bodies, traits, interfaces).
            let enclosing = syms
                .iter()
                .filter(|o| {
                    o.role == Role::Def
                        && is_type_kind(&o.kind)
                        && o.start_line <= s.start_line
                        && s.end_line <= o.end_line
                        && (o.start_line, o.end_line) != (s.start_line, s.end_line)
                })
                .min_by_key(|o| o.end_line - o.start_line);
            if let Some(o) = enclosing {
                return Some(o.name.clone());
            }
            // 2. Explicit qualification on the definition: C++ `Widget::helper`, JS `Foo.bar = ...`.
            if let Some(q) = s.qualifier.as_deref().filter(|q| !q.is_empty()) {
                return Some(q.to_string());
            }
            let first = lines.get(s.start_line - 1).copied().unwrap_or_default();
            // 3. Go method receivers: `func (s *Server) Name(`.
            if lang.name == "go" {
                return go_receiver(first);
            }
            // 4. Rust methods: the nearest enclosing `impl ... Type {` by indentation.
            if lang.name == "rust" {
                return rust_impl_type(&lines, s.start_line - 1);
            }
            None
        })
        .collect();
    for (s, c) in syms.iter_mut().zip(containers) {
        if s.role == Role::Def {
            s.container = c;
            s.qualifier = None;
        }
    }
    syms.extend(scopes(lang, src));
    syms
}

/// Multi-line anonymous functions passed to calls, named after the call: `onMount callback`.
fn scopes(lang: &Lang, src: &[u8]) -> Vec<Symbol> {
    use tree_sitter::{Parser, QueryCursor, StreamingIterator};
    let Some(query) = lang.scope_query() else {
        return Vec::new();
    };
    thread_local! {
        static PARSER: std::cell::RefCell<Parser> = std::cell::RefCell::new(Parser::new());
    }
    let Some(tree) = PARSER.with_borrow_mut(|p| {
        p.set_language(lang.language()).ok()?;
        p.parse(src, None)
    }) else {
        return Vec::new();
    };
    let (Some(callee_ix), Some(scope_ix)) = (
        query.capture_index_for_name("callee"),
        query.capture_index_for_name("scope"),
    ) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), src);
    while let Some(m) = matches.next() {
        let node = |ix| m.captures().iter().find(|c| c.index == ix).map(|c| c.node);
        let (Some(callee), Some(scope)) = (node(callee_ix), node(scope_ix)) else {
            continue;
        };
        let (start, end) = (scope.start_position(), scope.end_position());
        if start.row == end.row {
            continue;
        }
        let mut name: String = String::from_utf8_lossy(&src[callee.byte_range()])
            .split_whitespace()
            .collect();
        if name.chars().count() > 40 {
            name = format!("{}…", name.chars().take(40).collect::<String>());
        }
        out.push(Symbol {
            name: format!("{name} callback"),
            kind: "callback".to_string(),
            role: Role::Scope,
            line: start.row + 1,
            col: start.column + 1,
            start_line: start.row + 1,
            end_line: end.row + 1,
            container: None,
            qualifier: None,
        });
    }
    out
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
/// a symdex index.
pub fn discover_root(start: &Path) -> Option<PathBuf> {
    start
        .ancestors()
        .find(|d| d.join(".git").exists() || d.join(INDEX_DIR).join(INDEX_FILE).exists())
        .map(Path::to_path_buf)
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

        let (_, stats) = Index::build(dir.path(), Some(Index::load(dir.path()).unwrap())).unwrap();
        assert_eq!(stats.reparsed, 0);

        fs::write(dir.path().join("b.rs"), "fn b() {}\nfn c() {}\n").unwrap();
        let (idx, stats) =
            Index::build(dir.path(), Some(Index::load(dir.path()).unwrap())).unwrap();
        assert_eq!(stats.reparsed, 1);
        assert!(idx.symbols().any(|(p, s)| p == "b.rs" && s.name == "c"));

        // An index written by a build with different extraction rules is rebuilt from scratch.
        let mut idx = Index::load(dir.path()).unwrap();
        idx.fingerprint ^= 1;
        idx.save(dir.path()).unwrap();
        assert!(Index::load(dir.path()).is_err());
    }
}
