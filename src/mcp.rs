//! `aindex serve`: the same queries exposed as an MCP server over stdio.
//!
//! Every tool call refreshes the index incrementally first, so an agent that has just
//! edited files gets up-to-date answers without calling a separate "reindex" tool.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{
    CallToolResult, ContentBlock, Implementation, JsonObject, MetaObject, ServerCapabilities,
    ServerConfig,
};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::index::Index;
use crate::{impact, query, text};

/// Every empty-result message contains this, so a note on indexing gaps goes with it.
const EMPTY_MARK: &str = "none indexed";

/// Empty results say what aindex can't see, so an agent falls back instead of trusting a miss.
const NO_DEFS: &str = "  none indexed (aindex only sees definitions in supported source files; \
                       try grep for config, generated or vendored code, or other languages)";
const NO_REFS: &str = "  none indexed (dynamic calls, strings, aliases and unindexed files are \
                       not seen; grep before concluding it is unused)";

/// Cap on lines returned for a single query, to keep responses small for the model.
const DEFAULT_LIMIT: usize = 200;
/// Caps for the depth-2 section: definitions shown, and references shown per definition.
const DEPTH2_DEFS: usize = 20;
const DEPTH2_REFS: usize = 10;
/// Lines of the text check shown in full before summarising by file.
const TEXT_SHOWN: usize = 12;

/// Claude Code defers MCP tools behind a tool search by default, which costs the agent a
/// whole extra turn before its first lookup. These few small tools are worth always loading.
fn always_load() -> MetaObject {
    let mut m = JsonObject::new();
    m.insert("anthropic/alwaysLoad".into(), true.into());
    MetaObject(m)
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NameArgs {
    /// Exact symbol name, e.g. `ParseConfig` or `new`. Qualify with the type to narrow
    /// methods: `Index.build` (or `Index::build`).
    name: String,
    /// Maximum number of results (default 200).
    limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RefArgs {
    /// Exact symbol name, e.g. `ParseConfig` or `new`. Qualify with the type to narrow
    /// methods: `Index.build` (or `Index::build`).
    name: String,
    /// Maximum number of results (default 200).
    limit: Option<usize>,
    /// Drop references marked `?` (receiver type unknown). Stricter, but misses calls
    /// through variables whose type aindex can't infer.
    resolved_only: Option<bool>,
    /// One line per file with only the line numbers, for "where and how many" (default false).
    brief: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SymbolArgs {
    /// Exact symbol name, e.g. `ParseConfig` or `new`. Qualify with the type to narrow
    /// methods: `Index.build` (or `Index::build`).
    name: String,
    /// Maximum number of results per list (default 200).
    limit: Option<usize>,
    /// 2 also lists who references each function that references the symbol (callers of
    /// callers). Default 1.
    depth: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FileArgs {
    /// File path, relative to the repository root.
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactArgs {
    /// Git revision to diff the working tree against (default `HEAD`).
    rev: Option<String>,
    /// When the root is a folder of git repos: diff only this one (a path under the root).
    /// By default every repo under it is diffed.
    repo: Option<String>,
    /// List every unresolved (`?`) reference instead of a count per file (default false).
    expand_unresolved: Option<bool>,
}

/// Saves run in the background; each carries a generation so an older snapshot never
/// overwrites a newer one. A failed save is retried on the next call.
#[derive(Default)]
struct Saves {
    lock: Mutex<()>,
    generation: AtomicU64,
    failed: AtomicBool,
    /// The last save error, shown to the agent until a save succeeds.
    error: Mutex<Option<String>>,
}

/// Indexing problems are worth an agent's attention but not on every call: a note goes out
/// on the first call, whenever it changes, and with any empty or failed result.
#[derive(Default)]
struct Notes {
    last_shown: Mutex<Option<String>>,
}

impl Notes {
    fn attach(&self, note: Option<String>, text: &mut String, needed: bool) {
        let mut last = self.last_shown.lock().unwrap_or_else(|e| e.into_inner());
        let changed = *last != note;
        if let Some(n) = &note
            && (changed || needed)
        {
            text.push_str(&format!("\nnote: {n}\n"));
        }
        *last = note;
    }
}

#[derive(Clone)]
pub struct Aindex {
    root: PathBuf,
    /// False when started outside any repository: tools then refuse instead of indexing.
    enabled: bool,
    /// The index, kept in memory between calls and refreshed incrementally; the lock also
    /// serializes refreshes.
    index: Arc<Mutex<Option<Arc<Index>>>>,
    saves: Arc<Saves>,
    notes: Arc<Notes>,
    /// Which words each file contains, so the text check reads only the files that may
    /// contain the name.
    words: Arc<text::Cache>,
    tool_router: ToolRouter<Self>,
}

impl Aindex {
    pub fn new(root: PathBuf, enabled: bool) -> Self {
        Self {
            root,
            enabled,
            index: Arc::default(),
            saves: Arc::default(),
            notes: Arc::default(),
            words: Arc::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// Refresh the index and run `f` on a blocking thread; errors become tool errors.
    async fn with_index<F>(&self, f: F) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(&Path, &Index) -> Result<String> + Send + 'static,
    {
        if !self.enabled {
            return Ok(CallToolResult::error(vec![ContentBlock::text(format!(
                "aindex is not active: {} is not inside a git repository. Use grep instead, \
                 or run `aindex index` there first to opt in.",
                self.root.display()
            ))]));
        }
        let root = self.root.clone();
        let index = self.index.clone();
        let saves = self.saves.clone();
        let res = tokio::task::spawn_blocking(move || {
            let (idx, note) = refresh(&root, &index, &saves)?;
            Ok::<_, anyhow::Error>((f(&root, &idx), note))
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(match res {
            Ok((Ok(mut text), note)) => {
                let empty = text.contains(EMPTY_MARK);
                self.notes.attach(note, &mut text, empty);
                CallToolResult::success(vec![ContentBlock::text(text)])
            }
            Ok((Err(e), note)) => {
                let mut text = format!("{e:#}\n");
                self.notes.attach(note, &mut text, true);
                CallToolResult::error(vec![ContentBlock::text(text)])
            }
            // The index itself could not be built or loaded: nothing aindex says is reliable.
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "aindex could not index this repository ({e:#}). Its answers are unavailable \
                 until this is fixed; use grep/Read instead."
            ))]),
        })
    }
}

/// Bring the in-memory index up to date (loading it from disk on the first call) and
/// persist it in the background when it changed. Also returns a note on anything the
/// index is missing, for the agent.
fn refresh(
    root: &Path,
    index: &Mutex<Option<Arc<Index>>>,
    saves: &Arc<Saves>,
) -> Result<(Arc<Index>, Option<String>)> {
    let mut slot = index.lock().unwrap_or_else(|e| e.into_inner());
    let prev = match slot.take() {
        Some(idx) => Some(idx),
        None => Index::load(root).ok().map(Arc::new),
    };
    let had_index = prev.is_some();
    let (idx, stats) = Index::build(root, prev.as_deref())?;
    let idx = Arc::new(idx);
    *slot = Some(idx.clone());
    if stats.changed() || !had_index || saves.failed.swap(false, Ordering::SeqCst) {
        let generation = saves.generation.fetch_add(1, Ordering::SeqCst) + 1;
        let (saves, snapshot, root) = (saves.clone(), idx.clone(), root.to_path_buf());
        std::thread::spawn(move || {
            let _guard = saves.lock.lock().unwrap_or_else(|e| e.into_inner());
            if saves.generation.load(Ordering::SeqCst) == generation {
                let mut error = saves.error.lock().unwrap_or_else(|e| e.into_inner());
                match snapshot.save(&root) {
                    Ok(()) => *error = None,
                    Err(e) => {
                        eprintln!("aindex: could not save the index (will retry): {e:#}");
                        *error = Some(format!("{e:#}"));
                        saves.failed.store(true, Ordering::SeqCst);
                    }
                }
            }
        });
    }
    let mut notes: Vec<String> = stats.problems.summary().into_iter().collect();
    if let Some(e) = &*saves.error.lock().unwrap_or_else(|e| e.into_inner()) {
        notes.push(format!(
            "the index could not be saved to .aindex/ ({e}); answers are still current, \
             but each new session re-indexes from scratch"
        ));
    }
    Ok((idx, (!notes.is_empty()).then(|| notes.join("\nnote: "))))
}

/// `, N marked ?: ...` for a references header, or nothing when every reference resolved.
fn unresolved_note(hits: &[query::Hit]) -> String {
    match query::unresolved(hits) {
        0 => String::new(),
        n => format!(
            "; {n} marked `?` have a receiver of unknown type and may belong to another type"
        ),
    }
}

/// How [`limited`] prints hits: flat, or references grouped by file for this query.
enum Layout<'a> {
    Flat,
    Refs { query: &'a str, brief: bool },
}

/// Format at most `limit` hits, annotating only those that are shown.
fn limited(
    idx: &Index,
    root: &Path,
    mut hits: Vec<query::Hit>,
    limit: Option<usize>,
    empty: &str,
    layout: Layout,
) -> String {
    if hits.is_empty() {
        return format!("{empty}\n");
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let total = hits.len();
    hits.truncate(limit);
    let mut out = match layout {
        Layout::Flat => {
            query::annotate(idx, root, &mut hits);
            query::format_hits(&hits)
        }
        Layout::Refs { query, brief } => {
            if !brief {
                query::annotate(idx, root, &mut hits);
            }
            query::format_refs(&hits, query, brief)
        }
    };
    if total > limit {
        out.push_str(&format!(
            "... {} more (raise `limit` to see them)\n",
            total - limit
        ));
    }
    out
}

/// The depth-2 section of find_symbol. Lines are kept short (no source excerpt): this
/// section is for following the call chain, and can cover many functions.
fn format_callers<'s>(
    idx: &Index,
    callers: &[query::Callers],
    total: usize,
    lines_for: &dyn Fn(&str) -> Vec<&'s text::Line>,
    complete: bool,
) -> String {
    let mut out = format!(
        "callers of the definitions above that reference it ({}); each also gets a text \
         check, and no `text:` line means no other line mentions it:\n",
        total
    );
    if callers.is_empty() {
        out.push_str(
            "  none (every reference is at top level or in an anonymous callback; see `in` above)\n",
        );
    }
    for c in callers {
        let name = query::qualified(c.def.container.as_deref(), &c.def.name);
        out.push_str(&format!(
            "  {name} ({} {}:{}), {} refs{}\n",
            c.def.kind,
            c.def.path,
            c.def.line,
            c.refs.len(),
            if c.refs.is_empty() { "" } else { ":" }
        ));
        for h in c.refs.iter().take(DEPTH2_REFS) {
            let within = impact::enclosing_def(idx, &h.path, h.line)
                .map_or("<top level>".to_string(), |d| {
                    query::qualified(d.container, d.name)
                });
            out.push_str(&format!("    {}:{}  in {within}\n", h.path, h.line));
        }
        if c.refs.len() > DEPTH2_REFS {
            out.push_str(&format!(
                "    ... {} more (find_symbol {name})\n",
                c.refs.len() - DEPTH2_REFS
            ));
        }
        // Lines naming this function that are neither its definition nor a listed reference:
        // template markup, strings, exports, files too big to index.
        let listed: HashSet<(&str, usize)> =
            c.refs.iter().map(|h| (h.path.as_str(), h.line)).collect();
        let (imports, rest): (Vec<&text::Line>, Vec<&text::Line>) = lines_for(&c.def.name)
            .into_iter()
            .filter(|l| !(l.path == c.def.path && l.line == c.def.line))
            .filter(|l| !listed.contains(&(l.path.as_str(), l.line)))
            .partition(|l| is_import(&l.code));
        let (other, elsewhere): (Vec<&text::Line>, Vec<&text::Line>) = rest
            .into_iter()
            // A nested function is only reachable inside its enclosing function, or as a
            // member (`scene?.flip()`, `s["flip"]`) of something that function returned.
            // Other lines most likely name another function; they are counted, not hidden.
            .partition(|l| match c.outer {
                Some((from, to)) => {
                    (l.path == c.def.path && from <= l.line && l.line <= to) || l.member
                }
                None => true,
            });
        for l in other.iter().take(3) {
            out.push_str(&format!("    text: {}:{}  | {}\n", l.path, l.line, l.code));
        }
        if other.len() > 3 {
            out.push_str(&format!(
                "    text: ... {} more lines (grep -w {})\n",
                other.len() - 3,
                c.def.name
            ));
        }
        // Counted, not hidden: `const h = require('./h'); h.on(run)` also passes `run`.
        if !imports.is_empty() {
            out.push_str(&format!(
                "    text: {} import/require lines also contain `{}` (grep -w {})\n",
                imports.len(),
                c.def.name,
                c.def.name
            ));
        }
        if !elsewhere.is_empty() {
            out.push_str(&format!(
                "    text: {} lines outside its enclosing function also contain `{}`, most \
                 likely another function of that name (grep -w {})\n",
                elsewhere.len(),
                c.def.name,
                c.def.name
            ));
        }
    }
    if total > DEPTH2_DEFS {
        out.push_str(&format!(
            "  ... {} more definitions (query them by name)\n",
            total - DEPTH2_DEFS
        ));
    }
    if !complete {
        out.push_str(
            "  (the text search was incomplete, so a missing `text:` line proves nothing; \
             grep to confirm)\n",
        );
    }
    out
}

/// Lines that only import or re-export a name. They are not references, but they are most
/// of what a text search finds for a widely used name.
fn is_import(code: &str) -> bool {
    const STARTS: &[&str] = &[
        "import ",
        "import{",
        "import(",
        "from ",
        "use ",
        "pub use ",
        "pub(crate) use ",
        "#include",
        "using ",
        "export {",
        "export *",
        "export type {",
        "} from ",
    ];
    STARTS.iter().any(|p| code.starts_with(p)) || code.contains("require(")
}

/// "a.js (5), b.json (3), ..." for the files the given lines are in, most lines first.
fn by_file(lines: &[&text::Line]) -> String {
    let mut files: Vec<(&str, usize)> = Vec::new();
    for l in lines {
        match files.last_mut() {
            Some((p, n)) if *p == l.path => *n += 1,
            _ => files.push((&l.path, 1)),
        }
    }
    files.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
    let mut s = files
        .iter()
        .take(8)
        .map(|(p, n)| format!("{p} ({n})"))
        .collect::<Vec<_>>()
        .join(", ");
    if files.len() > 8 {
        s.push_str(&format!(", +{} more files", files.len() - 8));
    }
    s
}

/// The text check at the end of find_symbol: lines mentioning the word that the symbol
/// results above did not already list.
fn format_text_check(
    word: &str,
    lines: &[&text::Line],
    // Files searched, and whether it ran out of time, when the search is incomplete.
    stopped: Option<(usize, bool)>,
    covered: &HashSet<(String, usize)>,
    cut: bool,
) -> String {
    let (imports, other): (Vec<&text::Line>, Vec<&text::Line>) = lines
        .iter()
        .copied()
        .filter(|l| !covered.contains(&(l.path.clone(), l.line)))
        .partition(|l| is_import(&l.code));
    let complete = stopped.is_none();
    if complete && imports.is_empty() && other.is_empty() {
        return format!(
            "text check: no other line in the repository contains the word `{word}` \
             (whole-word search of every file git does not ignore), so nothing is missing {}\n",
            if cut {
                "beyond the results above and those cut off by `limit`"
            } else {
                "above"
            }
        );
    }
    let mut out = if complete {
        format!(
            "text check (whole-word search of every file git does not ignore): {} other \
             lines contain `{word}`",
            imports.len() + other.len()
        )
    } else {
        let (searched, timed_out) = stopped.unwrap_or_default();
        format!(
            "text check: {} after searching {searched} files, with {} other lines \
             containing `{word}`; grep to see them all",
            if timed_out {
                "stopped at its 3 s limit (files it has not seen since aindex started, or \
                 that changed since, are read in full; others only if they may contain the \
                 word, so a retry usually gets further)"
            } else {
                "incomplete (some files or folders could not be read)"
            },
            imports.len() + other.len()
        )
    };
    if !imports.is_empty() {
        out.push_str(&format!(
            "; {} are imports/exports (in {})",
            imports.len(),
            by_file(&imports)
        ));
    }
    if other.is_empty() {
        out.push_str("; nothing else\n");
        return out;
    }
    out.push_str(&format!(
        "; {} others (strings, comments, other files, or uses aindex could not tie to a \
         definition):\n",
        other.len()
    ));
    for l in other.iter().take(TEXT_SHOWN) {
        out.push_str(&format!("{}:{}  | {}\n", l.path, l.line, l.code));
    }
    if other.len() > TEXT_SHOWN {
        out.push_str(&format!(
            "... {} more in {}\n",
            other.len() - TEXT_SHOWN,
            by_file(&other[TEXT_SHOWN..])
        ));
    }
    out
}

#[tool_router]
impl Aindex {
    #[tool(
        description = "Look up a symbol in one call: its definitions, then every reference, each with the enclosing function and the source line. Start here to answer \"where is X and what uses it\"; it usually makes reading the files unnecessary. Pass `Type.name` to narrow a common method name to one type (references marked `?` have a receiver of unknown type), and depth=2 to also see who calls each function that uses it. Ends with a text check: a whole-word search of every file, like `grep -rw`, listing any other lines that mention the name (strings, comments, config, calls it could not resolve). That check is the grep confirmation, so you do not need to grep the same name again.",
        annotations(
            title = "Find symbol",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        meta = always_load()
    )]
    async fn find_symbol(
        &self,
        Parameters(args): Parameters<SymbolArgs>,
    ) -> Result<CallToolResult, McpError> {
        let cache = self.words.clone();
        self.with_index(move |root, idx| {
            let defs = query::defs(idx, &args.name);
            let (refs, _) = query::find_refs(idx, root, &args.name);
            let covered: HashSet<(String, usize)> = defs
                .iter()
                .chain(&refs)
                .map(|h| (h.path.clone(), h.line))
                .collect();
            let callers =
                (args.depth.unwrap_or(1) >= 2).then(|| query::callers_of(idx, &refs, DEPTH2_DEFS));
            let word = crate::resolve::split_qualified(&args.name).1;
            // One pass over the files for the symbol and, at depth 2, each caller's name.
            let mut words = vec![word];
            for c in callers.iter().flat_map(|(c, _)| c) {
                if !words.contains(&c.def.name.as_str()) {
                    words.push(&c.def.name);
                }
            }
            let scan = text::search(root, &words, &cache);
            let lines_for = |w: &str| -> Vec<&text::Line> {
                let i = words.iter().position(|x| *x == w);
                scan.lines.iter().filter(|l| Some(l.word) == i).collect()
            };
            let cut = defs.len().max(refs.len()) > args.limit.unwrap_or(DEFAULT_LIMIT).max(1);
            let mut out = format!(
                "definitions ({}):\n{}references ({}{}):\n{}",
                defs.len(),
                limited(idx, root, defs, args.limit, NO_DEFS, Layout::Flat),
                refs.len(),
                unresolved_note(&refs),
                limited(
                    idx,
                    root,
                    refs,
                    args.limit,
                    NO_REFS,
                    Layout::Refs {
                        query: &args.name,
                        brief: false
                    }
                )
            );
            if let Some((callers, total)) = &callers {
                out.push_str(&format_callers(
                    idx,
                    callers,
                    *total,
                    &lines_for,
                    scan.complete,
                ));
            }
            out.push_str(&format_text_check(
                word,
                &lines_for(word),
                (!scan.complete).then_some((scan.searched, scan.timed_out)),
                &covered,
                cut,
            ));
            Ok(out)
        })
        .await
    }

    #[tool(
        description = "Find where a symbol (function, method, type, etc.) is defined. Returns `path:line:col  kind  Type.name` lines. Exact name match; pass `Type.name` to pick one type's member.",
        annotations(
            title = "Find definition",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_definition(
        &self,
        Parameters(args): Parameters<NameArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let hits = query::defs(idx, &args.name);
            Ok(limited(
                idx,
                root,
                hits,
                args.limit,
                NO_DEFS.trim_start(),
                Layout::Flat,
            ))
        })
        .await
    }

    #[tool(
        description = "Find references to a symbol: call sites and type uses. Returns `path:line:col  kind  name` lines. Pass `Type.name` (as printed by find_definition) to keep only references that may target that type's member; references through other types or modules are dropped, and a variable's type is inferred from simple bindings in its file (`x = new T()`, `x: T`). Calls on values of unknown type are kept but marked `?` after the kind; pass resolved_only=true to drop them. When several JS/TS files define the name, each file's references show `[def FILE]`, the definition its relative import binds them to (`?` when unknown); pass `FILE:name` (e.g. `src/drawer/Section.jsx:Section`) to keep only references bound to that definition. Results are grouped by file; pass brief=true for just the line numbers per file when you only need where and how many.",
        annotations(
            title = "Find references",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_references(
        &self,
        Parameters(args): Parameters<RefArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let (mut hits, scope_note) = query::find_refs(idx, root, &args.name);
            if args.resolved_only == Some(true) {
                hits.retain(|h| h.resolved != Some(false));
            }
            let mut note = unresolved_note(&hits);
            let scoped_empty = hits.is_empty() && scope_note.is_some();
            if let Some(s) = scope_note {
                note += &format!("; {s}");
            }
            let out = limited(
                idx,
                root,
                hits,
                args.limit,
                NO_REFS.trim_start(),
                Layout::Refs {
                    query: &args.name,
                    brief: args.brief == Some(true),
                },
            );
            Ok(if scoped_empty {
                format!("no references bound to this definition{note}")
            } else if note.is_empty() {
                out
            } else {
                format!("references{note}:\n{out}")
            })
        })
        .await
    }

    #[tool(
        description = "List the definitions in one file, in order, with line numbers, what each is nested in, and its first source line. Cheaper than reading the file to see its structure.",
        annotations(
            title = "File outline",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        meta = always_load()
    )]
    async fn file_outline(
        &self,
        Parameters(args): Parameters<FileArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let hits = query::outline(idx, root, Path::new(&args.path))?;
            Ok(limited(
                idx,
                root,
                hits,
                Some(usize::MAX),
                "no definitions in this file",
                Layout::Flat,
            ))
        })
        .await
    }

    #[tool(
        description = "List definitions changed in the working tree since a git revision (default HEAD), each with every reference to it, the definition that reference sits in, and whether the diff also changed it. References whose receiver's type is unknown (so they may not call this definition) are counted per file in a note; pass `expand_unresolved` to list each one, marked `?`. When the root is a folder of git repos, every repo in it is diffed (or only `repo`). Use it to find callers that may need updating after an edit.",
        annotations(
            title = "Diff impact",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        ),
        meta = always_load()
    )]
    async fn diff_impact(
        &self,
        Parameters(args): Parameters<ImpactArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let rev = args.rev.as_deref().unwrap_or("HEAD");
            let (changed, notes) = impact::workspace_changes(root, rev, args.repo.as_deref())?;
            let mut report = impact::impact(idx, root, &changed);
            if !args.expand_unresolved.unwrap_or(false) {
                impact::collapse_unresolved(&mut report);
            }
            let mut out = query::format_impact(&report, rev);
            for n in notes {
                out.push_str(&format!("note: {n}\n"));
            }
            Ok(out)
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Aindex {
    fn get_info(&self) -> ServerConfig {
        let instructions = if self.enabled {
            format!(
                "Symbol index for the repository at {}. Use it first to find where code \
                 symbols are defined or used (find_symbol answers both in one call), and run \
                 diff_impact after editing to see which callers your change may affect. Names \
                 may be qualified (`Type.method`) to narrow references to one type's member.\n\n\
                 It is a fast first look, not the final word. It matches names syntactically \
                 (no type checking) and only indexes {} source files under {} KiB. It does not \
                 see strings, comments, config, docs, generated or vendored code, other \
                 languages, dynamic calls (reflection, `getattr`, string dispatch), or uses \
                 through import aliases and re-exports. When a result is empty, looks \
                 incomplete, or must be exhaustive (renames, deletions, security fixes), \
                 confirm with grep/Read or an LSP. Never conclude something is unused from \
                 aindex alone.\n\n\
                 find_symbol ends with a text check: a whole-word search of every file git \
                 does not ignore, the same as `grep -rw NAME`. It counts as that grep: when it \
                 says no other line contains the name, the results are complete; otherwise it \
                 lists the other lines. Grep yourself only for other patterns or names.",
                self.root.display(),
                crate::lang::all()
                    .iter()
                    .map(|l| l.name)
                    .collect::<Vec<_>>()
                    .join("/"),
                crate::index::MAX_FILE_BYTES / 1024
            )
        } else {
            format!(
                "Inactive: {} is not inside a git repository, so there is nothing to index.",
                self.root.display()
            )
        };
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("aindex", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }
}

pub fn serve(root: PathBuf, enabled: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let server = Aindex::new(root, enabled);
        if enabled {
            // Learn which words each file holds before the first lookup needs it.
            let (root, cache) = (server.root.clone(), server.words.clone());
            std::thread::spawn(move || text::warm(&root, &cache));
        }
        let service = server.serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}
