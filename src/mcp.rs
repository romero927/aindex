//! `symdex serve`: the same queries exposed as an MCP server over stdio.
//!
//! Every tool call refreshes the index incrementally first, so an agent that has just
//! edited files gets up-to-date answers without calling a separate "reindex" tool.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::Result;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolResult, ContentBlock, Implementation, ServerCapabilities, ServerConfig};
use rmcp::{ErrorData as McpError, ServerHandler, ServiceExt, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::index::Index;
use crate::{impact, query};

/// Cap on lines returned for a single query, to keep responses small for the model.
const DEFAULT_LIMIT: usize = 200;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct NameArgs {
    /// Exact symbol name, e.g. `ParseConfig` or `new`.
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
    /// Serializes index refreshes so concurrent calls don't race writing `.symdex/`.
    lock: Arc<Mutex<()>>,
    tool_router: ToolRouter<Self>,
}

impl Symdex {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root,
            lock: Arc::default(),
            tool_router: Self::tool_router(),
        }
    }

    /// Refresh the index and run `f` on a blocking thread; errors become tool errors.
    async fn with_index<F>(&self, f: F) -> Result<CallToolResult, McpError>
    where
        F: FnOnce(&Path, &Index) -> Result<String> + Send + 'static,
    {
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

fn limited(hits: Vec<query::Hit>, limit: Option<usize>, empty: &str) -> String {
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
        description = "Find where a symbol (function, method, type, etc.) is defined. Returns `path:line:col  kind  name` lines. Exact name match.",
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
        self.with_index(move |_, idx| {
            Ok(limited(
                query::defs(idx, &args.name),
                args.limit,
                "no definitions found",
            ))
        })
        .await
    }

    #[tool(
        description = "Find references to a symbol: call sites and type uses. Returns `path:line:col  kind  name` lines. Matches by name only, so same-named symbols in different packages are merged.",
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
        self.with_index(move |_, idx| {
            Ok(limited(
                query::refs(idx, &args.name),
                args.limit,
                "no references found",
            ))
        })
        .await
    }

    #[tool(
        description = "List the definitions in one file, in order, with line numbers.",
        annotations(
            title = "File outline",
            read_only_hint = true,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn file_outline(
        &self,
        Parameters(args): Parameters<FileArgs>,
    ) -> Result<CallToolResult, McpError> {
        self.with_index(move |root, idx| {
            let hits = query::outline(idx, root, Path::new(&args.path))?;
            Ok(limited(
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
        )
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
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new("symdex", env!("CARGO_PKG_VERSION")))
            .with_instructions(format!(
                "Symbol index for the repository at {}. Prefer these tools over grep to find \
                 where something is defined or used, and run diff_impact after editing to see \
                 which callers your change may affect. Supported languages: {}.",
                self.root.display(),
                crate::lang::all()
                    .iter()
                    .map(|l| l.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ))
    }
}

pub fn serve(root: PathBuf) -> Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(async {
        let service = Symdex::new(root).serve(rmcp::transport::stdio()).await?;
        service.waiting().await?;
        Ok(())
    })
}
