//! `symdex serve`: the same queries exposed as an MCP server over stdio.
//!
//! Every tool call refreshes the index incrementally first, so an agent that has just
//! edited files gets up-to-date answers without calling a separate "reindex" tool.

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
use crate::{impact, query};

/// Every empty-result message contains this, so a note on indexing gaps goes with it.
const EMPTY_MARK: &str = "none indexed";

/// Empty results say what symdex can't see, so an agent falls back instead of trusting a miss.
const NO_DEFS: &str = "  none indexed (symdex only sees definitions in supported source files; \
                       try grep for config, generated or vendored code, or other languages)";
const NO_REFS: &str = "  none indexed (dynamic calls, strings, aliases and unindexed files are \
                       not seen; grep before concluding it is unused)";

/// Cap on lines returned for a single query, to keep responses small for the model.
const DEFAULT_LIMIT: usize = 200;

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
pub struct FileArgs {
    /// File path, relative to the repository root.
    path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactArgs {
    /// Git revision to diff the working tree against (default `HEAD`).
    rev: Option<String>,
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
pub struct Symdex {
    root: PathBuf,
    /// False when started outside any repository: tools then refuse instead of indexing.
    enabled: bool,
    /// The index, kept in memory between calls and refreshed incrementally; the lock also
    /// serializes refreshes.
    index: Arc<Mutex<Option<Arc<Index>>>>,
    saves: Arc<Saves>,
    notes: Arc<Notes>,
    tool_router: ToolRouter<Self>,
}

impl Symdex {
    pub fn new(root: PathBuf, enabled: bool) -> Self {
        Self {
            root,
            enabled,
            index: Arc::default(),
            saves: Arc::default(),
            notes: Arc::default(),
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
                "symdex is not active: {} is not inside a git repository. Use grep instead, \
                 or run `symdex index` there first to opt in.",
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
            // The index itself could not be built or loaded: nothing symdex says is reliable.
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!(
                "symdex could not index this repository ({e:#}). Its answers are unavailable \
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
                        eprintln!("symdex: could not save the index (will retry): {e:#}");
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
            "the index could not be saved to .symdex/ ({e}); answers are still current, \
             but each new session re-indexes from scratch"
        ));
    }
    Ok((idx, (!notes.is_empty()).then(|| notes.join("\nnote: "))))
}

/// Format at most `limit` hits, annotating only those that are shown.
fn limited(
    idx: &Index,
    root: &Path,
    mut hits: Vec<query::Hit>,
    limit: Option<usize>,
    empty: &str,
) -> String {
    if hits.is_empty() {
        return format!("{empty}\n");
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let total = hits.len();
    hits.truncate(limit);
    query::annotate(idx, root, &mut hits);
    let mut out = query::format_hits(&hits);
    if total > limit {
        out.push_str(&format!(
            "... {} more (raise `limit` to see them)\n",
            total - limit
        ));
    }
    out
}

#[tool_router]
impl Symdex {
    #[tool(
        description = "Look up a symbol in one call: its definitions, then every reference, each with the enclosing function and the source line. Start here to answer \"where is X and what uses it\"; it usually makes reading the files unnecessary. Pass `Type.name` to narrow a common method name to one type. Name-based, so for exhaustive answers (renames, dead code) confirm with grep.",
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
        Parameters(args): Parameters<NameArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let defs = query::defs(idx, &args.name);
            let refs = query::refs(idx, &args.name);
            Ok(format!(
                "definitions ({}):\n{}references ({}):\n{}",
                defs.len(),
                limited(idx, root, defs, args.limit, NO_DEFS),
                refs.len(),
                limited(idx, root, refs, args.limit, NO_REFS)
            ))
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
            Ok(limited(idx, root, hits, args.limit, NO_DEFS.trim_start()))
        })
        .await
    }

    #[tool(
        description = "Find references to a symbol: call sites and type uses. Returns `path:line:col  kind  name` lines. Pass `Type.name` (as printed by find_definition) to keep only references that may target that type's member; references through other types or modules are dropped, while calls on values of unknown type are kept.",
        annotations(
            title = "Find references",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn find_references(
        &self,
        Parameters(args): Parameters<NameArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let hits = query::refs(idx, &args.name);
            Ok(limited(idx, root, hits, args.limit, NO_REFS.trim_start()))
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
            ))
        })
        .await
    }

    #[tool(
        description = "List definitions changed in the working tree since a git revision (default HEAD), each with every reference to it, the definition that reference sits in, and whether the diff also changed it. Use it to find callers that may need updating after an edit.",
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
            let changed = impact::changed_lines(root, rev)?;
            Ok(query::format_impact(&impact::impact(idx, &changed), rev))
        })
        .await
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Symdex {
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
                 symdex alone.",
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
            .with_server_info(Implementation::new("symdex", env!("CARGO_PKG_VERSION")))
            .with_instructions(instructions)
    }
}

pub fn serve(root: PathBuf, enabled: bool) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let service = Symdex::new(root, enabled)
            .serve(rmcp::transport::stdio())
            .await?;
        service.waiting().await?;
        Ok(())
    })
}
