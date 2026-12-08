//! Queries shared by the CLI and the MCP server, plus their text formatting.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Serialize;

use crate::impact::{Impacted, enclosing_def};
use crate::index::{self, Index, Role, Sym, is_type_kind};
use crate::resolve::{DESTRUCTURED, Resolver, Targets, split_qualified};

#[derive(Debug, Serialize)]
pub struct Hit {
    pub path: String,
    pub line: usize,
    pub col: usize,
    pub kind: String,
    pub name: String,
    /// For definitions: the enclosing class/type/impl, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    /// For references: the definition the reference sits in, e.g. `Server.handle`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub within: Option<String>,
    /// The trimmed source line, so a reader rarely needs to open the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    /// For references: false when it was kept only because its receiver's type is unknown
    /// (`db.update()` for `Service.update`), so it may belong to another type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resolved: Option<bool>,
    /// For a use of an import alias (`<H2 />` from `{ Header as H2 }`): the original name,
    /// while `name` is the token actually there.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias_of: Option<String>,
    /// For JS/TS references when several files define the name: the file whose definition
    /// this one is bound to through its import (or its own file), `external` for a package
    /// import, else `?`. Not set
    /// for member accesses (`x.name()`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub def: Option<String>,
    /// A member access (`x.name`), which an import binding says nothing about unless `x`
    /// is a namespace (`const x = require('./m')`).
    #[serde(skip)]
    member: bool,
    /// For a member access, its receiver (`x` in `x.name`).
    #[serde(skip)]
    qualifier: Option<String>,
    #[serde(skip)]
    role: Option<Role>,
}

impl Hit {
    fn new(path: &str, s: &Sym) -> Self {
        Hit {
            path: path.to_string(),
            line: s.line,
            col: s.col,
            kind: s.kind.to_string(),
            name: s.name.to_string(),
            container: s.container.map(str::to_string),
            within: None,
            code: None,
            resolved: None,
            alias_of: None,
            def: None,
            member: false,
            qualifier: None,
            role: Some(s.role),
        }
    }

    /// A reference, with whether it is a member access and whether `resolved` holds.
    pub(crate) fn reference(path: &str, s: &Sym, resolved: Option<bool>) -> Self {
        let mut h = Hit::new(path, s);
        h.member = s
            .qualifier
            .is_some_and(|q| !q.is_empty() && q != DESTRUCTURED);
        if h.member {
            h.qualifier = s.qualifier.map(str::to_string);
        }
        h.resolved = resolved;
        h
    }
}

/// Longest source excerpt shown per hit.
const MAX_CODE: usize = 160;

/// Fill in `code` (the source line) for every hit and `within` for references.
pub fn annotate(idx: &Index, root: &Path, hits: &mut [Hit]) {
    // Each file is read once and split into lines once, however many hits it has.
    let mut files: HashMap<String, Option<(String, Vec<usize>)>> = HashMap::new();
    for h in hits {
        let src = files.entry(h.path.clone()).or_insert_with(|| {
            let text = std::fs::read_to_string(root.join(&h.path)).ok()?;
            let starts = std::iter::once(0)
                .chain(text.match_indices('\n').map(|(i, _)| i + 1))
                .collect();
            Some((text, starts))
        });
        let line = src.as_ref().and_then(|(text, starts)| {
            let a = *starts.get(h.line - 1)?;
            let b = starts.get(h.line).map_or(text.len(), |e| e - 1);
            text.get(a..b)
        });
        if let Some(line) = line {
            // An alias use is indexed under the original name; report the token that's there.
            if h.role == Some(Role::Ref) {
                let at = line.get(h.col.saturating_sub(1)..).unwrap_or("");
                let end = at
                    .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .unwrap_or(at.len());
                let token = &at[..end];
                if !token.is_empty() && token != h.name && !at.starts_with("r#") {
                    h.alias_of = Some(std::mem::replace(&mut h.name, token.to_string()));
                }
            }
            let line = line.trim();
            h.code = Some(if line.len() > MAX_CODE {
                let cut = (0..=MAX_CODE)
                    .rev()
                    .find(|i| line.is_char_boundary(*i))
                    .unwrap_or(0);
                format!("{}…", &line[..cut])
            } else {
                line.to_string()
            });
        }
        let enclosing = match h.role {
            Some(Role::Ref) => enclosing_def(idx, &h.path, h.line),
            // For a definition, the code it is nested in (other than itself or its class).
            Some(Role::Def) => idx.files.get(&h.path).and_then(|f| {
                f.scopes()
                    .filter(|s| s.start_line <= h.line && h.line <= s.end_line)
                    .filter(|s| (s.line, s.col) != (h.line, h.col))
                    .filter(|s| Some(s.name) != h.container.as_deref())
                    .min_by_key(|s| s.end_line - s.start_line)
            }),
            _ => None,
        };
        h.within = enclosing.map(|d| qualified(d.container, d.name));
    }
}

/// Load the index and incrementally refresh it, so queries never see stale results. Also
/// returns what the refresh had to leave out.
pub fn fresh_index(root: &Path) -> Result<(Index, index::Problems)> {
    let prev = Index::load(root).ok();
    let had_index = prev.is_some();
    let (idx, stats) = Index::build(root, prev.as_ref())
        .context("aindex could not index this repository; use grep instead")?;
    if stats.changed() || !had_index {
        idx.save(root)?;
    }
    Ok((idx, stats.problems))
}

/// Definitions of `name`, which may be qualified (`Index.build`, `Index::build`).
pub fn defs(idx: &Index, name: &str) -> Vec<Hit> {
    let (container, name) = split_qualified(name);
    idx.named(name)
        .filter(|(_, s)| s.role == Role::Def)
        .filter(|(_, s)| container.is_none() || s.container == container)
        .map(|(p, s)| Hit::new(p, &s))
        .collect()
}

/// References to `name`. A qualified name (`Index.build`) keeps only references that may
/// point at that type's member. An unqualified name keeps references that may point at
/// any of its definitions, dropping ones that clearly point elsewhere (`Other::build()`).
pub fn refs(idx: &Index, name: &str) -> Vec<Hit> {
    let (container, name) = split_qualified(name);
    let mut targets = Targets::default();
    match container {
        Some(c) => targets.add(Some(c)),
        None => idx
            .named(name)
            .filter(|(_, s)| s.role == Role::Def)
            .for_each(|(p, s)| {
                let t = Resolver::target_of(&s);
                if t.is_none() {
                    targets.add_home(p);
                }
                targets.add(t);
            }),
    }
    let resolver = Resolver::new(idx);
    idx.named(name)
        .filter(|(_, s)| s.role == Role::Ref)
        // No known definition (e.g. a library function): nothing to narrow by.
        .filter(|(p, s)| targets.is_empty() || resolver.may_target_any(p, s, &targets))
        // No definition to resolve against (a library function): not marked either way.
        .map(|(p, s)| {
            Hit::reference(
                p,
                &s,
                (!targets.is_empty()).then(|| resolver.resolves(p, &s, &targets)),
            )
        })
        .collect()
}

/// References for a query that may name one definition's file (`drawer/Section.jsx:Section`).
/// When several JS/TS files define the name, each JS/TS reference is bound to one of them
/// through its file's relative import (`def`); a scoped query keeps only those bound to that
/// file. A scope drops only references bound to another definition; ones it can't bind
/// stay, marked `[def ?]`. Returns the hits and a note on what the scope did, if anything.
pub fn find_refs(idx: &Index, root: &Path, query: &str) -> (Vec<Hit>, Option<String>) {
    let (scope, name) = match query.rsplit_once(':') {
        Some((f, n)) if !n.is_empty() && idx.files.contains_key(f.trim_start_matches("./")) => {
            (Some(f.trim_start_matches("./")), n)
        }
        _ => (None, query),
    };
    let mut hits = refs(idx, name);
    if split_qualified(name).0.is_some() {
        return (hits, None);
    }
    if let Some(f) = scope
        && !idx.named(name).any(|(p, s)| s.role == Role::Def && p == f)
    {
        return (Vec::new(), Some(format!("{f} does not define {name}")));
    }
    let note = scope_refs(idx, &Resolve::new(idx, root), name, scope, &mut hits);
    (hits, note)
}

/// Binds JS/TS `hits` (references to `name`, grouped by file) to the definitions of `name`
/// and, for a `scope` file that defines it, keeps only those that may reach that one.
/// Returns a note on what the scope dropped, if anything.
pub(crate) fn scope_refs(
    idx: &Index,
    r: &Resolve,
    name: &str,
    scope: Option<&str>,
    hits: &mut Vec<Hit>,
) -> Option<String> {
    let homes: Vec<&str> = idx
        .named(name)
        .filter(|(p, s)| s.role == Role::Def && s.container.is_none() && is_js(p))
        .map(|(p, _)| p)
        .collect();
    if homes.len() < 2 && scope.is_none() {
        // Nothing to choose between, but `ns.name()` through `const ns = require(...)` of
        // the one defining file is known to reach it.
        if homes.len() == 1 && hits.iter().any(|h| h.member && h.resolved == Some(false)) {
            bind_defs(r, hits, &homes, true);
            hits.iter_mut().for_each(|h| h.def = None);
        }
        return None;
    }
    bind_defs(r, hits, &homes, false);
    let scope = scope?;
    let before = hits.len();
    let external = hits
        .iter()
        .filter(|h| h.def.as_deref() == Some("external"))
        .count();
    hits.retain(|h| h.def.as_deref().is_none_or(|d| d == scope || d == "?"));
    let dropped = before - hits.len() - external;
    // Where the scope file's own definitions of `name` can be reached by name. A method (of a
    // class, or an object literal: nested in another definition) is reached as a member; a
    // function or variable declared inside a function or callback only within it.
    let mut local = 0;
    let mut hidden = 0;
    if is_js(scope)
        && let Ok(text) = std::fs::read_to_string(r.root.join(scope))
    {
        let file = &idx.files[scope];
        let span = |d: &Sym| ((d.start_line, d.start_col), (d.end_line, d.end_col));
        let within = |outer: &Sym, inner: &Sym| {
            (outer.line, outer.col) != (inner.line, inner.col)
                && span(outer).0 <= span(inner).0
                && span(inner).1 <= span(outer).1
        };
        let mut method = false;
        let mut top = false;
        let mut regions = Vec::new();
        for d in idx
            .named(name)
            .filter(|(p, s)| *p == scope && s.role == Role::Def)
            .map(|(_, s)| s)
        {
            if d.container.is_some()
                || d.kind == "method"
                || file
                    .definitions()
                    .any(|o| within(&o, &d) && o.kind == "constant")
            {
                method = true;
                continue;
            }
            match file
                .scopes()
                .filter(|o| within(o, &d))
                .min_by_key(|o| (o.end_line - o.start_line, o.end_col))
            {
                Some(o) => regions.push(span(&o)),
                None => top = true,
            }
        }
        let visible = |line: usize, col: usize| {
            let at = (line, col.saturating_sub(1));
            top || regions.iter().any(|(a, b)| *a <= at && at <= *b)
        };
        // A bare use outside every block declaring it is some other variable (`let trip`
        // in another test).
        if !top && !method && !regions.is_empty() {
            let n = hits.len();
            hits.retain(|h| h.path != scope || h.member || visible(h.line, h.col));
            hidden = n - hits.len();
        }
        // A definition its module doesn't export (or one inside a block, which no module can
        // export) can't be reached by name from another file. Member accesses (`api.list()`)
        // can't reach it either, unless it is a method or the file hands it out as a value
        // (`const api = { list }`) where it is visible.
        if !method && (!top || (is_module(scope, &text) && !exports_name(&text, name))) {
            let escapes = idx.named(name).any(|(p, s)| {
                p == scope && s.role == Role::Ref && s.kind == "value" && visible(s.line, s.col)
            });
            let n = hits.len();
            hits.retain(|h| {
                h.path == scope
                    || !is_js(&h.path)
                    || (h.member && escapes)
                    || h.def.as_deref() == Some(scope)
            });
            local = n - hits.len();
        }
    }
    let unbound = hits
        .iter()
        .filter(|h| h.def.as_deref() == Some("?"))
        .count();
    let mut note = Vec::new();
    if dropped > 0 {
        note.push(format!(
            "{dropped} bound to other definitions of {name} dropped"
        ));
    }
    if external > 0 {
        note.push(format!("{external} imported from packages dropped"));
    }
    if local > 0 {
        note.push(format!(
            "{local} in other files dropped: {scope} does not export {name}"
        ));
    }
    if hidden > 0 {
        note.push(format!(
            "{hidden} in {scope} outside the block declaring {name} dropped"
        ));
    }
    if unbound > 0 && homes.len() > 1 {
        note.push(format!(
            "{unbound} kept marked [def ?]: not tied to one definition by an import, so they may belong to another"
        ));
    }
    (!note.is_empty()).then(|| note.join("; "))
}

pub(crate) fn is_js(path: &str) -> bool {
    const EXTS: [&str; 10] = [
        "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "vue", "svelte",
    ];
    path.rsplit_once('.')
        .is_some_and(|(_, e)| EXTS.contains(&e))
}

/// Sets `def` on each JS/TS hit: the file of `homes` its import binds it to (or its own
/// file). A member access `ns.name` is bound only through a namespace (`const ns =
/// require('./m')`, `import * as ns`), and then counts as resolved when it reaches one of
/// `homes`. `members_only`: bind just the unresolved member accesses.
fn bind_defs(r: &Resolve, hits: &mut [Hit], homes: &[&str], members_only: bool) {
    let mut i = 0;
    while i < hits.len() {
        let path = hits[i].path.clone();
        let n = hits[i..].iter().take_while(|h| h.path == path).count();
        let group = &mut hits[i..i + n];
        i += n;
        if !is_js(&path) {
            continue;
        }
        let own = homes.contains(&path.as_str());
        let wants_members = group
            .iter()
            .any(|h| h.member && (!members_only || h.resolved == Some(false)));
        if members_only && !wants_members {
            continue;
        }
        let text = if !own || wants_members {
            std::fs::read_to_string(r.root.join(&path)).ok()
        } else {
            None
        };
        let to_home = |spec: Option<String>| match spec.map(|s| r.module(&path, &s)) {
            Some(Module::File(f)) if homes.contains(&f.as_str()) => f,
            Some(Module::File(f)) => through_barrel(r, &f, homes).unwrap_or_else(|| "?".into()),
            Some(Module::External) => "external".into(),
            _ => "?".into(),
        };
        if !members_only {
            // The module this file imports the name from, found at its import or require.
            let bound = if own {
                path.clone()
            } else {
                to_home(text.as_deref().and_then(|text| {
                    group
                        .iter()
                        .filter(|h| matches!(h.kind.as_str(), "import" | "export" | "destructure"))
                        .find_map(|h| import_spec(text, h.line, h.col))
                }))
            };
            for h in group.iter_mut().filter(|h| !h.member) {
                // `const { X } = require('./x')` names the defining file: not a guess.
                if homes.contains(&bound.as_str()) && h.resolved == Some(false) {
                    h.resolved = Some(true);
                }
                h.def = Some(bound.clone());
            }
        }
        let Some(text) = text.filter(|_| wants_members) else {
            continue;
        };
        let starts: Vec<usize> = std::iter::once(0)
            .chain(text.match_indices('\n').map(|(i, _)| i + 1))
            .collect();
        let mut seen: HashMap<String, Option<String>> = HashMap::new();
        for h in group.iter_mut().filter(|h| h.member) {
            let Some(q) = h.qualifier.as_deref() else {
                continue;
            };
            let at = starts.get(h.line - 1).map_or(0, |s| s + h.col - 1);
            if !receiver_is(&text, at, q) {
                continue;
            }
            let bound = seen
                .entry(q.to_string())
                .or_insert_with(|| {
                    namespace_spec(&text, q).map(|(spec, prop)| match prop {
                        None => to_home(Some(spec)),
                        // A member of one export: known only when that file defines it.
                        Some(p) => match r.module(&path, &spec) {
                            Module::File(f)
                                if r.idx.files.get(&f).is_some_and(|ff| {
                                    ff.definitions()
                                        .any(|d| d.name == p && d.container.is_none())
                                }) =>
                            {
                                format!("{f}:{p}")
                            }
                            Module::External => "external".into(),
                            _ => "?".into(),
                        },
                    })
                })
                .clone();
            match bound {
                Some(d) => {
                    if homes.contains(&d.as_str()) {
                        h.resolved = Some(true);
                    }
                    h.def = Some(d);
                }
                // Not bound, though kept as if resolved (its receiver is named like a
                // defining file): it may belong to another definition.
                None if !members_only && !own && h.resolved != Some(false) => {
                    h.def = Some("?".into());
                }
                None => {}
            }
        }
    }
}

/// Whether the member access at byte `at` of `text` is on the plain identifier `q`
/// (`q.name`, `q?.name`), not on `a.q`.
fn receiver_is(text: &str, at: usize, q: &str) -> bool {
    let Some(before) = text.get(..at) else {
        return false;
    };
    let before = before.trim_end();
    let Some(before) = before
        .strip_suffix("?.")
        .or_else(|| before.strip_suffix('.'))
    else {
        return false;
    };
    before
        .trim_end()
        .strip_suffix(q)
        .is_some_and(|b| !b.ends_with(|c: char| is_ident_char(c) || c == '.'))
}

fn is_ident_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// Byte offsets of `word` in `text` as a whole identifier.
fn word_at<'t>(text: &'t str, word: &'t str) -> impl Iterator<Item = usize> + 't {
    text.match_indices(word).map(|(i, _)| i).filter(move |&i| {
        !text[..i].ends_with(is_ident_char) && !text[i + word.len()..].starts_with(is_ident_char)
    })
}

/// `= require('m')` at the start of `rest` (after a declared name or pattern): `m`, when the
/// value is the module itself, not `require('m').sub` or `require('m')(opts)`.
fn require_call(rest: &str) -> Option<&str> {
    let rest = rest.strip_prefix('=')?.trim_start();
    let rest = rest.strip_prefix("require(")?.trim_start();
    let quote = rest
        .chars()
        .next()
        .filter(|c| matches!(c, '\'' | '"' | '`'))?;
    let (spec, tail) = rest[1..].split_once(quote)?;
    let tail = tail.trim_start().strip_prefix(')')?.trim_start();
    (tail.is_empty() || tail.starts_with([';', ',', '\n'])).then_some(spec)
}

/// What `q` is bound to in `text`, when it is a module or one of its exports: `const q =
/// require('m')`, TS `import q = require('m')`, `import * as q from 'm'` or a default import
/// `import q from 'm'` give `('m', None)`; `const { p: q } = require('m')` and `const { q } =
/// require('m')` give `('m', Some(p))`, the export `q` stands for.
fn namespace_spec(text: &str, q: &str) -> Option<(String, Option<String>)> {
    for i in word_at(text, q) {
        let before = text[..i].trim_end();
        let after = text[i + q.len()..].trim_start();
        let declared = ["const", "let", "var", "import"].iter().any(|k| {
            before
                .strip_suffix(k)
                .is_some_and(|b| !b.ends_with(is_ident_char))
        });
        if declared && after.starts_with('=') {
            if let Some(spec) = require_call(after) {
                return Some((spec.to_string(), None));
            }
            continue;
        }
        let star = before
            .strip_suffix("as")
            .is_some_and(|b| b.trim_end().ends_with('*'));
        let default = before
            .strip_suffix("import")
            .is_some_and(|b| !b.ends_with(is_ident_char))
            && (after.starts_with("from") || after.starts_with(','));
        if star || default {
            return import_spec_at(text, i).map(|s| (s, None));
        }
        // In a destructuring pattern: `{ p: q }` or `{ a, q }`, the pattern declared and
        // assigned a require.
        let prop = if let Some(b) = before.strip_suffix(':') {
            let b = b.trim_end();
            let start = b.rfind(|c: char| !is_ident_char(c)).map_or(0, |j| j + 1);
            &b[start..]
        } else if before.ends_with(['{', ',']) {
            q
        } else {
            continue;
        };
        if prop.is_empty() || !after.starts_with([',', '}', '=']) {
            continue;
        }
        let Some(open) = before.rfind('{').filter(|&o| !before[o..].contains('}')) else {
            continue;
        };
        let decl = before[..open].trim_end();
        if !["const", "let", "var"].iter().any(|k| {
            decl.strip_suffix(k)
                .is_some_and(|b| !b.ends_with(is_ident_char))
        }) {
            continue;
        }
        let Some(close) = after.find('}') else {
            continue;
        };
        if let Some(spec) = require_call(after[close + 1..].trim_start()) {
            return Some((spec.to_string(), Some(prop.to_string())));
        }
    }
    None
}

/// Whether a JS/TS file is a module, whose top-level names other files can't see unless it
/// exports them: it imports or exports something, or is a test file (each runs as its own
/// module).
fn is_module(path: &str, text: &str) -> bool {
    let file = path.rsplit('/').next().unwrap_or(path);
    if path.contains("__tests__/")
        || file.contains(".test.")
        || file.contains(".spec.")
        || [".mjs", ".cjs", ".mts", ".cts", ".vue", ".svelte"]
            .iter()
            .any(|e| file.ends_with(e))
    {
        return true;
    }
    text.contains("require(")
        || word_at(text, "exports").next().is_some()
        || text.lines().any(|l| {
            let l = l.trim_start();
            ["import ", "import{", "export "]
                .iter()
                .any(|k| l.starts_with(k))
        })
}

/// Whether `text` may export `name` (or put it on a global): some `export` statement,
/// `module.exports` / `exports.x` assignment or `window.name` mentions it. Errs toward yes.
fn exports_name(text: &str, name: &str) -> bool {
    if ["window.", "global.", "globalThis.", "self."]
        .iter()
        .any(|g| word_at(text, name).any(|i| text[..i].ends_with(g)))
    {
        return true;
    }
    ["export", "exports"].iter().any(|kw| {
        word_at(text, kw).any(|i| {
            // The statement: to the end of the line, or past it while braces are open
            // (`export {\n a,\n b }`, `module.exports = {\n ... }`).
            let rest = &text[i + kw.len()..];
            let head = rest.trim_start();
            let decl = [
                "function",
                "class",
                "async",
                "default function",
                "default class",
            ]
            .iter()
            .any(|d| head.starts_with(d));
            let mut depth = 0i32;
            let mut end = rest.len();
            for (j, c) in rest.char_indices() {
                match c {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    '\n' if depth <= 0 || decl => {
                        end = j;
                        break;
                    }
                    ';' if depth <= 0 => {
                        end = j;
                        break;
                    }
                    _ => {}
                }
            }
            word_at(&rest[..end], name).next().is_some()
        })
    })
}

/// For a barrel file (`index.js` re-exporting with `export * from './x'`, `export { X } from`
/// or `...require('./x')`), the one defining file among the modules it re-exports from.
fn through_barrel(r: &Resolve, barrel: &str, homes: &[&str]) -> Option<String> {
    let text = std::fs::read_to_string(r.root.join(barrel)).ok()?;
    let mut found: Vec<String> = Vec::new();
    for pat in ["from", "require("] {
        for (i, _) in text.match_indices(pat) {
            let s = text[i + pat.len()..].trim_start();
            let Some(q) = s.chars().next().filter(|c| matches!(c, '\'' | '"')) else {
                continue;
            };
            let Some(spec) = s[1..].split(q).next() else {
                continue;
            };
            if let Module::File(f) = r.module(barrel, spec)
                && homes.contains(&f.as_str())
                && !found.contains(&f)
            {
                found.push(f);
            }
        }
    }
    (found.len() == 1).then(|| found.remove(0))
}

/// The module string of the import or require statement holding line:col.
fn import_spec(text: &str, line: usize, col: usize) -> Option<String> {
    let start = text
        .split_inclusive('\n')
        .take(line - 1)
        .map(str::len)
        .sum::<usize>()
        + col
        - 1;
    import_spec_at(text, start)
}

/// The module string of the import or require statement holding byte `start`.
fn import_spec_at(text: &str, start: usize) -> Option<String> {
    let rest = text.get(start..)?;
    let mut end = rest.len().min(2000);
    for stop in [";", "\nimport ", "\nexport ", "\nconst ", "\nlet ", "\n\n"] {
        if let Some(i) = rest[..end].find(stop) {
            end = i;
        }
    }
    let stmt = rest.get(..end)?;
    let at = stmt
        .rfind("from")
        .map(|i| i + 4)
        .or_else(|| stmt.find("require(").map(|i| i + 8))?;
    let s = stmt[at..].trim_start();
    let q = s.chars().next().filter(|c| matches!(c, '\'' | '"' | '`'))?;
    Some(s[1..].split(q).next()?.to_string())
}

/// Where an import's module path leads.
enum Module {
    File(String),
    /// A package (listed in a package.json, or a Node builtin): not a repo file.
    External,
    Unknown,
}

/// A tsconfig `paths` entry: the pattern and its targets.
type PathAlias = (String, Vec<String>);

/// Module resolution for one query: tsconfig/jsconfig `paths` and `baseUrl`, and the
/// package.json dependencies seen so far (by directory).
pub(crate) struct Resolve<'a> {
    idx: &'a Index,
    root: &'a Path,
    /// Directory `paths` targets are relative to, and the patterns (`@/*` -> `./src/*`).
    paths: Option<(String, Vec<PathAlias>)>,
    base_url: Option<String>,
    deps: std::cell::RefCell<HashMap<String, HashSet<String>>>,
}

impl<'a> Resolve<'a> {
    pub(crate) fn new(idx: &'a Index, root: &'a Path) -> Self {
        let mut r = Resolve {
            idx,
            root,
            paths: None,
            base_url: None,
            deps: Default::default(),
        };
        for name in ["tsconfig.json", "jsconfig.json"] {
            r.load_config(name, 0);
            if r.paths.is_some() || r.base_url.is_some() {
                break;
            }
        }
        r
    }

    /// Reads `compilerOptions` from a config at `rel` (repo-relative), following a relative
    /// `extends`; settings already found (from the extending file) win.
    fn load_config(&mut self, rel: &str, depth: usize) {
        let Some(v) = std::fs::read_to_string(self.root.join(rel))
            .ok()
            .and_then(|t| serde_json::from_str::<serde_json::Value>(&strip_jsonc(&t)).ok())
        else {
            return;
        };
        let dir = rel.rsplit_once('/').map_or("", |(d, _)| d);
        let opts = &v["compilerOptions"];
        let base = opts["baseUrl"].as_str().and_then(|b| join(dir, b));
        if self.base_url.is_none() {
            self.base_url = base.clone();
        }
        if self.paths.is_none()
            && let Some(map) = opts["paths"].as_object()
        {
            let pats = map
                .iter()
                .map(|(k, t)| {
                    let ts = t.as_array().into_iter().flatten();
                    (
                        k.clone(),
                        ts.filter_map(|t| t.as_str().map(str::to_string)).collect(),
                    )
                })
                .collect();
            self.paths = Some((base.unwrap_or_else(|| dir.to_string()), pats));
        }
        if depth < 4
            && let Some(ext) = v["extends"].as_str().filter(|e| e.starts_with('.'))
            && let Some(mut next) = join(dir, ext)
        {
            if !next.ends_with(".json") {
                next.push_str(".json");
            }
            self.load_config(&next, depth + 1);
        }
    }

    /// The module `spec` imported from file `from`.
    fn module(&self, from: &str, spec: &str) -> Module {
        let file = |base: Option<String>| base.and_then(|b| self.find_file(&b));
        let dir = from.rsplit_once('/').map_or("", |(d, _)| d);
        if spec.starts_with('.') {
            return file(join(dir, spec)).map_or(Module::Unknown, Module::File);
        }
        if spec.starts_with('/') {
            return Module::Unknown;
        }
        if let Some((pdir, pats)) = &self.paths {
            for (pat, targets) in pats {
                let star = match pat.split_once('*') {
                    Some((pre, suf)) => spec.strip_prefix(pre).and_then(|r| r.strip_suffix(suf)),
                    None => (pat == spec).then_some(""),
                };
                let Some(star) = star else { continue };
                return targets
                    .iter()
                    .find_map(|t| file(join(pdir, &t.replace('*', star))))
                    .map_or(Module::Unknown, Module::File);
            }
        }
        if let Some(f) = self.base_url.as_ref().and_then(|b| file(join(b, spec))) {
            return Module::File(f);
        }
        if self.is_package(dir, spec) {
            Module::External
        } else {
            Module::Unknown
        }
    }

    /// The indexed file for a repo-relative module path, trying the usual extensions.
    fn find_file(&self, base: &str) -> Option<String> {
        let stem = [".js", ".jsx", ".mjs"]
            .iter()
            .find_map(|e| base.strip_suffix(e))
            .unwrap_or(base);
        const EXTS: [&str; 8] = ["ts", "tsx", "js", "jsx", "mjs", "cjs", "mts", "cts"];
        std::iter::once(base.to_string())
            .chain(EXTS.iter().map(|e| format!("{stem}.{e}")))
            .chain(EXTS.iter().map(|e| format!("{base}/index.{e}")))
            .find(|f| self.idx.files.contains_key(f))
    }

    /// A Node builtin, or a package listed in a package.json from `dir` up to the root.
    fn is_package(&self, dir: &str, spec: &str) -> bool {
        const BUILTINS: [&str; 18] = [
            "assert",
            "buffer",
            "child_process",
            "crypto",
            "dns",
            "events",
            "fs",
            "http",
            "https",
            "net",
            "os",
            "path",
            "readline",
            "stream",
            "url",
            "util",
            "worker_threads",
            "zlib",
        ];
        let mut segs = spec.split('/');
        let first = segs.next().unwrap_or("");
        let name = if first.starts_with('@') {
            format!("{first}/{}", segs.next().unwrap_or(""))
        } else {
            first.to_string()
        };
        if spec.starts_with("node:") || BUILTINS.contains(&name.as_str()) {
            return true;
        }
        let mut d = dir.to_string();
        loop {
            let mut deps = self.deps.borrow_mut();
            let set = deps.entry(d.clone()).or_insert_with(|| {
                let p = if d.is_empty() {
                    "package.json".to_string()
                } else {
                    format!("{d}/package.json")
                };
                let v: serde_json::Value = std::fs::read_to_string(self.root.join(p))
                    .ok()
                    .and_then(|t| serde_json::from_str(&t).ok())
                    .unwrap_or_default();
                [
                    "dependencies",
                    "devDependencies",
                    "peerDependencies",
                    "optionalDependencies",
                ]
                .iter()
                .filter_map(|k| v[k].as_object())
                .flat_map(|m| m.keys().cloned())
                .collect()
            });
            if set.contains(&name) {
                return true;
            }
            match d.rsplit_once('/') {
                Some((up, _)) => d = up.to_string(),
                None if !d.is_empty() => d.clear(),
                None => return false,
            }
        }
    }
}

/// `rel` joined onto the repo-relative directory `dir`, with `.` and `..` resolved.
fn join(dir: &str, rel: &str) -> Option<String> {
    let mut parts: Vec<&str> = dir.split('/').filter(|p| !p.is_empty()).collect();
    for c in rel.split('/') {
        match c {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            c => parts.push(c),
        }
    }
    Some(parts.join("/"))
}

/// JSON with comments and trailing commas (tsconfig) made plain JSON.
fn strip_jsonc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut in_str = false;
    while let Some(c) = chars.next() {
        if in_str {
            out.push(c);
            if c == '\\' {
                out.extend(chars.next());
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if c == '/' && chars.peek() == Some(&'/') {
            while chars.next().is_some_and(|c| c != '\n') {}
            out.push('\n');
        } else if c == '/' && chars.peek() == Some(&'*') {
            chars.next();
            let mut prev = ' ';
            for c in chars.by_ref() {
                if prev == '*' && c == '/' {
                    break;
                }
                prev = c;
            }
        } else if c == '}' || c == ']' {
            let t = out.trim_end().len();
            if out[..t].ends_with(',') {
                out.truncate(t - 1);
            }
            out.push(c);
        } else {
            out.push(c);
        }
    }
    out
}

/// How many of `hits` are references marked unresolved.
pub fn unresolved(hits: &[Hit]) -> usize {
    hits.iter().filter(|h| h.resolved == Some(false)).count()
}

/// A definition that some reference sits in, with the references to that definition.
pub struct Callers {
    pub def: Hit,
    pub refs: Vec<Hit>,
    /// For a function nested in another function, that function's lines: the only place
    /// it can be called by its bare name.
    pub outer: Option<(usize, usize)>,
}

/// One more hop up the call graph: for each named definition that one of `refs` sits in
/// (the innermost function, method or type around it), the references to that definition.
/// Only the first `max` definitions get their references looked up; the second value is how
/// many definitions there are in all.
pub fn callers_of(idx: &Index, refs: &[Hit], max: usize) -> (Vec<Callers>, usize) {
    let mut seen = HashSet::new();
    let mut defs = Vec::new();
    for r in refs {
        let Some(def) = idx.files.get(&r.path).and_then(|f| {
            f.definitions()
                .filter(|s| s.start_line <= r.line && r.line <= s.end_line)
                .min_by_key(|s| s.end_line - s.start_line)
        }) else {
            continue;
        };
        if seen.insert((r.path.as_str(), def.line, def.col)) {
            defs.push((r.path.as_str(), def));
        }
    }
    let total = defs.len();
    let resolver = Resolver::new(idx);
    let out = defs
        .into_iter()
        .take(max)
        .map(|(path, def)| {
            let target = Resolver::target_of(&def);
            // A function nested in another function (a JS closure, a Python inner def) can
            // only be called by its bare name inside that function; bare calls elsewhere are
            // to other functions with the same name. Qualified references are left to the
            // resolver.
            let outer = idx.files.get(path).and_then(|f| {
                f.definitions()
                    .filter(|o| !is_type_kind(o.kind))
                    .filter(|o| o.start_line <= def.start_line && def.end_line <= o.end_line)
                    .filter(|o| (o.line, o.col) != (def.line, def.col))
                    .max_by_key(|o| o.end_line - o.start_line)
                    .map(|o| (o.start_line, o.end_line))
            });
            let refs = idx
                .named(def.name)
                .filter(|(_, s)| s.role == Role::Ref)
                .filter(|(p, s)| resolver.may_target(p, s, target))
                // Not recursion or other mentions inside the definition itself.
                .filter(|(p, s)| {
                    !(*p == path && def.start_line <= s.line && s.line <= def.end_line)
                })
                .filter(|(p, s)| match outer {
                    Some((from, to)) if s.qualifier.is_none() => {
                        *p == path && from <= s.line && s.line <= to
                    }
                    _ => true,
                })
                .map(|(p, s)| Hit::new(p, &s))
                .collect();
            Callers {
                def: Hit::new(path, &def),
                refs,
                outer,
            }
        })
        .collect();
    (out, total)
}

/// Definitions in `file`, which may be absolute or relative to the current directory.
pub fn outline(idx: &Index, root: &Path, file: &Path) -> Result<Vec<Hit>> {
    let abs = if file.is_absolute() {
        file.to_path_buf()
    } else {
        std::path::absolute(file)?
    };
    // Accept paths relative to the root too (what an MCP client will usually send).
    let key = index::rel_key(root, &abs)
        .filter(|k| idx.files.contains_key(k))
        .or_else(|| {
            let k = index::rel_key(root, &root.join(file))?;
            idx.files.contains_key(&k).then_some(k)
        })
        .with_context(|| {
            format!(
                "{} is not indexed (missing, ignored, over {} KiB, or not a supported \
                 language); read it directly instead",
                file.display(),
                index::MAX_FILE_BYTES / 1024
            )
        })?;
    Ok(idx.files[&key]
        .symbols()
        .filter(|s| s.role == Role::Def)
        .map(|s| Hit::new(&key, &s))
        .collect())
}

pub fn format_hits(hits: &[Hit]) -> String {
    let mut out = String::new();
    for h in hits {
        let _ = write!(
            out,
            "{}:{}:{}  {}{}  {}",
            h.path,
            h.line,
            h.col,
            h.kind,
            if h.resolved == Some(false) { "?" } else { "" },
            qualified(h.container.as_deref(), &h.name)
        );
        if let Some(w) = &h.within {
            let _ = write!(out, "  in {w}");
        }
        if let Some(c) = &h.code {
            let _ = write!(out, "  | {c}");
        }
        out.push('\n');
    }
    out
}

/// References grouped by file: the path once, then `line:col kind [name] [in X] | code`.
/// The name is shown only when it differs from the queried one (a `Type.name` container).
/// `brief`: one row per file with only the line numbers (`?` marks unresolved ones).
pub fn format_refs(hits: &[Hit], query: &str, brief: bool) -> String {
    let base = query.rsplit(['.', ':']).next().unwrap_or(query);
    let mut out = String::new();
    let mut i = 0;
    while i < hits.len() {
        let path = &hits[i].path;
        let n = hits[i..].iter().take_while(|h| &h.path == path).count();
        let group = &hits[i..i + n];
        i += n;
        let def = group[0]
            .def
            .as_deref()
            .filter(|d| group.iter().all(|h| h.def.as_deref() == Some(d)));
        let tag = def.map(|d| format!(" [def {d}]")).unwrap_or_default();
        if brief {
            let _ = write!(out, "{path} ({n}){tag}:");
            for h in group {
                let mark = if h.resolved == Some(false) { "?" } else { "" };
                let _ = write!(out, " {}{mark}", h.line);
            }
            out.push('\n');
            continue;
        }
        let _ = writeln!(out, "{path}{tag}");
        for h in group {
            let _ = write!(
                out,
                "  {}:{} {}{}",
                h.line,
                h.col,
                h.kind,
                if h.resolved == Some(false) { "?" } else { "" }
            );
            let name = qualified(h.container.as_deref(), &h.name);
            if name != base {
                let _ = write!(out, " {name}");
            }
            if let Some(w) = &h.within {
                let _ = write!(out, " in {w}");
            }
            if let (None, Some(d)) = (def, &h.def) {
                let _ = write!(out, " [def {d}]");
            }
            if let Some(c) = &h.code {
                let _ = write!(out, " | {c}");
            }
            out.push('\n');
        }
    }
    out
}

pub fn qualified(container: Option<&str>, name: &str) -> String {
    match container {
        Some(c) => format!("{c}.{name}"),
        None => name.to_string(),
    }
}

pub fn format_impact(report: &[Impacted], rev: &str) -> String {
    if report.is_empty() {
        return format!("no indexed definitions changed since {rev}\n");
    }
    /// Files named in a collapsed `?` note before "and K more files".
    const MAX_FILES: usize = 10;
    let mut out = String::new();
    for d in report {
        let _ = writeln!(
            out,
            "{}:{}  {} {}  ({} refs, {} not in diff)",
            d.path,
            d.line,
            d.kind,
            qualified(d.container.as_deref(), &d.name),
            d.refs(),
            d.not_in_diff()
        );
        if let Some(n) = &d.note {
            let _ = writeln!(out, "    note: {n}");
        }
        for c in &d.callers {
            let within = c.within.as_deref().unwrap_or("<top level>");
            let mark = if c.changed { " (changed)" } else { "" };
            let unsure = if c.resolved { "" } else { "?" };
            let _ = writeln!(out, "    {}:{}{unsure}  in {within}{mark}", c.path, c.line);
        }
        if !d.unresolved.is_empty() {
            let mut files: Vec<_> = d.unresolved.iter().collect();
            files.sort_by_key(|u| std::cmp::Reverse(u.lines.len()));
            let total: usize = files.iter().map(|u| u.lines.len()).sum();
            let shown: Vec<String> = files
                .iter()
                .take(MAX_FILES)
                .map(|u| format!("{} ({})", u.path, u.lines.len()))
                .collect();
            let more = files.len().saturating_sub(MAX_FILES);
            let _ = writeln!(
                out,
                "    note: {total} unresolved (?) in {} file{}: {}{}",
                files.len(),
                if files.len() == 1 { "" } else { "s" },
                shown.join(", "),
                if more > 0 {
                    format!(", and {more} more file{}", if more == 1 { "" } else { "s" })
                } else {
                    String::new()
                }
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn namespace_bindings() {
        let t = "const a = require('./a');\nlet b = require(\"./b\").sub;\nimport * as c from './c';\nimport d, { x } from './d';\nimport e = require('./e');\nconst f = g(require('./f'));\nconst { p: h, k } = require('./h');\nconst { m: n } = obj;\n";
        let ns = |q| namespace_spec(t, q);
        let m = |s: &str| Some((s.to_string(), None));
        assert_eq!(ns("a"), m("./a"));
        assert_eq!(ns("b"), None);
        assert_eq!(ns("c"), m("./c"));
        assert_eq!(ns("d"), m("./d"));
        assert_eq!(ns("e"), m("./e"));
        assert_eq!(ns("f"), None);
        assert_eq!(ns("x"), None);
        assert_eq!(ns("h"), Some(("./h".into(), Some("p".into()))));
        assert_eq!(ns("k"), Some(("./h".into(), Some("k".into()))));
        assert_eq!(ns("n"), None);
        assert!(receiver_is("a.run()", 2, "a"));
        assert!(receiver_is("a?.run()", 3, "a"));
        assert!(!receiver_is("o.a.run()", 4, "a"));
        assert!(!receiver_is("ba.run()", 3, "a"));
    }

    #[test]
    fn exported_names() {
        let yes = [
            "export function run() {}",
            "export { a,\n  run }",
            "export default run;",
            "module.exports = {\n  search,\n  run,\n};",
            "exports.run = run;",
            "module.exports.run = () => 1;",
            "window.run = run;",
        ];
        for t in yes {
            assert!(exports_name(t, "run"), "{t}");
        }
        let no = [
            "function run() {}\nmodule.exports = { other };",
            "export function other() {\n  run();\n}",
            "export * from './x';\nfunction run() {}",
        ];
        for t in no {
            assert!(!exports_name(t, "run"), "{t}");
        }
        assert!(is_module("test/a.test.js", "function run() {}"));
        assert!(!is_module("lib/a.js", "function run() {}"));
        assert!(is_module("lib/a.js", "import x from 'y';"));
    }
}
