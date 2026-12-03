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
/// The qualifier of a destructured name (`const { b } = x`): an object of unknown kind.
pub const DESTRUCTURED: &str = "?";

#[derive(Default)]
pub struct Targets<'a> {
    /// Some definition is free (no container, or a type matched by bare name).
    pub free: bool,
    pub types: HashSet<&'a str>,
    /// File stems and directory names of the free definitions: a qualifier naming one
    /// (`util.parse()`, Go `pkg.Do()`) is that module.
    pub homes: HashSet<&'a str>,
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

    /// Record where a free definition lives, for [`Resolver::resolves`].
    pub fn add_home(&mut self, path: &'a str) {
        let (dir, file) = path.rsplit_once('/').unwrap_or(("", path));
        self.homes.insert(file.split('.').next().unwrap_or(file));
        if let Some(d) = dir.rsplit('/').next().filter(|d| !d.is_empty()) {
            self.homes.insert(d);
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.free && self.types.is_empty()
    }
}

/// Languages whose names can refer to each other: a Rust `mod service` says nothing about
/// `c.service.run()` in TypeScript.
fn family(path: &str) -> &str {
    let ext = path.rsplit_once('.').map_or("", |(_, e)| e);
    match ext {
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "mts" | "cts" | "tsx" | "svelte" | "vue" => "js",
        "c" | "cpp" | "cc" | "cxx" | "c++" | "h" | "hpp" | "hh" | "hxx" => "c",
        "pyi" => "py",
        e => e,
    }
}

/// Languages where a bare `name()` inside a class can call an inherited method.
fn bare_calls_inherit(path: &str) -> bool {
    matches!(family(path), "java" | "cs" | "c")
}

pub struct Resolver<'a> {
    idx: &'a Index,
    /// Names of every class/struct/interface/... definition, with the language families
    /// that define them.
    types: HashMap<&'a str, HashSet<&'a str>>,
    /// Names of every module/namespace/package definition, likewise.
    modules: HashMap<&'a str, HashSet<&'a str>>,
    /// (container, name) of every member definition, to tell an inherited method (the
    /// class doesn't define it) from an override.
    members: HashSet<(&'a str, &'a str)>,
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
        let mut types: HashMap<&str, HashSet<&str>> = HashMap::new();
        let mut modules: HashMap<&str, HashSet<&str>> = HashMap::new();
        let mut members = HashSet::new();
        let mut go_private: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (path, f) in &idx.files {
            let go = path.ends_with(".go");
            for s in f.definitions() {
                if let Some(c) = s.container {
                    members.insert((c, s.name));
                }
                if go && is_type_kind(s.kind) && s.name.starts_with(|c: char| c.is_lowercase()) {
                    go_private.entry(s.name).or_default().insert(dir_of(path));
                } else if is_type_kind(s.kind) {
                    types.entry(s.name).or_default().insert(family(path));
                } else if matches!(s.kind, "module" | "namespace" | "package") {
                    modules.entry(s.name).or_default().insert(family(path));
                }
            }
        }
        Resolver {
            idx,
            types,
            modules,
            members,
            go_private,
        }
    }

    /// Whether `q`, used as a qualifier in `path`, names a type visible there.
    fn is_type(&self, path: &str, q: &str) -> bool {
        self.types.get(q).is_some_and(|f| f.contains(family(path)))
            || self
                .go_private
                .get(q)
                .is_some_and(|dirs| path.ends_with(".go") && dirs.contains(dir_of(path)))
    }

    /// Whether `q`, used as a qualifier in `path`, names a module in that language.
    fn is_module(&self, path: &str, q: &str) -> bool {
        self.modules
            .get(q)
            .is_some_and(|f| f.contains(family(path)))
    }

    /// Whether a reference to `name` through `self`/`this` (or, where `bare`, a bare call)
    /// inside type `ctx` may reach a member of another type `ty`: only when `ctx` does not
    /// define `name` itself, so it must be inherited, perhaps from `ty`.
    fn inherits(&self, ctx: Option<&str>, name: &str) -> bool {
        ctx.is_some_and(|c| !self.members.contains(&(c, name)))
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
            // `const { b } = x`: `x` may be an instance or a module (`require(...)`).
            _ if q == Some(DESTRUCTURED) => true,
            Some(ty) => match q {
                Some(q) if q == ty => true,
                Some(q) if SELF_WORDS.contains(&q) => {
                    let ctx = self.context_type(path, r.line);
                    ctx == Some(ty) || self.inherits(ctx, r.name)
                }
                Some(q) if SUPER_WORDS.contains(&q) => true,
                // `a().b()`, `x[0].b()`: unknown receiver type.
                Some("") => true,
                // `Child.b()` where `Child` doesn't define `b`: maybe inherited from `ty`.
                Some(q) if self.is_type(path, q) => self.inherits(Some(q), r.name),
                // `ns::b()`: a different module.
                Some(q) if self.is_module(path, q) => false,
                // `var.b()`: a variable of unknown type.
                Some(_) => true,
                // Bare `b()`: only a method call when inside the same type, or (Java, C#,
                // C++) a subclass that inherits it.
                None => {
                    let ctx = self.context_type(path, r.line);
                    ctx == Some(ty) || (bare_calls_inherit(path) && self.inherits(ctx, r.name))
                }
            },
            None => match q {
                None => true,
                // Rust `super::b()` is a path to the parent module.
                Some("super") if family(path) == "rs" => true,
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
            Some(DESTRUCTURED) => true,
            // Before receiver words: a type may itself be named `Me` or `cls`.
            Some(q) if targets.types.contains(q) => true,
            Some(q) if SELF_WORDS.contains(&q) => {
                let ctx = self.context_type(path, r.line);
                ctx.is_some_and(|c| targets.types.contains(c))
                    || (any_type && self.inherits(ctx, r.name))
            }
            Some(q) if SUPER_WORDS.contains(&q) => {
                any_type || (targets.free && q == "super" && family(path) == "rs")
            }
            Some("") => any_type,
            Some(q) => {
                let known = self.is_type(path, q);
                (any_type
                    && if known {
                        self.inherits(Some(q), r.name)
                    } else {
                        !self.is_module(path, q)
                    })
                    || (targets.free && !known)
            }
            None => {
                targets.free || {
                    let ctx = self.context_type(path, r.line);
                    any_type
                        && (ctx.is_some_and(|c| targets.types.contains(c))
                            || (bare_calls_inherit(path) && self.inherits(ctx, r.name)))
                }
            }
        }
    }

    /// Whether a reference that [`Self::may_target_any`] keeps is known to reach one of
    /// `targets`, rather than kept because its receiver's type is unknown.
    pub fn resolves(&self, path: &str, r: &Sym<'a>, targets: &Targets) -> bool {
        match r.qualifier {
            Some(q) if targets.types.contains(q) => true,
            Some(q) if SELF_WORDS.contains(&q) => self
                .context_type(path, r.line)
                .is_some_and(|c| targets.types.contains(c)),
            Some(q) if SUPER_WORDS.contains(&q) => false,
            Some("" | DESTRUCTURED) => false,
            Some(q) => targets.free && targets.homes.contains(q),
            None => {
                targets.free
                    || self
                        .context_type(path, r.line)
                        .is_some_and(|c| targets.types.contains(c))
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

    /// vscode: `this.rebind()` in a subclass of the class defining `rebind`, and
    /// `c.service.isAttached()` in TypeScript while the Rust CLI has a `mod service`.
    #[test]
    fn inherited_calls_and_other_languages_modules() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("a.ts"),
            "class Base {\n  rebind() {}\n  run() {}\n}\nclass Sub extends Base {\n  run() {}\n  f() {\n    this.rebind();\n    this.run();\n  }\n}\nclass T { isAttached() {} }\nfunction g(c) { c.service.isAttached(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("m.rs"),
            "mod service;\nfn h() { service::isAttached(); }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("B.java"),
            "class P { void go() {} }\nclass Q extends P { void k() { go(); } }\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("C.java"),
            "class P2 {\n  static void st() {}\n}\nclass Q2 {\n  static void st() {}\n}\nclass M { void a() { Q.st(); } }\nclass M2 { void a() { Q2.st(); } }\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("x.go"), "package x\ntype svc struct{}\n").unwrap();
        std::fs::write(
            dir.path().join("g.ts"),
            "export function top() {}\nsvc.top();\n",
        )
        .unwrap();
        std::fs::write(
            dir.path().join("r.rs"),
            "fn top() {}\nmod child {\n    fn f() {\n        super::top();\n    }\n}\n",
        )
        .unwrap();
        let (idx, _) = Index::build(dir.path(), None).unwrap();
        let r = Resolver::new(&idx);
        let kept = |name: &str, target: &str| {
            let mut t = Targets::default();
            t.add(Some(target));
            idx.named(name)
                .filter(|(_, s)| s.role == crate::index::Role::Ref)
                .map(|(p, s)| {
                    let one = r.may_target(p, &s, Some(target));
                    assert_eq!(one, r.may_target_any(p, &s, &t), "{p}:{}", s.line);
                    (p.to_string(), s.line, one)
                })
                .collect::<Vec<_>>()
        };
        // Inherited: kept. Overridden in Sub (`this.run()` is Sub's own run): dropped.
        assert_eq!(kept("rebind", "Base"), [("a.ts".to_string(), 8, true)]);
        assert_eq!(kept("run", "Base"), [("a.ts".to_string(), 9, false)]);
        // The Rust module doesn't hide the TypeScript call; it still marks the Rust one.
        assert_eq!(
            kept("isAttached", "T"),
            [
                ("a.ts".to_string(), 13, true),
                ("m.rs".to_string(), 2, false)
            ]
        );
        // Java: a bare call in a subclass reaches the inherited method.
        assert_eq!(kept("go", "P"), [("B.java".to_string(), 2, true)]);
        // Codex review: `Q.st()` may reach `P2.st` (Q doesn't define `st`); `Q2.st()` can't.
        assert_eq!(
            kept("st", "P2"),
            [
                ("C.java".to_string(), 7, true),
                ("C.java".to_string(), 8, false)
            ]
        );
        // Codex review: a Go file's private `type svc` says nothing about TypeScript's
        // `svc.top()`, and Rust's `super::top()` is the free function.
        let free = |name: &str| {
            let mut t = Targets::default();
            t.add(None);
            idx.named(name)
                .filter(|(_, s)| s.role == crate::index::Role::Ref)
                .map(|(p, s)| {
                    let one = r.may_target(p, &s, None);
                    assert_eq!(one, r.may_target_any(p, &s, &t), "{p}:{}", s.line);
                    (p.to_string(), one)
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            free("top"),
            [("g.ts".to_string(), true), ("r.rs".to_string(), true)]
        );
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
