//! Receiver types from simple bindings in the same file (issue #2).
//!
//! `const service = new GradeService(); service.update()` is a call to `GradeService.update`,
//! not to some other type's `update`. aindex has no type checker, so it reads a few plain
//! binding forms off the source text and, where a variable has exactly one type in scope,
//! rewrites the qualifier of references through it to that type:
//!
//! - `x = new T(...)` (JS/TS, Java, C#), `x = T(...)` (Python), `x := T{...}` / `&T{` (Go),
//!   `let x = T::new()` / `T { .. }` (Rust)
//! - annotations `x: T` (TypeScript, Python, Rust), declarations `T x;` / `T x = ...` (Java,
//!   C#) and Go parameters `x *T`
//!
//! A binding inside a function applies there; one through `this.x`/`self.x`, a TypeScript
//! parameter property (`private x: T`) or a field in a class body applies in that class.
//! A name bound to two types in scope, or (in JS, Python and Rust) assigned anything else, is
//! left alone, so its references stay "unknown receiver".

use std::collections::{HashMap, HashSet};

use crate::index::{Role, Symbol, is_type_kind};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Js,
    Py,
    Rs,
    Go,
    JavaLike,
    Other,
}

fn family(lang: &str) -> Family {
    match lang {
        "javascript" | "typescript" | "tsx" | "svelte" | "vue" => Family::Js,
        "python" => Family::Py,
        "rust" => Family::Rs,
        "go" => Family::Go,
        "java" | "csharp" => Family::JavaLike,
        _ => Family::Other,
    }
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

const KEYWORDS: &[&str] = &[
    "return",
    "new",
    "var",
    "let",
    "const",
    "if",
    "else",
    "for",
    "while",
    "in",
    "of",
    "case",
    "throw",
    "yield",
    "await",
    "typeof",
    "instanceof",
    "import",
    "export",
    "from",
    "as",
    "is",
    "not",
    "and",
    "or",
    "def",
    "class",
    "func",
    "fn",
    "pub",
    "mut",
    "ref",
    "static",
    "final",
    "public",
    "private",
    "protected",
    "readonly",
    "this",
    "self",
    "super",
    "package",
    "go",
    "defer",
    "type",
    "struct",
    "interface",
    "enum",
    "namespace",
    "using",
    "out",
    "params",
];

/// One binding of a name to a type, found on a line.
struct Binding {
    name: String,
    ty: String,
    line: usize,
    /// Through `this.`/`self.` or a TypeScript parameter property: scoped to the class.
    field: bool,
    /// A declared type (`x: T`, `T x`), which later assignments don't change.
    declared: bool,
}

/// Scans one line at a time with a byte cursor.
struct Line<'a> {
    s: &'a [u8],
}

impl<'a> Line<'a> {
    fn ws(&self, mut i: usize) -> usize {
        while i < self.s.len() && (self.s[i] == b' ' || self.s[i] == b'\t') {
            i += 1;
        }
        i
    }

    /// The identifier starting at `i`, and the index after it.
    fn ident(&self, i: usize) -> Option<(&'a str, usize)> {
        if i >= self.s.len() || !is_ident_start(self.s[i]) {
            return None;
        }
        let mut j = i;
        while j < self.s.len() && is_ident(self.s[j]) {
            j += 1;
        }
        Some((std::str::from_utf8(&self.s[i..j]).ok()?, j))
    }

    /// `a.b.C` / `a::b::C` from `i`: the last segment and the index after it.
    fn path(&self, i: usize) -> Option<(&'a str, usize)> {
        let (mut last, mut j) = self.ident(i)?;
        loop {
            let sep = if self.s[j..].starts_with(b"::") {
                2
            } else if self.s[j..].starts_with(b".") {
                1
            } else {
                break;
            };
            match self.ident(j + sep) {
                Some((seg, k)) => {
                    // Rust `T::new`: stop before the function so `T` is the type.
                    if sep == 2 && seg.starts_with(|c: char| c.is_lowercase()) {
                        break;
                    }
                    (last, j) = (seg, k);
                }
                None => break,
            }
        }
        Some((last, j))
    }

    /// Whether the expression at `i` (a `(`/`{` opening a call or literal, or the end of
    /// `new T`) ends the statement: no `.method()` chained after it. An opening bracket
    /// that closes on a later line counts as ending it.
    fn ends_at(&self, i: usize) -> bool {
        let mut i = i;
        if matches!(self.s.get(i), Some(b'(' | b'{')) {
            let mut depth = 0i32;
            let close = self.s[i..].iter().position(|b| {
                match b {
                    b'(' | b'{' | b'[' => depth += 1,
                    b')' | b'}' | b']' => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            match close {
                Some(k) => i += k + 1,
                None => return true,
            }
        }
        let i = self.ws(i);
        matches!(
            self.s.get(i),
            None | Some(b';' | b',' | b')' | b'}' | b'?' | b'\r')
        )
    }

    /// Skip a balanced `<...>` at `i`, if there is one.
    fn generics(&self, i: usize) -> usize {
        if self.s.get(i) != Some(&b'<') {
            return i;
        }
        let mut depth = 0;
        for (k, b) in self.s[i..].iter().enumerate() {
            match b {
                b'<' => depth += 1,
                b'>' => {
                    depth -= 1;
                    if depth == 0 {
                        return i + k + 1;
                    }
                }
                b'(' | b')' | b';' | b'=' => return i,
                _ => {}
            }
        }
        i
    }

    /// The name assigned at `eq` (the index of `=` or `:=`), with whether it went through
    /// `this.`/`self.`. None when the `=` is part of `==`, `=>`, `+=` etc.
    fn target_before(&self, eq: usize) -> Option<(&'a str, bool)> {
        let prev = eq.checked_sub(1).map(|i| self.s[i]);
        if matches!(
            prev,
            Some(
                b'=' | b'!'
                    | b'<'
                    | b'>'
                    | b'+'
                    | b'-'
                    | b'*'
                    | b'/'
                    | b'%'
                    | b'&'
                    | b'|'
                    | b'^'
                    | b'?'
            )
        ) {
            return None;
        }
        let mut i = eq;
        while i > 0 && (self.s[i - 1] == b' ' || self.s[i - 1] == b'\t') {
            i -= 1;
        }
        // Skip a type annotation: `x: T = ...` binds `x`.
        let end = i;
        let mut start = end;
        while start > 0 && is_ident(self.s[start - 1]) {
            start -= 1;
        }
        if start == end || !is_ident_start(self.s[start]) {
            return None;
        }
        let name = std::str::from_utf8(&self.s[start..end]).ok()?;
        let field = start >= 5
            && (self.s[..start].ends_with(b"this.") || self.s[..start].ends_with(b"self."));
        if !field && start > 0 && self.s[start - 1] == b'.' {
            return None; // `a.b = ...`: some other object's property
        }
        Some((name, field))
    }
}

/// Names a line binds without a type: arrow and lambda parameters, closure parameters,
/// loop variables, `var x` (C#/Java) and untyped function parameters.
fn unknown_params(fam: Family, s: &[u8]) -> Vec<&str> {
    let mut out = Vec::new();
    let text = std::str::from_utf8(s).unwrap_or("");
    fn idents(part: &str) -> Option<&str> {
        let p = part
            .trim()
            .trim_start_matches("...")
            .trim_start_matches(['*', '&']);
        let p = p.strip_prefix("mut ").unwrap_or(p);
        let end = p
            .find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
            .unwrap_or(p.len());
        let rest = p[end..].trim_start();
        // Typed (`x: T`) or a pattern: leave it to the other scanners.
        (end > 0 && !rest.starts_with(':') && !rest.starts_with('{')).then(|| &p[..end])
    }
    fn list<'a>(out: &mut Vec<&'a str>, inner: &'a str) {
        for part in inner.split(',') {
            let part = part.split('=').next().unwrap_or("");
            if let Some(n) = idents(part) {
                out.push(n);
            }
        }
    }
    // `(a, b) =>`, `a =>` (JS); `|a, b|` (Rust); `lambda a, b:` (Python).
    if fam == Family::Js || fam == Family::JavaLike {
        for (at, _) in text.match_indices("=>") {
            let head = text[..at].trim_end();
            if let Some(h) = head.strip_suffix(')') {
                if let Some(o) = h.rfind('(') {
                    list(&mut out, &h[o + 1..]);
                }
            } else {
                let start = head
                    .rfind(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
                    .map_or(0, |i| i + 1);
                list(&mut out, &head[start..]);
            }
        }
    }
    if fam == Family::Js {
        // `function f(a, b)` and methods `m(a, b) {`: untyped parameters.
        if let Some(o) = text
            .find("function")
            .and_then(|f| text[f..].find('(').map(|o| f + o))
            && let Some(c) = text[o..].find(')')
        {
            list(&mut out, &text[o + 1..o + c]);
        }
    }
    if fam == Family::Py {
        for (at, _) in text.match_indices("lambda ") {
            if let Some(c) = text[at..].find(':') {
                list(&mut out, &text[at + 7..at + c]);
            }
        }
        let t = text.trim_start();
        if let Some(d) = t
            .strip_prefix("def ")
            .or_else(|| t.strip_prefix("async def "))
            && let (Some(o), Some(c)) = (d.find('('), d.rfind(')'))
        {
            list(&mut out, &d[o + 1..c.max(o + 1)]);
        }
    }
    if fam == Family::Rs {
        let b = text.as_bytes();
        let mut i = 0;
        while let Some(o) = text[i..].find('|').map(|o| i + o) {
            let Some(c) = text[o + 1..].find('|').map(|c| o + 1 + c) else {
                break;
            };
            // `a || b` is not a closure.
            if c > o + 1 && b.get(o.wrapping_sub(1)) != Some(&b'|') {
                list(&mut out, &text[o + 1..c]);
            }
            i = c + 1;
        }
    }
    // `for x in` (Python, Rust), `for (const x of` (JS), `foreach (var x in` (C#).
    for kw in ["for ", "for (", "foreach ("] {
        for (at, _) in text.match_indices(kw) {
            let rest = text[at + kw.len()..].trim_start();
            let rest = ["const ", "let ", "var ", "final ", "mut "]
                .iter()
                .find_map(|k| rest.strip_prefix(k))
                .unwrap_or(rest);
            let rest = rest.trim_start_matches('(');
            if let Some(n) = idents(rest) {
                let after = rest[n.len()..].trim_start();
                if after.starts_with("in ") || after.starts_with("of ") || after.starts_with(',') {
                    out.push(n);
                }
            }
        }
    }
    if fam == Family::JavaLike {
        for (at, _) in text.match_indices("var ") {
            if (at == 0 || !text.as_bytes()[at - 1].is_ascii_alphanumeric())
                && let Some(n) = idents(&text[at + 4..])
            {
                out.push(n);
            }
        }
    }
    out
}

/// The type an assignment's right-hand side at `i` builds, if it is a plain construction.
fn constructed(fam: Family, l: &Line, i: usize) -> Option<String> {
    let i = l.ws(i);
    if let Some(("new", j)) = l.ident(i) {
        let (ty, e) = l.path(l.ws(j))?;
        let e = l.ws(l.generics(e));
        return l.ends_at(e).then(|| ty.to_string());
    }
    let amp = usize::from(fam == Family::Go && l.s.get(i) == Some(&b'&'));
    let (ty, j) = l.path(i + amp)?;
    let j = l.generics(j);
    let next = &l.s[j..];
    let upper = ty.starts_with(|c: char| c.is_uppercase());
    let ok = match fam {
        Family::Py => upper && next.starts_with(b"("),
        Family::Go => next.starts_with(b"{"),
        Family::Rs => {
            upper
                && (next.starts_with(b" {")
                    || next.starts_with(b"{")
                    || next.starts_with(b"::new(")
                    || next.starts_with(b"::default("))
        }
        _ => false,
    };
    // `A().to_b()`, `A::new().build()`: the chain's result is some other type.
    let open = j + next
        .iter()
        .position(|b| matches!(b, b'(' | b'{'))
        .unwrap_or(0);
    (ok && l.ends_at(open)).then(|| ty.to_string())
}

fn bindings(fam: Family, src: &[u8]) -> (Vec<Binding>, HashSet<String>) {
    let mut out = Vec::new();
    // Names assigned something we can't type: dynamic languages may rebind them.
    let mut untyped = HashSet::new();
    let rebinds = matches!(fam, Family::Js | Family::Py | Family::Rs);
    for (n, s) in src.split(|&b| b == b'\n').enumerate() {
        let line = n + 1;
        let l = Line { s };
        let mut push = |name: &str, ty: &str, field: bool, declared: bool| {
            if !KEYWORDS.contains(&name) && !KEYWORDS.contains(&ty) {
                out.push(Binding {
                    name: name.to_string(),
                    ty: ty.to_string(),
                    line,
                    field,
                    declared,
                });
            }
        };
        // Assignments: `x = new T(`, `x := &T{`, `let x = T::new(`.
        for (eq, _) in s.iter().enumerate().filter(|(_, b)| **b == b'=') {
            if s.get(eq + 1)
                .is_some_and(|b| matches!(b, b'=' | b'>' | b'~'))
            {
                continue;
            }
            let colon = eq > 0 && s[eq - 1] == b':';
            let Some((name, field)) = l.target_before(if colon { eq - 1 } else { eq }) else {
                continue;
            };
            match constructed(fam, &l, eq + 1) {
                Some(ty) => push(name, &ty, field, false),
                None if rebinds => {
                    untyped.insert(name.to_string());
                }
                None => {}
            }
        }
        // Parameters and loop variables of unknown type, which shadow outer bindings.
        for name in unknown_params(fam, s) {
            push(name, "", false, true);
        }
        // Annotations: `x: T` (TS, Python, Rust).
        if matches!(fam, Family::Js | Family::Py | Family::Rs) {
            for (c, _) in s.iter().enumerate().filter(|(_, b)| **b == b':') {
                if s.get(c + 1) == Some(&b':') || (c > 0 && s[c - 1] == b':') {
                    continue;
                }
                let mut start = c;
                while start > 0 && is_ident(s[start - 1]) {
                    start -= 1;
                }
                let Some((name, _)) = l.ident(start).filter(|(_, e)| *e == c) else {
                    continue;
                };
                if start > 0 && s[start - 1] == b'.' {
                    continue;
                }
                let mut t = l.ws(c + 1);
                for prefix in [&b"&"[..], b"mut "] {
                    if s[t..].starts_with(prefix) {
                        t = l.ws(t + prefix.len());
                    }
                }
                let Some((ty, j)) = l.path(t) else { continue };
                let j = l.generics(j);
                let after = s.get(l.ws(j)).copied();
                if !ty.starts_with(|c: char| c.is_uppercase())
                    || !matches!(after, None | Some(b',' | b')' | b'=' | b';' | b'{' | b'|'))
                    || s[j..].starts_with(b"::")
                {
                    continue;
                }
                let before = std::str::from_utf8(&s[..start]).unwrap_or("");
                let modifier = fam == Family::Js
                    && ["private", "public", "protected", "readonly"]
                        .iter()
                        .any(|m| before.trim_end().ends_with(m));
                // `x: A | B` is a union; only Rust closures (`|x: A|`) end in `|`.
                if after == Some(b'|') && fam != Family::Rs {
                    continue;
                }
                // `{x: A}` and `{key: A,}` are object or dict entries, not annotations.
                // Without a parse, a line-start `x: A,` can't be told from one: take it only
                // when it can't be an entry (`x: A;`, `x: A = ...`, a TS modifier).
                let prev = before.trim_end().as_bytes().last().copied();
                let def_line = before.trim_start().starts_with("def ")
                    || before.trim_start().starts_with("async def ");
                let entry = match (fam, prev) {
                    (Family::Rs, _) => false,
                    (_, Some(b'{')) => true,
                    (_, None) => !modifier && !matches!(after, Some(b';' | b'=')),
                    (Family::Py, Some(b'(' | b',')) => !def_line,
                    _ => false,
                };
                if entry {
                    continue;
                }
                push(name, ty, modifier, true);
            }
        }
        // Declarations: `T x;`, `T x = ...`, parameters `T x,` (Java, C#), `x *T` (Go).
        if matches!(fam, Family::JavaLike | Family::Go) {
            let mut i = 0;
            while i < s.len() {
                if !is_ident_start(s[i]) || (i > 0 && (is_ident(s[i - 1]) || s[i - 1] == b'.')) {
                    i += 1;
                    continue;
                }
                let Some((first, j)) = l.ident(i) else {
                    i += 1;
                    continue;
                };
                let found = if fam == Family::JavaLike {
                    let j = l.generics(j);
                    let k = l.ws(j);
                    l.ident(k).filter(|_| k > j).and_then(|(name, e)| {
                        let after = s.get(l.ws(e)).copied();
                        (first.starts_with(|c: char| c.is_uppercase())
                            && name.starts_with(|c: char| c.is_lowercase() || c == '_')
                            && (matches!(after, Some(b';' | b'=' | b',' | b')' | b':'))
                                || s[l.ws(e)..].starts_with(b"in ")))
                        .then(|| (name, first.to_string()))
                    })
                } else {
                    let k = l.ws(j);
                    let star = usize::from(s.get(k) == Some(&b'*'));
                    (k > j)
                        .then(|| l.path(k + star))
                        .flatten()
                        .and_then(|(ty, e)| {
                            let after = s.get(l.ws(e)).copied();
                            (ty.starts_with(|c: char| c.is_uppercase())
                                && matches!(after, Some(b',' | b')')))
                            .then(|| (first, ty.to_string()))
                        })
                };
                if let Some((name, ty)) = found {
                    push(name, &ty, false, true);
                }
                i = j;
            }
        }
    }
    (out, untyped)
}

/// (name, is a field, (first line, last line) of the scope).
type ScopeKey<'a> = (&'a str, bool, (usize, usize));

/// Rewrite the qualifier of references whose receiver is a variable with one known type.
pub fn receivers(lang: &str, src: &[u8], syms: &mut [Symbol]) {
    let fam = family(lang);
    if fam == Family::Other
        || !syms
            .iter()
            .any(|s| s.role == Role::Ref && s.qualifier.is_some())
    {
        return;
    }
    let (found, untyped) = bindings(fam, src);
    if found.is_empty() {
        return;
    }
    // Multi-line definitions, as (start, end, is a type).
    let scopes: Vec<(usize, usize, bool)> = syms
        .iter()
        .filter(|s| s.role == Role::Def && s.end_line > s.start_line)
        .map(|s| (s.start_line, s.end_line, is_type_kind(&s.kind)))
        .collect();
    let innermost = |line: usize, types_only: bool| {
        scopes
            .iter()
            .filter(|(a, b, t)| *a <= line && line <= *b && (*t || !types_only))
            .min_by_key(|(a, b, _)| b - a)
            .map_or((0, usize::MAX), |(a, b, _)| (*a, *b))
    };
    // (name, is a field, scope) -> types bound there.
    let mut by_scope: HashMap<ScopeKey, HashSet<&str>> = HashMap::new();
    for b in &found {
        if !b.declared && untyped.contains(&b.name) {
            continue;
        }
        let scope = innermost(b.line, b.field);
        // A declaration directly in a class body (a Java field, a TS/Python class attribute).
        let field = b.field || scopes.iter().any(|s| (s.0, s.1) == scope && s.2);
        by_scope
            .entry((b.name.as_str(), field, scope))
            .or_default()
            .insert(b.ty.as_str());
    }
    // Java and C# reach fields by bare name too; JS and Python only through `this`/`self`.
    let bare_fields = fam == Family::JavaLike;
    let starts: Vec<usize> = std::iter::once(0)
        .chain(memchr::memchr_iter(b'\n', src).map(|i| i + 1))
        .collect();
    for r in syms.iter_mut().filter(|s| s.role == Role::Ref) {
        let Some(q) = r
            .qualifier
            .as_deref()
            .filter(|q| !q.is_empty() && *q != crate::resolve::DESTRUCTURED)
        else {
            continue;
        };
        // Where the receiver starts: `q` right before the name, past `.`/`?.`/`->`/`::`.
        let Some(&ls) = starts.get(r.line - 1) else {
            continue;
        };
        let at = ls + r.col - 1;
        let Some(qpos) = src[..at.min(src.len())]
            .windows(q.len())
            .rposition(|w| w == q.as_bytes())
        else {
            continue;
        };
        let prefix = &src[..qpos];
        let through_self = prefix.ends_with(b"this.") || prefix.ends_with(b"self.");
        if !through_self && prefix.last().is_some_and(|b| *b == b'.' || *b == b':') {
            continue; // `a.q.run()`: a property of something else
        }
        let ty = by_scope
            .iter()
            .filter(|((name, field, (a, b)), _)| {
                *name == q
                    && *a <= r.line
                    && r.line <= *b
                    && if through_self {
                        *field
                    } else {
                        !*field || bare_fields
                    }
            })
            .min_by_key(|((_, _, (a, b)), _)| b - a)
            .and_then(|(_, tys)| (tys.len() == 1).then(|| *tys.iter().next().unwrap()))
            // "": a parameter or loop variable of unknown type shadows outer bindings.
            .filter(|t| !t.is_empty());
        if let Some(ty) = ty {
            r.qualifier = Some(ty.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::index::Index;
    use crate::query;

    /// (file:line, resolved) of `refs name`.
    fn refs(files: &[(&str, &str)], name: &str) -> Vec<(String, bool)> {
        let dir = tempfile::tempdir().unwrap();
        for (f, src) in files {
            std::fs::write(dir.path().join(f), src).unwrap();
        }
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        query::refs(&idx, name)
            .into_iter()
            .map(|h| (format!("{}:{}", h.path, h.line), h.resolved.unwrap_or(true)))
            .collect()
    }

    fn at(v: &[(&str, bool)]) -> Vec<(String, bool)> {
        v.iter().map(|(a, r)| (a.to_string(), *r)).collect()
    }

    /// Issue #2, as filed: one-line classes, a variable built with `new`, an unknown receiver.
    #[test]
    fn issue_2_receiver_from_new() {
        let files = [
            (
                "fuel.js",
                "class FuelService { static update(x) { return x; } }\n",
            ),
            (
                "grade.js",
                "class GradeService { update(x) { return x; } }\n",
            ),
            (
                "caller.js",
                "const service = new GradeService();\n\nFuelService.update(1);\nservice.update(2);\ndb.update(3);\n",
            ),
        ];
        assert_eq!(
            refs(&files, "FuelService.update"),
            at(&[("caller.js:3", true), ("caller.js:5", false)])
        );
        assert_eq!(
            refs(&files, "GradeService.update"),
            at(&[("caller.js:4", true), ("caller.js:5", false)])
        );
    }

    /// Declared types in each language, and where a binding must not apply.
    #[test]
    fn declared_types_and_scopes() {
        let a = "class A {\n  run() {}\n}\nclass B {\n  run() {}\n}\n";
        let ts = "class S {\n  constructor(private readonly a: A) {}\n  f() {\n    this.a.run();\n  }\n}\n\
                  function g(b: B) {\n  b.run();\n}\n\
                  function h(b) {\n  b.run();\n}\n\
                  let x = new A();\nx = make();\nx.run();\n\
                  const y = new A();\nfunction k() {\n  const y = new B();\n  y.run();\n}\n";
        assert_eq!(
            refs(&[("a.ts", a), ("s.ts", ts)], "A.run"),
            // h's untyped `b`, and `x` rebound to something else, stay unknown.
            at(&[("s.ts:4", true), ("s.ts:11", false), ("s.ts:15", false)])
        );
        let java = "class A {\n  void run() {}\n}\nclass B {\n  void run() {}\n}\n\
                    class M {\n  private final B b;\n  void f(A a) {\n    a.run();\n    b.run();\n  }\n}\n";
        assert_eq!(
            refs(&[("M.java", java)], "A.run"),
            at(&[("M.java:10", true)])
        );
        let py = "class A:\n    def run(self):\n        pass\n\nclass B:\n    def run(self):\n        pass\n\n\
                  def f(a: A, b):\n    b.run()\n    c = B()\n    c.run()\n    a.run()\n";
        assert_eq!(
            refs(&[("a.py", py)], "A.run"),
            at(&[("a.py:10", false), ("a.py:13", true)])
        );
        let go = "package p\ntype A struct{}\nfunc (A) Run() {}\ntype B struct{}\nfunc (B) Run() {}\n\
                  func f(a *A) {\n\tb := &B{}\n\tb.Run()\n\ta.Run()\n}\n";
        assert_eq!(refs(&[("a.go", go)], "A.Run"), at(&[("a.go:9", true)]));
        let rs = "struct A;\nimpl A {\n    fn run(&self) {}\n}\nstruct B;\nimpl B {\n    fn run(&self) {}\n}\n\
                  fn f(a: &A) {\n    let b = B::new();\n    b.run();\n    a.run();\n}\n";
        assert_eq!(refs(&[("a.rs", rs)], "A.run"), at(&[("a.rs:12", true)]));
    }

    /// A wrong type drops a real reference, so each of these must stay unknown (`?`) or
    /// get the right type. Cases from a Codex review.
    #[test]
    fn no_wrong_types() {
        let a = "class A {\n  run() {}\n}\nclass B {\n  run() {}\n}\n";
        let ts = "const x = new A();\nitems.forEach(x => x.run());\n\
                  function g(y: A | B) {\n  y.run();\n}\n\
                  const z = new A().toB();\nz.run();\n\
                  function h(w) {\n  const o = {w: A,};\n  w.run();\n}\n";
        assert_eq!(
            refs(&[("a.ts", a), ("s.ts", ts)], "A.run"),
            at(&[
                ("s.ts:2", false),
                ("s.ts:4", false),
                ("s.ts:7", false),
                ("s.ts:10", false)
            ])
        );
        let py = "class A:\n    def run(self):\n        pass\n\n\
                  x = A().to_b()\nx.run()\ny = A()\nfor y in items:\n    y.run()\n";
        assert_eq!(
            refs(&[("a.py", py)], "A.run"),
            at(&[("a.py:6", false), ("a.py:9", false)])
        );
        // The loop variable is a B, not the field: dropped from A.run, kept for B.run.
        let java = "class A {\n  void run() {}\n}\nclass B {\n  void run() {}\n}\n\
                    class C {\n  A x;\n  void f(B[] items) {\n    for (B x : items) {\n      x.run();\n    }\n  }\n}\n";
        assert_eq!(refs(&[("C.java", java)], "A.run"), at(&[]));
        assert_eq!(
            refs(&[("C.java", java)], "B.run"),
            at(&[("C.java:11", true)])
        );
        let rs = "struct A;\nimpl A {\n    fn new() -> A { A }\n    fn run(&self) {}\n}\n\
                  fn f() {\n    let x = A::new().into_b();\n    x.run();\n    let y = A::new();\n    ys.iter().for_each(|y| y.run());\n}\n";
        assert_eq!(
            refs(&[("a.rs", rs)], "A.run"),
            at(&[("a.rs:8", false), ("a.rs:10", false)])
        );
    }
}

/// Issue #3: React components and plain functions used through JSX, imports, exports and
/// values must not look unused.
#[cfg(test)]
mod jsx_tests {
    use crate::index::Index;
    use crate::query;

    #[test]
    fn jsx_imports_and_values() {
        let dir = tempfile::tempdir().unwrap();
        let files = [
            (
                "lib.js",
                "function helper(x) { return x; }\nclass Widget {}\nmodule.exports = { helper, Widget };\n",
            ),
            (
                "use.js",
                "const { helper, Widget } = require('./lib');\n[1, 2].map(helper);\nconst h = helper;\nhelper(1);\nnew Widget();\n",
            ),
            (
                "Comp.jsx",
                "export const Header = () => <div />;\nexport default Header;\n",
            ),
            (
                "Page.jsx",
                "import Header, { Header as H2 } from './Comp';\nconst onClick = () => {};\nexport const Page = () => <div onClick={onClick}><Header /><H2 /></div>;\n",
            ),
            (
                "Page.tsx",
                "import { Header as H2 } from './Comp';\nexport const P = () => <H2 />;\n",
            ),
            ("t.js", "stub.createSite.resolves(1);\n"),
        ];
        for (f, src) in files {
            std::fs::write(dir.path().join(f), src).unwrap();
        }
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let at = |name: &str| -> Vec<String> {
            query::refs(&idx, name)
                .iter()
                .map(|h| format!("{}:{}:{} {}", h.path, h.line, h.col, h.kind))
                .collect()
        };
        assert_eq!(
            at("Header"),
            [
                "Comp.jsx:2:16 export",
                "Page.jsx:1:8 import",
                "Page.jsx:1:18 import",
                "Page.jsx:3:51 jsx",
                "Page.jsx:3:61 jsx",
                "Page.tsx:1:10 import",
                "Page.tsx:2:25 jsx",
            ]
        );
        assert_eq!(at("onClick"), ["Page.jsx:3:41 value"]);
        assert_eq!(
            at("helper"),
            [
                "lib.js:3:20 value",
                "use.js:1:9 destructure",
                "use.js:2:12 value",
                "use.js:3:11 value",
                "use.js:4:1 call",
            ]
        );
        assert_eq!(
            at("Widget"),
            [
                "lib.js:3:28 value",
                "use.js:1:17 destructure",
                "use.js:5:5 class"
            ]
        );
        assert_eq!(at("createSite"), ["t.js:1:6 value"]);
    }

    /// Issue #4: closing tags, and the object of member-form tags and calls.
    #[test]
    fn jsx_closing_tags_and_objects() {
        let dir = tempfile::tempdir().unwrap();
        let page = "import { Card } from './Card';\nexport const Page = () => (\n  <Card>\n    <Card.Body>\n      text\n    </Card.Body>\n  </Card>\n);\nexport const Empty = () => <Card />;\nCard.Body({});\n";
        std::fs::write(
            dir.path().join("Card.jsx"),
            "export const Card = ({ children }) => <section>{children}</section>;\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Page.jsx"), page).unwrap();
        std::fs::write(dir.path().join("Page.tsx"), page).unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let at = |name: &str, file: &str| -> Vec<String> {
            query::refs(&idx, name)
                .iter()
                .filter(|h| h.path == file)
                .map(|h| format!("{}:{} {}", h.line, h.col, h.kind))
                .collect()
        };
        for f in ["Page.jsx", "Page.tsx"] {
            assert_eq!(
                at("Card", f),
                [
                    "1:10 import",
                    "3:4 jsx",
                    "4:6 jsx",
                    "6:7 jsx-close",
                    "7:5 jsx-close",
                    "9:29 jsx",
                    "10:1 object"
                ],
                "{f}"
            );
            assert_eq!(
                at("Body", f),
                ["4:11 jsx", "6:12 jsx-close", "10:6 call"],
                "{f}"
            );
        }
    }
}
