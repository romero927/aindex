//! Language registry: maps file extensions to a tree-sitter grammar and tags query.
//!
//! To add a language: add its grammar crate to Cargo.toml, then add an entry in `build`.
//! Most grammars ship a usable `TAGS_QUERY`; where one is missing patterns we append our own
//! from `queries/`, and for C/C++ we replace it outright (see `queries/c.scm`).

use std::path::Path;
use std::sync::OnceLock;

use tree_sitter::Language;
use tree_sitter_tags::TagsConfiguration;

pub struct Lang {
    pub name: &'static str,
    pub extensions: &'static [&'static str],
    /// Markup files (Svelte, Vue) whose code lives in `<script>` blocks; parsed as JS/TS.
    pub embedded: bool,
    language: Language,
    query: String,
    /// Compiled on first use: query compilation dominates startup, so a repo only pays for
    /// the languages it actually contains.
    config: OnceLock<TagsConfiguration>,
}

impl Lang {
    pub fn config(&self) -> &TagsConfiguration {
        self.config.get_or_init(|| {
            TagsConfiguration::new(self.language.clone(), &self.query, "")
                .unwrap_or_else(|e| panic!("invalid tags query for {}: {e}", self.name))
        })
    }

    /// Append a query tagging anonymous functions passed to calls as `@definition.callback`,
    /// so references inside `onMount(() => { ... })` can say where they are.
    fn with_scopes(mut self, scopes: &'static str) -> Self {
        self.query.push('\n');
        self.query.push_str(scopes);
        self
    }
}

fn lang(
    name: &'static str,
    extensions: &'static [&'static str],
    language: Language,
    queries: &[&str],
) -> Lang {
    Lang {
        name,
        extensions,
        embedded: false,
        language,
        query: queries.join("\n"),
        config: OnceLock::new(),
    }
}

fn build() -> Vec<Lang> {
    // TypeScript's tags.scm only covers TS-specific syntax; it is meant to sit on top of JS's.
    let js_extra = include_str!("../queries/js-extra.scm");
    let js_scopes = include_str!("../queries/scopes/js.scm");
    let jsx_extra = include_str!("../queries/jsx-extra.scm");
    let ts = [
        tree_sitter_javascript::TAGS_QUERY,
        tree_sitter_typescript::TAGS_QUERY,
        js_extra,
    ];
    // Upstream C# tags.scm ends with a pattern using an invalid `@module` capture; drop it.
    let csharp: String = tree_sitter_c_sharp::TAGS_QUERY
        .lines()
        .filter(|l| !l.trim_end().ends_with(" @module"))
        .collect::<Vec<_>>()
        .join("\n");
    vec![
        lang(
            "go",
            &["go"],
            tree_sitter_go::LANGUAGE.into(),
            &[
                tree_sitter_go::TAGS_QUERY,
                include_str!("../queries/go-extra.scm"),
            ],
        )
        .with_scopes(include_str!("../queries/scopes/go.scm")),
        lang(
            "rust",
            &["rs"],
            tree_sitter_rust::LANGUAGE.into(),
            &[
                tree_sitter_rust::TAGS_QUERY,
                include_str!("../queries/rust-extra.scm"),
            ],
        )
        .with_scopes(include_str!("../queries/scopes/rust.scm")),
        lang(
            "javascript",
            &["js", "jsx", "mjs", "cjs"],
            tree_sitter_javascript::LANGUAGE.into(),
            // JSX first: where both match a name (`Card` in `<Card.Body>`), the first kind wins.
            &[tree_sitter_javascript::TAGS_QUERY, jsx_extra, js_extra],
        )
        .with_scopes(js_scopes),
        lang(
            "typescript",
            &["ts", "mts", "cts"],
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            &ts,
        )
        .with_scopes(js_scopes),
        lang(
            "tsx",
            &["tsx"],
            tree_sitter_typescript::LANGUAGE_TSX.into(),
            &[ts[0], ts[1], jsx_extra, ts[2]],
        )
        .with_scopes(js_scopes),
        lang(
            "python",
            &["py", "pyi"],
            tree_sitter_python::LANGUAGE.into(),
            &[
                tree_sitter_python::TAGS_QUERY,
                include_str!("../queries/python-extra.scm"),
            ],
        ),
        lang(
            "c",
            &["c"],
            tree_sitter_c::LANGUAGE.into(),
            &[include_str!("../queries/c.scm")],
        ),
        lang(
            "cpp",
            &["cpp", "cc", "cxx", "c++", "h", "hpp", "hh", "hxx"],
            tree_sitter_cpp::LANGUAGE.into(),
            &[include_str!("../queries/cpp.scm")],
        ),
        lang(
            "java",
            &["java"],
            tree_sitter_java::LANGUAGE.into(),
            &[
                tree_sitter_java::TAGS_QUERY,
                include_str!("../queries/java-extra.scm"),
            ],
        ),
        lang(
            "csharp",
            &["cs"],
            tree_sitter_c_sharp::LANGUAGE.into(),
            &[&csharp, include_str!("../queries/csharp-extra.scm")],
        ),
        embedded("svelte", &["svelte"]),
        embedded("vue", &["vue"]),
    ]
}

fn embedded(name: &'static str, extensions: &'static [&'static str]) -> Lang {
    Lang {
        embedded: true,
        ..lang(
            name,
            extensions,
            tree_sitter_javascript::LANGUAGE.into(),
            &[tree_sitter_javascript::TAGS_QUERY],
        )
    }
}

/// The language used for `<script>` blocks of embedded files.
pub fn script_lang(typescript: bool) -> &'static Lang {
    let name = if typescript {
        "typescript"
    } else {
        "javascript"
    };
    all().iter().find(|l| l.name == name).expect("registered")
}

/// All supported languages. Built once and shared across threads.
pub fn all() -> &'static [Lang] {
    static LANGS: OnceLock<Vec<Lang>> = OnceLock::new();
    LANGS.get_or_init(build)
}

/// Changes whenever extraction could produce different symbols, so stale indexes are
/// rebuilt instead of silently missing new kinds of references.
pub fn fingerprint() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    env!("CARGO_PKG_VERSION").hash(&mut h);
    for l in all() {
        (l.name, l.extensions, l.embedded, &l.query).hash(&mut h);
    }
    h.finish()
}

pub fn for_path(path: &Path) -> Option<&'static Lang> {
    let ext = path.extension()?.to_str()?;
    all().iter().find(|l| l.extensions.contains(&ext))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tree_sitter_tags::TagsContext;

    use crate::index::{Role, Symbol, extract};

    #[test]
    fn every_query_compiles() {
        // Panics with the language name if any tags query is invalid for its grammar.
        assert_eq!(super::all().len(), 12);
        for lang in super::all() {
            lang.config();
        }
    }

    fn symbols(file: &str, src: &str) -> Vec<Symbol> {
        let lang = super::for_path(Path::new(file)).unwrap_or_else(|| panic!("no lang for {file}"));
        extract(&mut TagsContext::new(), lang, src.as_bytes())
    }

    /// `helper` is defined over lines 2..=4 and called on line 7, in every language.
    fn check(file: &str, src: &str) {
        let syms = symbols(file, src);
        let def = syms
            .iter()
            .find(|s| s.name == "helper" && s.role == Role::Def)
            .unwrap_or_else(|| panic!("{file}: no def of helper in {syms:#?}"));
        assert_eq!(def.line, 2, "{file}: def line");
        assert_eq!((def.start_line, def.end_line), (2, 4), "{file}: def span");
        assert!(
            syms.iter()
                .any(|s| s.name == "helper" && s.role == Role::Ref && s.line == 7),
            "{file}: no call on line 7 in {syms:#?}"
        );
    }

    #[test]
    fn javascript() {
        check(
            "a.js",
            "// x\nfunction helper(a) {\n  return a;\n}\n\nfunction main() {\n  helper(1);\n}\n",
        );
        check(
            "a.jsx",
            "// x\nconst helper = (a) => {\n  return <div>{a}</div>;\n};\n\nfunction App() {\n  return helper(1);\n}\n",
        );
        check(
            "a.js",
            "class A {\n  helper(a) {\n    return a;\n  }\n\n  run() {\n    this.helper(1);\n  }\n}\n",
        );
    }

    #[test]
    fn typescript() {
        check(
            "a.ts",
            "// x\nfunction helper(a: number): number {\n  return a;\n}\n\nexport function main(): void {\n  helper(1);\n}\n",
        );
        check(
            "a.tsx",
            "// x\nexport function helper(a: string) {\n  return <b>{a}</b>;\n}\n\nexport const App = () => {\n  return helper(\"x\");\n};\n",
        );
        let syms = symbols(
            "a.ts",
            "interface Shape {\n  area(): number;\n}\nlet s: Shape;\n",
        );
        assert!(
            syms.iter()
                .any(|s| s.name == "Shape" && s.role == Role::Def && s.kind == "interface")
        );
        assert!(
            syms.iter()
                .any(|s| s.name == "Shape" && s.role == Role::Ref && s.line == 4)
        );
    }

    /// Issue #1: a method read as a value, not called, is still a reference.
    #[test]
    fn methods_read_as_values() {
        let refs = |file: &str, src: &str, name: &str| -> Vec<(usize, String, Option<String>)> {
            symbols(file, src)
                .into_iter()
                .filter(|s| s.name == name && s.role == Role::Ref)
                .map(|s| (s.line, s.kind, s.qualifier))
                .collect()
        };
        let js = "c.fetchThing();\n\
                  assert.notCalled(c.fetchThing);\n\
                  const fn = c.fetchThing;\n\
                  const { fetchThing } = c;\n\
                  g = c.fetchThing;\n\
                  const { fetchThing: h } = c;\n";
        let c = || Some("c".to_string());
        let unknown = || Some(crate::resolve::DESTRUCTURED.to_string());
        let want = vec![
            (1, "call".to_string(), c()),
            (2, "value".to_string(), c()),
            (3, "value".to_string(), c()),
            (4, "destructure".to_string(), unknown()),
            (5, "value".to_string(), c()),
            (6, "destructure".to_string(), unknown()),
        ];
        assert_eq!(refs("a.js", js, "fetchThing"), want);
        assert_eq!(refs("a.ts", js, "fetchThing"), want);
        let go = "package p\nfunc f(w W) {\n\tregister(w.Run)\n\tg := w.Run\n\tg = w.Run\n}\n";
        let lines: Vec<usize> = refs("a.go", go, "Run").iter().map(|r| r.0).collect();
        assert_eq!(lines, [3, 4, 5]);
        let py = "def f(self):\n    map(self.run, [])\n    g = self.run\n";
        let lines: Vec<usize> = refs("a.py", py, "run").iter().map(|r| r.0).collect();
        assert_eq!(lines, [2, 3]);
    }

    #[test]
    fn python() {
        check(
            "a.py",
            "# x\ndef helper(a):\n    b = a\n    return b\n\ndef main():\n    helper(1)\n",
        );
        check(
            "a.py",
            "class A:\n    def helper(self):\n        x = 1\n        return x\n\n    def run(self):\n        self.helper()\n",
        );
    }

    #[test]
    fn c() {
        check(
            "a.c",
            "// x\nint helper(int a) {\n    return a;\n}\n\nint main(void) {\n    return helper(1);\n}\n",
        );
        let syms = symbols("a.c", "struct point { int x; };\nint helper(int a);\n");
        assert!(
            syms.iter()
                .any(|s| s.name == "point" && s.role == Role::Def)
        );
        assert!(
            syms.iter()
                .any(|s| s.name == "helper" && s.role == Role::Def && s.line == 2)
        );
    }

    #[test]
    fn cpp() {
        check(
            "a.cpp",
            "// x\nint helper(int a) {\n    return a;\n}\n\nint main() {\n    return helper(1);\n}\n",
        );
        check(
            "a.cpp",
            "// x\nvoid Widget::helper() {\n    draw();\n}\n\nvoid Widget::run() {\n    this->helper();\n}\n",
        );
        check(
            "a.cpp",
            "// x\nstd::string& helper() {\n    return s;\n}\n\nint main() {\n    ns::helper();\n}\n",
        );
        let syms = symbols(
            "a.h",
            "namespace app {\nclass MainWindow : public QMainWindow {\n    void helper();\n};\n}\n",
        );
        for (name, kind) in [
            ("app", "module"),
            ("MainWindow", "class"),
            ("helper", "method"),
        ] {
            assert!(
                syms.iter()
                    .any(|s| s.name == name && s.role == Role::Def && s.kind == kind),
                "{name} {kind} in {syms:#?}"
            );
        }
    }

    #[test]
    fn java() {
        check(
            "A.java",
            "class A {\n  int helper(int a) {\n    return a;\n  }\n\n  void run() {\n    helper(1);\n  }\n}\n",
        );
        let syms = symbols(
            "A.java",
            "enum Color { RED }\nrecord P(int x) {}\nclass B { B() {} }\n",
        );
        for name in ["Color", "P", "B"] {
            assert!(
                syms.iter().any(|s| s.name == name && s.role == Role::Def),
                "{name}"
            );
        }
    }

    #[test]
    fn csharp() {
        check(
            "A.cs",
            "class A {\n  int helper(int a) {\n    return a;\n  }\n\n  void Run() {\n    helper(1);\n  }\n}\n",
        );
        check(
            "A.cs",
            "class A {\n  static int helper(int a) {\n    return a;\n  }\n\n  void Run() {\n    A.helper(1);\n  }\n}\n",
        );
        let syms = symbols(
            "A.cs",
            "namespace N {\n  struct S {}\n  enum E { X }\n  class C { int P { get; set; } }\n}\n",
        );
        for name in ["N", "S", "E", "C", "P"] {
            assert!(
                syms.iter().any(|s| s.name == name && s.role == Role::Def),
                "{name}"
            );
        }
    }
}
