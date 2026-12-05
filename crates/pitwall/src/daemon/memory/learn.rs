//! Learning from sessions: a small model reads the part of a transcript not
//! read yet and suggests what's worth keeping, plus a handoff for the branch.
//! Runs in the background after the hook has answered, one at a time.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use pitwall_core::paths;
use pitwall_core::proto::{MemoryKind, MemoryStatus, Push};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::{project_of, project_paths, scopes, New};
use crate::daemon::Daemon;

/// After a turn, only once this much more transcript has built up.
const AFTER_TURN: u64 = 40_000;
/// When a session compacts or ends, anything more than a few exchanges.
const AT_END: u64 = 3_000;
/// The most transcript read in one go; past this, only the newest.
const MAX_READ: u64 = 2_000_000;
/// The most of it the model is shown.
const MAX_DIGEST: usize = 60_000;
/// Too little said to learn anything from.
const MIN_DIGEST: usize = 600;

pub struct Learner {
    running: Mutex<HashSet<String>>,
    /// Sessions whose last run failed, so a missing `claude` isn't retried
    /// on every turn.
    failed: Mutex<HashMap<String, Instant>>,
    one_at_a_time: tokio::sync::Semaphore,
}

impl Learner {
    fn start(&self, session: &str) -> bool {
        if self
            .failed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session)
            .is_some_and(|t| t.elapsed() < Duration::from_secs(600))
        {
            return false;
        }
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(session.to_string())
    }

    fn done(&self, session: &str, ok: bool) {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session);
        let mut failed = self.failed.lock().unwrap_or_else(|e| e.into_inner());
        failed.retain(|_, t| t.elapsed() < Duration::from_secs(3600));
        if ok {
            failed.remove(session);
        } else {
            failed.insert(session.to_string(), Instant::now());
        }
    }
}

impl Default for Learner {
    fn default() -> Learner {
        Learner {
            running: Mutex::default(),
            failed: Mutex::default(),
            one_at_a_time: tokio::sync::Semaphore::new(1),
        }
    }
}

/// Learn from the session the hook is about, if enough is new. Returns at
/// once; the work goes on in the background.
pub fn maybe_learn(d: &Arc<Daemon>, task: Option<&str>, payload: &Value, event: &str) {
    let Some(k) = d.memory.clone() else { return };
    if !d.cfg.memory.learn {
        return;
    }
    let s = |key: &str| payload.get(key).and_then(Value::as_str).map(String::from);
    let (Some(session), Some(transcript), Some(cwd)) =
        (s("session_id"), s("transcript_path"), s("cwd"))
    else {
        return;
    };
    let Ok(size) = std::fs::metadata(&transcript).map(|m| m.len()) else {
        return;
    };
    let from = k.store.read_to(&session, &transcript).unwrap_or(0);
    let enough = if event == "Stop" { AFTER_TURN } else { AT_END };
    if size.saturating_sub(from) < enough || !k.learner.start(&session) {
        return;
    }
    let (d, task) = (d.clone(), task.map(String::from));
    tokio::spawn(async move {
        let ok = {
            let _turn = k.learner.one_at_a_time.acquire().await;
            match learn(&d, &session, &transcript, &cwd, from, task.as_deref()).await {
                Ok(n) => {
                    if n > 0 {
                        tracing::info!("learned {n} thing(s) from session {session}");
                    }
                    true
                }
                Err(e) => {
                    tracing::warn!("couldn't learn from session {session}: {e:#}");
                    false
                }
            }
        };
        k.learner.done(&session, ok);
    });
}

async fn learn(
    d: &Arc<Daemon>,
    session: &str,
    transcript: &str,
    cwd: &str,
    from: u64,
    task: Option<&str>,
) -> Result<usize> {
    let k = d.memory.clone().ok_or_else(|| anyhow!("memory is off"))?;
    let path = PathBuf::from(transcript);
    let (digest, read_to) = tokio::task::spawn_blocking(move || digest(&path, from)).await??;
    if digest.len() < MIN_DIGEST {
        k.store.set_read_to(session, transcript, read_to)?;
        return Ok(0);
    }
    let cwd = PathBuf::from(cwd);
    let project = project_of(&cwd);
    let key = project.display().to_string();
    let branch = pitwall_core::git::current_branch(&cwd);
    let known: Vec<String> = k
        .store
        .list(
            &scopes(&project),
            &[MemoryStatus::Active, MemoryStatus::Candidate],
        )?
        .into_iter()
        .filter(|m| m.kind != MemoryKind::Handoff)
        .take(80)
        .map(|m| m.text)
        .collect();
    let prompt = prompt(&project, branch.as_deref(), &known, &digest);
    let reply = ask(d, &prompt).await?;
    let learned = parse(&reply)?;

    let source = match task {
        Some(t) => format!("learned from {t}"),
        None => format!("learned from session {}", &session[..session.len().min(8)]),
    };
    let status = if d.cfg.memory.review {
        MemoryStatus::Candidate
    } else {
        MemoryStatus::Active
    };
    let commit = super::head(&project);
    let mut added = 0;
    for m in learned.memories {
        let paths = project_paths(&cwd, &project, &m.paths);
        let new = New {
            project: key.clone(),
            kind: m.kind,
            text: crate::daemon::redact::redact(&m.text),
            commit: (!paths.is_empty()).then(|| commit.clone()).flatten(),
            paths,
            branch: None,
            pinned: false,
            status,
            source: source.clone(),
        };
        match k.store.add(new) {
            Ok((_, false)) => added += 1,
            Ok((_, true)) => {}
            Err(e) => tracing::debug!("skipped a learned memory: {e:#}"),
        }
    }
    if let (Some(b), Some(h)) = (branch, learned.handoff) {
        k.store.add(New {
            project: key.clone(),
            kind: MemoryKind::Handoff,
            text: crate::daemon::redact::redact(&h),
            paths: vec![],
            branch: Some(b),
            pinned: false,
            status: MemoryStatus::Active,
            source: source.clone(),
            commit: commit.clone(),
        })?;
    }
    k.store.set_read_to(session, transcript, read_to)?;
    let _ = k.store.expire();
    d.emit(Push::MemoryChanged { project: key });
    Ok(added)
}

/// What was said and done in the transcript after byte `from`, as plain
/// text, and where the last whole line ended.
pub fn digest(path: &Path, from: u64) -> Result<(String, u64)> {
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let size = f.metadata()?.len();
    let start = if size.saturating_sub(from) > MAX_READ {
        size - MAX_READ
    } else {
        from.min(size)
    };
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::with_capacity((size - start) as usize);
    f.read_to_end(&mut buf)?;
    // Only whole lines: the agent may be halfway through writing the last.
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok((String::new(), from));
    };
    let mut body = &buf[..=end];
    // Started mid-line after skipping ahead.
    if start != from {
        if let Some(nl) = body.iter().position(|&b| b == b'\n') {
            body = &body[nl + 1..];
        }
    }
    let mut parts = vec![];
    for line in String::from_utf8_lossy(body).lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if let Some(p) = entry(&v) {
            parts.push(p);
        }
    }
    let text = parts.join("\n");
    Ok((squeeze(&text, MAX_DIGEST), start + end as u64 + 1))
}

/// The whole conversation in a transcript, one entry per message, each
/// starting `User: ` or `Agent: `. Only the last MAX_READ bytes are read.
pub fn turns(path: &Path) -> Result<Vec<String>> {
    let mut f = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let size = f.metadata()?.len();
    let start = size.saturating_sub(MAX_READ);
    f.seek(SeekFrom::Start(start))?;
    let mut buf = vec![];
    f.read_to_end(&mut buf)?;
    let text = String::from_utf8_lossy(&buf);
    let mut lines = text.lines();
    if start > 0 {
        lines.next();
    }
    Ok(lines
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter_map(|v| entry(&v))
        .collect())
}

/// One transcript line as text: Claude Code's (`type` user/assistant with a
/// `message`) or Codex's (`response_item` with a `payload`).
fn entry(v: &Value) -> Option<String> {
    if v.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let (role, content) = match v.get("type").and_then(Value::as_str)? {
        "user" | "assistant" => {
            let m = v.get("message")?;
            (m.get("role").and_then(Value::as_str)?, m.get("content")?)
        }
        "response_item" => {
            let p = v.get("payload")?;
            match p.get("type").and_then(Value::as_str)? {
                "message" => (p.get("role").and_then(Value::as_str)?, p.get("content")?),
                "function_call" => {
                    let name = p.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let args = p.get("arguments").and_then(Value::as_str).unwrap_or("");
                    return Some(format!("[ran {name}: {}]", one_line(args, 200)));
                }
                _ => return None,
            }
        }
        _ => return None,
    };
    let who = match role {
        "user" => "User",
        "assistant" => "Agent",
        _ => return None,
    };
    let mut out = vec![];
    match content {
        Value::String(s) => out.push(clean(s)),
        Value::Array(blocks) => {
            for b in blocks {
                match b.get("type").and_then(Value::as_str).unwrap_or("") {
                    "text" | "input_text" | "output_text" => {
                        if let Some(t) = b.get("text").and_then(Value::as_str) {
                            out.push(clean(t));
                        }
                    }
                    "tool_use" => {
                        let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let input = b.get("input").cloned().unwrap_or(Value::Null);
                        let what = [
                            "command",
                            "file_path",
                            "pattern",
                            "path",
                            "description",
                            "url",
                        ]
                        .iter()
                        .find_map(|k| input.get(*k).and_then(Value::as_str))
                        .unwrap_or("");
                        out.push(format!("[ran {name}: {}]", one_line(what, 200)));
                    }
                    // What failed is often what's worth remembering.
                    "tool_result" if b.get("is_error").and_then(Value::as_bool) == Some(true) => {
                        let t = match b.get("content") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(a)) => a
                                .iter()
                                .filter_map(|x| x.get("text").and_then(Value::as_str))
                                .collect::<Vec<_>>()
                                .join(" "),
                            _ => String::new(),
                        };
                        out.push(format!("[failed: {}]", one_line(&t, 300)));
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
    let text: Vec<String> = out.into_iter().filter(|s| !s.trim().is_empty()).collect();
    if text.is_empty() {
        return None;
    }
    let joined = text.join("\n");
    Some(format!("{who}: {}", squeeze(&joined, 2500)))
}

/// Without the reminders and command wrappers the agent's harness adds.
fn clean(s: &str) -> String {
    let mut out = s.to_string();
    for (open, close) in [
        ("<system-reminder>", "</system-reminder>"),
        ("<local-command-stdout>", "</local-command-stdout>"),
        ("<command-message>", "</command-message>"),
        ("<pitwall-memory", "</pitwall-memory>"),
    ] {
        while let Some(a) = out.find(open) {
            let Some(b) = out[a..].find(close) else {
                out.truncate(a);
                break;
            };
            out.replace_range(a..a + b + close.len(), "");
        }
    }
    out.trim().to_string()
}

fn one_line(s: &str, max: usize) -> String {
    let s: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    squeeze(&s, max)
}

/// At most `max` bytes: the start and the end, which say most about a
/// session (what was asked, and how it ended).
fn squeeze(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let head = max / 5;
    let mut a = head;
    while !s.is_char_boundary(a) {
        a -= 1;
    }
    let mut b = s.len() - (max - head);
    while !s.is_char_boundary(b) {
        b += 1;
    }
    format!("{}\n[…]\n{}", &s[..a], &s[b..])
}

fn prompt(project: &Path, branch: Option<&str>, known: &[String], digest: &str) -> String {
    let known = if known.is_empty() {
        "(nothing yet)".to_string()
    } else {
        known
            .iter()
            .map(|k| format!("- {}", one_line(k, 300)))
            .collect::<Vec<_>>()
            .join("\n")
    };
    format!(
        "You keep the long-term memory of a software project, so that coding agents working on it \
later start out knowing what earlier sessions learned.

Below is part of a session transcript from the project at {project}{branch}. Pick out what a \
future session would want to know and could not easily see from the code or the git history:
- decisions, and the reason for them
- conventions this project follows
- gotchas: things that broke, misled, or took a while to find out, and what fixed them
- facts about the setup, the environment or the user's preferences that matter for the work

Leave out: what the code, README or commit messages already say; a step-by-step account of what \
was done; things only true for this one task; guesses; secrets, tokens and passwords.

Already remembered (don't repeat these; if the session shows one is wrong, add a memory that \
corrects it):
{known}

Also write a handoff: two to four sentences on where this work stands, what's done, what's \
left, and what the next session should pick up first. Use an empty string if nothing was worked on.

Reply with one JSON object and nothing else, no prose and no code fence:
{{\"memories\": [{{\"kind\": \"decision|convention|gotcha|fact\", \"text\": \"...\", \"paths\": [\"relative/path\"]}}], \"handoff\": \"...\"}}
Each memory is one fact in one or two plain sentences that make sense on their own; paths are \
the files it's about, if any. At most 6. An empty list is a good answer when nothing qualifies.

<transcript>
{digest}
</transcript>",
        project = project.display(),
        branch = branch.map(|b| format!(" (branch {b})")).unwrap_or_default(),
    )
}

struct Learned {
    memories: Vec<Found>,
    handoff: Option<String>,
}

struct Found {
    kind: MemoryKind,
    text: String,
    paths: Vec<String>,
}

/// The model's JSON, wherever it put it, checked item by item: one bad
/// item is dropped, not the lot.
fn parse(reply: &str) -> Result<Learned> {
    let (Some(a), Some(b)) = (reply.find('{'), reply.rfind('}')) else {
        bail!("no JSON in the reply: {}", one_line(reply, 200));
    };
    let v: Value = serde_json::from_str(&reply[a..=b])
        .with_context(|| format!("unreadable JSON: {}", one_line(reply, 200)))?;
    let memories = v
        .get("memories")
        .and_then(Value::as_array)
        .map(|a| a.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|m| {
            let text = m.get("text")?.as_str()?.trim().to_string();
            let n = text.chars().count();
            if !(12..=600).contains(&n) {
                return None;
            }
            let kind = m
                .get("kind")
                .and_then(Value::as_str)
                .and_then(MemoryKind::parse)
                .filter(|k| !matches!(k, MemoryKind::Handoff | MemoryKind::Note))
                .unwrap_or(MemoryKind::Fact);
            let paths = m
                .get("paths")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|p| p.trim().trim_start_matches("./").to_string())
                        .filter(|p| !p.is_empty() && !p.split('/').any(|c| c == ".."))
                        .take(8)
                        .collect()
                })
                .unwrap_or_default();
            Some(Found { kind, text, paths })
        })
        .take(8)
        .collect();
    let handoff = v
        .get("handoff")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_string())
        .filter(|s| s.chars().count() >= 12)
        .map(|s| squeeze(&s, 1200));
    Ok(Learned { memories, handoff })
}

/// Run the learning agent headless on `prompt` and return what it said.
async fn ask(d: &Daemon, prompt: &str) -> Result<String> {
    let name = &d.cfg.memory.learn_agent;
    let agent = d
        .cfg
        .agents
        .get(name)
        .ok_or_else(|| anyhow!("no agent `{name}` in [agents] to learn with"))?;
    let program = crate::daemon::task::resolve_command(&agent.command);
    let dir = paths::memory_runs();
    std::fs::create_dir_all(&dir)?;
    let mut cmd = tokio::process::Command::new(&program);
    let codex = agent.hooks.as_deref() == Some("codex")
        || Path::new(&program)
            .file_name()
            .is_some_and(|n| n == "codex");
    if codex {
        // The prompt comes on stdin; the last message is what it prints.
        cmd.args(["exec", "--skip-git-repo-check", "-"]);
    } else {
        // No tools, MCP servers or settings: it reads only what it's given.
        // Your CLAUDE.md would otherwise turn up in the handoff as if the
        // session had said it.
        cmd.arg("-p")
            .args(["--model", &d.cfg.memory.learn_model])
            .args(["--output-format", "json", "--tools", ""])
            .args(["--strict-mcp-config", "--setting-sources", ""]);
    }
    cmd.envs(&agent.env)
        // pitwall's hooks would hand it memories and learn from it in turn.
        .env("PITWALL_MEMORY_OFF", "1")
        .env_remove("PITWALL_TASK_ID")
        .current_dir(&dir)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().with_context(|| format!("start {program}"))?;
    let mut stdin = child.stdin.take().expect("piped");
    let text = prompt.to_string();
    tokio::spawn(async move {
        let _ = stdin.write_all(text.as_bytes()).await;
        let _ = stdin.shutdown().await;
    });
    let out = tokio::time::timeout(Duration::from_secs(300), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("{program} took more than five minutes"))??;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        let why = err
            .lines()
            .chain(stdout.lines())
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("no output");
        bail!("{program} failed: {}", one_line(why, 300));
    }
    if codex {
        return Ok(stdout);
    }
    // --output-format json: {"type":"result","is_error":…,"result":"…"}
    let v: Value = serde_json::from_str(stdout.trim())
        .with_context(|| format!("unexpected output: {}", one_line(&stdout, 200)))?;
    let result = v.get("result").and_then(Value::as_str).unwrap_or_default();
    if v.get("is_error").and_then(Value::as_bool) == Some(true) {
        bail!("{program}: {}", one_line(result, 300));
    }
    Ok(result.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn transcripts_read_as_a_conversation() {
        let tmp = std::env::temp_dir().join(format!("pitwall-learn-{}.jsonl", std::process::id()));
        let lines = [
            json!({"type": "user", "message": {"role": "user", "content": "Why does the build fail on Linux?<system-reminder>noise</system-reminder>"}}),
            json!({"type": "user", "isMeta": true, "message": {"role": "user", "content": "caveat"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "thinking", "thinking": "hmm"},
                {"type": "text", "text": "Checking the linker."},
                {"type": "tool_use", "name": "Bash", "input": {"command": "cargo build\n--release"}}
            ]}}),
            json!({"type": "user", "message": {"role": "user", "content": [
                {"type": "tool_result", "is_error": true, "content": "error: linker `cc` not found"},
                {"type": "tool_result", "content": "fine output"}
            ]}}),
            json!({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Codex says hi"}]}}),
            json!({"type": "summary", "summary": "x"}),
        ];
        let mut text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        // Half a line the agent is still writing.
        text.push_str("{\"type\": \"user\", \"mess");
        std::fs::write(&tmp, &text).unwrap();
        let (got, to) = digest(&tmp, 0).unwrap();
        assert_eq!(
            got,
            "User: Why does the build fail on Linux?\n\
             Agent: Checking the linker.\n[ran Bash: cargo build --release]\n\
             User: [failed: error: linker `cc` not found]\n\
             Agent: Codex says hi"
        );
        assert_eq!(to as usize, text.rfind('\n').unwrap() + 1);
        // Nothing new after that.
        let (again, to2) = digest(&tmp, to).unwrap();
        assert!(again.is_empty());
        assert_eq!(to2, to);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn replies_are_checked_item_by_item() {
        let got = parse(
            "Here you go:\n```json\n{\"memories\": [\
             {\"kind\": \"gotcha\", \"text\": \"The linker is missing on the Linux box; install build-essential.\", \"paths\": [\"./Makefile\", \"../etc/passwd\"]},\
             {\"kind\": \"weird\", \"text\": \"Unknown kinds count as facts about the setup.\"},\
             {\"kind\": \"fact\", \"text\": \"short\"},\
             {\"text\": 5}\
             ], \"handoff\": \"Build fixed; release script still untested.\"}\n```",
        )
        .unwrap();
        assert_eq!(got.memories.len(), 2);
        assert_eq!(got.memories[0].kind, MemoryKind::Gotcha);
        assert_eq!(got.memories[0].paths, vec!["Makefile".to_string()]);
        assert_eq!(got.memories[1].kind, MemoryKind::Fact);
        assert_eq!(
            got.handoff.as_deref(),
            Some("Build fixed; release script still untested.")
        );
        assert!(parse("no json here").is_err());
        let empty = parse("{\"memories\": [], \"handoff\": \"\"}").unwrap();
        assert!(empty.memories.is_empty() && empty.handoff.is_none());
    }

    #[test]
    fn long_text_keeps_its_start_and_end() {
        let s = format!("START{}END", "x".repeat(1000));
        let got = squeeze(&s, 100);
        assert!(got.starts_with("START") && got.ends_with("END") && got.len() < 120);
    }
}
