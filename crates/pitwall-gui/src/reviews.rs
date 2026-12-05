//! Each project's reviewer: an agent asked to look over the work and write
//! what it finds to `.pitwall/reviews/review-N.md`, numbered on from the
//! reviews already there.

use std::path::Path;

pub use pitwall_core::review::{dir, next_path};

/// One line: it's typed into an agent's prompt when the reviewer is already
/// running, and a newline there would submit it early.
pub fn prompt(path: &Path) -> String {
    format!(
        "Review the work in this repository; don't change any code. Look at what's been done: \
         `git status`, `git diff HEAD` and any new untracked files. If the working tree is clean, \
         review the latest commit instead (`git show HEAD`). Read the surrounding code as you need \
         to. Look for bugs, edge cases, security problems, missing tests and anything unclear. \
         Write the review as Markdown to {}: a title, a short summary of what changed and your \
         overall verdict, then findings ordered by severity, each with the file and line, what's \
         wrong, and a suggested fix. Say plainly if you found nothing worth changing. That file \
         is the only one you may write.",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_prompt_is_one_line() {
        assert!(!prompt(Path::new("/p/.pitwall/reviews/review-1.md")).contains('\n'));
    }
}
