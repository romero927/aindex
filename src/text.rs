//! Whole-word text search over the repository, so an agent can tell whether symbol results
//! are complete without running grep itself. It searches what `git grep --untracked` would:
//! every file not ignored by git, plus tracked files that a `.gitignore` pattern matches,
//! hidden ones included, skipping binary files.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, UNIX_EPOCH};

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
    /// Whether it stopped at its time budget (otherwise a file or folder was unreadable).
    pub timed_out: bool,
    /// Files searched: read, or ruled out by their cached word filter.
    pub searched: usize,
}

/// A text search should never cost more than the lookup it checks.
const BUDGET: Duration = Duration::from_secs(3);
/// Longest source excerpt kept per line.
const MAX_CODE: usize = 160;
/// How much of a file is checked for NUL bytes to decide it is binary (as ripgrep does).
const BINARY_PROBE: usize = 8 * 1024;
/// Files with more distinct words than this get no filter and are always read: a filter
/// that size would cost more memory than it saves.
const MAX_FILTER_WORDS: usize = 1 << 16;
/// Files larger than this get no filter either, which bounds the memory a build takes.
const MAX_FILTER_BYTES: usize = 4 << 20;

/// The words in each file searched so far, as a Bloom filter keyed by the file's mtime and
/// size, so a search reads only the files that may contain a word instead of every file
/// (a folder of ~150 repos can take longer than the whole budget to read). Kept by the
/// server between calls.
#[derive(Default)]
pub struct Cache {
    /// Keyed by the file's own path, not the lossy display key, so two non-UTF-8 names
    /// cannot share an entry.
    files: Mutex<Arc<HashMap<PathBuf, Arc<Filed>>>>,
    /// Set while [`warm`] runs: searches then leave building filters to it rather than
    /// build the same ones at the same time.
    warming: AtomicBool,
}

/// One file's entry in the [`Cache`].
struct Filed {
    mtime_ns: u128,
    size: u64,
    filter: Filter,
}

enum Filter {
    /// Binary: never searched.
    Binary,
    /// Too many words to be worth a filter: always read.
    All,
    /// Bits set for each distinct word (see [`probes`]); a power of two long.
    Bloom(Box<[u64]>),
}

impl Filter {
    /// Built from the file's contents.
    fn of(data: &[u8]) -> Self {
        if is_binary(data) {
            return Filter::Binary;
        }
        if data.len() > MAX_FILTER_BYTES {
            return Filter::All;
        }
        let mut hashes = Vec::new();
        tokens(data, |h| hashes.push(h));
        hashes.sort_unstable();
        hashes.dedup();
        if hashes.len() > MAX_FILTER_WORDS {
            return Filter::All;
        }
        // About 10 bits a word: a false positive (a needless read) about 1% of the time.
        let words = (hashes.len() * 10).max(64).next_power_of_two() / 64;
        let mut bits = vec![0u64; words].into_boxed_slice();
        for h in hashes {
            for bit in probes(h, bits.len() * 64) {
                bits[bit / 64] |= 1 << (bit % 64);
            }
        }
        Filter::Bloom(bits)
    }

    /// Whether the file may contain one of the words, each given by its tokens' hashes;
    /// `None` stands for a word with no word characters, which a filter cannot rule out.
    fn may_contain(&self, words: &[Option<Vec<u64>>]) -> bool {
        match self {
            Filter::Binary => false,
            Filter::All => true,
            Filter::Bloom(bits) => words.iter().any(|w| {
                w.as_ref().is_none_or(|hs| {
                    hs.iter().all(|h| {
                        probes(*h, bits.len() * 64).all(|b| bits[b / 64] & (1 << (b % 64)) != 0)
                    })
                })
            }),
        }
    }
}

/// The bits a word hash sets in a filter of `len` bits (a power of two).
fn probes(h: u64, len: usize) -> impl Iterator<Item = usize> {
    let (a, b) = (h, (h >> 32) | 1);
    (0..7u64).map(move |i| (a.wrapping_add(i.wrapping_mul(b)) as usize) & (len - 1))
}

/// The hash of a word for filters, 8 bytes at a time (FxHash's step, then a murmur3
/// finish so both halves are usable for probes).
fn hash(t: &[u8]) -> u64 {
    const K: u64 = 0x517c_c1b7_2722_0a95;
    let mut h = t.len() as u64;
    let (chunks, rest) = t.as_chunks::<8>();
    for c in chunks {
        h = (h.rotate_left(5) ^ u64::from_le_bytes(*c)).wrapping_mul(K);
    }
    if !rest.is_empty() {
        let mut w = [0u8; 8];
        w[..rest.len()].copy_from_slice(rest);
        h = (h.rotate_left(5) ^ u64::from_le_bytes(w)).wrapping_mul(K);
    }
    h ^= h >> 33;
    h = h.wrapping_mul(0xff51_afd7_ed55_8ccd);
    h ^= h >> 33;
    h = h.wrapping_mul(0xc4ce_b9fe_1a85_ec53);
    h ^ (h >> 33)
}

/// ASCII bytes that are word characters, and bytes that start or continue a non-ASCII one.
const CLASS: [u8; 256] = {
    let mut t = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        let b = i as u8;
        t[i] = if b >= 0x80 {
            2
        } else if b.is_ascii_alphanumeric() || b == b'_' {
            1
        } else {
            0
        };
        i += 1;
    }
    t
};

/// The [`hash`] of each maximal run of word characters (see [`is_word`]) in `data`. A
/// whole-word match of a word is made of such runs, so a file without one of the word's
/// runs cannot contain it.
fn tokens(data: &[u8], mut f: impl FnMut(u64)) {
    let (mut i, mut start) = (0, None);
    while i < data.len() {
        let (word, len) = match CLASS[data[i] as usize] {
            1 => (true, 1),
            0 => (false, 1),
            _ => match char_at(data, i) {
                Some(c) => (is_word(c), c.len_utf8()),
                None => (false, 1),
            },
        };
        match (word, start) {
            (true, None) => start = Some(i),
            (false, Some(s)) => {
                f(hash(&data[s..i]));
                start = None;
            }
            _ => {}
        }
        i += len;
    }
    if let Some(s) = start {
        f(hash(&data[s..]));
    }
}

fn is_binary(data: &[u8]) -> bool {
    memchr::memchr(0, &data[..data.len().min(BINARY_PROBE)]).is_some()
}

/// Every line under `root` containing one of `words` as a whole word, like `grep -rw`, in
/// one pass over the files. A line containing two of the words appears once for each.
/// Files whose words `cache` already knows are read only if they may contain one; the rest
/// are read and added to it.
pub fn search(root: &Path, words: &[&str], cache: &Cache) -> Scan {
    scan(root, words, cache, Some(Instant::now() + BUDGET))
}

/// Read every file not yet in `cache`, with no time limit, so later searches start warm.
pub fn warm(root: &Path, cache: &Cache) {
    cache.warming.store(true, Ordering::SeqCst);
    scan(root, &[], cache, None);
    cache.warming.store(false, Ordering::SeqCst);
}

/// What [`Filter::may_contain`] looks for: each word's token hashes, `None` for a word
/// with no word characters.
fn needles(words: &[&str]) -> Vec<Option<Vec<u64>>> {
    words
        .iter()
        .map(|w| {
            let mut hs = Vec::new();
            tokens(w.as_bytes(), |h| hs.push(h));
            (!hs.is_empty()).then_some(hs)
        })
        .collect()
}

fn scan(root: &Path, words: &[&str], cache: &Cache, deadline: Option<Instant>) -> Scan {
    let words: Vec<&str> = words.iter().copied().filter(|w| !w.is_empty()).collect();
    let finder = (!words.is_empty())
        .then(|| AhoCorasick::new(&words).ok())
        .flatten();
    let needles = needles(&words);
    let known = lock(&cache.files).clone();
    let build = deadline.is_none() || !cache.warming.load(Ordering::SeqCst);
    let lines = Mutex::new(Vec::new());
    let added: Mutex<Vec<(PathBuf, Arc<Filed>)>> = Mutex::new(Vec::new());
    let seen: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    let stopped = AtomicBool::new(false);
    let timed_out = AtomicBool::new(false);
    let searched = AtomicUsize::new(0);
    let late = || deadline.is_some_and(|d| Instant::now() > d);
    // Started first so git lists them while the walk runs.
    let tracked = tracked_but_ignored(root);
    let scan = |file: &Path, meta: Option<std::fs::Metadata>| {
        let path = rel_key(root, file).unwrap_or_else(|| file.display().to_string());
        let stamped = meta.or_else(|| file.metadata().ok()).map(|m| stamp(&m));
        lock(&seen).push(file.to_path_buf());
        let cached = stamped.and_then(|(mtime, size)| {
            known
                .get(file)
                .filter(|f| mtime != 0 && f.mtime_ns == mtime && f.size == size)
        });
        if let Some(f) = cached {
            searched.fetch_add(1, Ordering::Relaxed);
            if finder.is_none() || !f.filter.may_contain(&needles) {
                return;
            }
        }
        let Ok(data) = std::fs::read(file) else {
            stopped.store(true, Ordering::Relaxed);
            return;
        };
        if cached.is_none() {
            searched.fetch_add(1, Ordering::Relaxed);
        }
        if cached.is_none() && build {
            // Only when the file is unchanged since its metadata was read, so a file
            // written meanwhile is not cached under a stamp that no longer describes it.
            if let Some((mtime, size)) = stamped
                && size == data.len() as u64
                && file.metadata().ok().map(|m| stamp(&m)) == Some((mtime, size))
            {
                // Built before taking the lock, which would otherwise build one at a time.
                let filed = Arc::new(Filed {
                    mtime_ns: mtime,
                    size,
                    filter: Filter::of(&data),
                });
                lock(&added).push((file.to_path_buf(), filed));
            }
        }
        let Some(finder) = &finder else { return };
        let found = matches(finder, &data);
        if !found.is_empty() {
            lock(&lines).extend(found.into_iter().map(|(word, line, code, member)| Line {
                word,
                path: path.clone(),
                line,
                code,
                member,
            }));
        }
    };
    crate::index::walker(root).build_parallel().run(|| {
        let (scan, stopped, late, timed_out) = (&scan, &stopped, &late, &timed_out);
        Box::new(move |e| {
            if late() {
                stopped.store(true, Ordering::Relaxed);
                timed_out.store(true, Ordering::Relaxed);
                return ignore::WalkState::Quit;
            }
            let Ok(e) = e else {
                stopped.store(true, Ordering::Relaxed);
                return ignore::WalkState::Continue;
            };
            if e.file_type().is_some_and(|t| t.is_file()) {
                scan(e.path(), e.metadata().ok());
            }
            ignore::WalkState::Continue
        })
    });
    // Committed before a `.gitignore` pattern covered them: git still searches them.
    let tracked = tracked.map(|c| wait_paths(root, c)).unwrap_or_default();
    for file in tracked {
        if late() {
            stopped.store(true, Ordering::Relaxed);
            timed_out.store(true, Ordering::Relaxed);
            break;
        }
        if file.is_file() {
            scan(&file, None);
        }
    }
    // Release this search's hold on the map, so updating it below does not copy it.
    drop(known);
    let complete = !stopped.into_inner();
    let added = added.into_inner().unwrap_or_else(|e| e.into_inner());
    // A full walk saw every file there is: the ones it did not see were deleted.
    let seen: Option<HashSet<PathBuf>> = complete.then(|| {
        seen.into_inner()
            .unwrap_or_else(|e| e.into_inner())
            .into_iter()
            .collect()
    });
    let mut slot = lock(&cache.files);
    let gone = |p: &PathBuf| seen.as_ref().is_some_and(|s| !s.contains(p));
    if !added.is_empty() || slot.keys().any(gone) {
        let files = Arc::make_mut(&mut slot);
        files.extend(added);
        files.retain(|p, _| !gone(p));
    }
    drop(slot);
    let mut lines = lines.into_inner().unwrap_or_else(|e| e.into_inner());
    lines.sort_by(|a, b| (&a.path, a.line, a.word).cmp(&(&b.path, b.line, b.word)));
    Scan {
        lines,
        complete,
        timed_out: timed_out.into_inner(),
        searched: searched.into_inner(),
    }
}

/// A file's (mtime in ns, size), which a cache entry must match to be used.
fn stamp(m: &std::fs::Metadata) -> (u128, u64) {
    let mtime = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    (mtime, m.len())
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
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
    if is_binary(data) {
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
        // `.ignore` leaves c.txt out of the text check as well as the index.
        std::fs::write(dir.path().join(".ignore"), "c.txt\n").unwrap();
        std::fs::write(dir.path().join("c.txt"), "setPalette\n").unwrap();
        let scan = search(dir.path(), &["setPalette"], &Cache::default());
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
        let tracked = search(dir.path(), &["setPalette"], &Cache::default());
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
        assert_eq!(at, [(".github/ci.yml", 1), ("a.json", 1), ("b.md", 2),]);
    }

    #[test]
    fn filter_never_rules_out_a_match() {
        let cases: &[(&str, &str)] = &[
            ("run()\n", "run"),
            ("x.run_now(); a.run\n", "run"),
            ("\u{201c}run\u{201d} \u{2014}run", "run"),
            ("let $store = 1;\nfoo($store)\n", "$store"),
            ("const caf\u{e9} = 1;\n", "caf\u{e9}"),
            ("a\u{2014}na\u{ef}ve_x\u{2014}b\n", "na\u{ef}ve_x"),
            (
                "very_long_identifier_name_over_eight_bytes = 2\n",
                "very_long_identifier_name_over_eight_bytes",
            ),
            ("a::b::c", "b"),
            ("tail_without_newline", "tail_without_newline"),
        ];
        for (data, word) in cases {
            let data = data.as_bytes();
            assert!(!found_bytes(data, word).is_empty(), "{word} is in the case");
            assert!(
                Filter::of(data).may_contain(&needles(&[word])),
                "the filter ruled out {word}"
            );
        }
        let invalid = b"bad \xff utf8 \xffword \xc3\n";
        assert!(!found_bytes(invalid, "word").is_empty());
        assert!(Filter::of(invalid).may_contain(&needles(&["word"])));
        // Words absent from a file are ruled out, beyond the rare false positive.
        let filter = Filter::of(b"alpha beta gamma\n");
        assert!(!filter.may_contain(&needles(&["delta"])));
        assert!(!filter.may_contain(&needles(&["alph"])));
        assert!(filter.may_contain(&needles(&["delta", "beta"])));
        // A word with no word characters cannot be ruled out; a binary file always is.
        assert!(filter.may_contain(&needles(&["+"])));
        assert!(!Filter::of(b"beta\0").may_contain(&needles(&["beta"])));
    }

    fn found_bytes(data: &[u8], word: &str) -> Vec<usize> {
        matches(&AhoCorasick::new([word]).unwrap(), data)
            .into_iter()
            .map(|o| o.1)
            .collect()
    }

    #[test]
    fn cache_follows_edits_and_deletions() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a.js"), dir.path().join("b.md"));
        std::fs::write(&a, "load()\n").unwrap();
        std::fs::write(&b, "nothing here\n").unwrap();
        let cache = Cache::default();
        let at = |scan: Scan| -> Vec<(String, usize)> {
            assert!(scan.complete);
            scan.lines.into_iter().map(|l| (l.path, l.line)).collect()
        };
        assert_eq!(
            at(search(dir.path(), &["load"], &cache)),
            [("a.js".into(), 1)]
        );
        assert_eq!(lock(&cache.files).len(), 2);
        // Warm: the same answer, with b.md ruled out by its filter.
        assert_eq!(
            at(search(dir.path(), &["load"], &cache)),
            [("a.js".into(), 1)]
        );
        std::fs::write(&b, "see\nload in the docs\n").unwrap();
        assert_eq!(
            at(search(dir.path(), &["load"], &cache)),
            [("a.js".into(), 1), ("b.md".into(), 2)]
        );
        std::fs::remove_file(&a).unwrap();
        assert_eq!(
            at(search(dir.path(), &["load"], &cache)),
            [("b.md".into(), 2)]
        );
        assert_eq!(lock(&cache.files).len(), 1, "deleted files leave the cache");
        warm(dir.path(), &cache);
        assert_eq!(lock(&cache.files).len(), 1);
    }
}
