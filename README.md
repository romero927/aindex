# aindex

A fast symbol index for source code, built on [tree-sitter](https://tree-sitter.github.io/). Ask where something is defined, who references it, and, for a git diff, which definitions changed and which callers you might need to check.

```console
$ aindex index
indexed 100 files (100 re-parsed), 15378 symbols in 73 ms

$ aindex def build
src/index.rs:114:12  method  Index.build  | pub fn build(root: &Path, previous: Option<&Index>) -> Result<(Self, BuildStats)> {
src/lang.rs:75:4  function  build  | fn build() -> Vec<Lang> {

$ aindex refs Index.build      # only calls that may target Index::build
src/query.rs
  94:31 call in fresh_index | let (idx, stats) = Index::build(root, prev.as_ref())?;
...

$ aindex refs start            # code inside anonymous callbacks is named after the call
src/lib/components/TerrainBackground.svelte
  419:7 call in onMotionChange | start();
  455:5 call in onMount callback | start();

$ aindex refs --brief start    # where and how many: line numbers only
src/lib/components/TerrainBackground.svelte (2): 419 455

$ aindex impact HEAD~1
internal/activity/activity.go:19  type FileChange  (8 refs, 5 not in diff)
    internal/activity/activity.go:72  in Session
    internal/activity/activity.go:76  in Session (changed)
    internal/ui/changes.go:42  in changeItem
    ...
```

## Install

Download a prebuilt binary for Linux (x86_64, arm64; static), macOS (Apple silicon, Intel) or Windows from the [latest release](https://github.com/romero927/aindex/releases/latest), unpack it and put `aindex` on your `PATH`:

```sh
# Linux x86_64; swap the target for your platform
curl -sL https://github.com/romero927/aindex/releases/latest/download/aindex-x86_64-unknown-linux-musl.tar.gz | tar xz
install aindex-*/aindex ~/.local/bin/
```

Or build it from source with Rust 1.88 or later:

```sh
cargo install --git https://github.com/romero927/aindex
```

aindex was called symdex before 0.4. An old `.symdex/` cache is still recognised and is replaced by `.aindex/` the next time the index is saved. If you registered the old MCP server, re-add it under the new name (below) and remove the old one with `claude mcp remove symdex`.

## Commands

| Command | What it does |
|---|---|
| `aindex index [--full]` | Build or refresh the index. Only files whose size or mtime changed are re-parsed. |
| `aindex def NAME` | Where `NAME` is defined. Methods print as `Type.name`. |
| `aindex refs NAME` | Where `NAME` is referenced (calls, type uses). Pass `Type.name` (or `Type::name`) to narrow to one type's member. A `?` after the kind (`call?`) marks a reference kept only because its receiver's type is unknown; `--resolved-only` drops those. Grouped by file (the path once, then `line:col kind in FUNCTION \| code`); `--brief` prints only line numbers per file. `--json` stays flat. When several JS/TS files define `NAME`, each file is tagged `[def FILE]` with the definition its relative import binds it to (`?` when it can't tell: a package import, a barrel); Imports through a barrel (`./dir` → `dir/index.js` with `export * from './x'` or `...require('./x')`) are followed one hop, and `export { X } from './x'` binds too. `paths` and `baseUrl` from the root `tsconfig.json`/`jsconfig.json` (following a relative `extends`) resolve aliases like `@/drawer/Section`, and an import of a package listed in a `package.json` (or a Node builtin) is tagged `[def external]`. `refs FILE:NAME` (`refs src/drawer/Section.jsx:Section`) drops the references bound to another definition or to a package; ones it can't bind stay, marked `[def ?]`, and a note says how many of each. A member access through a namespace, `const c = require('./controller'); c.search()` (also `import * as c`, a default import, TS `import c = require(...)`), is bound to the file that namespace resolves to and is no longer marked `?` when it reaches a definition of `NAME`. A destructured export, `const { fooController: c } = require('./foo')` (or `{ fooController }`), binds `c.search` to `fooController` in that file, tagged `[def FILE:fooController]`. A member access kept only because its receiver is named like a defining file but not bound is tagged `[def ?]`. When `FILE` is a module (it imports or exports something, or is a test file) and doesn't export `NAME` (no `export`, `module.exports`/`exports.x` or `window.x` mentions it), bare references in other JS/TS files are dropped too: they can't reach a file-local definition. So are member accesses (`api.list()`), unless the definition is a method or the file uses it as a value (`{ list }`) where it is visible. A function or variable declared inside a function or callback (`describe('b', () => { const trip = ... })`) is visible only there: bare uses elsewhere in its file (another block's `let trip`) and references in other files are dropped, whatever the file exports. |
| `aindex outline FILE` | The definitions in one file, with what each is nested in. |
| `aindex impact [REV] [--repo PATH] [--collapse-unresolved]` | Definitions changed between `REV` (default `HEAD`) and the working tree, each with its references, the definition each reference sits in, and whether the diff touched it. When the root is a folder of git repos, every repo under it is diffed, or only `--repo`. For a changed top-level JS/TS definition, the references are the ones `refs FILE:NAME` keeps, with its note. `--collapse-unresolved` lists only the resolved references and counts the unresolved (`?`) ones per file in a note (the 10 files with the most, then `and K more files`); `--json` then lists them under `unresolved` as `{ path, lines }`. |
| `aindex serve` | Run as an MCP server over stdio (see [Use with coding agents](#use-with-coding-agents-mcp)). |

Every command takes `--root DIR` and `--json` for machine-readable output. Without `--root`, aindex uses the enclosing git repository (or a directory already indexed with `aindex index`), so it works from any subdirectory. Outside a repository, queries and `serve` refuse rather than crawl, say, your home directory; run `aindex index` there to opt in.

Each hit shows the trimmed source line after `|`, and references (plus nested definitions) say which function they sit `in`, so the answer usually doesn't need a follow-up read of the file.

Queries refresh the index incrementally before answering, so results are never stale. `aindex index` only needs to be run on its own to warm it up.

The index lives in `.aindex/` at the root. That folder contains its own `.gitignore`, so it never shows up in `git status`.

## Use with coding agents (MCP)

`aindex serve` speaks the [Model Context Protocol](https://modelcontextprotocol.io) over stdio, so an agent can ask "where is this defined?" or "what calls this?" instead of grepping. Both clients below start the server in the project folder, so no `--root` is needed. Tested with Claude Code 2.1 and Codex CLI 0.169.

**Claude Code**

```sh
claude mcp add --scope user aindex -- aindex serve
```

**Codex**

```sh
codex mcp add aindex -- aindex serve
```

or in `~/.codex/config.toml`:

```toml
[mcp_servers.aindex]
command = "aindex"
args = ["serve"]
```

**Other clients**

```json
{
  "mcpServers": {
    "aindex": { "command": "aindex", "args": ["serve", "--root", "/path/to/repo"] }
  }
}
```

If the client can't find `aindex`, use the full path (`~/.cargo/bin/aindex` after `cargo install`).

Every tool is marked read-only (`readOnlyHint`), so clients that auto-approve read-only tools, Codex among them, run it without prompting. The only thing it writes is its own `.aindex/` cache.

| Tool | Arguments | Returns |
|---|---|---|
| `find_symbol` | `name` (optionally `Type.name`), optional `limit`, optional `depth` | Definitions, then references, then a text check, in one call. `depth: 2` adds who calls each function that references it. Start here |
| `find_definition` | `name`, optional `limit` | `path:line:col  kind  Type.name` for each definition |
| `find_references` | `name` (optionally `Type.name`), optional `limit` | Each call site or type use |
| `file_outline` | `path` (relative to the root) | The file's definitions in order, with nesting |
| `diff_impact` | optional `rev` (default `HEAD`), `repo`, `expand_unresolved` | Changed definitions with their references, as in `aindex impact --collapse-unresolved`: unresolved (`?`) references are counted per file unless `expand_unresolved` is true |

Every line carries its source line and enclosing function, as in the CLI. `find_symbol`, `file_outline` and `diff_impact` set `_meta["anthropic/alwaysLoad"]`, so Claude Code loads them up front instead of deferring them behind a tool search, which would cost the agent a turn before its first lookup.

`find_symbol` ends with a **text check**: a whole-word search of every file git doesn't ignore, the files `git grep --untracked -w` would search (hidden files included, and tracked files that a later `.gitignore` pattern matches), less those an `.ignore` file leaves out. It lists the lines the symbol results didn't already cover: strings, comments, docs, config, files too big to index, and calls aindex couldn't tie to the definition. Import and export lines are only counted, by file. When nothing else turns up it says so, which is the grep confirmation an agent would otherwise spend a turn on:

```
definitions (1):
lib.go:3:6  function  Parse  | func Parse() int { return 1 }
references (1):
lib.go
  5:25 call in Use | func Use() int { return Parse() }
text check: no other line in the repository contains the word `Parse` (whole-word search of every file git does not ignore), so nothing is missing above
```

The search takes about 0.1 s on vscode or kubernetes. The server remembers which words each file holds (a small Bloom filter per file, refreshed when a file's mtime or size changes, learned in the background when it starts), so a search reads only the files that may contain the name: a 39,000-file folder of repos takes about 0.3 s. It gives up after 3 s, or marks itself incomplete when a file can't be read, and then says how many files it searched and to grep. It treats Unicode letters and digits as word characters, so it skips `run` inside `caféRun` where ASCII-only `git grep -w` would match, and like `git grep -I` it skips binary files. Coverage is per line: a line with a listed reference counts as covered even if the name appears on it a second time. With `depth: 2`, import/require lines and lines naming a caller outside that caller's enclosing function are counted rather than listed, since they usually name a different function with the same name.

Results are plain text lines to keep them cheap in a model's context. Lists are capped at 200 by default, with a note saying how many were left out. The server keeps the index in memory and refreshes it incrementally before every call, so the agent's own edits show up straight away; changes are saved to disk in the background.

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

Definitions and references come from each grammar's `tags.scm` query. For JS/TS, Python and Go, a function or method used as a value rather than called also counts as a reference, with kind `value`: passed as an argument (`addEventListener('resize', onResize)`, `assert.notCalled(c.fetch)`, `register(w.Run)`) or assigned (`const fn = c.fetch`). JS/TS also report plain identifiers used as values (`const h = helper`, `return helper`, `{ helper }`, `{ cb: c.fetch }`), a property in the middle of a chain (`stub.createSite.resolves()`), a capitalized object used as a namespace or class with kind `object` (`Card` in `Card.Body({})`), imports and exports with kinds `import` and `export` (`import { Header as H2 }`, `export default Header`), top-level `const`/`let`/`var` declarations with kind `constant` (other than functions, which stay `function`, and `x = require(...)`), and, in `.js`/`.jsx`/`.tsx`, JSX components with kind `jsx` (`<Header />`, `<UI.Header>`, and `UI` itself) and their closing tags with kind `jsx-close` (`</Header>`), so a rename sees both lines, and values in JSX attributes (`onClick={onClick}`). A use of an import alias also counts for the original name: `<H2 />` is a reference to `Header`, shown as `jsx H2` with `"name": "H2", "alias_of": "Header"` in `--json`, so a rename can tell the alias token from the original. A destructured name (`const { fetch } = c`, `const { helper } = require('./lib')`) is a `destructure` reference that matches any definition, since the object may be an instance or a module. For JS/TS, Go and Rust, a small extra query finds multi-line anonymous functions passed to calls (`onMount(() => {...})`, `t.Run(name, func...)`, `thread::spawn(|| {...})`), so references inside them report `in onMount callback` instead of nothing. The upstream C and C++ queries find no references and tag only a function's name rather than its whole body, so aindex ships its own. Java and C# get extra patterns for constructors, enums, records, structs and properties. `.h` files are parsed as C++, which also handles plain C headers.

Adding a language takes one grammar crate and one entry in [`src/lang.rs`](src/lang.rs). Each query is compiled the first time a file of that language is seen, so a repo only pays startup cost for the languages it contains.

## How it works

1. **Walk:** the [`ignore`](https://crates.io/crates/ignore) crate, the same walker ripgrep uses, lists files and respects `.gitignore` and `.ignore` files, in a git repo or not. Put an `.ignore` file at a root that is a folder of repos to leave out its scratch folders and copies of code.
2. **Diff against the last index:** files whose size and mtime match are reused as-is.
3. **Parse in parallel:** [`rayon`](https://crates.io/crates/rayon) gives each worker thread its own `TagsContext`. [`tree-sitter-tags`](https://crates.io/crates/tree-sitter-tags) yields each definition or reference with its name position and the line span of the whole node.
4. **Save:** the result is written atomically to `.aindex/index.bin`, along with a fingerprint of the aindex version and every language's queries. When the fingerprint changes (after an upgrade), the whole index is rebuilt rather than mixing old and new extraction rules. Nothing is written when no file changed.

The index is compact: each file stores its distinct names once in a sorted string table, and every symbol is a fixed 33-byte record of ids and positions. A query binary-searches each file's table for the name, so files that never mention it are skipped without decoding anything. Files over 1 MiB (bundles, minified or generated code) are skipped and counted in `aindex index` output.

`impact` parses `git diff -U0 REV`, so brand-new untracked files aren't counted until they're added with `git add`. A definition counts as changed when the diff touched its own span: on a line it shares with other definitions (`{ a() {}, b() {} }`), only the part of the line that differs counts. When the root is not a git repo, each git repo under it is diffed and its paths are taken relative to the root, so callers in other repos are found too; repos that can't be diffed (no commits, or no `REV`) are skipped with a note. Its callers are the references with the same name, excluding references inside the definition itself. For a top-level JS/TS definition, references bound to another definition of the same name (through their imports or `require` namespaces), to a package, or, for a definition its module doesn't export, in other files are left out, as in `refs FILE:NAME`.

### Narrowing same-named symbols

aindex does no type checking, which keeps it fast and language-agnostic. Instead it records two cheap facts:

- **Container** of each definition: the enclosing class, struct, interface or trait; the `impl` block in Rust; the receiver in Go (`func (s *Server) Run`); the qualifier in C++ (`void Widget::draw()`).
- **Qualifier** of each reference: what it is accessed through (`Index::build()`, `self.run()`, `pkg.Do()`, `a().b()`).

A reference to `Type.name` is kept when it is qualified by `Type`; when it goes through `self`/`this`/`Self` inside that type, or is a bare call inside it; when it goes through `self`/`this` (or, in Java, C# and C++, is a bare call) inside another type that doesn't define that name itself, since it may be inherited; or when its receiver can't be known (a variable or a call result). A receiver variable's type is inferred from simple bindings in the same file: `x = new T()`, `x = T()` (Python), `x := &T{}` (Go), `let x = T::new()` (Rust), annotations `x: T` and Java/C# declarations `T x`, using the innermost enclosing function or class. A name rebound to something else, a parameter or loop variable of unknown type, a union (`A | B`) or a chained call (`new A().toB()`) leaves the type unknown. References kept with an unknown receiver are marked `?` (`"resolved": false` in `--json`), and `refs --resolved-only` (MCP `resolved_only`) drops them: stricter, but it misses calls through variables aindex can't type. It is dropped when it goes through a *different* known type of the same language that defines its own `name` (`Child.name()` is kept when `Child` doesn't, since it may inherit it), a known module, or `self` in a type that defines its own `name`. A dropped reference is still listed by `find_symbol`'s text check. The same rules apply to `impact` callers (with the same `?` mark) and to unqualified `refs NAME`, which keeps references that may target any of `NAME`'s definitions. The result is usually a small superset of the true callers. It can miss calls that aindex can't see through, such as a re-export under another name. Use the unqualified name when in doubt.

## Performance

Release build on a 4-core Intel i5-4690K (2014), with shallow clones of two large repositories:

| | VS Code (16.8k files) | Kubernetes (18.4k files) |
|---|---|---|
| Symbols | 3.3 M | 3.5 M |
| Full index | 17.4 s | 11.5 s |
| Index on disk | 127 MB | 126 MB |
| Refresh, nothing changed | 0.20 s | 0.21 s |
| `aindex def main` | 0.21 s | 0.23 s |
| `aindex refs` on a hot name | 0.58 s (`dispose`, 16k refs) | 0.34 s (`Get`, 5.1k refs) |
| MCP `find_symbol`, warm server, with text check | ~0.2 s | ~0.2 s |

Parsing is about two thirds of indexing time and the tags query most of the rest, so a full index runs close to tree-sitter's own speed. Re-indexing after an edit only re-parses changed files. A small repo (100 files) indexes in under 0.1 s.

## Limits: when to use grep or an LSP instead

aindex is a fast first look, not the final word. Agents should treat it the way they treat grep: as evidence, not proof. It does not see:

- Anything that isn't a code symbol: strings, comments, docs, config files, SQL, templates.
- Languages it doesn't support, files over 1 MiB, and files ignored by `.gitignore` or `.ignore` (vendored or generated code).
- Dynamic uses: reflection, `getattr`, string-keyed dispatch, dependency injection by name.
- Uses through re-exports under another name (`export { build as make }`) and non-JS import aliases, or a call in a base class that dispatches to a subclass override (`this.run()` inside `Base` when you ask for `Sub.run`; ask for `run` instead).
- Overloads and look-alike names: `this.run(1)` in a class with its own `run(String)` is taken as the class's own method, and a variable named like a type or module (`Client.run()` where `Client` is a parameter) as that type. Rust `self::run()` is taken as a method call.
- Syntax with no reference tag yet, such as JSX `<Panel />`, Java `worker::run`, C# `client?.Run()`, a method read in other positions (`return c.fetch`, `{ cb: c.fetch }`), string-named methods (`sinon.stub(client, 'fetch')`) and bare decorators. These lines show up in `find_symbol`'s text check but not in `refs` or `depth: 2` callers.
- Types: two unrelated `run` methods on values of unknown type both match (marked `?`). Type inference reads one line at a time without a parse, so it can still be fooled: a block-scoped variable that shadows an outer one in the same function, a Rust `match` arm binding, a destructuring reassignment (`({x} = ...)`), a generic parameter named like a class, or two classes written on one line. The same holds one level up with `depth: 2`: callers are matched by name, so a same-named function in another file can show up as a caller.

When a result is empty, looks incomplete, or has to be exhaustive (a rename, deleting "unused" code, a security fix), confirm with grep or an LSP. Over MCP, `find_symbol`'s text check is that grep for the name itself; for other patterns, grep. The MCP server tells agents this in its instructions, and empty results say what aindex can't see rather than just "none".

aindex also says when the index itself has gaps: files over 1 MiB, files it couldn't read, folders it couldn't list, or an index it couldn't save. `aindex index` prints them, CLI queries print them with an empty result, and the MCP server adds a `note:` to its first answer, whenever the gaps change, and to every empty or failed result:

```
note: not indexed: 1 file over 1024 KiB (big.js); 1 folder that could not be listed (locked: Permission denied (os error 13)). Symbols in these are invisible to aindex; use grep/Read for them.
```

## Pairing with an LSP

aindex answers "where is this name" in one cheap call across a whole repo; a language server answers type-aware questions (go to definition of *this* call, find references, rename, diagnostics) but is slower to start and works one position at a time. They complement each other: use aindex to find the place, an LSP to be sure.

Claude Code can talk to language servers through code-intelligence plugins from the official marketplace. Install the server binary so it is on `PATH`, then the plugin with `/plugin install NAME@claude-plugins-official`:

| Language | Plugin | Server to install |
|---|---|---|
| Go | `gopls-lsp` | `go install golang.org/x/tools/gopls@latest` |
| Rust | `rust-analyzer-lsp` | `rustup component add rust-analyzer` |
| TypeScript / JavaScript | `typescript-lsp` | `npm i -g typescript typescript-language-server` |
| Python | `pyright-lsp` | `npm i -g pyright` (or `pip install pyright`) |
| C / C++ | `clangd-lsp` | `clangd` from LLVM; needs a `compile_commands.json` |
| Java | `jdtls-lsp` | Eclipse JDT Language Server (`jdtls`) |
| C# | `csharp-lsp` | `dotnet tool install -g csharp-ls` |

Svelte and Vue have no official plugin; their language servers (`svelte-language-server`, `@vue/language-server`) can be added as a custom plugin. Other plugins in the marketplace cover Kotlin, Swift, PHP, Ruby and Lua, which aindex doesn't index.

## Roadmap

- [x] JavaScript/TypeScript, Python, C/C++, Java, C#
- [x] Svelte/Vue `<script>` blocks
- [x] `aindex serve`: the same queries as an MCP server for coding agents
- [ ] `--watch` mode using `notify`
- [x] Container/qualifier-aware reference matching to cut false positives
- [ ] Import-aware matching (resolve `use`/`import` aliases)
- [x] Compact binary index and benchmarks on large repos

## Development

```sh
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

## License

MIT
