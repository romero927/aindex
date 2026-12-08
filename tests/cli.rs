//! End-to-end tests: run the built binary against a throwaway git repo.

use std::fs;
use std::path::Path;
use std::process::Command;

fn run(dir: &Path, cmd: &str, args: &[&str]) -> String {
    let out = Command::new(cmd)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("spawn");
    assert!(
        out.status.success(),
        "{cmd} {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn aindex(dir: &Path, args: &[&str]) -> String {
    run(dir, env!("CARGO_BIN_EXE_aindex"), args)
}

fn git_repo() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    run(p, "git", &["config", "user.email", "test@example.com"]);
    run(p, "git", &["config", "user.name", "test"]);
    fs::write(
        p.join("lib.go"),
        "package lib\n\nfunc Parse(s string) int {\n\treturn len(s)\n}\n\nfunc Use() int {\n\treturn Parse(\"x\")\n}\n",
    )
    .unwrap();
    fs::write(
        p.join("other.go"),
        "package lib\n\nfunc Other() int {\n\treturn Parse(\"y\")\n}\n",
    )
    .unwrap();
    run(p, "git", &["add", "."]);
    run(
        p,
        "git",
        &["-c", "commit.gpgsign=false", "commit", "-qm", "init"],
    );
    dir
}

#[test]
fn def_and_refs() {
    let repo = git_repo();
    let p = repo.path();
    aindex(p, &["index"]);
    assert_eq!(
        aindex(p, &["def", "Parse"]).trim(),
        "lib.go:3:6  function  Parse  | func Parse(s string) int {"
    );
    let refs = aindex(p, &["refs", "Parse"]);
    assert!(
        refs.contains("lib.go\n  8:9 call in Use | return Parse(\"x\")")
            && refs.contains("other.go\n  4:"),
        "{refs}"
    );
}

#[test]
fn queries_pick_up_edits_without_reindex() {
    let repo = git_repo();
    let p = repo.path();
    aindex(p, &["index"]);
    fs::write(p.join("new.go"), "package lib\n\nfunc Fresh() {}\n").unwrap();
    assert!(aindex(p, &["def", "Fresh"]).contains("new.go:3:6"));
}

#[test]
fn impact_reports_changed_defs_and_callers() {
    let repo = git_repo();
    let p = repo.path();
    fs::write(
        p.join("lib.go"),
        "package lib\n\nfunc Parse(s string) int {\n\treturn len(s) * 2\n}\n\nfunc Use() int {\n\treturn Parse(\"x\")\n}\n",
    )
    .unwrap();

    let json: serde_json::Value = serde_json::from_str(&aindex(p, &["--json", "impact"])).unwrap();
    let report = json.as_array().unwrap();
    assert_eq!(report.len(), 1, "{json:#}");
    assert_eq!(report[0]["name"], "Parse");
    let callers = report[0]["callers"].as_array().unwrap();
    let within: Vec<_> = callers
        .iter()
        .map(|c| c["within"].as_str().unwrap())
        .collect();
    assert_eq!(within, vec!["Use", "Other"]);
    assert!(callers.iter().all(|c| c["changed"] == false));
}

#[test]
fn qualified_names_separate_same_named_methods() {
    let dir = git_repo();
    let p = dir.path();
    fs::write(
        p.join("m.rs"),
        "mod lang {\n    pub fn build() {}\n}\n\nstruct Index;\n\nimpl Index {\n    fn build() -> Self {\n        Index\n    }\n\n    fn refresh(&self) {\n        Self::build();\n    }\n}\n\nfn main() {\n    Index::build();\n    lang::build();\n}\n",
    )
    .unwrap();

    let defs = aindex(p, &["def", "build"]);
    assert!(defs.contains("m.rs:8:8  method  Index.build"), "{defs}");
    assert!(defs.contains("m.rs:2:12  method  build"), "{defs}");

    // Grouped by file: `m.rs`, then `  line:col kind ...`.
    let lines = |out: String| -> Vec<String> {
        out.lines()
            .filter(|l| l.starts_with("  "))
            .map(|l| format!("m.rs:{}", l.split_whitespace().next().unwrap()))
            .collect()
    };
    assert_eq!(
        lines(aindex(p, &["refs", "Index.build"])),
        ["m.rs:13:15", "m.rs:18:12"]
    );
    assert_eq!(lines(aindex(p, &["refs", "lang::build"])), ["m.rs:19:11"]);
    assert_eq!(lines(aindex(p, &["refs", "build"])).len(), 3);
}

#[test]
fn finds_repo_root_from_a_subdirectory() {
    let dir = git_repo();
    let sub = dir.path().join("pkg");
    fs::create_dir(&sub).unwrap();
    let out = aindex(&sub, &["def", "Parse"]);
    assert!(out.contains("lib.go:3:6"), "{out}");
    assert!(!sub.join(".aindex").exists());
}

#[test]
fn queries_refuse_outside_a_repository_until_indexed() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    fs::write(p.join("a.go"), "package a\nfunc A() {}\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_aindex"))
        .args(["def", "A"])
        .current_dir(p)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not inside a git repository"));
    assert!(!p.join(".aindex").exists());

    aindex(p, &["index"]); // explicit opt-in
    assert!(aindex(p, &["def", "A"]).contains("a.go:2:6"));
}

#[test]
fn functions_passed_as_values_are_references() {
    let dir = git_repo();
    let p = dir.path();
    fs::write(
        p.join("app.js"),
        "function resize() {}\nresize();\nwindow.addEventListener('resize', resize);\n",
    )
    .unwrap();
    let refs = aindex(p, &["refs", "resize"]);
    assert_eq!(
        refs,
        "app.js\n  2:1 call | resize();\n  3:35 value | window.addEventListener('resize', resize);\n"
    );
    assert_eq!(
        aindex(p, &["refs", "--brief", "resize"]),
        "app.js (2): 2 3\n"
    );
}

#[test]
fn alias_uses_report_the_alias_token() {
    let dir = git_repo();
    let p = dir.path();
    fs::write(p.join("Comp.jsx"), "export const Header = () => <div />;\n").unwrap();
    fs::write(
        p.join("Page.jsx"),
        "import { Header as H2 } from './Comp';\nexport const Page = () => <div><Header /><H2 /></div>;\n",
    )
    .unwrap();
    let refs = aindex(p, &["refs", "Header"]);
    assert!(refs.contains("  2:43 jsx H2 in Page |"), "{refs}");
    assert!(refs.contains("  2:33 jsx in Page |"), "{refs}");
    let json = aindex(p, &["--json", "refs", "Header"]);
    assert!(json.contains("\"name\": \"H2\""), "{json}");
    assert!(json.contains("\"alias_of\": \"Header\""), "{json}");
    assert!(json.contains("\"code\""), "{json}");
}

#[test]
fn refs_bind_to_the_imported_definition() {
    let dir = git_repo();
    let p = dir.path();
    for d in ["drawer", "filter"] {
        fs::create_dir(p.join(d)).unwrap();
        fs::write(
            p.join(d).join("Section.jsx"),
            "const Section = () => <div />;\nexport default Section;\n",
        )
        .unwrap();
    }
    fs::write(
        p.join("a.jsx"),
        "import Section from './drawer/Section';\nexport const A = () => <Section></Section>;\n",
    )
    .unwrap();
    fs::write(
        p.join("b.jsx"),
        "import Section from './filter/Section';\nexport const B = () => <Section />;\n",
    )
    .unwrap();
    let all = aindex(p, &["refs", "--brief", "Section"]);
    assert!(
        all.contains("a.jsx (3) [def drawer/Section.jsx]: 1 2 2\n"),
        "{all}"
    );
    assert!(
        all.contains("b.jsx (2) [def filter/Section.jsx]: 1 2\n"),
        "{all}"
    );
    let one = aindex(p, &["refs", "--brief", "drawer/Section.jsx:Section"]);
    assert_eq!(
        one,
        "a.jsx (3) [def drawer/Section.jsx]: 1 2 2\ndrawer/Section.jsx (1) [def drawer/Section.jsx]: 2\n"
    );
    let json = aindex(p, &["--json", "refs", "Section"]);
    assert!(json.contains("\"def\": \"filter/Section.jsx\""), "{json}");
}

#[test]
fn scoped_refs_follow_barrels_and_keep_unbound() {
    let dir = git_repo();
    let p = dir.path();
    fs::create_dir(p.join("cjs")).unwrap();
    fs::create_dir(p.join("esm")).unwrap();
    let files = [
        (
            "cjs/client.js",
            "class Client {}\nmodule.exports = { Client };\n",
        ),
        (
            "cjs/index.js",
            "module.exports = { ...require('./client') };\n",
        ),
        (
            "use-cjs.js",
            "const { Client } = require('./cjs');\nnew Client();\n",
        ),
        ("esm/widget.js", "export class Widget {}\n"),
        ("esm/gadget.js", "export const Gadget = () => null;\n"),
        (
            "esm/index.js",
            "export * from './widget';\nexport { Gadget } from './gadget';\n",
        ),
        (
            "use-esm.js",
            "import { Widget, Gadget } from './esm';\nnew Widget();\nGadget();\n",
        ),
        ("other.js", "export class Widget {}\n"),
        (
            "use-pkg.js",
            "import { Widget } from 'pkg';\nnew Widget();\n",
        ),
    ];
    for (f, src) in files {
        fs::write(p.join(f), src).unwrap();
    }
    let brief = |q: &str| aindex(p, &["refs", "--brief", q]);
    assert_eq!(
        brief("cjs/client.js:Client"),
        "cjs/client.js (1) [def cjs/client.js]: 2\nuse-cjs.js (2) [def cjs/client.js]: 1 2\n"
    );
    assert_eq!(
        brief("esm/gadget.js:Gadget"),
        "esm/index.js (1) [def esm/gadget.js]: 2\nuse-esm.js (2) [def esm/gadget.js]: 1 3\n"
    );
    // Two definitions: the barrel import binds; the package import stays, marked `?`.
    assert_eq!(
        brief("esm/widget.js:Widget"),
        "use-esm.js (2) [def esm/widget.js]: 1 2\nuse-pkg.js (2) [def ?]: 1 2\n"
    );
}

#[test]
fn scoped_refs_resolve_path_aliases_and_drop_packages() {
    let dir = git_repo();
    let p = dir.path();
    fs::create_dir_all(p.join("src/drawer")).unwrap();
    fs::create_dir_all(p.join("src/filter")).unwrap();
    let files = [
        (
            "tsconfig.json",
            "{\n  // aliases\n  \"compilerOptions\": { \"baseUrl\": \".\", \"paths\": { \"@/*\": [\"./src/*\"], }, },\n}\n",
        ),
        (
            "package.json",
            "{\"dependencies\": {\"@acme/ui\": \"1\"}}\n",
        ),
        (
            "src/drawer/Section.jsx",
            "const Section = () => <div />;\nexport default Section;\n",
        ),
        (
            "src/filter/Section.jsx",
            "const Section = () => <span />;\nexport default Section;\n",
        ),
        (
            "src/a.jsx",
            "import Section from '@/drawer/Section';\nexport const A = () => <Section />;\n",
        ),
        (
            "src/pkg.jsx",
            "import { Section } from '@acme/ui';\nexport const P = () => <Section />;\n",
        ),
        (
            "src/m.jsx",
            "import { Section } from '~/mystery';\nexport const M = () => <Section />;\n",
        ),
    ];
    for (f, src) in files {
        fs::write(p.join(f), src).unwrap();
    }
    let all = aindex(p, &["refs", "--brief", "Section"]);
    assert!(
        all.contains("src/pkg.jsx (2) [def external]: 1 2\n"),
        "{all}"
    );
    // An import that is neither an alias nor a listed package stays unknown, not external.
    assert!(all.contains("src/m.jsx (2) [def ?]: 1 2\n"), "{all}");
    assert_eq!(
        aindex(p, &["refs", "--brief", "src/drawer/Section.jsx:Section"]),
        "src/a.jsx (2) [def src/drawer/Section.jsx]: 1 2\nsrc/drawer/Section.jsx (1) [def src/drawer/Section.jsx]: 2\nsrc/m.jsx (2) [def ?]: 1 2\n"
    );
}

fn commit(p: &Path) {
    run(p, "git", &["add", "-A"]);
    run(
        p,
        "git",
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@e",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "c",
        ],
    );
}

/// Issue #12: a sibling on the same line is not changed, and callers of a method on an
/// object literal (no type to match the receiver against) are marked `?`.
#[test]
fn impact_is_span_granular_and_marks_unknown_receivers() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    fs::write(
        p.join("helper.js"),
        "const logger = { info() {}, debug() {}, error() {} };\nmodule.exports = { logger };\n",
    )
    .unwrap();
    fs::write(
        p.join("svc.js"),
        "class Svc {\n  a() { this.log.debug(\"a\"); }\n  b() { console.error(\"b\"); }\n}\n",
    )
    .unwrap();
    commit(p);
    fs::write(
        p.join("helper.js"),
        "const logger = { info() {}, debug() { return 1 }, error() {} };\nmodule.exports = { logger };\n",
    )
    .unwrap();
    let out = aindex(p, &["impact"]);
    assert!(out.contains("method debug"), "{out}");
    assert!(out.contains("svc.js:2?  in Svc.a"), "{out}");
    assert!(!out.contains("info") && !out.contains("error"), "{out}");
    // The object holding it changed too (a top-level constant since #18).
    assert!(out.contains("constant logger"), "{out}");
}

/// Issue #11: a root that is a folder of git repos diffs each repo under it.
#[test]
fn impact_over_a_folder_of_repos() {
    let ws = tempfile::tempdir().unwrap();
    let w = ws.path();
    let a = w.join("repo-a");
    fs::create_dir_all(&a).unwrap();
    run(&a, "git", &["init", "-q"]);
    fs::write(
        a.join("greet.js"),
        "export function greet(n) { return n; }\n",
    )
    .unwrap();
    commit(&a);
    let b = w.join("group/repo-b");
    fs::create_dir_all(&b).unwrap();
    run(&b, "git", &["init", "-q"]); // no commits: skipped with a note
    fs::write(
        w.join("use.js"),
        "import { greet } from './repo-a/greet.js';\ngreet(1);\n",
    )
    .unwrap();
    fs::write(
        a.join("greet.js"),
        "export function greet(n, m) { return m; }\n",
    )
    .unwrap();
    aindex(w, &["index"]);
    let out = aindex(w, &["impact"]);
    assert!(
        out.starts_with("repo-a/greet.js:1  function greet"),
        "{out}"
    );
    assert!(out.contains("use.js:2"), "{out}");
    assert_eq!(aindex(w, &["impact", "--repo", "repo-a"]), out);
}

/// Issue #10: `.ignore` (and `.gitignore` outside a git repo) leave folders out.
#[test]
fn ignore_files_apply_outside_git() {
    let ws = tempfile::tempdir().unwrap();
    let w = ws.path();
    fs::create_dir_all(w.join("keep")).unwrap();
    fs::create_dir_all(w.join("notes")).unwrap();
    fs::create_dir_all(w.join("scratch")).unwrap();
    for d in ["keep", "notes", "scratch"] {
        fs::write(w.join(d).join("a.js"), "export function used() {}\n").unwrap();
    }
    fs::write(w.join(".ignore"), "notes/\n").unwrap();
    fs::write(w.join(".gitignore"), "scratch/\n").unwrap();
    aindex(w, &["index"]);
    assert_eq!(
        aindex(w, &["def", "used"]).trim(),
        "keep/a.js:1:17  function  used  | export function used() {}"
    );
}

/// Issues #13, #14, #15: CommonJS repo with two `search` definitions and two test-local `run`s.
#[test]
fn impact_and_scoped_refs_bind_commonjs_and_file_locals() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    for d in ["src/a", "src/b", "test"] {
        fs::create_dir_all(p.join(d)).unwrap();
    }
    let files = [
        (
            "src/a/controller.js",
            "function search(req) {\n  return [req];\n}\n\nfunction helper(x) {\n  return x;\n}\n\nmodule.exports = { search, helper };\n",
        ),
        (
            "src/b/controller.js",
            "function search(req) {\n  return [];\n}\n\nmodule.exports = { search };\n",
        ),
        (
            "src/a/index.js",
            "const controller = require(\"./controller\");\nmodule.exports = { list: controller.search };\n",
        ),
        (
            "src/b/index.js",
            "const controller = require(\"./controller\");\nmodule.exports = { list: controller.search };\n",
        ),
        (
            "src/a/v2.js",
            "const controllerV1 = require(\"./controller\");\nfunction listV2(req) {\n  return controllerV1.helper(controllerV1.search(req));\n}\nmodule.exports = { listV2 };\n",
        ),
        (
            "src/a/esm.mjs",
            "import * as ctl from './controller.js';\nctl.search(1);\nother.ctl.search(2);\n",
        ),
        (
            "test/a.test.js",
            "function run(x) {\n  return x;\n}\ntest(\"a\", () => run(1));\n",
        ),
        (
            "test/b.test.js",
            "function run(y) {\n  return y * 2;\n}\ntest(\"b1\", () => run(1));\ntest(\"b2\", () => run(2));\n",
        ),
        ("test/c.test.js", "test(\"c\", () => run(5));\n"),
        ("package.json", "{\"name\":\"repro\"}\n"),
    ];
    for (f, t) in files {
        fs::write(p.join(f), t).unwrap();
    }
    commit(p);
    fs::write(p.join(files[0].0), files[0].1.replace("[req]", "[req, 1]")).unwrap();
    fs::write(
        p.join(files[6].0),
        files[6].1.replace("return x;", "return x + 1;"),
    )
    .unwrap();

    // #15: `controllerV1.search()` is bound to a/controller.js; b's `controller.search` to b.
    let out = aindex(p, &["refs", "src/a/controller.js:search"]);
    assert!(out.contains("3:43 call in listV2"), "{out}");
    assert!(
        out.contains("2:5 call [def src/a/controller.js] |"),
        "{out}"
    );
    assert!(!out.contains("src/b/"), "{out}");
    // Unscoped with one definition: still resolved through the require.
    let out = aindex(p, &["refs", "helper"]);
    assert!(out.contains("3:23 call in listV2"), "{out}");
    // #14: c.test.js's global `run()` is not a.test.js's file-local one.
    let out = aindex(p, &["refs", "test/a.test.js:run"]);
    assert!(!out.contains("c.test.js"), "{out}");
    // #13: impact keeps only what the scoped refs keep.
    let out = aindex(p, &["impact"]);
    assert!(out.contains("function search  (5 refs"), "{out}");
    assert!(out.contains("src/a/v2.js:3  in listV2"), "{out}");
    assert!(out.contains("function run  (1 refs"), "{out}");
    assert!(out.contains("test/a.test.js does not export run"), "{out}");
    assert!(
        !out.contains("src/b/") && !out.contains("b.test.js:"),
        "{out}"
    );
}

/// Issues #16, #17, #18: member calls for a file-local definition, rename-destructured
/// requires, and top-level variables as definitions.
#[test]
fn locals_destructured_requires_and_top_level_variables() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    for d in ["src/a", "src/b", "test"] {
        fs::create_dir_all(p.join(d)).unwrap();
    }
    let files = [
        (
            "src/a/controller.js",
            "function search(req) {\n  return [req];\n}\n\nmodule.exports = { search };\n",
        ),
        (
            "src/b/controller.js",
            "const bController = {\n  search(req) {\n    return [];\n  }\n};\n\nmodule.exports = { bController };\n",
        ),
        (
            "src/b/index.js",
            "const { bController: controller } = require(\"./controller\");\nmodule.exports = { list: controller.search };\n",
        ),
        (
            "src/b/schema.js",
            "const search = { type: \"object\" };\n\nmodule.exports = { search };\n",
        ),
        (
            "test/a.test.js",
            "function list(q) {\n  return [q];\n}\ntest(\"a\", () => list(1));\n",
        ),
        (
            "test/b.test.js",
            "const api = { list: q => [q] };\ntest(\"b\", () => api.list(2));\n",
        ),
        (
            "src/b/service.js",
            "function run(svc) {\n  return svc.list(3);\n}\nmodule.exports = { run };\n",
        ),
        ("package.json", "{\"name\":\"repro\"}\n"),
    ];
    for (f, t) in files {
        fs::write(p.join(f), t).unwrap();
    }
    commit(p);
    fs::write(p.join(files[0].0), files[0].1.replace("[req]", "[req, 1]")).unwrap();
    fs::write(p.join(files[4].0), files[4].1.replace("[q];", "[q, 1];")).unwrap();

    // #18: the top-level `const search` is a definition its own export binds to.
    let out = aindex(p, &["refs", "src/b/schema.js:search"]);
    assert!(
        out.starts_with("src/b/schema.js [def src/b/schema.js]\n  3:20 value"),
        "{out}"
    );
    // #17: `controller` is `bController` from b/controller.js.
    let out = aindex(p, &["refs", "search"]);
    assert!(
        out.contains("src/b/index.js [def src/b/controller.js:bController]"),
        "{out}"
    );
    let out = aindex(p, &["refs", "src/a/controller.js:search"]);
    assert!(!out.contains("src/b/"), "{out}");
    // #16: `api.list()` and `svc.list()` can't reach a.test.js's unexported `list`.
    let out = aindex(p, &["refs", "test/a.test.js:list"]);
    assert!(
        !out.contains("b.test.js") && !out.contains("service.js"),
        "{out}"
    );
    let out = aindex(p, &["impact"]);
    assert!(out.contains("function search  (1 refs"), "{out}");
    assert!(out.contains("function list  (1 refs"), "{out}");
    assert!(out.contains("2 in other files dropped"), "{out}");
}

/// Issue #19: a helper declared inside one block, and an unrelated `let` of the same name in
/// another block of the same file.
#[test]
fn block_local_definition_is_only_visible_in_its_block() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    fs::create_dir_all(p.join("test")).unwrap();
    fs::create_dir_all(p.join("app")).unwrap();
    fs::write(
        p.join("test/t.test.js"),
        "describe(\"a\", () => {\n  it(\"x\", () => {\n    let trip = make();\n    send(trip);\n  });\n});\n\ndescribe(\"b\", () => {\n  const trip = day => make(day);\n  test(\"y\", () => trip(1));\n});\n",
    )
    .unwrap();
    fs::write(
        p.join("app/fields.js"),
        "const modelFields = { trip: [\"id\"] };\nmodule.exports = { TRIP: modelFields.trip };\n",
    )
    .unwrap();
    commit(p);
    let out = aindex(p, &["refs", "test/t.test.js:trip"]);
    assert_eq!(
        out,
        "test/t.test.js [def test/t.test.js]\n  10:19 call in describe callback | test(\"y\", () => trip(1));\n"
    );
    fs::write(
        p.join("test/t.test.js"),
        fs::read_to_string(p.join("test/t.test.js"))
            .unwrap()
            .replace("make(day)", "make(day, 1)"),
    )
    .unwrap();
    let out = aindex(p, &["impact"]);
    assert!(out.contains("function trip  (1 refs"), "{out}");
    assert!(
        out.contains("outside the block declaring trip dropped"),
        "{out}"
    );
}

/// Issue #20: `--collapse-unresolved` lists resolved callers and counts `?` ones per file.
#[test]
fn impact_collapses_unresolved_callers() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    run(p, "git", &["init", "-q"]);
    fs::create_dir_all(p.join("src/mods")).unwrap();
    fs::write(
        p.join("src/service.js"),
        "class OrderService {\n  search(q) {\n    return [q];\n  }\n}\nmodule.exports = { OrderService };\n",
    )
    .unwrap();
    fs::write(
        p.join("src/caller.js"),
        "const { OrderService } = require(\"./service\");\nconst svc = new OrderService();\nmodule.exports = { list: q => svc.search(q) };\n",
    )
    .unwrap();
    for i in 1..=12 {
        fs::write(
            p.join(format!("src/mods/m{i:02}.js")),
            format!("function h{i}(index, client) {{\n  return [index.search(1), client.search(2)];\n}}\nmodule.exports = {{ h{i} }};\n"),
        )
        .unwrap();
    }
    fs::write(p.join("src/mods/m01.js"), "function h(a) {\n  a.search(1);\n  a.search(2);\n  a.search(3);\n}\nmodule.exports = { h };\n").unwrap();
    commit(p);
    fs::write(
        p.join("src/service.js"),
        "class OrderService {\n  search(q) {\n    return [q, 1];\n  }\n}\nmodule.exports = { OrderService };\n",
    )
    .unwrap();
    let out = aindex(p, &["impact", "--collapse-unresolved"]);
    assert!(out.contains("method OrderService.search  (26 refs, 26 not in diff)\n    src/caller.js:3  in list\n    note: 25 unresolved (?) in 12 files: src/mods/m01.js (3), src/mods/m02.js (2),"), "{out}");
    assert!(
        out.contains("src/mods/m10.js (2), and 2 more files\n"),
        "{out}"
    );
    // The destructured require names the defining file: resolved.
    assert!(
        out.contains("    src/caller.js:1  in <top level>\n"),
        "{out}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&aindex(p, &["--json", "impact", "--collapse-unresolved"])).unwrap();
    let m = &json[1];
    assert_eq!(m["callers"].as_array().unwrap().len(), 1);
    assert_eq!(
        m["unresolved"][0],
        serde_json::json!({"path": "src/mods/m01.js", "lines": [2, 3, 4]})
    );
    // Without the flag every row is listed.
    assert_eq!(aindex(p, &["impact"]).matches("?  in").count(), 25);
}
