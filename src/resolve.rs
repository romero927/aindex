//! Narrowing name matches using containers and qualifiers.
//!
//! aindex has no type checker, so it cannot resolve `x.build()` exactly. What it can do is
//! rule out references that clearly point elsewhere: `lang::build()` is not a call to
//! `Index::build`, and `self.build()` inside `impl Wrap` is not either. References it cannot
//! decide (`x.build()` on a local variable) are kept.

use std::collections::{HashMap, HashSet};

use crate::index::{Index, Sym, is_type_kind};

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

/// The containers a set of definitions live in, for [`Resolver::may_target_any`].
#[derive(Default)]
pub struct Targets<'a> {
    /// Some definition is free (no container, or a type matched by bare name).
    pub free: bool,
    pub types: HashSet<&'a str>,
}

impl<'a> Targets<'a> {
    pub fn add(&mut self, t: Option<&'a str>) {
        match t {
            Some(t) => {
                self.types.insert(t);
            }
            None => self.free = true,
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.free && self.types.is_empty()
    }
}

pub struct Resolver<'a> {
    idx: &'a Index,
    /// Names of every class/struct/interface/... definition.
    types: HashSet<&'a str>,
    /// Names of every module/namespace/package definition.
    modules: HashSet<&'a str>,
    /// Unexported Go types (`type validation struct`), by the directories (packages) that
    /// define them. They are invisible elsewhere, where the same word is usually a package
    /// name: `validation.ValidatePodSpec()`.
    go_private: HashMap<&'a str, HashSet<&'a str>>,
}

/// The directory part of an index path, which for Go is the package.
fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(d, _)| d)
}

impl<'a> Resolver<'a> {
    pub fn new(idx: &'a Index) -> Self {
        let mut types = HashSet::new();
        let mut modules = HashSet::new();
        let mut go_private: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (path, f) in &idx.files {
            let go = path.ends_with(".go");
            for s in f.definitions() {
                if go && is_type_kind(s.kind) && s.name.starts_with(|c: char| c.is_lowercase()) {
                    go_private.entry(s.name).or_default().insert(dir_of(path));
                } else if is_type_kind(s.kind) {
                    types.insert(s.name);
                } else if matches!(s.kind, "module" | "namespace" | "package") {
                    modules.insert(s.name);
                }
            }
        }
        Resolver {
            idx,
            types,
            modules,
            go_private,
        }
    }

    /// Whether `q`, used as a qualifier in `path`, names a type visible there.
    fn is_type(&self, path: &str, q: &str) -> bool {
        self.types.contains(q)
            || self
                .go_private
                .get(q)
                .is_some_and(|dirs| !path.ends_with(".go") || dirs.contains(dir_of(path)))
    }

    /// The type that code at `line` of `path` belongs to, if any.
    pub fn context_type(&self, path: &str, line: usize) -> Option<&'a str> {
        let file = self.idx.files.get(path)?;
        file.definitions()
            .filter(|s| s.start_line <= line && line <= s.end_line)
            .filter_map(|s| {
                let ty = if is_type_kind(s.kind) {
                    Some(s.name)
                } else {
                    s.container
                };
                ty.map(|t| (s.end_line - s.start_line, t))
            })
            .min_by_key(|(size, _)| *size)
            .map(|(_, t)| t)
    }

    /// Could reference `r` in `path` refer to a definition whose container is `target`
    /// (`None` for free functions, top-level variables and types)?
    pub fn may_target(&self, path: &str, r: &Sym<'a>, target: Option<&str>) -> bool {
        let q = r.qualifier;
        match target {
            Some(ty) => match q {
                Some(q) if q == ty => true,
                Some(q) if SELF_WORDS.contains(&q) => self.context_type(path, r.line) == Some(ty),
                Some(q) if SUPER_WORDS.contains(&q) => true,
                // `a().b()`, `x[0].b()`: unknown receiver type.
                Some("") => true,
                // `Other::b()` / `ns::b()`: a different type or module.
                Some(q) if self.is_type(path, q) || self.modules.contains(q) => false,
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
                Some(q) => !self.is_type(path, q),
            },
        }
    }

    /// `targets.iter().any(|t| self.may_target(path, r, *t))`, in constant time however many
    /// targets there are (a name like `dispose` can have thousands of containers).
    pub fn may_target_any(&self, path: &str, r: &Sym<'a>, targets: &Targets) -> bool {
        let any_type = !targets.types.is_empty();
        match r.qualifier {
            // Before receiver words: a type may itself be named `Me` or `cls`.
            Some(q) if targets.types.contains(q) => true,
            Some(q) if SELF_WORDS.contains(&q) => self
                .context_type(path, r.line)
                .is_some_and(|c| targets.types.contains(c)),
            Some(q) if SUPER_WORDS.contains(&q) => any_type,
            Some("") => any_type,
            Some(q) => {
                let known = self.is_type(path, q);
                (any_type && !known && !self.modules.contains(q)) || (targets.free && !known)
            }
            None => {
                targets.free
                    || (any_type
                        && self
                            .context_type(path, r.line)
                            .is_some_and(|c| targets.types.contains(c)))
            }
        }
    }

    /// The container to match references of `def` against: types are matched as free names
    /// (they are used bare, imported, etc.); members by their container.
    pub fn target_of<'s>(def: &Sym<'s>) -> Option<&'s str> {
        if is_type_kind(def.kind) {
            None
        } else {
            def.container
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

    /// `may_target_any` is an optimization of checking each target in turn.
    /// kubernetes: `type validation struct` in one package hid every
    /// `validation.ValidatePodSpec()` call made through the `validation` package elsewhere.
    #[test]
    fn go_package_qualifier_is_not_an_unexported_type_elsewhere() {
        let dir = tempfile::tempdir().unwrap();
        for d in ["validation", "celtest", "api"] {
            std::fs::create_dir(dir.path().join(d)).unwrap();
        }
        std::fs::write(
            dir.path().join("validation/v.go"),
            "package validation\nfunc ValidatePodSpec() {}\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("celtest/e.go"),
            "package celtest\ntype validation struct{}\nfunc (validation) ValidatePodSpec() {}\nfunc f() { validation.ValidatePodSpec(validation{}) }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("api/t.go"),
            "package api\nfunc t() { validation.ValidatePodSpec() }\n",
        )
        .unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let r = Resolver::new(&idx);
        let at = |p: &str| {
            idx.named("ValidatePodSpec")
                .filter(|(f, s)| *f == p && s.role == crate::index::Role::Ref)
                .map(|(f, s)| {
                    (
                        r.may_target(f, &s, None),
                        r.may_target(f, &s, Some("validation")),
                    )
                })
                .collect::<Vec<_>>()
        };
        // Elsewhere it is the package: the free function, not the private type's method.
        assert_eq!(at("api/t.go"), [(true, true)]);
        // In the type's own package it is the type.
        assert_eq!(at("celtest/e.go"), [(false, true)]);
    }

    #[test]
    fn may_target_any_matches_each_target() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.rs"),
            "mod m { pub fn run() {} }\nstruct Me;\nimpl Me { fn run() {} }\nfn me() { Me::run(); }\nstruct A;\nstruct B;\nimpl A {\n    fn run(&self) {\n        self.run();\n        Self::run();\n        run();\n        m::run();\n        B::run();\n        x.run();\n        f().run();\n        super::run();\n    }\n}\nimpl B {\n    fn run() { run(); A::run(); }\n}\nfn run() {}\nfn main() { run(); A::run(); m::run(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("b.py"),
            "class C:\n    def run(self):\n        self.run()\n        super().run()\n\ndef run():\n    run()\n    C.run()\n",
        )
        .unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let r = Resolver::new(&idx);
        let refs: Vec<_> = idx
            .named("run")
            .filter(|(_, s)| s.role == crate::index::Role::Ref)
            .collect();
        assert!(refs.len() > 12);
        let choices: [&[Option<&str>]; 8] = [
            &[None],
            &[Some("A")],
            &[Some("B")],
            &[Some("C")],
            &[None, Some("A")],
            &[Some("A"), Some("B"), Some("C")],
            &[None, Some("m"), Some("Z")],
            // Codex review: a type named like a receiver word.
            &[Some("Me")],
        ];
        for list in choices {
            let mut t = Targets::default();
            list.iter().for_each(|x| t.add(*x));
            for (p, s) in &refs {
                let slow = list.iter().any(|x| r.may_target(p, s, *x));
                assert_eq!(
                    r.may_target_any(p, s, &t),
                    slow,
                    "{list:?} {p}:{} {:?}",
                    s.line,
                    s.qualifier
                );
            }
        }
    }
}
