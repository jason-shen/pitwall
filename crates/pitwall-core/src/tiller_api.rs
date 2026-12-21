//! What tillerd answers, typed, and the calls that ask for it. The shapes are
//! Tiller's docs/PROTOCOL.md; everything is lenient, so a field a newer host
//! adds or an older one leaves out doesn't fail the whole reply.

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tiller::Link;

/// Each element of `v` that reads as a `T`.
pub fn list<T: DeserializeOwned>(v: &Value) -> Vec<T> {
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|x| serde_json::from_value(x.clone()).ok())
        .collect()
}

fn one<T: DeserializeOwned + Default>(v: Value) -> T {
    serde_json::from_value(v).unwrap_or_default()
}

/// What `hello` says about the host.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct HostInfo {
    pub hostname: String,
    pub name: String,
    pub os: String,
    pub user: String,
    pub home: String,
    pub host_id: String,
}

#[derive(Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AgentState {
    Working,
    Waiting,
    Ended,
    #[default]
    #[serde(other)]
    Idle,
}

/// An agent session on the host, from `agents.list` and `agent.state`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Agent {
    pub session_id: String,
    /// claude, codex, opencode and so on.
    pub agent: String,
    pub cwd: String,
    pub project: String,
    pub pane: Option<u32>,
    pub state: AgentState,
    pub tool: String,
    pub model: String,
    pub title: String,
    pub last_message: String,
    pub updated: i64,
    pub usage: Option<Usage>,
}

impl Agent {
    /// The agent CLI's name as people write it.
    pub fn label(&self) -> &'static str {
        match self.agent.as_str() {
            "codex" => "Codex",
            "opencode" => "OpenCode",
            "gemini" => "Gemini",
            "qwen" => "Qwen",
            "cursor" => "Cursor",
            "copilot" => "Copilot",
            "droid" => "Droid",
            _ => "Claude",
        }
    }

    /// Its title, or the project when it has none yet.
    pub fn heading(&self) -> &str {
        if self.title.is_empty() {
            &self.project
        } else {
            &self.title
        }
    }
}

/// A tool call an agent is waiting on, from `approvals.list` and
/// `approval.requested`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Approval {
    pub id: String,
    pub session_id: String,
    pub tool: String,
    pub summary: String,
    pub input: Value,
    pub cwd: String,
    pub pane: Option<u32>,
    pub created: i64,
    pub expires: i64,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Usage {
    pub session_id: String,
    pub model: String,
    pub cost_usd: f64,
    pub lines_added: i64,
    pub lines_removed: i64,
    pub context_used_pct: f64,
    pub context_size: i64,
    pub duration_ms: i64,
    pub updated: i64,
}

/// One of the plan's limits: how much is used and when it resets.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Limit {
    pub used_pct: f64,
    /// Unix seconds, when the host knows.
    pub resets_at: Option<i64>,
}

/// The account-wide limits Claude Code reports in its status line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RateLimits {
    pub five_hour: Option<Limit>,
    pub seven_day: Option<Limit>,
}

impl RateLimits {
    pub fn from_json(v: &Value) -> Option<RateLimits> {
        let limit = |v: &Value| {
            v.is_object().then(|| Limit {
                used_pct: v["used_percentage"].as_f64().unwrap_or(0.0),
                resets_at: v["resets_at"].as_f64().map(|t| t as i64),
            })
        };
        let r = RateLimits { five_hour: limit(&v["five_hour"]), seven_day: limit(&v["seven_day"]) };
        (r.five_hour.is_some() || r.seven_day.is_some()).then_some(r)
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ChatTool {
    pub id: String,
    pub name: String,
    pub summary: String,
}

/// A line of an agent's transcript.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ChatItem {
    pub uuid: String,
    pub ts: String,
    /// user, assistant or system.
    pub role: String,
    /// text, tool_use, tool_result or thinking.
    pub kind: String,
    pub text: String,
    pub tool: Option<ChatTool>,
    pub is_error: bool,
}

impl ChatItem {
    pub fn tool_id(&self) -> &str {
        self.tool.as_ref().map_or("", |t| t.id.as_str())
    }
}

/// A transcript as shown: tool results sit with the call they answer, and an
/// item sent twice (history, then live) shows once.
#[derive(Clone, Debug, Default)]
pub struct Chat {
    pub items: Vec<ChatItem>,
    pub results: std::collections::HashMap<String, ChatItem>,
}

impl Chat {
    pub fn add(&mut self, it: ChatItem) {
        if it.kind == "tool_result" {
            self.results.insert(it.tool_id().to_string(), it);
            return;
        }
        if !it.uuid.is_empty() && self.items.iter().rev().take(50).any(|x| x.uuid == it.uuid && x.kind == it.kind && x.text == it.text) {
            return;
        }
        self.items.push(it);
    }

    pub fn result(&self, call: &ChatItem) -> Option<&ChatItem> {
        let id = call.tool_id();
        (!id.is_empty()).then(|| self.results.get(id)).flatten()
    }
}

/// A directory entry from `files.list` or `files.stat`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct FileEntry {
    pub name: String,
    pub dir: bool,
    pub size: u64,
    pub mtime: i64,
    pub mode: String,
    pub link: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Listing {
    /// The folder as the host resolved it (`~` expanded).
    pub path: String,
    pub entries: Vec<FileEntry>,
}

/// What `files.read` gives back.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FileData {
    pub data: Vec<u8>,
    pub size: u64,
    pub truncated: bool,
}

impl FileData {
    /// Text, or None for something that isn't.
    pub fn text(&self) -> Option<String> {
        let probe = &self.data[..self.data.len().min(8000)];
        if probe.contains(&0) {
            return None;
        }
        String::from_utf8(self.data.clone()).ok()
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct GitFile {
    pub path: String,
    pub x: String,
    pub y: String,
    pub orig: Option<String>,
}

impl GitFile {
    fn letter(s: &str) -> char {
        s.chars().next().unwrap_or(' ')
    }

    pub fn untracked(&self) -> bool {
        Self::letter(&self.x) == '?'
    }

    pub fn staged(&self) -> bool {
        !matches!(Self::letter(&self.x), '.' | ' ' | '?')
    }

    pub fn unstaged(&self) -> bool {
        !matches!(Self::letter(&self.y), '.' | ' ')
    }

    /// One letter for the file list: what happened to it, staged or not.
    pub fn mark(&self) -> char {
        if self.untracked() {
            return 'U';
        }
        let c = if self.unstaged() { Self::letter(&self.y) } else { Self::letter(&self.x) };
        match c {
            '.' | ' ' => 'M',
            c => c,
        }
    }
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct GitStatus {
    pub branch: String,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub files: Vec<GitFile>,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Commit {
    pub hash: String,
    pub short: String,
    pub author: String,
    pub ts: i64,
    pub subject: String,
}

/// A background command on the host, from `runs.*` and `run.finished`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Run {
    pub id: String,
    pub name: String,
    pub cwd: String,
    pub cmd: String,
    pub started: i64,
    pub ended: Option<i64>,
    pub exit_code: Option<i32>,
    pub running: bool,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Pane {
    pub id: u32,
    pub index: u32,
    pub active: bool,
    pub cols: u32,
    pub rows: u32,
    pub cwd: String,
    pub cmd: String,
    pub title: String,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Window {
    /// tmux's id, `@3`.
    pub id: String,
    pub index: u32,
    pub name: String,
    pub active: bool,
    pub panes: Vec<Pane>,
}

impl Window {
    pub fn active_pane(&self) -> Option<&Pane> {
        self.panes.iter().find(|p| p.active).or(self.panes.first())
    }
}

/// A session's windows and panes, from `sessions.attach` and `tmux.layout`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Layout {
    pub session: String,
    pub windows: Vec<Window>,
}

impl Layout {
    pub fn active_window(&self) -> Option<&Window> {
        self.windows.iter().find(|w| w.active).or(self.windows.first())
    }

    pub fn window_of(&self, pane: u32) -> Option<&Window> {
        self.windows.iter().find(|w| w.panes.iter().any(|p| p.id == pane))
    }
}

/// A display the host can share, from `screen.list`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Display {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub scale: f64,
    pub primary: bool,
}

#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct ScreenSupport {
    pub displays: Vec<Display>,
    pub control: bool,
}

/// How the host handles Claude Code's permission prompts: in the terminal as
/// usual, or held for an answer from a device.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalMode {
    #[default]
    Terminal,
    Device,
}

impl ApprovalMode {
    pub fn parse(s: &str) -> ApprovalMode {
        if s == "phone" {
            ApprovalMode::Device
        } else {
            ApprovalMode::Terminal
        }
    }

    pub fn wire(self) -> &'static str {
        match self {
            ApprovalMode::Terminal => "off",
            ApprovalMode::Device => "phone",
        }
    }
}

/// An answer to an approval. Ask hands the prompt back to the terminal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny,
    Ask,
}

impl Decision {
    pub fn wire(self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::Deny => "deny",
            Decision::Ask => "ask",
        }
    }
}

fn opt(v: &mut Value, k: &str, s: Option<&str>) {
    if let Some(s) = s.filter(|s| !s.is_empty()) {
        v[k] = s.into();
    }
}

impl Link {
    pub async fn client_state(&self, foreground: bool) -> Result<()> {
        self.call("client.state", json!({"foreground": foreground})).await.map(drop)
    }

    // tmux

    pub async fn sessions_new(&self, name: &str, cwd: Option<&str>, cmd: Option<&str>) -> Result<String> {
        let mut p = json!({"name": name});
        opt(&mut p, "cwd", cwd);
        opt(&mut p, "cmd", cmd);
        let r = self.call("sessions.new", p).await?;
        Ok(r["name"].as_str().unwrap_or(name).to_string())
    }

    pub async fn sessions_kill(&self, name: &str) -> Result<()> {
        self.call("sessions.kill", json!({"name": name})).await.map(drop)
    }

    pub async fn attach(&self, name: &str, cols: u16, rows: u16) -> Result<Layout> {
        let r = self.call("sessions.attach", json!({"name": name, "cols": cols, "rows": rows})).await?;
        Ok(one(r))
    }

    /// A new window in `session`; its id and its pane.
    pub async fn window_new(&self, session: &str, cwd: Option<&str>, cmd: Option<&str>, name: Option<&str>) -> Result<(String, Option<u32>)> {
        let mut p = json!({"session": session});
        opt(&mut p, "cwd", cwd);
        opt(&mut p, "cmd", cmd);
        opt(&mut p, "name", name);
        let r = self.call("window.new", p).await?;
        Ok((r["window"].as_str().unwrap_or_default().to_string(), r["pane"].as_u64().map(|p| p as u32)))
    }

    pub async fn window_select(&self, window: &str) -> Result<()> {
        self.call("window.select", json!({"window": window})).await.map(drop)
    }

    pub async fn window_kill(&self, window: &str) -> Result<()> {
        self.call("window.kill", json!({"window": window})).await.map(drop)
    }

    pub async fn window_rename(&self, window: &str, name: &str) -> Result<()> {
        self.call("window.rename", json!({"window": window, "name": name})).await.map(drop)
    }

    pub async fn pane_select(&self, pane: u32) -> Result<()> {
        self.call("pane.select", json!({"pane": pane})).await.map(drop)
    }

    /// Zooms the pane, or unzooms it.
    pub async fn pane_zoom(&self, pane: u32) -> Result<()> {
        self.call("pane.zoom", json!({"pane": pane})).await.map(drop)
    }

    /// Pastes as one bracketed paste, then Enter if `enter`.
    pub async fn pane_paste(&self, pane: u32, text: &str, enter: bool) -> Result<()> {
        self.call("pane.paste", json!({"pane": pane, "text": text, "enter": enter})).await.map(drop)
    }

    /// Asks for a fresh PANE_OUT snapshot of the pane.
    pub async fn pane_snapshot(&self, pane: u32) -> Result<()> {
        self.call("pane.snapshot", json!({"pane": pane})).await.map(drop)
    }

    // agents

    pub async fn agents(&self) -> Result<Vec<Agent>> {
        Ok(list(&self.call("agents.list", json!({})).await?["agents"]))
    }

    pub async fn approvals(&self) -> Result<Vec<Approval>> {
        Ok(list(&self.call("approvals.list", json!({})).await?["approvals"]))
    }

    pub async fn decide(&self, id: &str, d: Decision, message: Option<&str>) -> Result<()> {
        let mut p = json!({"id": id, "decision": d.wire()});
        opt(&mut p, "message", message);
        self.call("approvals.decide", p).await.map(drop)
    }

    /// The approval mode, after setting it when `set` is given.
    pub async fn approval_mode(&self, set: Option<ApprovalMode>) -> Result<ApprovalMode> {
        let p = match set {
            Some(m) => json!({"mode": m.wire()}),
            None => json!({}),
        };
        let r = self.call("approvals.mode", p).await?;
        Ok(ApprovalMode::parse(r["mode"].as_str().unwrap_or("off")))
    }

    pub async fn usage(&self) -> Result<(Vec<Usage>, Option<RateLimits>)> {
        let r = self.call("usage.get", json!({})).await?;
        Ok((list(&r["sessions"]), RateLimits::from_json(&r["rate_limits"])))
    }

    pub async fn chat_history(&self, session_id: &str, limit: u32) -> Result<Vec<ChatItem>> {
        Ok(list(&self.call("chat.history", json!({"session_id": session_id, "limit": limit})).await?["items"]))
    }

    /// The transcript's recent items; `chat.item` events follow for new ones.
    pub async fn chat_subscribe(&self, session_id: &str, limit: u32) -> Result<Vec<ChatItem>> {
        Ok(list(&self.call("chat.subscribe", json!({"session_id": session_id, "limit": limit})).await?["items"]))
    }

    pub async fn chat_unsubscribe(&self, session_id: &str) -> Result<()> {
        self.call("chat.unsubscribe", json!({"session_id": session_id})).await.map(drop)
    }

    pub async fn chat_send(&self, session_id: &str, text: &str) -> Result<()> {
        self.call("chat.send", json!({"session_id": session_id, "text": text})).await.map(drop)
    }

    /// Esc in the agent's pane.
    pub async fn chat_interrupt(&self, session_id: &str) -> Result<()> {
        self.call("chat.interrupt", json!({"session_id": session_id})).await.map(drop)
    }

    // files

    pub async fn files_list(&self, path: &str, hidden: bool) -> Result<Listing> {
        let r = self.call("files.list", json!({"path": path, "hidden": hidden})).await?;
        Ok(Listing { path: r["path"].as_str().unwrap_or(path).to_string(), entries: list(&r["entries"]) })
    }

    pub async fn files_stat(&self, path: &str) -> Result<FileEntry> {
        Ok(one(self.call("files.stat", json!({"path": path})).await?))
    }

    pub async fn files_read(&self, path: &str, max: u32) -> Result<FileData> {
        let r = self.call("files.read", json!({"path": path, "max": max})).await?;
        let data = STANDARD.decode(r["data"].as_str().unwrap_or_default())?;
        Ok(FileData { size: r["size"].as_u64().unwrap_or(data.len() as u64), truncated: r["truncated"] == true, data })
    }

    /// Writes the file, making its folders when `mkdirs`; the path as
    /// written.
    pub async fn files_write(&self, path: &str, data: &[u8], append: bool, mkdirs: bool) -> Result<String> {
        let p = json!({"path": path, "data": STANDARD.encode(data), "append": append, "mkdirs": mkdirs});
        let r = self.call("files.write", p).await?;
        Ok(r["path"].as_str().unwrap_or(path).to_string())
    }

    pub async fn files_delete(&self, path: &str, recursive: bool) -> Result<()> {
        self.call("files.delete", json!({"path": path, "recursive": recursive})).await.map(drop)
    }

    pub async fn files_mkdir(&self, path: &str) -> Result<()> {
        self.call("files.mkdir", json!({"path": path})).await.map(drop)
    }

    pub async fn files_rename(&self, from: &str, to: &str) -> Result<()> {
        self.call("files.rename", json!({"from": from, "to": to})).await.map(drop)
    }

    // git

    pub async fn git_status(&self, cwd: &str) -> Result<GitStatus> {
        Ok(one(self.call("git.status", json!({"cwd": cwd})).await?))
    }

    /// The working tree's diff, or the index's with `staged`; one file when
    /// `path` is given.
    pub async fn git_diff(&self, cwd: &str, path: Option<&str>, staged: bool) -> Result<String> {
        let mut p = json!({"cwd": cwd, "staged": staged});
        opt(&mut p, "path", path);
        Ok(self.call("git.diff", p).await?["diff"].as_str().unwrap_or_default().to_string())
    }

    pub async fn git_log(&self, cwd: &str, limit: u32) -> Result<Vec<Commit>> {
        Ok(list(&self.call("git.log", json!({"cwd": cwd, "limit": limit})).await?["commits"]))
    }

    pub async fn git_show(&self, cwd: &str, rev: &str) -> Result<String> {
        Ok(self.call("git.show", json!({"cwd": cwd, "rev": rev})).await?["diff"].as_str().unwrap_or_default().to_string())
    }

    // runs

    pub async fn runs_start(&self, cwd: &str, cmd: &str, name: Option<&str>) -> Result<String> {
        let mut p = json!({"cwd": cwd, "cmd": cmd});
        opt(&mut p, "name", name);
        Ok(self.call("runs.start", p).await?["id"].as_str().unwrap_or_default().to_string())
    }

    pub async fn runs(&self) -> Result<Vec<Run>> {
        Ok(list(&self.call("runs.list", json!({})).await?["runs"]))
    }

    /// A run and what it has printed so far.
    pub async fn run_get(&self, id: &str) -> Result<(Run, String)> {
        let r = self.call("runs.get", json!({"id": id})).await?;
        Ok((one(r["run"].clone()), r["output"].as_str().unwrap_or_default().to_string()))
    }

    pub async fn run_kill(&self, id: &str) -> Result<()> {
        self.call("runs.kill", json!({"id": id})).await.map(drop)
    }

    /// The displays the host can share; None when it can't share its screen
    /// (an older host, or one without the desktop app).
    pub async fn screen_support(&self) -> Option<ScreenSupport> {
        self.call("screen.list", json!({})).await.ok().map(one)
    }
}

/// Joins a folder and a name the way the host's paths go.
pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    format!("{}/{}", dir.trim_end_matches('/'), name)
}

/// The folder above `path`, staying at `/` and `~`.
pub fn parent(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => p[..i].to_string(),
        None if p.is_empty() => "/".into(),
        None => p.to_string(),
    }
}

/// The last part of a path.
pub fn base_name(path: &str) -> &str {
    match path.trim_end_matches('/') {
        "" if path.starts_with('/') => "/",
        p => p.rsplit('/').next().unwrap_or(p),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_agents_and_approvals() {
        let v = json!({"agents":[
            {"session_id":"s1","agent":"codex","cwd":"/w/app","project":"app","pane":12,"state":"working","tool":"Bash","updated":1700000000,
             "usage":{"session_id":"s1","cost_usd":0.42,"context_used_pct":31.5,"lines_added":10}},
            {"session_id":"s2","state":"something-new","updated":1},
            "junk"
        ]});
        let a: Vec<Agent> = list(&v["agents"]);
        assert_eq!(a.len(), 2);
        assert_eq!((a[0].label(), a[0].pane, a[0].state), ("Codex", Some(12), AgentState::Working));
        assert_eq!(a[0].usage.as_ref().unwrap().context_used_pct, 31.5);
        assert_eq!(a[0].heading(), "app");
        // A state this build doesn't know reads as idle, not an error.
        assert_eq!((a[1].label(), a[1].state), ("Claude", AgentState::Idle));

        let ap: Vec<Approval> = list(&json!([{"id":"a1","session_id":"s1","tool":"Bash","summary":"rm -rf build","input":{"command":"rm -rf build"},"cwd":"/w","created":5,"expires":65}]));
        assert_eq!(ap[0].input["command"], "rm -rf build");
        assert_eq!(ap[0].pane, None);
    }

    #[test]
    fn reads_rate_limits() {
        let r = RateLimits::from_json(&json!({"five_hour":{"used_percentage":12.5,"resets_at":1700003600},"seven_day":{"used_percentage":40}})).unwrap();
        assert_eq!(r.five_hour, Some(Limit { used_pct: 12.5, resets_at: Some(1700003600) }));
        assert_eq!(r.seven_day.unwrap().resets_at, None);
        assert_eq!(RateLimits::from_json(&Value::Null), None);
        assert_eq!(RateLimits::from_json(&json!({})), None);
    }

    #[test]
    fn chat_pairs_results_and_drops_repeats() {
        let item = |v: Value| -> ChatItem { serde_json::from_value(v).unwrap() };
        let mut c = Chat::default();
        c.add(item(json!({"uuid":"u1","role":"user","kind":"text","text":"hi"})));
        c.add(item(json!({"uuid":"u2","role":"assistant","kind":"tool_use","text":"","tool":{"id":"t1","name":"Bash","summary":"ls"}})));
        c.add(item(json!({"uuid":"u3","role":"user","kind":"tool_result","text":"a\nb","tool":{"id":"t1"}})));
        // The same line again, as when history and a live event overlap.
        c.add(item(json!({"uuid":"u1","role":"user","kind":"text","text":"hi"})));
        assert_eq!(c.items.len(), 2);
        assert_eq!(c.result(&c.items[1]).unwrap().text, "a\nb");
        assert!(c.result(&c.items[0]).is_none());
    }

    #[test]
    fn git_marks() {
        let f = |x: &str, y: &str| GitFile { path: "f".into(), x: x.into(), y: y.into(), orig: None };
        assert_eq!(f("?", "?").mark(), 'U');
        assert!(f("?", "?").untracked() && !f("?", "?").staged());
        assert_eq!(f("M", ".").mark(), 'M');
        assert!(f("M", ".").staged() && !f("M", ".").unstaged());
        assert_eq!(f(".", "D").mark(), 'D');
        assert_eq!(f("A", "M").mark(), 'M');
        assert_eq!(f("R", ".").mark(), 'R');
        let st: GitStatus = serde_json::from_value(json!({"branch":"main","ahead":2,"files":[{"path":"a","x":"M","y":"."}]})).unwrap();
        assert_eq!((st.branch.as_str(), st.ahead, st.upstream, st.files.len()), ("main", 2, None, 1));
    }

    #[test]
    fn layouts() {
        let l: Layout = serde_json::from_value(json!({"session":"main","windows":[
            {"id":"@1","index":0,"name":"zsh","active":false,"panes":[{"id":1,"active":true}]},
            {"id":"@2","index":1,"name":"claude","active":true,"panes":[{"id":4},{"id":7,"active":true,"cwd":"/w"}]}
        ]}))
        .unwrap();
        assert_eq!(l.active_window().unwrap().id, "@2");
        assert_eq!(l.active_window().unwrap().active_pane().unwrap().id, 7);
        assert_eq!(l.window_of(1).unwrap().name, "zsh");
        assert!(l.window_of(9).is_none());
    }

    #[test]
    fn file_text_and_paths() {
        assert_eq!(FileData { data: b"hello".to_vec(), size: 5, truncated: false }.text().as_deref(), Some("hello"));
        assert_eq!(FileData { data: vec![0, 1, 2], size: 3, truncated: false }.text(), None);
        assert_eq!(join("/home/jo", "a.txt"), "/home/jo/a.txt");
        assert_eq!(join("/", "etc"), "/etc");
        assert_eq!(join("~/", "x"), "~/x");
        assert_eq!(parent("/home/jo/a.txt"), "/home/jo");
        assert_eq!(parent("/home"), "/");
        assert_eq!(parent("/"), "/");
        assert_eq!(base_name("/home/jo/src/"), "src");
        assert_eq!(base_name("/"), "/");
    }

    #[test]
    fn approval_modes() {
        assert_eq!(ApprovalMode::parse("phone"), ApprovalMode::Device);
        assert_eq!(ApprovalMode::parse("off"), ApprovalMode::Terminal);
        assert_eq!(ApprovalMode::Device.wire(), "phone");
        assert_eq!(Decision::Ask.wire(), "ask");
    }
}

/// Every call above against a real tillerd. Run it against a scratch one,
/// never the one you use:
///
/// ```sh
/// S=$(mktemp -d); export XDG_CONFIG_HOME=$S/c XDG_STATE_HOME=$S/s TMUX_TMPDIR=$S/t; mkdir -p $S/t
/// env -u TMUX tillerd serve --log-stderr &
/// TILLER_TICKET=$(tillerd pair | grep -o 'tiller://[^ ]*') TILLERD=$(command -v tillerd) \
///   TILLER_SCRATCH=$S/w PITWALL_HOME=$S/pw cargo test -p pitwall-core live_everything -- --ignored --nocapture
/// ```
#[cfg(test)]
mod live {
    use super::*;
    use crate::tiller::{Incoming, TillerHost};
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    /// The next event `want` accepts, keeping pane output seen on the way.
    async fn event(rx: &mut UnboundedReceiver<Incoming>, out: &mut String, want: impl Fn(&str, &Value) -> bool) -> Value {
        let wait = async {
            loop {
                match rx.recv().await.expect("link closed") {
                    Incoming::Event { name, data } if want(&name, &data) => return data,
                    Incoming::PaneOut { data, .. } => out.push_str(&String::from_utf8_lossy(&data)),
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), wait).await.expect("event in time")
    }

    async fn output_contains(rx: &mut UnboundedReceiver<Incoming>, out: &mut String, text: &str) {
        let wait = async {
            while !out.contains(text) {
                if let Incoming::PaneOut { data, .. } = rx.recv().await.expect("link closed") {
                    out.push_str(&String::from_utf8_lossy(&data));
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(15), wait).await.unwrap_or_else(|_| panic!("{text:?} in {out:?}"));
    }

    fn hook(tillerd: &str, pane: &str, cwd: &std::path::Path, input: Value, wait: bool) -> std::process::Child {
        use std::io::Write;
        let mut c = std::process::Command::new(tillerd)
            .arg("hook")
            .env("TMUX_PANE", pane)
            .current_dir(cwd)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        if !wait {
            return c;
        }
        let _ = c.wait();
        c
    }

    #[tokio::test]
    #[ignore = "needs a scratch tillerd"]
    async fn live_everything() {
        let env = |k: &str| std::env::var(k).unwrap_or_else(|_| panic!("{k}"));
        let (ticket, tillerd) = (env("TILLER_TICKET"), env("TILLERD"));
        let scratch = std::path::PathBuf::from(env("TILLER_SCRATCH")).join(format!("run{}", std::process::id()));
        std::fs::create_dir_all(&scratch).unwrap();
        let w = scratch.display().to_string();
        let t = crate::tiller_iroh::parse_ticket(&ticket).unwrap();
        let h = TillerHost::from_ticket(&t);
        drop(Link::pair(&h, &t.code).await.unwrap());
        let (link, mut rx) = Link::connect(&h, true).await.unwrap();
        link.keep_alive();
        println!("connected · {:?}", link.route());
        let mut out = String::new();

        // Connection: focus, and a probe that comes back.
        link.client_state(false).await.unwrap();
        link.client_state(true).await.unwrap();
        link.probe();
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert_eq!(link.closed(), None);
        assert!(link.latency().is_some());
        println!("latency {:?}", link.latency());

        // tmux: a session, a second window, rename, select, zoom, paste, kill.
        let name = format!("pwtest{}", std::process::id());
        assert_eq!(link.sessions_new(&name, Some(&w), None).await.unwrap(), name);
        let layout = link.attach(&name, 100, 30).await.unwrap();
        let first = layout.active_window().unwrap().clone();
        let pane = first.active_pane().unwrap().id;
        let (win, p2) = link.window_new(&name, Some(&w), None, Some("second")).await.unwrap();
        assert!(win.starts_with('@') && p2.is_some(), "{win} {p2:?}");
        let n = name.clone();
        event(&mut rx, &mut out, |e, d| e == "tmux.layout" && d["session"] == n.as_str() && d["windows"].as_array().is_some_and(|w| w.len() == 2)).await;
        link.window_rename(&win, "renamed").await.unwrap();
        event(&mut rx, &mut out, |e, d| e == "tmux.layout" && d.to_string().contains("renamed")).await;
        link.window_select(&first.id).await.unwrap();
        link.pane_zoom(pane).await.unwrap();
        link.pane_zoom(pane).await.unwrap();
        link.pane_paste(pane, "echo pasted-$((40+2))", true).await.unwrap();
        output_contains(&mut rx, &mut out, "pasted-42").await;
        link.window_kill(&win).await.unwrap();
        let n = name.clone();
        let after = event(&mut rx, &mut out, |e, d| e == "tmux.layout" && d["session"] == n.as_str() && d["windows"].as_array().is_some_and(|w| w.len() == 1)).await;
        assert_eq!(serde_json::from_value::<Layout>(after).unwrap().windows[0].id, first.id);
        println!("tmux ok");

        // Files.
        let dir = format!("{w}/files");
        link.files_mkdir(&dir).await.unwrap();
        link.files_write(&format!("{dir}/a.txt"), b"hello", false, false).await.unwrap();
        link.files_write(&format!("{dir}/a.txt"), b" world", true, false).await.unwrap();
        link.files_write(&format!("{dir}/deep/er/c.txt"), b"x", false, true).await.unwrap();
        assert_eq!(link.files_stat(&format!("{dir}/a.txt")).await.unwrap().size, 11);
        let l = link.files_list(&dir, false).await.unwrap();
        let mut names: Vec<_> = l.entries.iter().map(|e| (e.name.as_str(), e.dir)).collect();
        names.sort();
        assert_eq!(names, [("a.txt", false), ("deep", true)]);
        assert_eq!(link.files_read(&format!("{dir}/a.txt"), 1024).await.unwrap().text().as_deref(), Some("hello world"));
        let cut = link.files_read(&format!("{dir}/a.txt"), 5).await.unwrap();
        assert!(cut.truncated && cut.size == 11 && cut.data == b"hello", "{cut:?}");
        link.files_rename(&format!("{dir}/a.txt"), &format!("{dir}/b.txt")).await.unwrap();
        link.files_delete(&format!("{dir}/deep"), true).await.unwrap();
        let l = link.files_list(&dir, false).await.unwrap();
        assert_eq!(l.entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(), ["b.txt"]);
        assert!(link.files_read(&format!("{dir}/nope"), 10).await.is_err());
        println!("files ok");

        // Git, in a repository made by hand: no commits, one untracked file.
        let repo = format!("{w}/repo");
        for d in ["objects", "refs/heads"] {
            std::fs::create_dir_all(format!("{repo}/.git/{d}")).unwrap();
        }
        std::fs::write(format!("{repo}/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        std::fs::write(format!("{repo}/.git/config"), "[core]\n\trepositoryformatversion = 0\n\tbare = false\n").unwrap();
        std::fs::write(format!("{repo}/new.txt"), "x\n").unwrap();
        let st = link.git_status(&repo).await.unwrap();
        assert_eq!(st.branch, "main", "{st:?}");
        assert_eq!((st.files.len(), st.files[0].path.as_str(), st.files[0].mark()), (1, "new.txt", 'U'));
        assert_eq!(link.git_diff(&repo, None, false).await.unwrap(), "");
        let log = link.git_log(&repo, 10).await;
        println!("git log on a repo with no commits: {log:?}");
        assert!(link.git_status(&dir).await.is_err());
        // A repository with history, when one is given: its first commit
        // added hello.txt.
        if let Ok(r) = std::env::var("TILLER_REPO") {
            let log = link.git_log(&r, 5).await.unwrap();
            let first = log.last().unwrap();
            assert_eq!(first.subject, "first", "{log:?}");
            let shown = link.git_show(&r, &first.hash).await.unwrap();
            assert!(shown.contains("+hello"), "{shown}");
        }
        println!("git ok");

        // Runs.
        let id = link.runs_start(&w, "echo one; sleep 0.3; echo two", Some("pair")).await.unwrap();
        let i = id.clone();
        let fin = event(&mut rx, &mut out, |e, d| e == "run.finished" && d["id"] == i.as_str()).await;
        assert_eq!(serde_json::from_value::<Run>(fin).unwrap().exit_code, Some(0));
        let (run, text) = link.run_get(&id).await.unwrap();
        assert!(!run.running && text.contains("one") && text.contains("two"), "{text:?}");
        assert!(link.runs().await.unwrap().iter().any(|r| r.id == id && r.name == "pair"));
        let long = link.runs_start(&w, "sleep 30", None).await.unwrap();
        assert!(link.runs().await.unwrap().iter().any(|r| r.id == long && r.running));
        link.run_kill(&long).await.unwrap();
        let l = long.clone();
        let fin = event(&mut rx, &mut out, |e, d| e == "run.finished" && d["id"] == l.as_str()).await;
        assert!(!serde_json::from_value::<Run>(fin).unwrap().running);
        println!("runs ok");

        // Agents and chat: an agent made up through tillerd's hook, in the
        // session's pane.
        let tp = scratch.join("t.jsonl");
        std::fs::write(&tp, "{\"type\":\"user\",\"uuid\":\"u1\",\"message\":{\"role\":\"user\",\"content\":\"hi there\"}}\n").unwrap();
        let sid = format!("s{}", std::process::id());
        let pane_s = format!("%{pane}");
        let start = json!({"session_id": sid, "cwd": w, "hook_event_name": "SessionStart", "transcript_path": tp});
        hook(&tillerd, &pane_s, &scratch, start, true).wait().ok();
        let s2 = sid.clone();
        event(&mut rx, &mut out, |e, d| e == "agent.state" && d["session_id"] == s2.as_str()).await;
        let a = link.agents().await.unwrap().into_iter().find(|a| a.session_id == sid).unwrap();
        assert_eq!(a.pane, Some(pane));
        assert_eq!(link.chat_history(&sid, 10).await.unwrap()[0].text, "hi there");
        let items = link.chat_subscribe(&sid, 10).await.unwrap();
        assert_eq!(items.len(), 1);
        {
            use std::io::Write;
            let mut f = std::fs::OpenOptions::new().append(true).open(&tp).unwrap();
            writeln!(f, "{{\"type\":\"assistant\",\"uuid\":\"a1\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"hello back\"}}]}}}}").unwrap();
        }
        let s2 = sid.clone();
        let it = event(&mut rx, &mut out, |e, d| e == "chat.item" && d["session_id"] == s2.as_str()).await;
        assert_eq!(serde_json::from_value::<ChatItem>(it["item"].clone()).unwrap().text, "hello back");
        link.chat_send(&sid, "echo sent-$((6*7))").await.unwrap();
        output_contains(&mut rx, &mut out, "sent-42").await;
        link.chat_interrupt(&sid).await.unwrap();
        link.chat_unsubscribe(&sid).await.unwrap();
        println!("agents and chat ok");

        // Usage, through the status line.
        let sl = json!({"session_id": sid, "model": {"display_name": "Opus"}, "cost": {"total_cost_usd": 1.25, "total_lines_added": 7},
            "context_window": {"used_percentage": 12, "context_window_size": 200000},
            "rate_limits": {"five_hour": {"used_percentage": 33}, "seven_day": {"used_percentage": 5}}});
        {
            use std::io::Write;
            let mut c = std::process::Command::new(&tillerd)
                .arg("statusline")
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap();
            c.stdin.take().unwrap().write_all(sl.to_string().as_bytes()).unwrap();
            c.wait().unwrap();
        }
        let s2 = sid.clone();
        event(&mut rx, &mut out, |e, d| e == "usage.updated" && d["session_id"] == s2.as_str()).await;
        let (u, limits) = link.usage().await.unwrap();
        let u = u.into_iter().find(|u| u.session_id == sid).unwrap();
        assert_eq!((u.cost_usd, u.lines_added, u.context_used_pct), (1.25, 7, 12.0));
        assert_eq!(limits.unwrap().five_hour.unwrap().used_pct, 33.0);
        println!("usage ok");

        // Approvals: held for an answer here, then allowed.
        assert_eq!(link.approval_mode(Some(ApprovalMode::Device)).await.unwrap(), ApprovalMode::Device);
        let ask = json!({"session_id": sid, "cwd": w, "hook_event_name": "PermissionRequest", "tool_name": "Bash", "tool_input": {"command": "rm -rf build"}});
        let child = hook(&tillerd, &pane_s, &scratch, ask, false);
        let req = event(&mut rx, &mut out, |e, _| e == "approval.requested").await;
        let ap: Approval = serde_json::from_value(req).unwrap();
        assert_eq!((ap.tool.as_str(), ap.input["command"].as_str()), ("Bash", Some("rm -rf build")));
        assert!(link.approvals().await.unwrap().iter().any(|a| a.id == ap.id));
        link.decide(&ap.id, Decision::Allow, None).await.unwrap();
        let i = ap.id.clone();
        event(&mut rx, &mut out, |e, d| e == "approval.resolved" && d["id"] == i.as_str()).await;
        let answer = child.wait_with_output().unwrap();
        let answer = String::from_utf8_lossy(&answer.stdout);
        assert!(answer.contains("allow"), "{answer}");
        assert_eq!(link.approval_mode(Some(ApprovalMode::Terminal)).await.unwrap(), ApprovalMode::Terminal);
        println!("approvals ok");

        link.sessions_kill(&name).await.unwrap();
        assert!(!crate::tiller::sessions(&link).await.unwrap().iter().any(|s| s.name == name));
        println!("screen: {:?}", link.screen_support().await);

        // A host that stops answering is given up on in about 12 seconds.
        if let Ok(pid) = std::env::var("TILLERD_PID") {
            let signal = |s: &str| assert!(std::process::Command::new("kill").args([s, &pid]).status().unwrap().success());
            signal("-STOP");
            let t = std::time::Instant::now();
            let why = tokio::time::timeout(Duration::from_secs(25), link.wait_closed()).await;
            signal("-CONT");
            let gone = t.elapsed();
            println!("host gone after {gone:?}: {why:?}");
            assert!(why.is_ok() && gone >= Duration::from_secs(7) && gone <= Duration::from_secs(18), "{gone:?}");
        }
    }
}
