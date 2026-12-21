//! The Tiller tab: machines running tillerd. Each host gets one connection,
//! kept open while the tab is on, that keeps its agents, approvals, usage
//! and runs up to date from the host's events; the agents, files, git and
//! activity cards read from it. A tmux session opens as a terminal card
//! that runs `pitwall tiller-pane`, the way an SSH session card runs `ssh`,
//! so the daemon treats it as any other terminal.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pitwall_core::git::ParsedDiff;
use pitwall_core::proto::{NewTask, Request, Response};
use pitwall_core::tiller::{
    self, Agent, AgentState, Approval, ApprovalMode, Chat, Commit, Decision, GitStatus, HostInfo, Incoming, Link, Listing,
    RateLimits, Route, Run, ScreenSupport, Session, TillerHost, Usage,
};
use pitwall_core::tiller_iroh;
use tokio::sync::{watch, Notify};

use crate::app::{App, Reply};
use crate::i18n::{tr, trf};
use crate::net::Ev;

/// The pseudo-project Tiller cards belong to, as SSH sessions have "ssh:".
pub const TILLER_PROJECT: &str = "tiller:";

/// A host's own cards (agents, files, git, activity) sit under an item of
/// their own, as a project's Changes and Files do.
pub fn host_item(host: &str) -> String {
    format!("tiller-host:{host}")
}

pub fn item_host(id: &str) -> Option<&str> {
    id.strip_prefix("tiller-host:")
}

/// Which of a host's cards.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum View {
    Agents,
    /// One agent's transcript, by session id.
    Chat(String),
    Files,
    /// A file on the host, by path.
    File(String),
    Git,
    Activity,
}

#[derive(Default)]
pub struct TillerUi {
    /// One per host while the Tiller tab is on, by host name.
    pub conns: HashMap<String, Conn>,
    pub ui: HashMap<String, HostUi>,
    /// A pairing code being pasted, while the add form is open.
    pub form: Option<String>,
    /// A pasted code is being redeemed with its host.
    pub pairing: bool,
    /// A new session's name being typed, per host.
    pub new_session: HashMap<String, String>,
    /// Hosts' screens, each in a window of its own.
    pub screens: Vec<crate::screen::Shared>,
    /// Whether the window had focus, as last told to the hosts.
    focused: Option<bool>,
}

/// A host's connection: the task that keeps it, and what it knows.
pub struct Conn {
    pub st: Arc<Mutex<HostState>>,
    stop: watch::Sender<bool>,
    kick: Arc<Notify>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

#[derive(Default, Clone, PartialEq)]
pub enum Phase {
    #[default]
    Connecting,
    Connected,
    /// Lost, or never reached; trying again. Says why.
    Reconnecting(String),
}

/// What a host's connection knows, kept up to date by its task.
#[derive(Default)]
pub struct HostState {
    pub phase: Phase,
    pub link: Option<Link>,
    /// Whether it ever connected, so the first attempt reads "Connecting".
    pub was_up: bool,
    pub info: HostInfo,
    pub sessions: Vec<Session>,
    pub agents: HashMap<String, Agent>,
    pub approvals: Vec<Approval>,
    pub usage: HashMap<String, Usage>,
    pub limits: Option<RateLimits>,
    pub runs: Vec<Run>,
    /// What each run printed, as far as this connection has seen.
    pub output: HashMap<String, String>,
    pub mode: ApprovalMode,
    /// What `screen.list` said; None when the host can't share its screen.
    pub screen: Option<ScreenSupport>,
    /// Transcripts being watched, by session id.
    pub chats: HashMap<String, Loaded<Chat>>,
    /// Folders listed, by path as asked for.
    pub dirs: HashMap<String, Loaded<Listing>>,
    /// Whether the listings show hidden files.
    pub hidden: bool,
    /// Files opened, by path.
    pub files: HashMap<String, Loaded<FileView>>,
    pub git: GitData,
    /// For the window to pick up: toasts, and approvals to tell about.
    pub news: Vec<News>,
}

impl HostState {
    pub fn agent_list(&self) -> Vec<Agent> {
        let mut v: Vec<Agent> = self.agents.values().cloned().collect();
        v.sort_by_key(|a| std::cmp::Reverse(a.updated));
        v
    }

    /// Approvals and agents that want an answer.
    pub fn waiting(&self) -> usize {
        self.approvals.len() + self.agents.values().filter(|a| a.state == AgentState::Waiting).count()
    }
}

/// Something fetched: None while it loads.
pub struct Loaded<T> {
    pub value: Option<Result<T, String>>,
}

impl<T> Default for Loaded<T> {
    fn default() -> Self {
        Loaded { value: None }
    }
}

impl<T> Loaded<T> {
    pub fn ok(&self) -> Option<&T> {
        self.value.as_ref().and_then(|r| r.as_ref().ok())
    }

    pub fn err(&self) -> Option<&str> {
        self.value.as_ref().and_then(|r| r.as_ref().err()).map(String::as_str)
    }
}

pub struct FileView {
    pub text: Option<String>,
    pub size: u64,
    pub truncated: bool,
}

#[derive(Default)]
pub struct GitData {
    /// The repository shown, as typed or picked.
    pub cwd: String,
    pub status: Loaded<(GitStatus, Vec<Commit>)>,
    pub diff: Option<(String, Loaded<ParsedDiff>)>,
}

pub enum News {
    Notice(String, bool),
    Approval(Approval),
}

/// What the cards keep while they're drawn: what's typed and picked.
#[derive(Default)]
pub struct HostUi {
    /// The folder the Files card starts from.
    pub root: String,
    pub root_edit: String,
    pub hidden: bool,
    pub open_dirs: HashSet<String>,
    /// A name being typed for a new file or folder, or a rename.
    pub naming: Option<Naming>,
    pub git_cwd: String,
    /// Which row of the git lists is showing on the diff side.
    pub git_sel: Option<String>,
    pub drafts: HashMap<String, String>,
    pub thinking: bool,
    pub run_cmd: String,
    pub run_cwd: String,
    pub run_sel: Option<String>,
    /// Files being edited: their text as changed so far.
    pub edits: HashMap<String, String>,
}

#[derive(Clone)]
pub enum Naming {
    NewFile(String, String),
    NewFolder(String, String),
    Rename(String, String),
    /// A delete to be sure about, and whether it's a folder.
    Delete(String, bool),
}

/// A route as the UI words it.
pub fn route_text(r: &Route) -> String {
    match r {
        Route::Direct => tr("Direct").into(),
        Route::Relay(host) => trf!("Relay: {host}", host = host),
        Route::PublicRelay => tr("Public relay (backup)").into(),
        Route::Ssh => "SSH".into(),
    }
}

/// Where a host's cards run. They need a folder of their own: it's how a
/// card is recognised as a Tiller card after a restart.
fn tiller_root() -> PathBuf {
    pitwall_core::paths::home().join("tiller")
}

fn card_dir(host: &str) -> PathBuf {
    let d = tiller_root().join(pitwall_core::tiller::slug(host));
    let _ = std::fs::create_dir_all(&d);
    d
}

pub fn is_tiller_dir(dir: &str) -> bool {
    std::path::Path::new(dir).starts_with(tiller_root())
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

type St = Arc<Mutex<HostState>>;

/// Keeps one host connected: connects, follows its events, checks the
/// connection when the network changes, and connects again when it drops,
/// waiting longer each time up to 30 s.
async fn keep(h: TillerHost, st: St, ctx: egui::Context, mut stop: watch::Receiver<bool>, kick: Arc<Notify>, fg: Arc<AtomicBool>) {
    let mut net = tiller_iroh::network_events();
    let mut attempt = 0u32;
    loop {
        let r = tokio::select! {
            r = tiller::Link::connect_as(&h, true, fg.load(Ordering::Relaxed)) => r,
            _ = stop.changed() => return,
        };
        let why = match r {
            Ok((link, mut rx)) => {
                attempt = 0;
                link.keep_alive();
                {
                    let mut s = st.lock().unwrap();
                    s.phase = Phase::Connected;
                    s.was_up = true;
                    s.link = Some(link.clone());
                }
                ctx.request_repaint();
                tokio::spawn(refresh_all(link.clone(), st.clone(), ctx.clone()));
                let mut sessions = tokio::time::interval(Duration::from_secs(15));
                sessions.tick().await;
                loop {
                    tokio::select! {
                        m = rx.recv() => match m {
                            Some(Incoming::Event { name, data }) => {
                                apply(&mut st.lock().unwrap(), &name, data);
                                ctx.request_repaint();
                            }
                            Some(_) => {}
                            None => break,
                        },
                        // The network moved or the machine woke: find out now
                        // whether the connection survived.
                        Ok(()) = net.recv() => link.probe(),
                        _ = kick.notified() => link.close(tr("reconnecting")),
                        _ = sessions.tick() => {
                            tokio::spawn(refresh_sessions(link.clone(), st.clone(), ctx.clone()));
                        }
                        _ = stop.changed() => {
                            link.close("removed");
                            return;
                        }
                    }
                }
                link.closed().unwrap_or_else(|| tr("tillerd closed the connection").into())
            }
            Err(e) => format!("{e:#}"),
        };
        {
            let mut s = st.lock().unwrap();
            s.link = None;
            s.phase = Phase::Reconnecting(why);
        }
        ctx.request_repaint();
        attempt += 1;
        let wait = Duration::from_secs(1u64 << attempt.min(5)).min(Duration::from_secs(30));
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = kick.notified() => {}
            Ok(()) = net.recv() => {}
            _ = stop.changed() => return,
        }
        let mut s = st.lock().unwrap();
        if !s.was_up {
            s.phase = Phase::Connecting;
        }
    }
}

/// Everything the cards show, fetched again after (re)connecting. Watched
/// transcripts are subscribed again; open folders and files read again.
async fn refresh_all(link: Link, st: St, ctx: egui::Context) {
    let (agents, approvals, usage, runs, mode, screen) = tokio::join!(
        link.agents(),
        link.approvals(),
        link.usage(),
        link.runs(),
        link.approval_mode(None),
        link.screen_support(),
    );
    {
        let mut s = st.lock().unwrap();
        if let Ok(a) = agents {
            s.agents = a.into_iter().map(|a| (a.session_id.clone(), a)).collect();
        }
        if let Ok(a) = approvals {
            s.approvals = a;
            s.approvals.sort_by_key(|a| a.created);
        }
        if let Ok((u, l)) = usage {
            for u in u {
                if let Some(a) = s.agents.get_mut(&u.session_id) {
                    a.usage = Some(u.clone());
                }
                s.usage.insert(u.session_id.clone(), u);
            }
            if l.is_some() {
                s.limits = l;
            }
        }
        if let Ok(r) = runs {
            s.runs = r;
        }
        if let Ok(m) = mode {
            s.mode = m;
        }
        s.screen = screen;
    }
    ctx.request_repaint();
    refresh_sessions(link.clone(), st.clone(), ctx.clone()).await;
    let (chats, dirs, files, git) = {
        let s = st.lock().unwrap();
        (
            s.chats.keys().cloned().collect::<Vec<_>>(),
            s.dirs.keys().cloned().collect::<Vec<_>>(),
            s.files.keys().cloned().collect::<Vec<_>>(),
            s.git.cwd.clone(),
        )
    };
    for sid in chats {
        tokio::spawn(subscribe(link.clone(), st.clone(), ctx.clone(), sid));
    }
    for d in dirs {
        tokio::spawn(list_dir(link.clone(), st.clone(), ctx.clone(), d, None));
    }
    for f in files {
        tokio::spawn(read_file(link.clone(), st.clone(), ctx.clone(), f));
    }
    if !git.is_empty() {
        tokio::spawn(git_status(link.clone(), st.clone(), ctx.clone(), git));
    }
}

async fn refresh_sessions(link: Link, st: St, ctx: egui::Context) {
    if let Ok(mut s) = tiller::sessions(&link).await {
        s.sort_by_key(|s| std::cmp::Reverse(s.activity));
        st.lock().unwrap().sessions = s;
        ctx.request_repaint();
    }
}

async fn subscribe(link: Link, st: St, ctx: egui::Context, sid: String) {
    let r = link.chat_subscribe(&sid, 400).await.map_err(|e| format!("{e:#}"));
    let mut s = st.lock().unwrap();
    let c = s.chats.entry(sid).or_default();
    c.value = Some(r.map(|items| {
        let mut chat = Chat::default();
        for it in items {
            chat.add(it);
        }
        chat
    }));
    ctx.request_repaint();
}

/// Lists `path`. `hidden` changes the setting when given; otherwise the
/// listing keeps the one it had.
async fn list_dir(link: Link, st: St, ctx: egui::Context, path: String, hidden: Option<bool>) {
    let hidden = hidden.unwrap_or_else(|| st.lock().unwrap().hidden);
    let r = link.files_list(&path, hidden).await.map_err(|e| format!("{e:#}"));
    st.lock().unwrap().dirs.entry(path).or_default().value = Some(r);
    ctx.request_repaint();
}

/// The most of a file the Files card reads; the rest shows as cut off.
const READ_MAX: u32 = 4 << 20;

async fn read_file(link: Link, st: St, ctx: egui::Context, path: String) {
    let r = link
        .files_read(&path, READ_MAX)
        .await
        .map(|d| FileView { text: d.text(), size: d.size, truncated: d.truncated })
        .map_err(|e| format!("{e:#}"));
    st.lock().unwrap().files.entry(path).or_default().value = Some(r);
    ctx.request_repaint();
}

async fn git_status(link: Link, st: St, ctx: egui::Context, cwd: String) {
    let r = async { anyhow::Ok((link.git_status(&cwd).await?, link.git_log(&cwd, 60).await?)) }
        .await
        .map_err(|e| format!("{e:#}"));
    let mut s = st.lock().unwrap();
    if s.git.cwd == cwd {
        s.git.status.value = Some(r);
    }
    ctx.request_repaint();
}

/// An event from the host, folded into what the cards show.
fn apply(s: &mut HostState, name: &str, d: serde_json::Value) {
    fn from<T: serde::de::DeserializeOwned>(d: serde_json::Value) -> Option<T> {
        serde_json::from_value(d).ok()
    }
    match name {
        "agent.state" => {
            if let Some(mut a) = from::<Agent>(d).filter(|a| !a.session_id.is_empty()) {
                if a.usage.is_none() {
                    a.usage = s.usage.get(&a.session_id).cloned();
                }
                s.agents.insert(a.session_id.clone(), a);
            }
        }
        "approval.requested" => {
            if let Some(a) = from::<Approval>(d) {
                if !s.approvals.iter().any(|x| x.id == a.id) {
                    s.news.push(News::Approval(a.clone()));
                    s.approvals.push(a);
                }
            }
        }
        "approval.resolved" => {
            let id = d["id"].as_str().unwrap_or_default();
            s.approvals.retain(|a| a.id != id);
        }
        "usage.updated" => {
            if let Some(l) = RateLimits::from_json(&d["rate_limits"]) {
                s.limits = Some(l);
            }
            if let Some(u) = from::<Usage>(d) {
                if let Some(a) = s.agents.get_mut(&u.session_id) {
                    a.usage = Some(u.clone());
                }
                s.usage.insert(u.session_id.clone(), u);
            }
        }
        "run.output" => {
            let id = d["id"].as_str().unwrap_or_default().to_string();
            s.output.entry(id).or_default().push_str(d["data"].as_str().unwrap_or_default());
        }
        "run.finished" => {
            if let Some(r) = from::<Run>(d) {
                s.runs.retain(|x| x.id != r.id);
                s.runs.insert(0, r);
            }
        }
        "chat.item" => {
            let sid = d["session_id"].as_str().unwrap_or_default().to_string();
            if let (Some(c), Some(it)) = (s.chats.get_mut(&sid), from(d["item"].clone())) {
                if let Some(Ok(chat)) = &mut c.value {
                    chat.add(it);
                }
            }
        }
        _ => {}
    }
}

impl App {
    fn tiller_host(&self, name: &str) -> Option<TillerHost> {
        self.settings.tiller_hosts.iter().find(|h| h.name == name).cloned()
    }

    pub fn tiller_state(&self, host: &str) -> Option<Arc<Mutex<HostState>>> {
        self.tiller.conns.get(host).map(|c| c.st.clone())
    }

    pub fn tiller_link(&self, host: &str) -> Option<Link> {
        self.tiller_state(host).and_then(|s| s.lock().unwrap().link.clone())
    }

    /// Once a frame: a connection for each host while the tab is on, the
    /// window's focus told to the hosts, and their news shown.
    pub fn tiller_tick(&mut self, ctx: &egui::Context) {
        let want: Vec<TillerHost> = if self.settings.tiller { self.settings.tiller_hosts.clone() } else { vec![] };
        self.tiller.conns.retain(|name, _| want.iter().any(|h| &h.name == name));
        let focused = ctx.input(|i| i.focused);
        let changed = self.tiller.focused.replace(focused) != Some(focused);
        for h in want {
            if !self.tiller.conns.contains_key(&h.name) {
                let st: St = Arc::default();
                let (stop, rx) = watch::channel(false);
                let kick = Arc::new(Notify::new());
                let fg = Arc::new(AtomicBool::new(focused));
                self.rt.spawn(keep(h.clone(), st.clone(), self.ctx.clone(), rx, kick.clone(), fg));
                self.tiller.conns.insert(h.name.clone(), Conn { st, stop, kick });
            } else if changed {
                // The host pushes to the phone only while nobody is looking here.
                if let Some(l) = self.tiller_link(&h.name) {
                    self.rt.spawn(async move { l.client_state(focused).await });
                }
            }
        }
        self.tiller_forget_chats();
        let mut news = vec![];
        for (name, c) in &self.tiller.conns {
            news.extend(c.st.lock().unwrap().news.drain(..).map(|n| (name.clone(), n)));
        }
        for (host, n) in news {
            match n {
                News::Notice(m, err) => self.notify(m, err),
                News::Approval(a) => {
                    let title = trf!("{host} wants to use {tool}", host = host, tool = a.tool);
                    self.notify_away(&title, &a.summary);
                }
            }
        }
    }

    /// Runs `f` on the host's connection, with errors as a toast. Does
    /// nothing but say so while the host isn't connected.
    pub fn tiller_do<F, Fut>(&self, host: &str, f: F)
    where
        F: FnOnce(Link, St, egui::Context) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let Some(st) = self.tiller_state(host) else { return };
        let link = st.lock().unwrap().link.clone();
        let Some(link) = link else {
            st.lock().unwrap().news.push(News::Notice(trf!("{host} isn't connected", host = host), true));
            return;
        };
        let ctx = self.ctx.clone();
        self.rt.spawn(async move {
            if let Err(e) = f(link, st.clone(), ctx.clone()).await {
                st.lock().unwrap().news.push(News::Notice(format!("{e:#}"), true));
            }
            ctx.request_repaint();
        });
    }

    /// Connects again now, or fetches its sessions again when connected.
    pub fn tiller_refresh(&mut self, name: &str) {
        let Some(c) = self.tiller.conns.get(name) else { return };
        let link = c.st.lock().unwrap().link.clone();
        match link {
            Some(l) => {
                self.rt.spawn(refresh_all(l, c.st.clone(), self.ctx.clone()));
            }
            None => c.kick.notify_one(),
        }
    }

    /// A card showing a session's active pane.
    pub fn tiller_open(&mut self, host: &str, session: &str) {
        let Some(h) = self.tiller_host(host) else {
            return;
        };
        let mut cmd = vec![
            sh_quote(&crate::net::pitwall_binary().display().to_string()),
            "tiller-pane".into(),
            "--name".into(),
            sh_quote(&h.name),
            "--session".into(),
            sh_quote(session),
        ];
        if h.local {
            cmd.push("--local".into());
        } else {
            cmd.extend(["--ssh".into(), sh_quote(&h.ssh_target()), "--port".into(), h.port().to_string()]);
        }
        if let Some(helper) = h.helper.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.extend(["--helper".into(), sh_quote(helper)]);
        }
        if !h.addr.is_empty() {
            cmd.extend(["--addr".into(), sh_quote(&h.addr), "--transport".into(), h.transport.as_str().into()]);
        }
        if !h.relay.is_empty() {
            cmd.extend(["--relay".into(), sh_quote(&h.relay)]);
        }
        let (rows, cols) = self.pane_grid();
        let req = NewTask {
            name: format!("{session} · {}", h.name),
            agent: "shell".into(),
            no_worktree: true,
            cwd: Some(card_dir(&h.name).display().to_string()),
            args: vec!["-c".into(), format!("exec {}", cmd.join(" "))],
            rows,
            cols,
            ..Default::default()
        };
        self.call(Request::NewTask(req), move |r| match r {
            Ok(Response::Task(t)) => Some(Reply::TillerCard(t)),
            Err(e) => Some(Reply::CreateFailed(e)),
            _ => None,
        });
    }

    /// Starts a tmux session on the host and opens it.
    pub fn tiller_new_session(&mut self, host: &str) {
        let name = self.tiller.new_session.remove(host).unwrap_or_default().trim().to_string();
        if name.is_empty() {
            return;
        }
        let (tx, hname) = (self.tx.clone(), host.to_string());
        self.tiller_do(host, move |link, st, ctx| async move {
            let name = link.sessions_new(&name, None, None).await?;
            refresh_sessions(link, st, ctx.clone()).await;
            let _ = tx.send(Ev::Reply(Reply::TillerSessionStarted { host: hname, session: name }));
            ctx.request_repaint();
            Ok(())
        });
    }

    pub fn tiller_kill_session(&mut self, host: &str, session: &str) {
        let s = session.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            link.sessions_kill(&s).await?;
            refresh_sessions(link, st, ctx).await;
            Ok(())
        });
    }

    /// Pairs with the host in the pasted code (from `tillerd pair` on it),
    /// then adds it, or updates it if it's there already.
    pub fn tiller_add_from_form(&mut self) {
        let text = self.tiller.form.clone().unwrap_or_default();
        let ticket = match tiller_iroh::parse_ticket(&text) {
            Ok(t) => t,
            Err(e) => return self.notify(format!("{e:#}"), true),
        };
        self.tiller.pairing = true;
        let (tx, ctx) = (self.tx.clone(), self.ctx.clone());
        self.rt.spawn(async move {
            let h = TillerHost::from_ticket(&ticket);
            let r = async {
                // The relay's token goes in before the first dial: the relay
                // turns away whoever comes without it.
                if let Some((url, token)) = &ticket.relay {
                    tiller_iroh::set_relay_token(url, token)?;
                }
                Link::pair(&h, &ticket.code).await
            }
            .await
            .map(|_| h)
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Ev::Reply(Reply::TillerPaired(r)));
            ctx.request_repaint();
        });
    }

    pub fn tiller_paired(&mut self, r: Result<TillerHost, String>) {
        self.tiller.pairing = false;
        match r {
            Ok(h) => {
                self.tiller.form = None;
                self.tiller_save_host(h);
            }
            Err(e) => self.notify(e, true),
        }
    }

    /// tillerd on this machine, reached without SSH.
    pub fn tiller_add_local(&mut self) {
        let name = hostname();
        self.tiller_save_host(TillerHost { name, local: true, ..Default::default() });
    }

    fn tiller_save_host(&mut self, h: TillerHost) {
        let hosts = &mut self.settings.tiller_hosts;
        let same = |x: &TillerHost| (!h.host_id.is_empty() && x.host_id == h.host_id) || (h.local && x.local) || x.name == h.name;
        let name = h.name.clone();
        match hosts.iter_mut().find(|x| same(x)) {
            Some(x) => {
                *x = h;
                self.notify(trf!("Updated {name}", name = name), false);
            }
            None => {
                hosts.push(h);
                self.notify(trf!("Added {name}", name = name), false);
            }
        }
        // A new address or relay needs a new connection.
        self.tiller.conns.remove(&name);
    }

    /// Shows the host's screen, or brings its window forward.
    pub fn tiller_screen(&mut self, name: &str) {
        if let Some(v) = self.tiller.screens.iter().find(|v| v.lock().unwrap().host == name) {
            let id = v.lock().unwrap().id;
            self.ctx.send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
            return;
        }
        let Some(h) = self.tiller_host(name).filter(|h| !h.addr.is_empty()) else {
            return;
        };
        let source = crate::screen::Source::Iroh(h.addr, h.relay);
        let v = crate::screen::Viewer::new(name, source, self.rt.handle().clone());
        v.lock().unwrap().fill = self.settings.screen_fill;
        self.tiller.screens.push(v);
    }

    /// The made-up desktop, for the screenshot harness.
    #[cfg(debug_assertions)]
    pub fn tiller_screen_demo(&mut self) {
        let v = crate::screen::Viewer::new("demo", crate::screen::Source::Demo, self.rt.handle().clone());
        self.tiller.screens.push(v);
    }

    /// Keeps each screen's window open; egui drops a viewport that isn't
    /// shown in a pass.
    pub fn show_screens(&mut self, ctx: &egui::Context) {
        self.tiller.screens.retain(|v| !v.lock().unwrap().closed);
        for v in &self.tiller.screens {
            let (id, title) = {
                let mut s = v.lock().unwrap();
                if std::mem::take(&mut s.fill_changed) {
                    self.settings.screen_fill = s.fill;
                }
                (s.id, s.title())
            };
            let builder = egui::ViewportBuilder::default()
                .with_title(title)
                .with_inner_size([1200.0, 780.0])
                .with_min_inner_size([420.0, 300.0]);
            let v = v.clone();
            ctx.show_viewport_deferred(id, builder, move |ui, _| crate::screen::show(ui, &v));
        }
    }

    pub fn tiller_remove(&mut self, name: &str) {
        for v in &self.tiller.screens {
            let mut s = v.lock().unwrap();
            if s.host == name {
                s.close();
            }
        }
        self.settings.tiller_hosts.retain(|h| h.name != name);
        self.tiller.conns.remove(name);
        self.tiller.ui.remove(name);
        let item = host_item(name);
        self.cards.retain(|c| c.item != item);
        self.tabs.retain(|t| t.id != item);
        self.notify(tr("Removed. Its open cards keep running until you close them."), false);
    }

    // ── what the cards ask for ─────────────────────────────────────────

    pub fn tiller_decide(&mut self, host: &str, id: &str, d: Decision) {
        let id = id.to_string();
        self.tiller_do(host, move |link, st, _| async move {
            link.decide(&id, d, None).await?;
            st.lock().unwrap().approvals.retain(|a| a.id != id);
            Ok(())
        });
    }

    pub fn tiller_set_mode(&mut self, host: &str, m: ApprovalMode) {
        self.tiller_do(host, move |link, st, _| async move {
            let m = link.approval_mode(Some(m)).await?;
            st.lock().unwrap().mode = m;
            Ok(())
        });
    }

    /// Starts watching an agent's transcript, once.
    pub fn tiller_watch_chat(&mut self, host: &str, sid: &str) {
        let Some(st) = self.tiller_state(host) else { return };
        let link = {
            let mut s = st.lock().unwrap();
            if s.chats.contains_key(sid) {
                return;
            }
            s.chats.insert(sid.to_string(), Loaded::default());
            s.link.clone()
        };
        if let Some(l) = link {
            self.rt.spawn(subscribe(l, st, self.ctx.clone(), sid.to_string()));
        }
    }

    /// Stops watching transcripts no card shows any more.
    pub fn tiller_forget_chats(&mut self) {
        for (host, c) in &self.tiller.conns {
            let item = host_item(host);
            let shown: HashSet<String> = self
                .cards
                .iter()
                .filter(|t| t.item == item)
                .filter_map(|t| match &t.child {
                    crate::app::Child::Tiller(View::Chat(sid)) => Some(sid.clone()),
                    _ => None,
                })
                .collect();
            let mut s = c.st.lock().unwrap();
            let gone: Vec<String> = s.chats.keys().filter(|k| !shown.contains(*k)).cloned().collect();
            for sid in gone {
                s.chats.remove(&sid);
                if let Some(l) = s.link.clone() {
                    self.rt.spawn(async move { l.chat_unsubscribe(&sid).await });
                }
            }
        }
    }

    pub fn tiller_chat_send(&mut self, host: &str, sid: &str, text: String) {
        let sid = sid.to_string();
        self.tiller_do(host, move |link, _, _| async move { link.chat_send(&sid, &text).await });
    }

    pub fn tiller_interrupt(&mut self, host: &str, sid: &str) {
        let sid = sid.to_string();
        self.tiller_do(host, move |link, _, _| async move { link.chat_interrupt(&sid).await });
    }

    /// Lists a folder, now or again.
    pub fn tiller_list(&mut self, host: &str, path: &str, hidden: bool) {
        let path = path.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            {
                let mut s = st.lock().unwrap();
                s.hidden = hidden;
                s.dirs.entry(path.clone()).or_default();
            }
            list_dir(link, st, ctx, path, Some(hidden)).await;
            Ok(())
        });
    }

    pub fn tiller_open_file(&mut self, host: &str, path: &str, reload: bool) {
        let Some(st) = self.tiller_state(host) else { return };
        {
            let mut s = st.lock().unwrap();
            if s.files.contains_key(path) && !reload {
                return;
            }
            s.files.insert(path.to_string(), Loaded::default());
        }
        let path = path.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            read_file(link, st, ctx, path).await;
            Ok(())
        });
    }

    pub fn tiller_save_file(&mut self, host: &str, path: &str, text: String) {
        let path = path.to_string();
        let h = host.to_string();
        if let Some(u) = self.tiller.ui.get_mut(host) {
            u.edits.remove(&path);
        }
        self.tiller_do(host, move |link, st, ctx| async move {
            link.files_write(&path, text.as_bytes(), false, false).await?;
            st.lock().unwrap().news.push(News::Notice(trf!("Saved {file} on {host}", file = tiller::base_name(&path), host = h), false));
            read_file(link, st, ctx, path).await;
            Ok(())
        });
    }

    /// Runs a change to the host's files, then lists `dir` again.
    pub fn tiller_files_op(&mut self, host: &str, dir: &str, op: FileOp) {
        let dir = dir.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            match op {
                FileOp::Mkdir(p) => link.files_mkdir(&p).await?,
                FileOp::Create(p) => {
                    link.files_write(&p, b"", false, true).await?;
                }
                FileOp::Rename(from, to) => link.files_rename(&from, &to).await?,
                FileOp::Delete(p, recursive) => link.files_delete(&p, recursive).await?,
            }
            list_dir(link, st, ctx, dir, None).await;
            Ok(())
        });
    }

    pub fn tiller_git_load(&mut self, host: &str, cwd: &str) {
        let Some(st) = self.tiller_state(host) else { return };
        {
            let mut s = st.lock().unwrap();
            s.git = GitData { cwd: cwd.to_string(), ..Default::default() };
        }
        let cwd = cwd.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            git_status(link, st, ctx, cwd).await;
            Ok(())
        });
    }

    /// Shows a diff on the git card's right side: a file's changes, all of
    /// them, or a commit.
    pub fn tiller_git_diff(&mut self, host: &str, what: GitDiff) {
        let Some(st) = self.tiller_state(host) else { return };
        let (cwd, title) = {
            let mut s = st.lock().unwrap();
            let title = match &what {
                GitDiff::All(false) => tr("Unstaged").to_string(),
                GitDiff::All(true) => tr("Staged").to_string(),
                GitDiff::File(p, _) => p.clone(),
                GitDiff::Commit(c) => c.subject.clone(),
            };
            s.git.diff = Some((title.clone(), Loaded::default()));
            (s.git.cwd.clone(), title)
        };
        self.tiller_do(host, move |link, st, ctx| async move {
            let r = match &what {
                GitDiff::All(staged) => link.git_diff(&cwd, None, *staged).await,
                GitDiff::File(p, staged) => link.git_diff(&cwd, Some(p), *staged).await,
                GitDiff::Commit(c) => link.git_show(&cwd, &c.hash).await,
            };
            let r = r.map(|t| pitwall_core::git::parse(&t)).map_err(|e| format!("{e:#}"));
            let mut s = st.lock().unwrap();
            if let Some((t, d)) = &mut s.git.diff {
                if *t == title {
                    d.value = Some(r);
                }
            }
            ctx.request_repaint();
            Ok(())
        });
    }

    pub fn tiller_run_start(&mut self, host: &str, cwd: &str, cmd: &str) {
        let (cwd, cmd) = (cwd.to_string(), cmd.to_string());
        let h = host.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            let id = link.runs_start(&cwd, &cmd, None).await?;
            let runs = link.runs().await?;
            {
                let mut s = st.lock().unwrap();
                s.runs = runs;
                s.news.push(News::Notice(trf!("Started on {host}", host = h), false));
                s.output.entry(id).or_default();
            }
            ctx.request_repaint();
            Ok(())
        });
    }

    /// What a run printed before this connection saw it, then live.
    pub fn tiller_run_load(&mut self, host: &str, id: &str) {
        let id = id.to_string();
        self.tiller_do(host, move |link, st, ctx| async move {
            let (run, out) = link.run_get(&id).await?;
            let mut s = st.lock().unwrap();
            s.output.insert(id.clone(), out);
            if let Some(r) = s.runs.iter_mut().find(|r| r.id == id) {
                *r = run;
            }
            ctx.request_repaint();
            Ok(())
        });
    }

    pub fn tiller_run_kill(&mut self, host: &str, id: &str) {
        let id = id.to_string();
        self.tiller_do(host, move |link, _, _| async move { link.run_kill(&id).await });
    }

    /// The first approval waiting on any host, when no local one is.
    pub fn tiller_shown_approval(&self) -> Option<(String, Approval)> {
        let mut names: Vec<&String> = self.tiller.conns.keys().collect();
        names.sort();
        names.into_iter().find_map(|h| {
            let s = self.tiller.conns[h].st.lock().unwrap();
            s.approvals.first().map(|a| (h.clone(), a.clone()))
        })
    }

    pub fn tiller_approval_count(&self) -> usize {
        self.tiller.conns.values().map(|c| c.st.lock().unwrap().approvals.len()).sum()
    }
}

pub enum FileOp {
    Mkdir(String),
    Create(String),
    Rename(String, String),
    Delete(String, bool),
}

pub enum GitDiff {
    /// Every change, staged or not.
    All(bool),
    File(String, bool),
    Commit(Commit),
}

fn hostname() -> String {
    std::process::Command::new("hostname")
        .arg("-s")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "This machine".into())
}
