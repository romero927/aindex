//! Drives `aindex serve` over stdio with raw JSON-RPC, the way an MCP client would.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl Server {
    fn start(root: &std::path::Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_aindex"))
            .args(["serve", "--root"])
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn aindex serve");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut s = Server {
            child,
            stdin,
            stdout,
            next_id: 1,
        };
        let init = s.request(
            "initialize",
            json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": { "name": "test", "version": "0" }
            }),
        );
        assert_eq!(init["serverInfo"]["name"], "aindex");
        s.send(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }));
        s
    }

    fn send(&mut self, msg: Value) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        loop {
            let mut line = String::new();
            assert!(
                self.stdout.read_line(&mut line).unwrap() > 0,
                "server closed stdout"
            );
            let msg: Value = serde_json::from_str(&line).unwrap();
            if msg["id"] == id {
                assert!(msg.get("error").is_none(), "{msg}");
                return msg["result"].clone();
            }
        }
    }

    /// Call a tool; returns (text, is_error).
    fn call(&mut self, tool: &str, args: Value) -> (String, bool) {
        let r = self.request("tools/call", json!({ "name": tool, "arguments": args }));
        let text = r["content"][0]["text"].as_str().unwrap().to_string();
        (text, r["isError"] == true)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn tools_answer_queries() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("lib.go"),
        "package lib\n\nfunc Parse() int { return 1 }\n\nfunc Use() int { return Parse() }\n",
    )
    .unwrap();
    let mut s = Server::start(dir.path());

    let tools = s.request("tools/list", json!({}));
    let mut names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    for t in tools["tools"].as_array().unwrap() {
        // Clients such as Codex only auto-approve tools that declare themselves read-only.
        assert_eq!(t["annotations"]["readOnlyHint"], true, "{t}");
        let always =
            ["find_symbol", "file_outline", "diff_impact"].contains(&t["name"].as_str().unwrap());
        assert_eq!(t["_meta"]["anthropic/alwaysLoad"] == true, always, "{t}");
    }
    assert_eq!(
        names,
        [
            "diff_impact",
            "file_outline",
            "find_definition",
            "find_references",
            "find_symbol"
        ]
    );

    let (text, err) = s.call("find_definition", json!({ "name": "Parse" }));
    assert!(!err);
    assert_eq!(
        text.trim(),
        "lib.go:3:6  function  Parse  | func Parse() int { return 1 }"
    );

    let (text, _) = s.call("find_symbol", json!({ "name": "Parse" }));
    assert_eq!(
        text,
        "definitions (1):\nlib.go:3:6  function  Parse  | func Parse() int { return 1 }\n\
         references (1):\nlib.go\n  5:25 call in Use | func Use() int { return Parse() }\n\
         text check: no other line in the repository contains the word `Parse` (whole-word \
         search of every file git does not ignore), so nothing is missing above\n"
    );

    let (text, _) = s.call("find_references", json!({ "name": "Parse" }));
    assert!(text.contains("lib.go\n  5:"), "{text}");

    let (text, _) = s.call("file_outline", json!({ "path": "lib.go" }));
    assert_eq!(text.lines().count(), 2, "{text}");

    let (text, err) = s.call("file_outline", json!({ "path": "missing.go" }));
    assert!(err && text.contains("not indexed"), "{text}");

    // Edits made while the server runs are picked up on the next call.
    fs::write(
        dir.path().join("new.go"),
        "package lib\n\nfunc Fresh() {}\n",
    )
    .unwrap();
    let (text, _) = s.call("find_definition", json!({ "name": "Fresh" }));
    assert!(text.contains("new.go:3:6"), "{text}");
}

#[test]
fn limit_truncates_results() {
    let dir = tempfile::tempdir().unwrap();
    let calls: String = (0..5).map(|_| "\tF()\n").collect();
    fs::write(
        dir.path().join("a.go"),
        format!("package a\n\nfunc F() {{}}\n\nfunc G() {{\n{calls}}}\n"),
    )
    .unwrap();
    let mut s = Server::start(dir.path());
    let (text, _) = s.call("find_references", json!({ "name": "F", "limit": 2 }));
    assert_eq!(text.lines().count(), 4, "{text}"); // the file, 2 refs, the note
    assert!(
        text.ends_with("... 3 more (raise `limit` to see them)\n"),
        "{text}"
    );
    let (text, _) = s.call("find_references", json!({ "name": "F", "brief": true }));
    assert_eq!(text, "a.go (5): 6 7 8 9 10\n");
}

/// Files aindex can't index are mentioned once, then again only with empty results.
#[test]
fn notes_indexing_gaps() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("a.go"),
        "package a\n\nfunc A() { B() }\n\nfunc B() {}\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("big.js"),
        "function x() {}\n".repeat(70_000),
    )
    .unwrap();
    let mut s = Server::start(dir.path());
    let (text, _) = s.call("find_definition", json!({ "name": "A" }));
    assert!(
        text.contains("note: not indexed: 1 file over 1024 KiB (big.js)"),
        "{text}"
    );
    let (text, _) = s.call("find_definition", json!({ "name": "A" }));
    assert!(!text.contains("note:"), "{text}");
    let (text, _) = s.call("find_symbol", json!({ "name": "A" }));
    assert!(
        text.contains("none indexed") && text.contains("big.js"),
        "{text}"
    );
}

/// depth=2 lists callers of the callers; the text check lists lines the symbols missed.
#[test]
fn depth_two_and_text_check() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::write(
        dir.path().join("a.js"),
        "function frame() {}\n\
         function tick() {\n  frame();\n}\n\
         function start() {\n  tick();\n}\n\
         start();\n\
         const msg = 'frame';\n",
    )
    .unwrap();
    fs::write(dir.path().join("notes.md"), "frame is called by tick\n").unwrap();
    // Codex review: an import-looking line can pass the function along too.
    fs::write(
        dir.path().join("c.js"),
        "const h = require('./a.js'); h.on(() => tick);\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("x.html"),
        "<button onclick=\"tick()\">go</button>\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("b.js"),
        "import { frame } from './a.js';\n\
         function scene() {\n  function draw() {\n    frame();\n  }\n  draw();\n  return { draw };\n}\n\
         function other() {\n  function draw() {}\n  draw();\n}\n\
         scene().draw();\n\
         const longLineSoTheExcerptIsCutBeforeTheCall = [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]; scene()[\"draw\"]();\n",
    )
    .unwrap();
    let mut s = Server::start(dir.path());
    let (text, _) = s.call("find_symbol", json!({ "name": "frame", "depth": 2 }));
    assert!(
        text.contains(
            "tick (function a.js:2), 1 refs:\n    a.js:6  in start\n    \
             text: notes.md:1  | frame is called by tick\n    \
             text: x.html:1  | <button onclick=\"tick()\">go</button>\n    \
             text: 1 import/require lines also contain `tick` (grep -w tick)\n  draw"
        ),
        "{text}"
    );
    // The nested draw: called and returned (`{ draw }`) in its own scene, not by other's
    // draw() call.
    assert!(
        text.contains(
            "draw (function b.js:3), 2 refs:\n    b.js:6  in scene\n    b.js:7  in scene\n"
        ),
        "{text}"
    );
    // A member call is kept even when it is past the excerpt or a string key; other's
    // draw lines are counted, not silently dropped.
    assert!(
        text.contains("    text: b.js:13  | scene().draw();\n    text: b.js:14  | const longLine")
            && text
                .contains("    text: 2 lines outside its enclosing function also contain `draw`"),
        "{text}"
    );
    assert!(
        text.contains("2 other lines contain `frame`; 2 others")
            && text.contains("a.js:9  | const msg = 'frame';")
            && text.contains("notes.md:1  | frame is called by tick"),
        "{text}"
    );
}

#[test]
fn text_check_admits_results_cut_by_limit() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join(".git")).unwrap();
    fs::write(
        dir.path().join("a.js"),
        "function go() {}\ngo();\ngo();\ngo();\n",
    )
    .unwrap();
    let mut s = Server::start(dir.path());
    let (text, _) = s.call("find_symbol", json!({ "name": "go", "limit": 1 }));
    assert!(
        text.contains("... 2 more (raise `limit` to see them)")
            && text.contains(
                "nothing is missing beyond the results above and those cut off by `limit`"
            ),
        "{text}"
    );
}

#[test]
fn refuses_outside_a_repository() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.go"), "package a\nfunc A() {}\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_aindex"))
        .arg("serve")
        .current_dir(dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut s = Server {
        stdin: child.stdin.take().unwrap(),
        stdout: BufReader::new(child.stdout.take().unwrap()),
        child,
        next_id: 1,
    };
    s.request(
        "initialize",
        json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "0"}}),
    );
    let (text, err) = s.call("find_definition", json!({ "name": "A" }));
    assert!(
        err && text.contains("not inside a git repository"),
        "{text}"
    );
    assert!(!dir.path().join(".aindex").exists());
}

/// Issue #20: `diff_impact` counts unresolved references per file unless asked to expand them.
#[test]
fn diff_impact_collapses_unresolved_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .args([
                    "-c",
                    "user.name=t",
                    "-c",
                    "user.email=t@e",
                    "-c",
                    "commit.gpgsign=false"
                ])
                .args(args)
                .current_dir(p)
                .status()
                .unwrap()
                .success()
        )
    };
    git(&["init", "-q"]);
    fs::write(
        p.join("s.js"),
        "class S {\n  go() {\n    return 1;\n  }\n}\nmodule.exports = { S };\n",
    )
    .unwrap();
    fs::write(
        p.join("u.js"),
        "function f(x) {\n  x.go();\n  x.go();\n}\nmodule.exports = { f };\n",
    )
    .unwrap();
    git(&["add", "."]);
    git(&["commit", "-qm", "i"]);
    fs::write(
        p.join("s.js"),
        "class S {\n  go() {\n    return 2;\n  }\n}\nmodule.exports = { S };\n",
    )
    .unwrap();
    let mut s = Server::start(p);
    let (out, err) = s.call("diff_impact", json!({}));
    assert!(!err, "{out}");
    assert!(
        out.contains("note: 2 unresolved (?) in 1 file: u.js (2)"),
        "{out}"
    );
    let (out, _) = s.call("diff_impact", json!({ "expand_unresolved": true }));
    assert!(out.contains("u.js:2?") && out.contains("u.js:3?"), "{out}");
}
