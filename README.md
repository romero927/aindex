# symdex

A fast symbol index for source code, built on [tree-sitter](https://tree-sitter.github.io/). Ask where something is defined, who references it, and, for a git diff, which definitions changed and which callers you might need to check.

```console
$ symdex index
indexed 100 files (100 re-parsed), 15378 symbols in 73 ms

$ symdex def build
src/index.rs:114:12  method  Index.build  | pub fn build(root: &Path, previous: Option<Index>) -> Result<(Self, BuildStats)> {
src/lang.rs:75:4  function  build  | fn build() -> Vec<Lang> {

$ symdex refs Index.build      # only calls that may target Index::build
src/query.rs:94:31  call  build  in fresh_index  | let (idx, stats) = Index::build(root, prev)?;
...

$ symdex refs start            # code inside anonymous callbacks is named after the call
src/lib/components/TerrainBackground.svelte:419:7  call  start  in onMotionChange  | start();
src/lib/components/TerrainBackground.svelte:455:5  call  start  in onMount callback  | start();

$ symdex impact HEAD~1
internal/activity/activity.go:19  type FileChange  (8 refs, 5 not in diff)
    internal/activity/activity.go:72  in Session
    internal/activity/activity.go:76  in Session (changed)
    internal/ui/changes.go:42  in changeItem
    ...
```

## Install

```sh
cargo install --git https://github.com/romero927/symdex
```

## Commands

| Command | What it does |
|---|---|
| `symdex index [--full]` | Build or refresh the index. Only files whose size or mtime changed are re-parsed. |
| `symdex def NAME` | Where `NAME` is defined. Methods print as `Type.name`. |
| `symdex refs NAME` | Where `NAME` is referenced (calls, type uses). Pass `Type.name` (or `Type::name`) to narrow to one type's member. |
| `symdex outline FILE` | The definitions in one file, with what each is nested in. |
| `symdex impact [REV]` | Definitions changed between `REV` (default `HEAD`) and the working tree, each with its references, the definition each reference sits in, and whether the diff touched it. |
| `symdex serve` | Run as an MCP server over stdio (see [Use with coding agents](#use-with-coding-agents-mcp)). |

Every command takes `--root DIR` and `--json` for machine-readable output. Without `--root`, symdex uses the enclosing git repository (or a directory already indexed with `symdex index`), so it works from any subdirectory. Outside a repository, queries and `serve` refuse rather than crawl, say, your home directory; run `symdex index` there to opt in.

Each hit shows the trimmed source line after `|`, and references (plus nested definitions) say which function they sit `in`, so the answer usually doesn't need a follow-up read of the file.

Queries refresh the index incrementally before answering, so results are never stale. `symdex index` only needs to be run on its own to warm it up.

The index lives in `.symdex/` at the root. That folder contains its own `.gitignore`, so it never shows up in `git status`.

## Use with coding agents (MCP)

`symdex serve` speaks the [Model Context Protocol](https://modelcontextprotocol.io) over stdio, so an agent can ask "where is this defined?" or "what calls this?" instead of grepping. Both clients below start the server in the project folder, so no `--root` is needed. Tested with Claude Code 2.1 and Codex CLI 0.169.

**Claude Code**

```sh
claude mcp add --scope user symdex -- symdex serve
```

**Codex**

```sh
codex mcp add symdex -- symdex serve
```

or in `~/.codex/config.toml`:

```toml
[mcp_servers.symdex]
command = "symdex"
args = ["serve"]
```

**Other clients**

```json
{
  "mcpServers": {
    "symdex": { "command": "symdex", "args": ["serve", "--root", "/path/to/repo"] }
  }
}
```

If the client can't find `symdex`, use the full path (`~/.cargo/bin/symdex` after `cargo install`).

Every tool is marked read-only (`readOnlyHint`), so clients that auto-approve read-only tools, Codex among them, run it without prompting. The only thing it writes is its own `.symdex/` cache.

| Tool | Arguments | Returns |
|---|---|---|
| `find_symbol` | `name` (optionally `Type.name`), optional `limit` | Definitions, then references, in one call. Start here |
| `find_definition` | `name`, optional `limit` | `path:line:col  kind  Type.name` for each definition |
| `find_references` | `name` (optionally `Type.name`), optional `limit` | Each call site or type use |
| `file_outline` | `path` (relative to the root) | The file's definitions in order, with nesting |
| `diff_impact` | optional `rev` (default `HEAD`) | Changed definitions with their references, as in `symdex impact` |

Every line carries its source line and enclosing function, as in the CLI. `find_symbol`, `file_outline` and `diff_impact` set `_meta["anthropic/alwaysLoad"]`, so Claude Code loads them up front instead of deferring them behind a tool search, which would cost the agent a turn before its first lookup.

Results are plain text lines to keep them cheap in a model's context. Lists are capped at 200 by default, with a note saying how many were left out. Every call refreshes the index first, so the agent's own edits show up straight away.

## Languages

| Language | Extensions | Tags query |
|---|---|---|
| Go | `.go` | upstream |
| Rust | `.rs` | upstream + [`queries/rust-extra.scm`](queries/rust-extra.scm) (path calls like `Foo::new()`) |
| JavaScript | `.js` `.jsx` `.mjs` `.cjs` | upstream |
| TypeScript | `.ts` `.tsx` `.mts` `.cts` | upstream JS + TS |
| Python | `.py` `.pyi` | upstream |
| C | `.c` | [`queries/c.scm`](queries/c.scm) |
| C++ | `.cpp` `.cc` `.cxx` `.h` `.hpp` `.hh` `.hxx` | [`queries/cpp.scm`](queries/cpp.scm) |
| Java | `.java` | upstream + [`queries/java-extra.scm`](queries/java-extra.scm) |
| C# | `.cs` | upstream + [`queries/csharp-extra.scm`](queries/csharp-extra.scm) |
| Svelte, Vue | `.svelte` `.vue` | `<script>` blocks as JS, or TS with `lang="ts"` |

Definitions and references come from each grammar's `tags.scm` query. For JS/TS, Python and Go, a function passed as a value (`addEventListener('resize', onResize)`) also counts as a reference. For JS/TS, Go and Rust, a small extra query finds multi-line anonymous functions passed to calls (`onMount(() => {...})`, `t.Run(name, func...)`, `thread::spawn(|| {...})`), so references inside them report `in onMount callback` instead of nothing. The upstream C and C++ queries find no references and tag only a function's name rather than its whole body, so symdex ships its own. Java and C# get extra patterns for constructors, enums, records, structs and properties. `.h` files are parsed as C++, which also handles plain C headers.

Adding a language takes one grammar crate and one entry in [`src/lang.rs`](src/lang.rs). Each query is compiled the first time a file of that language is seen, so a repo only pays startup cost for the languages it contains.

## How it works

1. **Walk:** the [`ignore`](https://crates.io/crates/ignore) crate, the same walker ripgrep uses, lists files and respects `.gitignore`.
2. **Diff against the last index:** files whose size and mtime match are reused as-is.
3. **Parse in parallel:** [`rayon`](https://crates.io/crates/rayon) gives each worker thread its own `TagsContext`. [`tree-sitter-tags`](https://crates.io/crates/tree-sitter-tags) yields each definition or reference with its name position and the line span of the whole node.
4. **Save:** the result is written atomically to `.symdex/index.json`, along with a fingerprint of the symdex version and every language's queries. When the fingerprint changes (after an upgrade), the whole index is rebuilt rather than mixing old and new extraction rules.

`impact` parses `git diff -U0 REV`, so brand-new untracked files aren't counted until they're added with `git add`. A definition counts as changed when any changed line falls inside its span. Its callers are the references with the same name, excluding references inside the definition itself.

### Narrowing same-named symbols

symdex does no type checking, which keeps it fast and language-agnostic. Instead it records two cheap facts:

- **Container** of each definition: the enclosing class, struct, interface or trait; the `impl` block in Rust; the receiver in Go (`func (s *Server) Run`); the qualifier in C++ (`void Widget::draw()`).
- **Qualifier** of each reference: what it is accessed through (`Index::build()`, `self.run()`, `pkg.Do()`, `a().b()`).

A reference to `Type.name` is kept when it is qualified by `Type`; when it goes through `self`/`this`/`Self` inside that type, or is a bare call inside it; or when its receiver can't be known (a variable or a call result). It is dropped when it goes through a *different* known type or module, or through `self` in another type. The same rules apply to `impact` callers and to unqualified `refs NAME`, which keeps references that may target any of `NAME`'s definitions. The result is usually a small superset of the true callers. It can miss calls that symdex can't see through: an inherited method called as `self.name()` from a subclass, or a call through an import alias. Use the unqualified name when in doubt.

## Roadmap

- [x] JavaScript/TypeScript, Python, C/C++, Java, C#
- [x] Svelte/Vue `<script>` blocks
- [x] `symdex serve`: the same queries as an MCP server for coding agents
- [ ] `--watch` mode using `notify`
- [x] Container/qualifier-aware reference matching to cut false positives
- [ ] Import-aware matching (resolve `use`/`import` aliases)
- [ ] Binary index format (e.g. `rkyv`) and benchmarks on large repos

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## License

MIT
