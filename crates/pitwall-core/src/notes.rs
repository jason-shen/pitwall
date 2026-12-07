//! Notes on a diff: a line or two over each change saying what it does,
//! written by the reviewer or by Explain and shown in Changes. They're for
//! you to read. They're kept in the repo's `.git` folder, which git doesn't
//! track, and never go to the agent.
//!
//! A note belongs to the lines a change adds and removes, not to line
//! numbers, so it stays put as code around it moves and is gone once the
//! change itself is edited.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::git::{self, Hunk};

/// The most change notes a repo keeps; the oldest go first.
const KEPT: usize = 3000;

/// How the model is asked to write notes. Each `@@` line of the diff it was
/// given ends with a label, from `label`.
pub const HOW: &str = "Each `@@` line of the diff ends with a label like [H3]. After \
everything else, write a line that is just `NOTES`, then:\n\
- for each file, one line `FILE <path>: <what changed in it and why, in one sentence>`;\n\
- for each labelled change, one line `H<n>: <what it does and why, in one or two short sentences>`. \
Write `H<n>!:` instead, with the surprise first, when it's a surprise: it does something the request didn't ask for, \
changes behaviour beyond its obvious purpose, or does something a reader could easily miss.\n\
Say what a change does, not what each line says. Leave out changes there's nothing to say \
about, like a moved import.";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Note {
    pub text: String,
    /// A surprise: not asked for, or easy to miss.
    #[serde(default)]
    pub flag: bool,
    /// When it was written, in ms. Notes written together share it.
    pub batch: i64,
}

#[derive(Serialize, Deserialize, Default, Debug)]
pub struct Store {
    #[serde(default)]
    pub hunks: HashMap<String, Note>,
    /// Each file's summary, by path.
    #[serde(default)]
    pub files: HashMap<String, Note>,
}

impl Store {
    /// A file's summary, when it was written with a note on one of the
    /// changes showing now. Otherwise it's about a version of the file
    /// that's gone.
    pub fn file_note(&self, file: &str, keys: &[String]) -> Option<&Note> {
        let n = self.files.get(file)?;
        keys.iter()
            .filter_map(|k| self.hunks.get(k))
            .any(|h| h.batch == n.batch)
            .then_some(n)
    }
}

#[derive(Default, Debug, PartialEq)]
pub struct Batch {
    pub hunks: Vec<(String, Note)>,
    pub files: Vec<(String, Note)>,
}

impl Batch {
    pub fn is_empty(&self) -> bool {
        self.hunks.is_empty() && self.files.is_empty()
    }
}

/// A change's key: its file and the lines it adds and removes. FNV-1a, so
/// the daemon and the app agree whatever they were built with.
pub fn key(h: &Hunk) -> String {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    let mut eat = |b: &[u8]| {
        for &x in b {
            hash ^= u64::from(x);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
    };
    eat(h.file.as_bytes());
    for l in h.body.iter().filter(|l| l.starts_with(['+', '-'])) {
        eat(b"\n");
        eat(l.as_bytes());
    }
    format!("{hash:016x}")
}

/// The diff with each change labelled `[H1]`, `[H2]` … at the end of its
/// `@@` line, and the key of each, in order.
pub fn label(diff: &str) -> (String, Vec<String>) {
    let keys: Vec<String> = git::parse(diff).hunks.iter().map(key).collect();
    let mut out = String::with_capacity(diff.len() + keys.len() * 6);
    let mut n = 0;
    for l in diff.lines() {
        out.push_str(l);
        if l.starts_with("@@") {
            n += 1;
            out.push_str(&format!(" [H{n}]"));
        }
        out.push('\n');
    }
    (out, keys)
}

fn is_marker(l: &str) -> bool {
    l.trim().trim_matches(|c: char| matches!(c, '#' | '*' | '`' | ':' | ' ')) == "NOTES"
}

/// A reply in two: what comes before its `NOTES` line, and the notes.
pub fn split(reply: &str) -> (String, Option<String>) {
    let lines: Vec<&str> = reply.lines().collect();
    match lines.iter().rposition(|l| is_marker(l)) {
        Some(i) => (
            lines[..i].join("\n").trim_end().to_string() + "\n",
            Some(lines[i + 1..].join("\n")),
        ),
        None => (reply.to_string(), None),
    }
}

/// The notes in what a model wrote after `NOTES`, for the changes `keys`
/// labelled. A line that isn't a note carries on the one before it.
pub fn parse(notes: &str, keys: &[String], batch: i64) -> Batch {
    let mut out = Batch::default();
    // Which list the last note went in, so a wrapped line can join it.
    let mut last: Option<bool> = None;
    for raw in notes.lines() {
        let l = raw
            .trim()
            .trim_start_matches(['-', '*', '•'])
            .trim()
            .trim_matches(|c| c == '*' || c == '`')
            .trim();
        if l.is_empty() {
            last = None;
            continue;
        }
        if let Some((path, text)) = l.strip_prefix("FILE ").and_then(|r| r.split_once(": ")) {
            let path = path.trim().trim_matches(|c| c == '`' || c == '*').to_string();
            out.files.push((path, note(text, false, batch)));
            last = Some(false);
            continue;
        }
        if let Some((n, flag, text)) = change_line(l) {
            match keys.get(n.wrapping_sub(1)) {
                Some(k) => {
                    out.hunks.push((k.clone(), note(text, flag, batch)));
                    last = Some(true);
                }
                None => last = None,
            }
            continue;
        }
        let list = match last {
            Some(true) => &mut out.hunks,
            Some(false) => &mut out.files,
            None => continue,
        };
        if let Some((_, n)) = list.last_mut() {
            n.text.push(' ');
            n.text.push_str(l);
        }
    }
    out
}

fn note(text: &str, flag: bool, batch: i64) -> Note {
    Note {
        text: text.trim().trim_matches('*').trim().to_string(),
        flag,
        batch,
    }
}

/// `H3: text` or `H3!: text`: the change's number, the flag, the text.
fn change_line(l: &str) -> Option<(usize, bool, &str)> {
    let rest = l.strip_prefix('H').or_else(|| l.strip_prefix("[H"))?;
    let digits = rest.find(|c: char| !c.is_ascii_digit())?;
    let n = rest[..digits].parse().ok()?;
    let rest = rest[digits..].trim_start_matches(']').trim_start();
    let (flag, rest) = match rest.strip_prefix('!') {
        Some(r) => (true, r.trim_start()),
        None => (false, rest),
    };
    Some((n, flag, rest.strip_prefix(':')?.trim()))
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default()
}

/// Where a repo's notes are kept: in the `.git` folder its worktrees share,
/// so every worktree sees them and git never picks them up.
pub fn path(dir: &Path) -> Option<PathBuf> {
    Some(git::common_dir(dir)?.join("pitwall").join("notes.json"))
}

pub fn load(path: &Path) -> Store {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

/// Add `batch` to the notes in `path`. Two reviews can finish together, so
/// one at a time, written whole and moved into place for the app to read.
pub fn save(path: &Path, batch: Batch) -> std::io::Result<()> {
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
    let mut s = load(path);
    s.hunks.extend(batch.hunks);
    s.files.extend(batch.files);
    if s.hunks.len() > KEPT {
        let mut ages: Vec<i64> = s.hunks.values().map(|n| n.batch).collect();
        ages.sort_unstable();
        // Whole batches go, so a change isn't left with half its file's notes.
        // One batch bigger than KEPT is kept all the same.
        let cut = ages[s.hunks.len() - KEPT];
        if ages.last().is_some_and(|&newest| cut < newest) {
            s.hunks.retain(|_, n| n.batch > cut);
            s.files.retain(|_, n| n.batch > cut);
        }
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(&s).map_err(std::io::Error::other)?)?;
    std::fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
--- a/src/a.rs\n\
+++ b/src/a.rs\n\
@@ -1,3 +1,3 @@ fn main() {\n\
 keep\n\
-old\n\
+new\n\
@@ -20,2 +20,3 @@\n\
 more\n\
+added\n";

    #[test]
    fn changes_are_labelled_in_order() {
        let (text, keys) = label(DIFF);
        assert_eq!(keys.len(), 2);
        assert!(text.contains("@@ -1,3 +1,3 @@ fn main() { [H1]\n"));
        assert!(text.contains("@@ -20,2 +20,3 @@ [H2]\n"));
        assert_ne!(keys[0], keys[1]);
    }

    #[test]
    fn a_key_ignores_line_numbers_and_context() {
        let moved = DIFF
            .replace("@@ -1,3 +1,3 @@ fn main() {", "@@ -40,3 +41,3 @@")
            .replace(" keep", " something else");
        assert_eq!(label(DIFF).1[0], label(&moved).1[0]);
        assert_ne!(label(DIFF).1[0], label(&DIFF.replace("+new", "+newer")).1[0]);
    }

    #[test]
    fn notes_are_read_after_the_marker() {
        let (_, keys) = label(DIFF);
        let reply = "VERDICT: PASS\n# Fine\nAll good.\n\n## NOTES\n\
- FILE `src/a.rs`: Renames the setting.\n\
- **H1:** Swaps old for new\n  so callers see the new name.\n\
H2!: Adds a line nobody asked for.\n\
H9: Not a change in this diff.\n";
        let (review, notes) = split(reply);
        assert_eq!(review, "VERDICT: PASS\n# Fine\nAll good.\n");
        let b = parse(&notes.unwrap(), &keys, 7);
        assert_eq!(b.files, vec![("src/a.rs".into(), note("Renames the setting.", false, 7))]);
        assert_eq!(b.hunks.len(), 2);
        assert_eq!(b.hunks[0], (keys[0].clone(), note("Swaps old for new so callers see the new name.", false, 7)));
        assert_eq!(b.hunks[1], (keys[1].clone(), note("Adds a line nobody asked for.", true, 7)));
    }

    #[test]
    fn a_reply_without_notes_is_left_whole() {
        let (review, notes) = split("VERDICT: FIX\n# Notes\nsee below");
        assert_eq!(review, "VERDICT: FIX\n# Notes\nsee below");
        assert!(notes.is_none());
    }

    #[test]
    fn a_file_summary_shows_only_beside_its_own_notes() {
        let mut s = Store::default();
        s.files.insert("a".into(), note("x", false, 5));
        s.hunks.insert("k1".into(), note("y", false, 5));
        s.hunks.insert("k2".into(), note("z", false, 4));
        assert!(s.file_note("a", &["k1".into()]).is_some());
        assert!(s.file_note("a", &["k2".into(), "gone".into()]).is_none());
    }

    #[test]
    fn saving_keeps_the_newest() {
        let dir = std::env::temp_dir().join(format!("pitwall-notes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = dir.join("notes.json");
        let batch = |b: i64, n: usize| Batch {
            hunks: (0..n).map(|i| (format!("{b}-{i}"), note("t", false, b))).collect(),
            files: vec![(format!("f{b}"), note("t", false, b))],
        };
        save(&p, batch(1, KEPT)).unwrap();
        save(&p, batch(2, 10)).unwrap();
        let s = load(&p);
        assert_eq!(s.hunks.len(), 10);
        assert!(s.files.contains_key("f2") && !s.files.contains_key("f1"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
