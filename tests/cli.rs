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

fn symdex(dir: &Path, args: &[&str]) -> String {
    run(dir, env!("CARGO_BIN_EXE_symdex"), args)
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
    symdex(p, &["index"]);
    assert_eq!(
        symdex(p, &["def", "Parse"]).trim(),
        "lib.go:3:6  function  Parse"
    );
    let refs = symdex(p, &["refs", "Parse"]);
    assert!(
        refs.contains("lib.go:8:") && refs.contains("other.go:4:"),
        "{refs}"
    );
}

#[test]
fn queries_pick_up_edits_without_reindex() {
    let repo = git_repo();
    let p = repo.path();
    symdex(p, &["index"]);
    fs::write(p.join("new.go"), "package lib\n\nfunc Fresh() {}\n").unwrap();
    assert!(symdex(p, &["def", "Fresh"]).contains("new.go:3:6"));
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

    let json: serde_json::Value = serde_json::from_str(&symdex(p, &["--json", "impact"])).unwrap();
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
