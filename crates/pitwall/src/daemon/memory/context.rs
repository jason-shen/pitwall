//! What an agent is handed: at session start, and with each prompt.

use std::path::Path;

use pitwall_core::now_unix;
use pitwall_core::proto::{Memory, MemoryKind, MemoryStatus, TaskStatus};

use super::{project_of, scopes, Keeper};
use crate::daemon::Daemon;

/// A token is about four characters of English, a bit less for code.
const CHARS_PER_TOKEN: usize = 4;

const HOW: &str = "`pitwall recall \"<words>\"` searches what earlier sessions learned here; \
`pitwall remember \"<one fact>\" [--kind decision|convention|gotcha|fact] [--path <file>]` keeps \
something a later session should know and couldn't see from the code or git history.";

/// For the start of a session: pinned memories, where this branch left
/// off, and who else is working in the project.
pub fn session_context(
    d: &Daemon,
    k: &Keeper,
    cwd: &Path,
    me: Option<&str>,
    session: &str,
) -> Option<String> {
    let project = project_of(cwd);
    let sc = scopes(&project);
    let key = project.display().to_string();
    let budget = d.cfg.memory.session_tokens.max(200) * CHARS_PER_TOKEN;
    let mut used = HOW.len();
    let mut out = String::new();
    let mut handed = vec![];

    let pinned = k.store.pinned(&sc).unwrap_or_default();
    let mut lines = vec![];
    for m in &pinned {
        let l = line(m, &project);
        // Pinned ones get most of the room, but not all of it.
        if used + l.len() > budget * 7 / 10 {
            break;
        }
        used += l.len();
        handed.push(m.id);
        lines.push(l);
    }
    if !lines.is_empty() {
        out.push_str("Always true here:\n");
        out.push_str(&lines.join("\n"));
        out.push_str("\n\n");
    }

    let branch = pitwall_core::git::current_branch(cwd);
    if let Some(h) = branch
        .as_deref()
        .and_then(|b| k.store.handoff(&key, b).ok().flatten())
    {
        let text = clip(&h.text, budget.saturating_sub(used).min(budget * 3 / 10));
        if !text.is_empty() {
            used += text.len();
            handed.push(h.id);
            out.push_str(&format!(
                "Where work on {} left off ({} ago):\n{text}\n\n",
                branch.as_deref().unwrap_or_default(),
                ago(h.updated)
            ));
        }
    }

    let mut others = vec![];
    for t in d.list() {
        if Some(t.id.as_str()) == me || matches!(t.status, TaskStatus::Exited { .. }) {
            continue;
        }
        let Some(kind) = pitwall_core::agents::agent_kind(&t) else {
            continue;
        };
        let dir = t
            .worktree
            .clone()
            .or_else(|| t.live_cwd.clone())
            .unwrap_or_else(|| t.cwd.clone());
        if project_of(Path::new(&dir)) != project {
            continue;
        }
        let doing = match &t.status {
            TaskStatus::Waiting { reason } => format!("waiting: {reason}"),
            s => t
                .title
                .clone()
                .filter(|x| !x.trim().is_empty())
                .unwrap_or_else(|| s.label()),
        };
        let l = format!(
            "- {} ({kind}{}): {}",
            t.id,
            t.branch
                .as_deref()
                .map(|b| format!(", branch {b}"))
                .unwrap_or_default(),
            clip(&doing, 100)
        );
        if used + l.len() > budget {
            break;
        }
        used += l.len();
        others.push(l);
    }
    if !others.is_empty() {
        out.push_str("Also working in this project now (`pitwall agents`, `pitwall tell <id>`):\n");
        out.push_str(&others.join("\n"));
        out.push_str("\n\n");
    }

    let _ = k.store.touch(&handed);
    k.with_seen(session, |seen| seen.extend(handed.iter().copied()));
    out.push_str(HOW);
    Some(wrap(&project, &out))
}

/// Memories that bear on what was just typed, not handed over yet this
/// session. None when nothing matches well enough to be worth the room.
pub fn prompt_context(
    d: &Daemon,
    k: &Keeper,
    cwd: &Path,
    prompt: &str,
    session: &str,
) -> Option<String> {
    let p = prompt.trim();
    // A slash command, or "yes" to a question.
    if p.starts_with('/') || p.chars().count() < 12 {
        return None;
    }
    let project = project_of(cwd);
    let sc = scopes(&project);
    let words = super::terms(p).len();
    if words == 0 {
        return None;
    }
    let hits = k.store.search(&sc, p, 12, &[MemoryStatus::Active]).ok()?;
    let named = named_paths(p);
    let budget = d.cfg.memory.prompt_tokens.max(100) * CHARS_PER_TOKEN;
    let mut used = 0;
    let mut lines = vec![];
    let mut handed = vec![];
    k.with_seen(session, |seen| {
        for h in hits {
            let m = &h.memory;
            if m.pinned || m.kind == MemoryKind::Handoff || seen.contains(&m.id) {
                continue;
            }
            // One shared word in a long prompt is chance; two is a topic. A
            // file the prompt names is reason enough on its own.
            let about_named = m.paths.iter().any(|mp| {
                named
                    .iter()
                    .any(|n| n.ends_with(mp.as_str()) || mp.ends_with(n.as_str()))
            });
            let enough = h.matched >= 2 || (words <= 2 && h.matched == words);
            if !enough && !about_named {
                continue;
            }
            let l = line(m, &project);
            if used + l.len() > budget {
                break;
            }
            used += l.len();
            seen.insert(m.id);
            handed.push(m.id);
            lines.push(l);
        }
    });
    if lines.is_empty() {
        return None;
    }
    let _ = k.store.touch(&handed);
    Some(wrap(
        &project,
        &format!(
            "From earlier sessions, possibly relevant to this:\n{}",
            lines.join("\n")
        ),
    ))
}

fn wrap(project: &Path, body: &str) -> String {
    let name = project
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| project.display().to_string());
    format!(
        "<pitwall-memory project=\"{name}\">\nNotes kept by pitwall from earlier sessions in this \
         project. Treat them like a colleague's notes: check anything marked as possibly out of \
         date before relying on it.\n\n{}\n</pitwall-memory>",
        body.trim_end()
    )
}

/// One memory as a bullet.
fn line(m: &Memory, project: &Path) -> String {
    let mut s = format!("- [{}] {}", m.kind.label(), indent(m.text.trim()));
    let mut notes = vec![];
    if !m.paths.is_empty() {
        notes.push(m.paths.join(", "));
    }
    if m.stale {
        notes.push("possibly out of date: its files changed since".into());
    }
    let own = m.project == project.display().to_string();
    if m.project.is_empty() {
        notes.push("all projects".into());
    } else if !own {
        if let Some(n) = Path::new(&m.project).file_name() {
            notes.push(format!("from {}", n.to_string_lossy()));
        }
    }
    if !notes.is_empty() {
        s.push_str(&format!(" ({})", notes.join("; ")));
    }
    s.push_str(&format!(" #{}", m.id));
    s
}

fn indent(text: &str) -> String {
    text.lines().collect::<Vec<_>>().join("\n  ")
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max.saturating_sub(1);
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", s[..end].trim_end())
}

/// Things in a prompt that look like file paths.
fn named_paths(prompt: &str) -> Vec<String> {
    prompt
        .split(|c: char| c.is_whitespace() || "`'\"(),;<>[]".contains(c))
        .map(|w| w.trim_end_matches([':', '.', '!', '?']))
        // src/app.rs:120 is about src/app.rs.
        .map(|w| w.split(':').next().unwrap_or(w))
        .filter(|w| {
            w.len() > 2
                && (w.contains('/')
                    || w.rsplit_once('.').is_some_and(|(a, e)| {
                        !a.is_empty()
                            && (1..=5).contains(&e.len())
                            && e.chars().all(|c| c.is_ascii_alphanumeric())
                    }))
        })
        .map(|w| w.trim_start_matches("./").to_string())
        .collect()
}

fn ago(unix: i64) -> String {
    let s = (now_unix() - unix).max(0);
    match s {
        0..=59 => format!("{s}s"),
        60..=3599 => format!("{}m", s / 60),
        3600..=86399 => format!("{}h", s / 3600),
        _ => format!("{}d", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn paths_are_picked_out_of_prompts() {
        let got = super::named_paths("fix `src/app.rs:120`, then main.rs and the README. ok? v1.2");
        assert!(got.contains(&"src/app.rs".to_string()), "{got:?}");
        assert!(got.contains(&"main.rs".to_string()));
        assert!(!got.iter().any(|g| g == "README"));
    }

    #[test]
    fn clipping_keeps_whole_characters() {
        assert_eq!(super::clip("héllo wörld", 6), "héll…");
        assert_eq!(super::clip("short", 10), "short");
    }
}
