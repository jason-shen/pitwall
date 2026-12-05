//! Where reviews are kept: `.pitwall/reviews/review-N.md` in the project,
//! numbered on from the ones already there. The app's Review button and the
//! daemon's review of each agent's work share the numbering.

use std::path::{Path, PathBuf};

pub fn dir(root: &Path) -> PathBuf {
    root.join(".pitwall").join("reviews")
}

/// The next review's file: one past the highest number there, so deleting
/// an old review doesn't hand its number to a new one.
pub fn next_path(root: &Path) -> PathBuf {
    let n = std::fs::read_dir(dir(root))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| number(&e.file_name().to_string_lossy()))
        .max()
        .unwrap_or(0)
        + 1;
    dir(root).join(format!("review-{n}.md"))
}

fn number(name: &str) -> Option<u32> {
    name.strip_prefix("review-")?
        .strip_suffix(".md")?
        .parse()
        .ok()
}

/// Keep `.pitwall/` (briefs, reviews) out of commits until you choose
/// otherwise.
pub fn ignore_folder(root: &Path) -> std::io::Result<()> {
    let dir = root.join(".pitwall");
    std::fs::create_dir_all(&dir)?;
    let ignore = dir.join(".gitignore");
    if !ignore.exists() {
        std::fs::write(
            &ignore,
            "# pitwall's briefs and reviews; delete this file to commit them\n*\n",
        )?;
    }
    Ok(())
}

/// What the reviewer decided, from the `VERDICT: PASS` or `VERDICT: FIX`
/// line it's asked to start with, and the review without that line. No
/// verdict counts as findings: better you look than it slips through.
pub fn verdict(reply: &str) -> (bool, String) {
    let text = reply.trim();
    // Some models fence the whole reply.
    let text = text
        .strip_prefix("```markdown")
        .or_else(|| text.strip_prefix("```md"))
        .map(|t| t.trim().strip_suffix("```").unwrap_or(t).trim())
        .unwrap_or(text);
    let mut pass = None;
    let mut kept = vec![];
    for (i, line) in text.lines().enumerate() {
        let l = line.trim().trim_matches(|c| c == '*' || c == '`').trim();
        if pass.is_none() && i < 6 {
            if let Some(v) = l
                .strip_prefix("VERDICT:")
                .or_else(|| l.strip_prefix("Verdict:"))
            {
                pass = Some(v.trim().eq_ignore_ascii_case("pass"));
                continue;
            }
        }
        kept.push(line);
    }
    (pass.unwrap_or(false), kept.join("\n").trim().to_string() + "\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_go_on_from_the_highest() {
        let root = std::env::temp_dir().join(format!("pitwall-reviews-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(next_path(&root).ends_with("review-1.md"));
        std::fs::create_dir_all(dir(&root)).unwrap();
        for f in ["review-1.md", "review-7.md", "review-x.md", "notes.md"] {
            std::fs::write(dir(&root).join(f), "").unwrap();
        }
        assert!(next_path(&root).ends_with("review-8.md"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_verdict_line_is_read_and_dropped() {
        let (pass, text) = verdict("VERDICT: PASS\n# Login fix\nAll good.");
        assert!(pass);
        assert_eq!(text, "# Login fix\nAll good.\n");
        let (pass, text) = verdict("```markdown\n**VERDICT: FIX**\n# Title\n- bug\n```");
        assert!(!pass);
        assert_eq!(text, "# Title\n- bug\n");
        // Nothing to go on: you look at it.
        assert!(!verdict("# Title\nLooks fine").0);
    }
}
