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

const INDEX_VERSION: u32 = 1;
pub const INDEX_DIR: &str = ".symdex";
const INDEX_FILE: &str = "index.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Def,
    Ref,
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
                    Ok(src) => extract(ctx, lang, &src),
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

pub(crate) fn extract(ctx: &mut TagsContext, lang: &Lang, src: &[u8]) -> Vec<Symbol> {
    let Ok((tags, _)) = ctx.generate_tags(lang.config(), src, None) else {
        return Vec::new();
    };
    let line_starts = line_starts(src);
    let line_of = |byte: usize| line_starts.partition_point(|&s| s <= byte); // 1-based
    tags.filter_map(|t| t.ok())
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
        })
        .collect()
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
    }
}
