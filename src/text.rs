//! Whole-word text search over the repository, so an agent can tell whether symbol results
//! are complete without running grep itself. It searches what ripgrep (and so Claude Code's
//! Grep tool) would: every file not ignored by git, skipping hidden and binary files.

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
}

pub struct Scan {
    /// Matching lines, sorted by path then line.
    pub lines: Vec<Line>,
    /// False when the search stopped early (time budget), so `lines` may be missing some.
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
        ignore::WalkBuilder::new(root).build_parallel().run(|| {
            let (finder, lines, stopped) = (finder.clone(), &lines, &stopped);
            Box::new(move |e| {
                if Instant::now() > deadline {
                    stopped.store(true, Ordering::Relaxed);
                    return ignore::WalkState::Quit;
                }
                let Ok(e) = e else {
                    return ignore::WalkState::Continue;
                };
                if !e.file_type().is_some_and(|t| t.is_file()) {
                    return ignore::WalkState::Continue;
                }
                let Ok(data) = std::fs::read(e.path()) else {
                    return ignore::WalkState::Continue;
                };
                let found = matches(&finder, &data);
                if !found.is_empty() {
                    let path =
                        rel_key(root, e.path()).unwrap_or_else(|| e.path().display().to_string());
                    let mut all = lines.lock().unwrap_or_else(|e| e.into_inner());
                    all.extend(found.into_iter().map(|(word, line, code)| Line {
                        word,
                        path: path.clone(),
                        line,
                        code,
                    }));
                }
                ignore::WalkState::Continue
            })
        });
    }
    let mut lines = lines.into_inner().unwrap_or_else(|e| e.into_inner());
    lines.sort_by(|a, b| (&a.path, a.line, a.word).cmp(&(&b.path, b.line, b.word)));
    Scan {
        lines,
        complete: !stopped.into_inner(),
    }
}

/// Word characters for `grep -w`: letters, digits and `_`. Non-ASCII bytes count as word
/// characters too, so a match inside a Unicode identifier is not a whole word.
fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b >= 0x80
}

/// (word index, line number, trimmed line) for each line of `data` containing a word, once
/// per word and line.
fn matches(finder: &AhoCorasick, data: &[u8]) -> Vec<(usize, usize, String)> {
    let mut out: Vec<(usize, usize, String)> = Vec::new();
    if memchr::memchr(0, &data[..data.len().min(BINARY_PROBE)]).is_some() {
        return out;
    }
    let (mut line, mut counted) = (1, 0);
    // Overlapping, so `run` is still found in `run_x run` when `run_x` is also a word.
    for m in finder.find_overlapping_iter(data) {
        let (pos, word) = (m.start(), m.pattern().as_usize());
        let before = pos.checked_sub(1).map(|i| data[i]);
        let after = data.get(m.end()).copied();
        if before.is_some_and(is_word) || after.is_some_and(is_word) {
            continue;
        }
        // Overlapping matches come in order of their end, so a start can move backwards.
        if pos >= counted {
            line += memchr::memchr_iter(b'\n', &data[counted..pos]).count();
        } else {
            line -= memchr::memchr_iter(b'\n', &data[pos..counted]).count();
        }
        counted = pos;
        if out
            .iter()
            .rev()
            .take_while(|o| o.1 == line)
            .any(|o| o.0 == word)
        {
            continue;
        }
        let start = memchr::memrchr(b'\n', &data[..pos]).map_or(0, |i| i + 1);
        let end = memchr::memchr(b'\n', &data[pos..]).map_or(data.len(), |i| pos + i);
        out.push((word, line, excerpt(&data[start..end])));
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
            .map(|(_, line, code)| (line, code))
            .collect()
    }

    #[test]
    fn several_words_in_one_pass() {
        let ac = AhoCorasick::new(["run", "run_x", "go"]).unwrap();
        let got: Vec<_> = matches(&ac, b"go\nrun_x run\nrunning\ngo run\n")
            .into_iter()
            .map(|(w, l, _)| (w, l))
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
        let scan = search(dir.path(), &["setPalette"]);
        assert!(scan.complete);
        let at: Vec<_> = scan
            .lines
            .iter()
            .map(|l| (l.path.as_str(), l.line))
            .collect();
        assert_eq!(at, [("a.json", 1), ("b.md", 2)]);
    }
}
