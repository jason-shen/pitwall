//! Reviewing an agent's work each time it finishes a turn with changes: a
//! reviewer checks the change against what you asked for, and what it finds
//! goes back to the agent, through you or straight to it, until a review
//! passes. Runs here rather than in the app so an agent on auto keeps
//! going with the window closed.

use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use pitwall_core::config::AgentConfig;
use pitwall_core::proto::{ReviewInfo, ReviewState, TaskStatus};
use pitwall_core::review;
use tokio::io::AsyncWriteExt;

use super::task::Task;
use super::Daemon;

/// Findings handed straight back this many times in a row, then you're asked:
/// two models can disagree forever.
pub const AUTO_ROUNDS: u32 = 5;
/// A turn has to stay ended this long. You answering the agent straight
/// away shouldn't start a review of half-done work.
const SETTLE: Duration = Duration::from_secs(8);
/// The most diff put in the prompt; past it, the reviewer reads the files.
const MAX_DIFF: usize = 120_000;
const MAX_ASKED: usize = 30_000;

#[derive(Default)]
pub struct Track {
    pub info: Option<ReviewInfo>,
    /// The change last reviewed, so a turn that changed nothing isn't
    /// reviewed again.
    reviewed: Option<u64>,
    running: bool,
    /// Counts turn ends, so a review waiting out SETTLE knows another came.
    turn: u64,
    /// The agent's session transcript, from its hooks.
    pub transcript: Option<PathBuf>,
}

/// On unless turned off in Settings, which also stops agents already
/// running from being reviewed.
pub fn enabled() -> bool {
    pitwall_core::config::app_flag("review_agents").unwrap_or(true)
}

/// Whether a new agent hands findings back without asking, when nobody
/// chose for it.
pub fn auto_default() -> bool {
    pitwall_core::config::app_flag("review_auto").unwrap_or(false)
}

pub fn after_turn(d: &Arc<Daemon>, t: &Arc<Task>) {
    if t.host.is_some()
        || t.no_review.load(std::sync::atomic::Ordering::Relaxed)
        || !enabled()
        || t.review_place().is_none()
    {
        return;
    }
    let turn = {
        let mut r = t.review.lock().unwrap();
        r.turn += 1;
        r.turn
    };
    let (d, t) = (d.clone(), t.clone());
    tokio::spawn(async move {
        tokio::time::sleep(SETTLE).await;
        if let Err(e) = run(&d, &t, turn).await {
            tracing::warn!("review of {}: {e:#}", t.id);
            set(&d, &t, |r| {
                r.state = ReviewState::Failed;
                r.note = Some(format!("{e:#}"));
            });
        }
        t.review.lock().unwrap().running = false;
    });
}

async fn run(d: &Arc<Daemon>, t: &Arc<Task>, turn: u64) -> Result<()> {
    let info = t.info();
    let idle = matches!(info.status, TaskStatus::Idle) && info.turn_done;
    // Someone has to be there to fix what it finds.
    if !idle || !pitwall_core::agents::is_agent(&info) {
        return Ok(());
    }
    let Some((cwd, project, base)) = t.review_place() else {
        return Ok(());
    };
    {
        let mut r = t.review.lock().unwrap();
        let waiting = r
            .info
            .as_ref()
            .is_some_and(|i| i.state == ReviewState::Findings);
        if r.turn != turn || r.running || waiting {
            return Ok(());
        }
        r.running = true;
    }
    let (c2, b2) = (cwd.clone(), base.clone());
    let (diff, stat) = tokio::task::spawn_blocking(move || {
        let diff = pitwall_core::git::diff(&c2, &pitwall_core::git::DiffMode::Base(b2.clone()), None)
            .unwrap_or_default();
        let stat = std::process::Command::new("git")
            .args(["diff", "--stat", &b2])
            .current_dir(&c2)
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
            .unwrap_or_default();
        (diff, stat)
    })
    .await?;
    if diff.trim().is_empty() {
        return Ok(());
    }
    let print = {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        diff.hash(&mut h);
        h.finish()
    };
    if t.review.lock().unwrap().reviewed == Some(print) {
        return Ok(());
    }
    set(d, t, |r| {
        r.state = ReviewState::Reviewing;
        r.note = None;
    });

    let (labelled, keys) = pitwall_core::notes::label(&diff);
    let prompt = prompt(&objective(t), last_said(t).as_deref(), &labelled, &stat);
    let (reply, stood_in) = ask(d, &cwd, &prompt, false).await?;
    let (review_part, notes) = pitwall_core::notes::split(&reply);
    keep_notes(&cwd, notes.as_deref(), &keys).await;
    let (pass, text) = review::verdict(&review_part);
    let path = tokio::task::spawn_blocking(move || -> Result<PathBuf> {
        review::ignore_folder(&project)?;
        std::fs::create_dir_all(review::dir(&project))?;
        let path = review::next_path(&project);
        std::fs::write(&path, text)?;
        Ok(path)
    })
    .await??;
    t.review.lock().unwrap().reviewed = Some(print);
    let shown = path.display().to_string();
    d.audit.log(serde_json::json!({
        "source": "review", "event": "reviewed", "task": t.id, "pass": pass, "path": shown,
    }));

    if pass {
        set(d, t, |r| {
            r.state = ReviewState::Passed;
            r.round = 0;
            r.path = Some(shown.clone());
            r.note = stood_in;
        });
        return Ok(());
    }
    let round = t.review.lock().unwrap().info.as_ref().map_or(0, |i| i.round) + 1;
    let auto = t.review_auto.load(std::sync::atomic::Ordering::Relaxed);
    set(d, t, |r| {
        r.round = round;
        r.path = Some(shown.clone());
        r.state = ReviewState::Findings;
        r.note = stood_in;
        if auto && round > AUTO_ROUNDS {
            r.note = Some(format!(
                "{AUTO_ROUNDS} reviews in a row found something; have a look yourself"
            ));
        }
    });
    if auto && round <= AUTO_ROUNDS {
        hand_back(d, t).await?;
    }
    Ok(())
}

/// Type the latest review into the agent's prompt as something to fix.
pub async fn hand_back(d: &Arc<Daemon>, t: &Arc<Task>) -> Result<()> {
    let (path, round) = {
        let r = t.review.lock().unwrap();
        let i = r.info.as_ref().ok_or_else(|| anyhow!("{} has no review", t.id))?;
        (i.path.clone().unwrap_or_default(), i.round)
    };
    let line = format!(
        "[pitwall review {round}] A reviewer checked your work against what was asked and found \
         things to fix. They're in {path}. Read it, fix what's right, and say which findings you \
         left alone and why. pitwall reviews the work again when you're done."
    );
    let text = format!("review {round} is in {path}; fix what it found");
    if let Err(e) = d.deliver(t, Some("reviewer".into()), &line, text).await {
        set(d, t, |r| r.note = Some(format!("couldn't hand it back: {e:#}")));
        return Err(e);
    }
    set(d, t, |r| {
        r.state = ReviewState::HandedBack;
        r.note = None;
    });
    Ok(())
}

/// What you decided about findings that were waiting on you.
pub async fn answer(d: &Arc<Daemon>, t: &Arc<Task>, send: bool, auto: bool) -> Result<()> {
    let waiting = t
        .review
        .lock()
        .unwrap()
        .info
        .as_ref()
        .is_some_and(|i| i.state == ReviewState::Findings);
    if !waiting {
        bail!("{} has no review waiting on you", t.id);
    }
    if auto {
        t.review_auto.store(true, std::sync::atomic::Ordering::Relaxed);
        set(d, t, |r| {
            r.auto = true;
            // A fresh run of rounds before it asks you again.
            r.round = r.round.min(1);
        });
        d.saved_changed(t);
    }
    if send {
        hand_back(d, t).await
    } else {
        set(d, t, |r| r.state = ReviewState::Dismissed);
        Ok(())
    }
}

fn set(d: &Daemon, t: &Arc<Task>, f: impl FnOnce(&mut ReviewInfo)) {
    {
        let auto = t.review_auto.load(std::sync::atomic::Ordering::Relaxed);
        let mut r = t.review.lock().unwrap();
        let info = r.info.get_or_insert(ReviewInfo {
            state: ReviewState::Reviewing,
            round: 0,
            auto,
            path: None,
            note: None,
        });
        info.auto = auto;
        f(info);
    }
    d.emit_task(t);
}

/// What the agent was asked to do: the task it started with, its brief,
/// and what you typed to it since, from its transcript. Without a
/// transcript, the end of its screen.
fn objective(t: &Task) -> String {
    let mut out = vec![];
    if let Some(p) = t.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
        out.push(format!("The task it was started with:\n{}", p.trim()));
    }
    if let Some(b) = &t.brief {
        if let Ok(text) = std::fs::read_to_string(b) {
            out.push(format!("Its brief ({b}):\n{}", squeeze(&text, 20_000)));
        }
    }
    let transcript = t.review.lock().unwrap().transcript.clone();
    let asked: Vec<String> = transcript
        .and_then(|p| super::memory::learn::turns(&p).ok())
        .unwrap_or_default()
        .into_iter()
        .filter_map(|e| e.strip_prefix("User: ").map(str::to_string))
        // Its own tool errors come back as the user's turn.
        .filter(|e| !e.starts_with("[failed"))
        .collect();
    if !asked.is_empty() {
        out.push(format!(
            "What the user typed to it, oldest first:\n{}",
            keep_ends(&asked, MAX_ASKED)
        ));
    } else {
        out.push(format!(
            "There's no transcript of what the user typed to it. The end of its screen, which \
             may show the conversation:\n{}",
            t.tail_text(80).join("\n")
        ));
    }
    out.join("\n\n")
}

/// The agent's last message: what it says it did.
fn last_said(t: &Task) -> Option<String> {
    let path = t.review.lock().unwrap().transcript.clone()?;
    super::memory::learn::turns(&path)
        .ok()?
        .into_iter()
        .rev()
        .filter_map(|e| e.strip_prefix("Agent: ").map(str::to_string))
        .find(|e| !e.starts_with("[ran "))
        .map(|e| squeeze(&e, 4000))
}

/// The first request and as many of the latest as fit: the first says what
/// the job is, the latest what it's become.
fn keep_ends(asked: &[String], max: usize) -> String {
    let fmt = |i: usize, s: &str| format!("{}. {}", i + 1, squeeze(s, 4000));
    let first = fmt(0, &asked[0]);
    let mut tail = vec![];
    let mut used = first.len();
    for (i, s) in asked.iter().enumerate().skip(1).rev() {
        let e = fmt(i, s);
        if used + e.len() > max {
            tail.push("(earlier messages left out)".to_string());
            break;
        }
        used += e.len();
        tail.push(e);
    }
    tail.reverse();
    std::iter::once(first).chain(tail).collect::<Vec<_>>().join("\n")
}

fn squeeze(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

fn prompt(asked: &str, said: Option<&str>, diff: &str, stat: &str) -> String {
    let (diff, cut) = match diff.char_indices().nth(MAX_DIFF) {
        Some((i, _)) => (&diff[..i], true),
        None => (diff, false),
    };
    let said = said
        .map(|s| format!("## What the agent says it did\n\n{s}\n\n"))
        .unwrap_or_default();
    let cut = if cut {
        format!(
            "The diff is cut short. Every changed file:\n\n```\n{stat}```\n\nRead the ones \
             the diff doesn't reach.\n\n"
        )
    } else {
        String::new()
    };
    format!(
        "You are reviewing work a coding agent did in this git worktree. Don't change anything; \
         read files when you need more than the diff.\n\n\
         Judge two things:\n\
         1. Does the change do what the user asked for? Compare it with the requests below. \
         Look for parts of the request that are missing or only half done, things done \
         differently from what was asked, and changes nobody asked for.\n\
         2. Is the code right? Bugs, edge cases, security problems, missing or broken tests.\n\n\
         ## What the user asked for\n\n{asked}\n\n\
         {said}\
         ## The change (git diff against where the agent started)\n\n```diff\n{diff}\n```\n\n\
         {cut}\
         Reply with Markdown and nothing else. The first line must be exactly `VERDICT: PASS` \
         when the change does what was asked and nothing needs fixing, or `VERDICT: FIX` when \
         something should change. Then a `# ` title, a short summary of what changed and \
         whether it meets the request, then findings ordered by severity: the file and line, \
         what's wrong, and a fix. Only report what should change before this is merged, not \
         style preferences.\n\n{how}",
        how = pitwall_core::notes::HOW,
    )
}

/// Save the notes a reply had on the diff, for Changes to show. Losing
/// them isn't worth failing a review over.
async fn keep_notes(cwd: &Path, notes: Option<&str>, keys: &[String]) -> usize {
    let Some(notes) = notes else {
        return 0;
    };
    let batch = pitwall_core::notes::parse(notes, keys, pitwall_core::notes::now_ms());
    let n = batch.hunks.len() + batch.files.len();
    if batch.is_empty() {
        return 0;
    }
    let dir = cwd.to_path_buf();
    let saved = tokio::task::spawn_blocking(move || {
        let path = pitwall_core::notes::path(&dir).ok_or_else(|| anyhow!("not in a git repo"))?;
        pitwall_core::notes::save(&path, batch).map_err(anyhow::Error::from)
    })
    .await;
    match saved {
        Ok(Ok(())) => n,
        Ok(Err(e)) => {
            tracing::warn!("diff notes in {}: {e:#}", cwd.display());
            0
        }
        Err(e) => {
            tracing::warn!("diff notes: {e}");
            0
        }
    }
}

/// Explain a diff for Changes, without judging it: the agent's work since
/// it started when `base` is given, else what's staged and what isn't.
/// Returns how many notes it wrote.
pub async fn explain(d: &Arc<Daemon>, dir: PathBuf, base: Option<String>, task: Option<Arc<Task>>) -> Result<usize> {
    let d2 = dir.clone();
    let diff = tokio::task::spawn_blocking(move || -> Result<String> {
        use pitwall_core::git::{diff, DiffMode};
        Ok(match base {
            Some(b) => diff(&d2, &DiffMode::Base(b), None)?,
            None => diff(&d2, &DiffMode::Staged, None)? + &diff(&d2, &DiffMode::Unstaged, None)?,
        })
    })
    .await??;
    if diff.trim().is_empty() {
        bail!("there are no changes to explain");
    }
    let (labelled, keys) = pitwall_core::notes::label(&diff);
    let asked = task.as_ref().map(|t| objective(t));
    let (reply, _) = ask(d, &dir, &explain_prompt(asked.as_deref(), &labelled), true).await?;
    let notes = pitwall_core::notes::split(&reply).1.unwrap_or(reply);
    match keep_notes(&dir, Some(&notes), &keys).await {
        0 => bail!("the reply had no notes in it"),
        n => Ok(n),
    }
}

fn explain_prompt(asked: Option<&str>, diff: &str) -> String {
    let (diff, cut) = match diff.char_indices().nth(MAX_DIFF) {
        Some((i, _)) => (&diff[..i], "\n(The diff is cut short here.)\n"),
        None => (diff, ""),
    };
    let asked = asked
        .map(|a| format!("## What the user asked the agent for\n\n{a}\n\n"))
        .unwrap_or_default();
    format!(
        "Explain this git diff to the person about to review it, so they can read it faster. \
         Don't change anything, and don't judge whether it's good; read files when the diff \
         doesn't show enough to say what a change does.\n\n\
         {asked}\
         ## The diff\n\n```diff\n{diff}```\n{cut}\n\
         {how}\n\nWrite nothing before the `NOTES` line.",
        how = pitwall_core::notes::HOW,
    )
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum Kind {
    Claude,
    Codex,
    Agy,
}

pub(crate) fn kind_of(command: &str) -> Option<Kind> {
    match Path::new(command).file_name()?.to_str()? {
        "claude" => Some(Kind::Claude),
        "codex" => Some(Kind::Codex),
        "agy" => Some(Kind::Agy),
        _ => None,
    }
}

/// The agent that reviews: the Reviewer from Settings when pitwall can run
/// it headless, else Claude or Codex, whichever is installed, with a note
/// saying it stood in. Failing every turn over the choice would be worse.
fn reviewer(d: &Daemon) -> Result<(String, AgentConfig, Kind, Option<String>)> {
    let chosen = pitwall_core::config::app_str("reviewer_agent").unwrap_or_else(|| "claude".into());
    let config = |name: &str| {
        d.cfg
            .agents
            .get(name)
            .cloned()
            .or_else(|| pitwall_core::config::installed_agent(name))
    };
    let installed = |a: &AgentConfig| {
        Path::new(&a.command).is_absolute() || pitwall_core::shellenv::find(&a.command).is_some()
    };
    if let Some(a) = config(&chosen) {
        if let Some(k) = kind_of(&a.command) {
            return Ok((chosen, a, k, None));
        }
    }
    for name in ["claude", "codex"] {
        if let Some(a) = config(name).filter(installed) {
            if let Some(k) = kind_of(&a.command) {
                let note = format!(
                    "{chosen} can't review without a window, so {name} reviewed instead; \
                     pick claude, codex or agy as the Reviewer in Settings"
                );
                return Ok((name.to_string(), a, k, Some(note)));
            }
        }
    }
    bail!(
        "the reviewer runs {chosen}, and pitwall can only review with claude, codex or agy; \
         pick one of those as the Reviewer in Settings"
    )
}

/// Run the reviewer headless in the agent's worktree and return its reply,
/// and a note when another agent stood in for the one you picked.
/// `quick` is for explaining a diff, where a faster model will do.
async fn ask(d: &Daemon, cwd: &Path, prompt: &str, quick: bool) -> Result<(String, Option<String>)> {
    static ONE_AT_A_TIME: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(2);
    let _turn = ONE_AT_A_TIME.acquire().await?;
    let (name, agent, kind, note) = reviewer(d)?;
    let how = Headless {
        model: (quick && kind == Kind::Claude).then(|| "haiku".to_string()),
        web: false,
        what: "review",
    };
    let reply = headless(&name, &agent, kind, cwd, prompt, &how).await?;
    Ok((reply, note))
}

pub(crate) struct Headless {
    /// None for the agent's default.
    pub model: Option<String>,
    /// Let it search and read the web.
    pub web: bool,
    /// For errors: "took more than 20 minutes to {what}".
    pub what: &'static str,
}

/// Run one prompt through claude, codex or agy without a window and return
/// the reply. All of them read only: Claude gets just its reading tools,
/// Codex a read-only sandbox, agy its plan mode.
pub(crate) async fn headless(
    name: &str,
    agent: &AgentConfig,
    kind: Kind,
    cwd: &Path,
    prompt: &str,
    how: &Headless,
) -> Result<String> {
    static RUNS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let what = how.what;
    let program = super::task::resolve_command(&agent.command);
    let last = std::env::temp_dir().join(format!(
        "pitwall-{what}-{}-{}.md",
        std::process::id(),
        RUNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let mut cmd = tokio::process::Command::new(&program);
    let mut stdin = Some(prompt.to_string());
    match kind {
        Kind::Codex => {
            // --search belongs to codex itself, not to exec.
            if how.web {
                cmd.arg("--search");
            }
            cmd.args(["exec", "--sandbox", "read-only", "--ephemeral", "--skip-git-repo-check"]);
            if let Some(m) = &how.model {
                cmd.args(["-m", m]);
            }
            cmd.arg("--output-last-message").arg(&last).arg("-");
        }
        Kind::Claude => {
            let tools = if how.web {
                "Read,Grep,Glob,WebSearch,WebFetch"
            } else {
                "Read,Grep,Glob"
            };
            cmd.args(["-p", "--output-format", "json", "--tools", tools])
                .arg("--strict-mcp-config");
            if how.web {
                // Print mode can't ask, so the web tools need saying yes to here.
                cmd.args(["--allowedTools", "WebSearch,WebFetch"]);
            }
            if let Some(m) = &how.model {
                cmd.args(["--model", m]);
            }
        }
        // -p takes the prompt itself; it doesn't read stdin. In print mode
        // it can't ask to run a command and gives up with no output if it
        // tries, so it's told to stay with its file tools.
        Kind::Agy => {
            stdin = None;
            if let Some(m) = &how.model {
                cmd.args(["--model", m]);
            }
            cmd.args(["--mode", "plan", "--output-format", "text", "-p"]).arg(format!(
                "{prompt}\n\nDon't run shell commands: you can't be given permission here. \
                 Read and search files with your file tools."
            ));
        }
    }
    cmd.envs(&agent.env)
        .env("PITWALL_MEMORY_OFF", "1")
        .env_remove("PITWALL_TASK_ID")
        .current_dir(cwd)
        .stdin(if stdin.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = cmd.spawn().with_context(|| format!("start {program}"))?;
    if let (Some(text), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = pipe.write_all(text.as_bytes()).await;
            let _ = pipe.shutdown().await;
        });
    }
    let out = tokio::time::timeout(Duration::from_secs(20 * 60), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("{name} took more than 20 minutes to {what}"))??;
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    let last_line = |t: &str| {
        t.lines()
            .rfind(|l| !l.trim().is_empty())
            .unwrap_or("no output")
            .to_string()
    };
    if !out.status.success() {
        let _ = std::fs::remove_file(&last);
        let why = if stderr.trim().is_empty() { &stdout } else { &stderr };
        bail!("{name} failed: {}", last_line(why));
    }
    let reply = match kind {
        Kind::Codex => {
            let reply = std::fs::read_to_string(&last).unwrap_or(stdout);
            let _ = std::fs::remove_file(&last);
            reply
        }
        Kind::Claude => {
            let v: serde_json::Value = serde_json::from_str(stdout.trim())
                .with_context(|| format!("unexpected output from {name}"))?;
            let result = v["result"].as_str().unwrap_or_default().to_string();
            if v["is_error"] == true {
                bail!("{name}: {result}");
            }
            result
        }
        Kind::Agy => stdout,
    };
    // agy exits 0 with nothing on stdout when it gives up, and says why
    // on stderr.
    if reply.trim().is_empty() {
        bail!("{name} wrote nothing: {}", last_line(&stderr));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewers_are_known_by_their_program() {
        assert_eq!(kind_of("claude"), Some(Kind::Claude));
        assert_eq!(kind_of("/opt/homebrew/bin/codex"), Some(Kind::Codex));
        assert_eq!(kind_of("/Users/me/.local/bin/agy"), Some(Kind::Agy));
        assert_eq!(kind_of("gemini"), None);
    }

    #[test]
    fn the_first_request_and_the_latest_are_kept() {
        let asked: Vec<String> = (1..=50).map(|i| format!("request {i} {}", "x".repeat(50))).collect();
        let s = keep_ends(&asked, 600);
        assert!(s.starts_with("1. request 1 "));
        assert!(s.contains("(earlier messages left out)"));
        assert!(s.trim_end().ends_with(&format!("request 50 {}", "x".repeat(50))));
        assert!(!s.contains("request 2 "));
    }

    #[test]
    fn the_prompt_puts_the_request_first_and_asks_for_a_verdict() {
        let p = prompt("1. add a logout button", Some("Added it."), "+button", "");
        let asked = p.find("add a logout button").unwrap();
        assert!(asked < p.find("+button").unwrap());
        assert!(p.contains("VERDICT: PASS") && p.contains("VERDICT: FIX"));
        // Notes on each change come back in the same reply.
        assert!(p.contains("`NOTES`"));
        assert!(!p.contains("cut short"));
        let big = "+x\n".repeat(MAX_DIFF);
        assert!(prompt("a", None, &big, " a | 1 +\n").contains("cut short"));
    }
}
