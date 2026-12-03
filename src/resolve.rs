//! Narrowing name matches using containers and qualifiers.
//!
//! symdex has no type checker, so it cannot resolve `x.build()` exactly. What it can do is
//! rule out references that clearly point elsewhere: `lang::build()` is not a call to
//! `Index::build`, and `self.build()` inside `impl Wrap` is not either. References it cannot
//! decide (`x.build()` on a local variable) are kept.

use std::collections::HashSet;

use crate::index::{Index, Role, Symbol, is_type_kind};

/// Receivers that mean "the enclosing type".
const SELF_WORDS: &[&str] = &["self", "this", "Self", "cls", "me", "Me"];
/// Receivers that mean "some ancestor of the enclosing type": we can't tell which.
const SUPER_WORDS: &[&str] = &["super", "base", "parent", "MyBase"];

/// Split `Type.method`, `Type::method` or `Type#method` into `(Some("Type"), "method")`.
pub fn split_qualified(name: &str) -> (Option<&str>, &str) {
    for sep in ["::", "#", "."] {
        if let Some((q, n)) = name.rsplit_once(sep)
            && !q.is_empty()
            && !n.is_empty()
        {
            let q = q.rsplit(['.', ':']).next().unwrap_or(q);
            return (Some(q), n);
        }
    }
    (None, name)
}

pub struct Resolver<'a> {
    idx: &'a Index,
    /// Names of every class/struct/interface/... definition.
    types: HashSet<&'a str>,
    /// Names of every module/namespace/package definition.
    modules: HashSet<&'a str>,
}

impl<'a> Resolver<'a> {
    pub fn new(idx: &'a Index) -> Self {
        let mut types = HashSet::new();
        let mut modules = HashSet::new();
        for (_, s) in idx.symbols().filter(|(_, s)| s.role == Role::Def) {
            if is_type_kind(&s.kind) {
                types.insert(s.name.as_str());
            } else if s.kind == "module" || s.kind == "namespace" || s.kind == "package" {
                modules.insert(s.name.as_str());
            }
        }
        Resolver {
            idx,
            types,
            modules,
        }
    }

    /// The type that code at `line` of `path` belongs to, if any.
    pub fn context_type(&self, path: &str, line: usize) -> Option<&'a str> {
        let file = self.idx.files.get(path)?;
        file.symbols
            .iter()
            .filter(|s| s.role == Role::Def && s.start_line <= line && line <= s.end_line)
            .filter_map(|s| {
                let ty = if is_type_kind(&s.kind) {
                    Some(s.name.as_str())
                } else {
                    s.container.as_deref()
                };
                ty.map(|t| (s.end_line - s.start_line, t))
            })
            .min_by_key(|(size, _)| *size)
            .map(|(_, t)| t)
    }

    /// Could reference `r` in `path` refer to a definition whose container is `target`
    /// (`None` for free functions, top-level variables and types)?
    pub fn may_target(&self, path: &str, r: &Symbol, target: Option<&str>) -> bool {
        let q = r.qualifier.as_deref();
        match target {
            Some(ty) => match q {
                Some(q) if q == ty => true,
                Some(q) if SELF_WORDS.contains(&q) => self.context_type(path, r.line) == Some(ty),
                Some(q) if SUPER_WORDS.contains(&q) => true,
                // `a().b()`, `x[0].b()`: unknown receiver type.
                Some("") => true,
                // `Other::b()` / `ns::b()`: a different type or module.
                Some(q) if self.types.contains(q) || self.modules.contains(q) => false,
                // `var.b()`: a variable of unknown type.
                Some(_) => true,
                // Bare `b()`: only a method call when inside the same type (Java, C#, C++).
                None => self.context_type(path, r.line) == Some(ty),
            },
            None => match q {
                None => true,
                Some(q) if SELF_WORDS.contains(&q) || SUPER_WORDS.contains(&q) => false,
                Some("") => false,
                // `SomeType::f()` is an associated function, not our free function.
                Some(q) => !self.types.contains(q),
            },
        }
    }

    /// The container to match references of `def` against: types are matched as free names
    /// (they are used bare, imported, etc.); members by their container.
    pub fn target_of(def: &Symbol) -> Option<&str> {
        if is_type_kind(&def.kind) {
            None
        } else {
            def.container.as_deref()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_qualified_names() {
        assert_eq!(split_qualified("Index::build"), (Some("Index"), "build"));
        assert_eq!(split_qualified("Index.build"), (Some("Index"), "build"));
        assert_eq!(
            split_qualified("crate::index::Index::build"),
            (Some("Index"), "build")
        );
        assert_eq!(split_qualified("build"), (None, "build"));
        assert_eq!(split_qualified("::build"), (None, "::build"));
    }
}
