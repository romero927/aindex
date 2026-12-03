//! Whole-word text search over the repository, so an agent can tell whether symbol results
//! are complete without running grep itself. It searches what `git grep --untracked` would:
//! every file not ignored by git, plus tracked files that a `.gitignore` pattern matches,
//! hidden ones included, skipping binary files.

use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use aho_corasick::AhoCorasick;

use crate::index::rel_key;

/// One line containing a word.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// Index of the word in the list searched for.
    pub word: usize,
    pub path: String,
    pub line: usize,
    pub code: String,
    /// The word is accessed as a member or key somewhere on the line (`x.word`, `x?.word`,
    /// `x["word"]`), judged on the whole line rather than the shortened `code`.
    pub member: bool,
}

pub struct Scan {
    /// Matching lines, sorted by path then line.
    pub lines: Vec<Line>,
    /// False when the search stopped early (time budget) or a file or folder could not be
    /// read, so `lines` may be missing some.
    pub complete: bool,
}

/// A text search should never cost more than the lookup it checks.
const BUDGET: Duration = Duration::from_secs(3);
/// Longest source excerpt kept per line.
const MAX_CODE: usize = 160;
/// How much of a file is checked for NUL bytes to decide it is binary (as ripgrep does).
const BINARY_PROBE: usize = 8 * 1024;

/// Every line under `root` containing one of `words` as a whole word, like `grep -rw`, in
/// one pass over the files. A line containing two of the words appears once for each.
pub fn search(root: &Path, words: &[&str]) -> Scan {
    let deadline = Instant::now() + BUDGET;
    let words: Vec<&str> = words.iter().copied().filter(|w| !w.is_empty()).collect();
    let lines = Mutex::new(Vec::new());
    let stopped = AtomicBool::new(false);
    if let Some(finder) = (!words.is_empty())
        .then(|| AhoCorasick::new(&words).ok())
        .flatten()
    {
        // Started first so git lists them while the walk runs.
        let tracked = tracked_but_ignored(root);
        let scan = |file: &Path| {
            let Ok(data) = std::fs::read(file) else {
                stopped.store(true, Ordering::Relaxed);
                return;
            };
            let found = matches(&finder, &data);
            if !found.is_empty() {
                let path = rel_key(root, file).unwrap_or_else(|| file.display().to_string());
                let mut all = lines.lock().unwrap_or_else(|e| e.into_inner());
                all.extend(found.into_iter().map(|(word, line, code, member)| Line {
                    word,
                    path: path.clone(),
                    line,
                    code,
                    member,
                }));
            }
        };
        crate::index::walker(root).build_parallel().run(|| {
            let (scan, stopped) = (&scan, &stopped);
            Box::new(move |e| {
                if Instant::now() > deadline {
                    stopped.store(true, Ordering::Relaxed);
                    return ignore::WalkState::Quit;
                }
                let Ok(e) = e else {
                    stopped.store(true, Ordering::Relaxed);
                    return ignore::WalkState::Continue;
                };
                if e.file_type().is_some_and(|t| t.is_file()) {
                    scan(e.path());
                }
                ignore::WalkState::Continue
            })
        });
        // Committed before a `.gitignore` pattern covered them: git still searches them.
        let tracked = tracked.map(|c| wait_paths(root, c)).unwrap_or_default();
        for file in tracked {
            if Instant::now() > deadline {
                stopped.store(true, Ordering::Relaxed);
                break;
            }
            if file.is_file() {
                scan(&file);
            }
        }
    }
    let mut lines = lines.into_inner().unwrap_or_else(|e| e.into_inner());
    lines.sort_by(|a, b| (&a.path, a.line, a.word).cmp(&(&b.path, b.line, b.word)));
    Scan {
        lines,
        complete: !stopped.into_inner(),
    }
}

/// Tracked files that a `.gitignore` pattern matches, which the walk skips. Empty outside a
/// git repository.
fn tracked_but_ignored(root: &Path) -> Option<std::process::Child> {
    if !root.join(".git").exists() {
        return None;
    }
    std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args([
            "ls-files",
            "-z",
            "--cached",
            "--ignored",
            "--exclude-standard",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()
}

/// The paths a `tracked_but_ignored` listing printed, joined to `root`.
fn wait_paths(root: &Path, child: std::process::Child) -> Vec<std::path::PathBuf> {
    let Some(out) = child.wait_with_output().ok().filter(|o| o.status.success()) else {
        return Vec::new();
    };
    out.stdout
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .filter_map(|p| std::str::from_utf8(p).ok())
        .map(|p| root.join(p))
        .collect()
}

/// Word characters for `grep -w`: letters, digits and `_`, Unicode ones included (so a
/// match inside `caférun` is not a whole word, but one next to `—` or `“` is).
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The character ending just before `pos`, if it decodes.
fn char_before(data: &[u8], pos: usize) -> Option<char> {
    let from = pos.saturating_sub(4);
    (from..pos)
        .find_map(|i| std::str::from_utf8(&data[i..pos]).ok())
        .and_then(|s| s.chars().next_back())
}

/// The character starting at `pos`, if it decodes.
fn char_at(data: &[u8], pos: usize) -> Option<char> {
    let to = (pos + 4).min(data.len());
    (pos + 1..=to)
        .find_map(|i| std::str::from_utf8(&data[pos..i]).ok())
        .and_then(|s| s.chars().next())
}

/// Whether the match at `pos` is a member access or string key: `.word`, `?.word`, `["word"]`.
fn is_member(data: &[u8], pos: usize) -> bool {
    match pos.checked_sub(1).map(|i| data[i]) {
        Some(b'.') => true,
        Some(b'"' | b'\'' | b'`') => pos >= 2 && data[pos - 2] == b'[',
        _ => false,
    }
}

/// (word index, line number, trimmed line, member) for each line of `data` containing a
/// word, once per word and line.
fn matches(finder: &AhoCorasick, data: &[u8]) -> Vec<(usize, usize, String, bool)> {
    let mut out: Vec<(usize, usize, String, bool)> = Vec::new();
    if memchr::memchr(0, &data[..data.len().min(BINARY_PROBE)]).is_some() {
        return out;
    }
    let (mut line, mut counted) = (1, 0);
    // Overlapping, so `run` is still found in `run_x run` when `run_x` is also a word.
    for m in finder.find_overlapping_iter(data) {
        let (pos, word) = (m.start(), m.pattern().as_usize());
        if char_before(data, pos).is_some_and(is_word)
            || char_at(data, m.end()).is_some_and(is_word)
        {
            continue;
        }
        // Overlapping matches come in order of their end, so a start can move backwards.
        if pos >= counted {
            line += memchr::memchr_iter(b'\n', &data[counted..pos]).count();
        } else {
            line -= memchr::memchr_iter(b'\n', &data[pos..counted]).count();
        }
        counted = pos;
        let member = is_member(data, pos);
        if let Some(o) = out
            .iter_mut()
            .rev()
            .take_while(|o| o.1 == line)
            .find(|o| o.0 == word)
        {
            o.3 |= member;
            continue;
        }
        let start = memchr::memrchr(b'\n', &data[..pos]).map_or(0, |i| i + 1);
        let end = memchr::memchr(b'\n', &data[pos..]).map_or(data.len(), |i| pos + i);
        out.push((word, line, excerpt(&data[start..end]), member));
    }
    out.sort_by_key(|o| (o.1, o.0));
    out
}

fn excerpt(line: &[u8]) -> String {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.len() <= MAX_CODE {
        return text.to_string();
    }
    let cut = (0..=MAX_CODE)
        .rev()
        .find(|i| text.is_char_boundary(*i))
        .unwrap_or(0);
    format!("{}…", &text[..cut])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(data: &str, word: &str) -> Vec<(usize, String)> {
        matches(&AhoCorasick::new([word]).unwrap(), data.as_bytes())
            .into_iter()
            .map(|(_, line, code, _)| (line, code))
            .collect()
    }

    #[test]
    fn several_words_in_one_pass() {
        let ac = AhoCorasick::new(["run", "run_x", "go"]).unwrap();
        let got: Vec<_> = matches(&ac, b"go\nrun_x run\nrunning\ngo run\n")
            .into_iter()
            .map(|(w, l, _, _)| (w, l))
            .collect();
        // (word, line), by line then word; `running` is not a whole word.
        assert_eq!(got, [(2, 1), (0, 2), (1, 2), (0, 4), (2, 4)]);
    }

    #[test]
    fn whole_words_only_once_per_line() {
        let src = "run()\nrunner()\nrun(); run()\n// rerun\n  x.run_now(); a.run\n\"run\"\n";
        assert_eq!(
            found(src, "run"),
            [
                (1, "run()".to_string()),
                (3, "run(); run()".to_string()),
                (5, "x.run_now(); a.run".to_string()),
                (6, "\"run\"".to_string()),
            ]
        );
        assert!(found("caf\u{e9}run()", "run").is_empty());
        let members: Vec<bool> = matches(
            &AhoCorasick::new(["run"]).unwrap(),
            b"run()\nx.run()\nx?.run()\nx[\"run\"]()\nf(\"run\")\nrun(); y.run\n",
        )
        .into_iter()
        .map(|o| o.3)
        .collect();
        assert_eq!(members, [false, true, true, true, false, true]);
        assert_eq!(found("\u{201c}run\u{201d} \u{2014}run", "run").len(), 1);
        assert!(
            found("run\0()", "run").is_empty(),
            "binary files are skipped"
        );
    }

    #[test]
    fn searches_unindexed_files_and_respects_gitignore() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
        std::fs::create_dir(dir.path().join("out")).unwrap();
        std::fs::write(dir.path().join("out/x.js"), "setPalette()\n").unwrap();
        std::fs::write(dir.path().join("a.json"), "{\"fn\": \"setPalette\"}\n").unwrap();
        std::fs::write(dir.path().join("b.md"), "intro\nsee setPalette\n").unwrap();
        std::fs::create_dir(dir.path().join(".github")).unwrap();
        std::fs::write(dir.path().join(".github/ci.yml"), "run: setPalette\n").unwrap();
        std::fs::write(dir.path().join(".git/HEAD"), "setPalette\n").unwrap();
        // ripgrep's `.ignore` is not git's: git still sees c.txt.
        std::fs::write(dir.path().join(".ignore"), "c.txt\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "setPalette\n").unwrap();
        let scan = search(dir.path(), &["setPalette"]);
        assert!(scan.complete);
        // Codex review: a file committed before `.gitignore` covered it is still searched.
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(dir.path())
                .args(args)
                .output()
                .unwrap()
        };
        std::fs::remove_dir_all(dir.path().join(".git")).unwrap();
        git(&["init", "-q"]);
        std::fs::write(dir.path().join(".gitignore"), "").unwrap();
        git(&["add", "out/x.js"]);
        std::fs::write(dir.path().join(".gitignore"), "out/\n").unwrap();
        let tracked = search(dir.path(), &["setPalette"]);
        assert!(
            tracked.lines.iter().any(|l| l.path == "out/x.js"),
            "tracked file under an ignored folder"
        );
        assert!(tracked.lines.iter().all(|l| !l.path.starts_with(".git/")));
        let at: Vec<_> = scan
            .lines
            .iter()
            .map(|l| (l.path.as_str(), l.line))
            .collect();
        assert_eq!(
            at,
            [
                (".github/ci.yml", 1),
                ("a.json", 1),
                ("b.md", 2),
                ("c.txt", 1)
            ]
        );
    }
}
