//! `symdex serve`: the same queries exposed as an MCP server over stdio.
//!
//! Every tool call refreshes the index incrementally first, so an agent that has just
//! edited files gets up-to-date answers without calling a separate "reindex" tool.

use std::path::{Path, PathBuf};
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

#[derive(Clone)]
pub struct Symdex {
    root: PathBuf,
    /// False when started outside any repository: tools then refuse instead of indexing.
    enabled: bool,
    /// Serializes index refreshes so concurrent calls don't race writing `.symdex/`.
    lock: Arc<Mutex<()>>,
    tool_router: ToolRouter<Self>,
}

impl Symdex {
    pub fn new(root: PathBuf, enabled: bool) -> Self {
        Self {
            root,
            enabled,
            lock: Arc::default(),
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
        let lock = self.lock.clone();
        let res = tokio::task::spawn_blocking(move || {
            let idx = {
                let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                query::fresh_index(&root)?
            };
            f(&root, &idx)
        })
        .await
        .map_err(|e| McpError::internal_error(e.to_string(), None))?;

        Ok(match res {
            Ok(text) => CallToolResult::success(vec![ContentBlock::text(text)]),
            Err(e) => CallToolResult::error(vec![ContentBlock::text(format!("{e:#}"))]),
        })
    }
}

fn limited(hits: &[query::Hit], limit: Option<usize>, empty: &str) -> String {
    if hits.is_empty() {
        return format!("{empty}\n");
    }
    let limit = limit.unwrap_or(DEFAULT_LIMIT).max(1);
    let total = hits.len();
    let mut out = query::format_hits(&hits[..total.min(limit)]);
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
        description = "Look up a symbol in one call: its definitions, then every reference, each with the enclosing function and the source line. Start here to answer \"where is X and what uses it\"; it usually makes reading the files unnecessary. Pass `Type.name` to narrow a common method name to one type.",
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
            let mut defs = query::defs(idx, &args.name);
            let mut refs = query::refs(idx, &args.name);
            query::annotate(idx, root, &mut defs);
            query::annotate(idx, root, &mut refs);
            Ok(format!(
                "definitions ({}):\n{}references ({}):\n{}",
                defs.len(),
                limited(&defs, args.limit, "  none in this repository"),
                refs.len(),
                limited(&refs, args.limit, "  none")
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
            let mut hits = query::defs(idx, &args.name);
            query::annotate(idx, root, &mut hits);
            Ok(limited(&hits, args.limit, "no definitions found"))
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
            let mut hits = query::refs(idx, &args.name);
            query::annotate(idx, root, &mut hits);
            Ok(limited(&hits, args.limit, "no references found"))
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
            let mut hits = query::outline(idx, root, Path::new(&args.path))?;
            query::annotate(idx, root, &mut hits);
            Ok(limited(
                &hits,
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
                "Symbol index for the repository at {}. Prefer these tools over grep to find \
                 where something is defined or used (find_symbol answers both in one call), and run diff_impact after editing to see \
                 which callers your change may affect. Names may be qualified (`Type.method`) \
                 to narrow references to one type's member. Supported languages: {}.",
                self.root.display(),
                crate::lang::all()
                    .iter()
                    .map(|l| l.name)
                    .collect::<Vec<_>>()
                    .join(", ")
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
