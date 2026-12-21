//! Client side of the Tiller protocol, so pitwall can work with a machine
//! running tillerd the way the Tiller phone app does: its tmux sessions as
//! terminals, its agents and their approvals.
//!
//! The wire format is Tiller's docs/PROTOCOL.md: frames of `len u32 BE`
//! (kind byte + payload), `kind`, payload. JSON frames carry requests,
//! responses and events; PANE_OUT/PANE_IN carry raw terminal bytes. Over
//! iroh (see [crate::tiller_iroh]) the link is one QUIC stream; over SSH it's
//! the stdin/stdout of `tillerd stdio` on the host.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::time::Instant;

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot, watch};

pub use crate::tiller_iroh::Route;
pub use crate::tiller_api::*;

pub const KIND_JSON: u8 = 0x01;
pub const KIND_PANE_OUT: u8 = 0x02;
pub const KIND_PANE_IN: u8 = 0x03;
pub const KIND_PING: u8 = 0x05;
pub const KIND_PONG: u8 = 0x06;
pub(crate) const MAX_FRAME: usize = 16 << 20;

/// A ping is a few bytes, so every 5 s costs nothing, and a host that went
/// away without closing the connection shows as gone within about 15 s.
pub const PING_EVERY: Duration = Duration::from_secs(5);
pub const PONG_DEADLINE: Duration = Duration::from_secs(12);
/// How long a [Link::probe] waits for its pong.
pub const PROBE_DEADLINE: Duration = Duration::from_secs(5);

/// What runs over SSH: tillerd from ~/.local/bin, where the deploy puts it,
/// or from PATH.
pub const DEFAULT_HELPER: &str = r#"if [ -x "$HOME/.local/bin/tillerd" ]; then exec "$HOME/.local/bin/tillerd" stdio; else exec tillerd stdio; fi"#;

/// A Tiller host as pitwall keeps it.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct TillerHost {
    pub name: String,
    /// tillerd's host id, so pairing the same host again updates it.
    pub host_id: String,
    /// The host's iroh address (`EndpointAddr` as JSON), from its pairing code.
    pub addr: String,
    pub ssh_host: String,
    pub ssh_port: u16,
    pub ssh_user: String,
    /// Overrides [DEFAULT_HELPER].
    pub helper: Option<String>,
    /// tillerd on this machine: run the helper directly, no SSH.
    pub local: bool,
    pub transport: Transport,
    /// The relay the host runs instead of the public ones, from its pairing
    /// code. Its token is kept apart, see [crate::tiller_iroh::relay_token].
    pub relay: String,
}

/// How to reach a host. Auto uses iroh when the host is paired for it and
/// falls back to SSH.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Auto,
    Ssh,
    #[serde(alias = "webrtc")]
    Iroh,
}

impl Transport {
    pub fn as_str(self) -> &'static str {
        match self {
            Transport::Auto => "auto",
            Transport::Ssh => "ssh",
            Transport::Iroh => "iroh",
        }
    }

    pub fn parse(s: &str) -> Option<Transport> {
        match s {
            "auto" => Some(Transport::Auto),
            "ssh" => Some(Transport::Ssh),
            "iroh" | "webrtc" => Some(Transport::Iroh),
            _ => None,
        }
    }
}

impl TillerHost {
    /// From a pairing code. The code itself is only good for [Link::pair].
    pub fn from_ticket(t: &crate::tiller_iroh::Ticket) -> TillerHost {
        let (ssh_host, ssh_port, ssh_user) = t.ssh.clone().unwrap_or_default();
        TillerHost {
            name: if t.name.is_empty() { t.host_id.clone() } else { t.name.clone() },
            host_id: t.host_id.clone(),
            addr: t.addr.clone(),
            ssh_host,
            ssh_port,
            ssh_user,
            relay: t.relay.as_ref().map(|r| r.0.clone()).unwrap_or_default(),
            ..Default::default()
        }
    }

    fn iroh(&self) -> bool {
        !self.addr.is_empty() && self.transport != Transport::Ssh
    }

    fn ssh(&self) -> bool {
        !self.ssh_host.is_empty() && self.transport != Transport::Iroh
    }

    /// How the host is reached, for the host list.
    pub fn route_label(&self) -> String {
        if self.local {
            return self.ssh_target();
        }
        match (self.iroh(), self.ssh()) {
            (true, true) => format!("iroh · {}", self.ssh_target()),
            (true, false) => "iroh".into(),
            _ => self.ssh_target(),
        }
    }

    /// `user@host`, or just the host when no user is set.
    pub fn ssh_target(&self) -> String {
        if self.local {
            return "this machine".into();
        }
        if self.ssh_user.is_empty() {
            self.ssh_host.clone()
        } else {
            format!("{}@{}", self.ssh_user, self.ssh_host)
        }
    }

    pub fn port(&self) -> u16 {
        if self.ssh_port == 0 {
            22
        } else {
            self.ssh_port
        }
    }

    pub fn helper(&self) -> &str {
        self.helper.as_deref().filter(|h| !h.trim().is_empty()).unwrap_or(DEFAULT_HELPER)
    }

    /// The `ssh` arguments that open a link. `batch` fails instead of
    /// prompting, for connections with no terminal to prompt in.
    pub fn ssh_args(&self, batch: bool) -> Vec<String> {
        let mut a = vec![
            "-T".into(),
            "-o".into(),
            "ServerAliveInterval=15".into(),
            "-o".into(),
            "ConnectTimeout=10".into(),
            "-p".into(),
            self.port().to_string(),
        ];
        if batch {
            a.extend(["-o".into(), "BatchMode=yes".into()]);
        }
        a.push(self.ssh_target());
        a.push(self.helper().to_string());
        a
    }
}

#[derive(Clone, Copy)]
struct Hello<'a> {
    pair: &'a str,
    foreground: bool,
}

/// Something the host sent that isn't a reply.
#[derive(Debug)]
pub enum Incoming {
    Event { name: String, data: Value },
    PaneOut { pane: u32, data: Vec<u8> },
}

type Pending = Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>;
type Child = Arc<tokio::sync::Mutex<tokio::process::Child>>;

/// What a link's tasks share. The keepalive holds only this and weak
/// handles, so it never keeps a connection open by itself.
struct Shared {
    pending: Pending,
    /// Why the link ended, once it has.
    closed: watch::Sender<Option<String>>,
    /// Pings carry the time they were sent, counted from here.
    born: Instant,
    last_pong: Mutex<Instant>,
    latency: Mutex<Option<Duration>>,
}

impl Shared {
    /// Ends the link: fails what's waiting and stops the reader, which drops
    /// the event channel so its receiver sees the end.
    fn close(&self, reason: &str) -> bool {
        let first = self.closed.send_if_modified(|c| {
            if c.is_some() {
                return false;
            }
            *c = Some(reason.to_string());
            true
        });
        if first {
            for (_, tx) in self.pending.lock().unwrap().drain() {
                let _ = tx.send(Err(anyhow!("{reason}")));
            }
        }
        first
    }

    fn reason(&self) -> Option<String> {
        self.closed.borrow().clone()
    }
}

/// One connection to tillerd. Cheap to clone; the connection (and the ssh
/// process behind it) closes when the last clone and the receiver are gone,
/// or at once with [Link::close].
#[derive(Clone)]
pub struct Link {
    out: mpsc::UnboundedSender<Vec<u8>>,
    shared: Arc<Shared>,
    next: Arc<AtomicU64>,
    _child: Option<Child>,
    via: Via,
}

#[derive(Clone)]
enum Via {
    /// A byte stream we know nothing about, or tillerd on this machine.
    Other,
    Ssh,
    /// Weak, so the route can be read without keeping the connection open.
    Iroh(iroh::endpoint::WeakConnectionHandle),
}

impl Link {
    /// Connects the way the host's transport says. Auto goes over iroh when
    /// the host is paired for it, and tries SSH if that fails.
    pub async fn connect(h: &TillerHost, batch: bool) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        Link::connect_as(h, batch, true).await
    }

    /// [Link::connect], saying whether someone is looking at this client.
    /// The host sends its push notifications only while nobody is.
    pub async fn connect_as(h: &TillerHost, batch: bool, foreground: bool) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        let hello = Hello { pair: "", foreground };
        if h.local {
            return Link::connect_ssh_as(h, batch, hello).await;
        }
        match (h.iroh(), h.ssh()) {
            (true, false) => Link::connect_iroh(h, hello).await,
            (false, true) => Link::connect_ssh_as(h, batch, hello).await,
            (true, true) => match Link::connect_iroh(h, hello).await {
                Ok(l) => Ok(l),
                Err(e) => Link::connect_ssh_as(h, batch, hello).await.map_err(|s| anyhow!("iroh: {e:#}\nSSH: {s:#}")),
            },
            (false, false) => bail!("{} has no address; paste a new pairing code from `tillerd pair` on it", h.name),
        }
    }

    /// Redeems a pairing code: the host trusts this install from then on.
    pub async fn pair(h: &TillerHost, code: &str) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        if code.is_empty() {
            bail!("the pairing code has no code in it");
        }
        Link::connect_iroh(h, Hello { pair: code, foreground: true }).await
    }

    async fn connect_iroh(h: &TillerHost, hello: Hello<'_>) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        let (conn, r, w) = crate::tiller_iroh::open(&h.addr, &h.relay).await?;
        let (mut link, rx) = Link::over(r, w);
        link.via = Via::Iroh(conn.weak_handle());
        link.hello_with(hello).await?;
        Ok((link, rx))
    }

    /// Runs tillerd over `ssh` (or directly, for this machine) and says hello.
    pub async fn connect_ssh(h: &TillerHost, batch: bool) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        Link::connect_ssh_as(h, batch, Hello { pair: "", foreground: true }).await
    }

    async fn connect_ssh_as(h: &TillerHost, batch: bool, hello: Hello<'_>) -> Result<(Link, mpsc::UnboundedReceiver<Incoming>)> {
        let mut cmd = if h.local {
            let mut c = tokio::process::Command::new("sh");
            c.arg("-c").arg(h.helper());
            c
        } else {
            let mut c = tokio::process::Command::new("ssh");
            c.args(h.ssh_args(batch));
            c
        };
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("running ssh")?;
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut stderr = child.stderr.take().expect("piped");
        // ssh and the remote shell explain failures on stderr ("Permission
        // denied", "tillerd: not found"); keep the tail for the error.
        let err_tail = Arc::new(Mutex::new(String::new()));
        let et = err_tail.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 1024];
            while let Ok(n) = stderr.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let mut t = et.lock().unwrap();
                t.push_str(&String::from_utf8_lossy(&buf[..n]));
                let keep = t.len().saturating_sub(2000);
                t.drain(..keep);
            }
        });
        let (mut link, rx) = Link::over(stdout, stdin);
        link._child = Some(Arc::new(tokio::sync::Mutex::new(child)));
        if !h.local {
            link.via = Via::Ssh;
        }
        match link.hello_with(hello).await {
            Ok(_) => Ok((link, rx)),
            Err(e) => {
                // Let stderr drain before reporting.
                tokio::time::sleep(Duration::from_millis(200)).await;
                let tail = err_tail.lock().unwrap().trim().to_string();
                if tail.is_empty() {
                    Err(e)
                } else {
                    Err(anyhow!("{}", last_lines(&tail, 3)))
                }
            }
        }
    }

    /// A link over any byte stream.
    pub fn over<R, W>(r: R, w: W) -> (Link, mpsc::UnboundedReceiver<Incoming>)
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (in_tx, in_rx) = mpsc::unbounded_channel();
        let now = Instant::now();
        let shared = Arc::new(Shared {
            pending: Mutex::default(),
            closed: watch::channel(None).0,
            born: now,
            last_pong: Mutex::new(now),
            latency: Mutex::default(),
        });

        let mut w = w;
        let mut stop = shared.closed.subscribe();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    f = out_rx.recv() => {
                        let Some(f) = f else { break };
                        if w.write_all(&f).await.is_err() || w.flush().await.is_err() {
                            break;
                        }
                    }
                    _ = until_closed(&mut stop) => break,
                }
            }
            let _ = w.shutdown().await;
        });

        let (sh, o) = (shared.clone(), out.clone());
        tokio::spawn(async move {
            let mut stop = sh.closed.subscribe();
            let reason = tokio::select! {
                r = read_loop(r, &sh, &in_tx, &o) => r,
                _ = until_closed(&mut stop) => return,
            };
            sh.close(&reason);
        });

        let link = Link { out, shared, next: Arc::new(AtomicU64::new(1)), _child: None, via: Via::Other };
        (link, in_rx)
    }

    /// Why the link ended, or None while it's up.
    pub fn closed(&self) -> Option<String> {
        self.shared.reason()
    }

    /// Waits until the link ends and says why.
    pub async fn wait_closed(&self) -> String {
        let mut rx = self.shared.closed.subscribe();
        let r = rx.wait_for(Option::is_some).await.map(|r| r.clone().unwrap_or_default());
        r.unwrap_or_else(|_| "connection closed".into())
    }

    /// Hangs up now, for a host that stopped answering.
    pub fn close(&self, reason: &str) {
        hang_up(&self.shared, &self.via, self._child.as_ref().map(Arc::downgrade), reason);
    }

    /// Round trip of the last ping that came back.
    pub fn latency(&self) -> Option<Duration> {
        *self.shared.latency.lock().unwrap()
    }

    pub fn ping(&self) {
        send_ping(&self.out, &self.shared);
    }

    /// Pings every [PING_EVERY] and hangs up once nothing has come back for
    /// [PONG_DEADLINE]. Stops when the link ends.
    pub fn keep_alive(&self) {
        let out = self.out.downgrade();
        let (sh, via, child) = (self.shared.clone(), self.via.clone(), self._child.as_ref().map(Arc::downgrade));
        *sh.last_pong.lock().unwrap() = Instant::now();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(PING_EVERY).await;
                let Some(out) = out.upgrade() else { return };
                if sh.reason().is_some() {
                    return;
                }
                if sh.last_pong.lock().unwrap().elapsed() > PONG_DEADLINE {
                    hang_up(&sh, &via, child, "no response from host");
                    return;
                }
                send_ping(&out, &sh);
            }
        });
    }

    /// Pings now and hangs up unless the answer comes within
    /// [PROBE_DEADLINE], for when there's reason to doubt the connection: the
    /// network changed, or the machine woke up.
    pub fn probe(&self) {
        if self.closed().is_some() {
            return;
        }
        let sent = Instant::now();
        self.ping();
        let (sh, via, child) = (self.shared.clone(), self.via.clone(), self._child.as_ref().map(Arc::downgrade));
        tokio::spawn(async move {
            tokio::time::sleep(PROBE_DEADLINE).await;
            if *sh.last_pong.lock().unwrap() < sent {
                hang_up(&sh, &via, child, "no response from host");
            }
        });
    }

    /// How this link reaches the host right now. None for tillerd on this
    /// machine, and over iroh until a path is picked or once it has closed.
    pub fn route(&self) -> Option<Route> {
        match &self.via {
            Via::Other => None,
            Via::Ssh => Some(Route::Ssh),
            Via::Iroh(weak) => Route::of(&weak.upgrade()?),
        }
    }

    pub async fn hello(&self) -> Result<Value> {
        self.hello_with(Hello { pair: "", foreground: true }).await
    }

    /// Hello, with a pairing code when this install isn't trusted yet.
    async fn hello_with(&self, h: Hello<'_>) -> Result<Value> {
        let mut p = json!({"client": "pitwall", "version": crate::VERSION, "last_seq": 0, "foreground": h.foreground});
        if !h.pair.is_empty() {
            p["pair"] = h.pair.into();
        }
        self.call("hello", p).await
    }

    /// One request; fails after 30 s.
    pub async fn call(&self, method: &str, params: Value) -> Result<Value> {
        if let Some(why) = self.closed() {
            bail!("{why}");
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.shared.pending.lock().unwrap().insert(id, tx);
        // It may have closed in between, after the pending calls were failed.
        if let Some(why) = self.closed() {
            self.shared.pending.lock().unwrap().remove(&id);
            bail!("{why}");
        }
        let body = json!({"t": "req", "id": id, "m": method, "p": params});
        self.out.send(frame(KIND_JSON, body.to_string().as_bytes())).map_err(|_| anyhow!("connection closed"))?;
        match tokio::time::timeout(Duration::from_secs(30), rx).await {
            Ok(Ok(r)) => r,
            Ok(Err(_)) => bail!("connection closed"),
            Err(_) => {
                self.shared.pending.lock().unwrap().remove(&id);
                bail!("{method}: no answer from tillerd")
            }
        }
    }

    /// Types bytes into a pane.
    pub fn input(&self, pane: u32, data: &[u8]) {
        let mut p = pane.to_be_bytes().to_vec();
        p.extend_from_slice(data);
        let _ = self.out.send(frame(KIND_PANE_IN, &p));
    }
}

async fn until_closed(rx: &mut watch::Receiver<Option<String>>) {
    let _ = rx.wait_for(Option::is_some).await.is_ok();
}

fn send_ping(out: &mpsc::UnboundedSender<Vec<u8>>, sh: &Shared) {
    let at = sh.born.elapsed().as_micros() as u64;
    let _ = out.send(frame(KIND_PING, &at.to_be_bytes()));
}

fn hang_up(sh: &Shared, via: &Via, child: Option<Weak<tokio::sync::Mutex<tokio::process::Child>>>, reason: &str) {
    if !sh.close(reason) {
        return;
    }
    if let Via::Iroh(weak) = via {
        if let Some(c) = weak.upgrade() {
            c.close(0u32.into(), b"closed");
        }
    }
    if let Some(c) = child.and_then(|c| c.upgrade()) {
        if let Ok(mut c) = c.try_lock() {
            let _ = c.start_kill();
        }
    }
}

fn last_lines(s: &str, n: usize) -> String {
    let lines: Vec<&str> = s.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

pub fn frame(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = Vec::with_capacity(5 + payload.len());
    f.extend_from_slice(&((payload.len() + 1) as u32).to_be_bytes());
    f.push(kind);
    f.extend_from_slice(payload);
    f
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut r: R,
    sh: &Shared,
    events: &mpsc::UnboundedSender<Incoming>,
    out: &mpsc::UnboundedSender<Vec<u8>>,
) -> String {
    let pending = &sh.pending;
    loop {
        let mut len = [0u8; 4];
        if r.read_exact(&mut len).await.is_err() {
            return "tillerd closed the connection".into();
        }
        let len = u32::from_be_bytes(len) as usize;
        if len == 0 || len > MAX_FRAME {
            return format!("bad frame length {len}");
        }
        let mut buf = vec![0u8; len];
        if r.read_exact(&mut buf).await.is_err() {
            return "tillerd closed the connection".into();
        }
        let (kind, body) = (buf[0], &buf[1..]);
        match kind {
            KIND_JSON => {
                let Ok(v) = serde_json::from_slice::<Value>(body) else { continue };
                match v["t"].as_str() {
                    Some("res") => {
                        let id = v["id"].as_u64().unwrap_or(0);
                        if let Some(tx) = pending.lock().unwrap().remove(&id) {
                            let r = if v["ok"] == true {
                                Ok(v["r"].clone())
                            } else {
                                Err(anyhow!("{}", v["err"]["msg"].as_str().unwrap_or("request failed")))
                            };
                            let _ = tx.send(r);
                        }
                    }
                    Some("evt") => {
                        let name = v["e"].as_str().unwrap_or_default().to_string();
                        let _ = events.send(Incoming::Event { name, data: v["d"].clone() });
                    }
                    _ => {}
                }
            }
            KIND_PANE_OUT if body.len() >= 4 => {
                let pane = u32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                let _ = events.send(Incoming::PaneOut { pane, data: body[4..].to_vec() });
            }
            KIND_PING => {
                let _ = out.send(frame(KIND_PONG, body));
            }
            KIND_PONG => {
                let now = Instant::now();
                *sh.last_pong.lock().unwrap() = now;
                if let Ok(b) = <[u8; 8]>::try_from(body) {
                    let sent = sh.born + Duration::from_micros(u64::from_be_bytes(b));
                    *sh.latency.lock().unwrap() = Some(now.saturating_duration_since(sent));
                }
            }
            _ => {}
        }
    }
}

/// A host name as a folder name.
pub fn slug(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '.' { c.to_ascii_lowercase() } else { '-' })
        .collect();
    let s = s.trim_matches('-');
    if s.is_empty() { "host".into() } else { s.into() }
}

/// A tmux session on the host, from `sessions.list`.
#[derive(Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct Session {
    pub name: String,
    pub windows: u32,
    pub attached: u32,
    pub activity: i64,
    pub path: String,
}

pub async fn sessions(link: &Link) -> Result<Vec<Session>> {
    let r = link.call("sessions.list", json!({})).await?;
    Ok(serde_json::from_value(r["sessions"].clone()).unwrap_or_default())
}

/// The pane to show for a session: the active pane of its active window.
pub fn active_pane(layout: &Value) -> Option<u32> {
    let windows = layout["windows"].as_array()?;
    let w = windows.iter().find(|w| w["active"] == true).or_else(|| windows.first())?;
    let panes = w["panes"].as_array()?;
    let p = panes.iter().find(|p| p["active"] == true).or_else(|| panes.first())?;
    p["id"].as_u64().map(|n| n as u32)
}

/// Whether a layout still has a pane.
pub fn has_pane(layout: &Value, pane: u32) -> bool {
    layout["windows"].as_array().into_iter().flatten().any(|w| {
        w["panes"].as_array().into_iter().flatten().any(|p| p["id"].as_u64() == Some(pane as u64))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_from_tickets() {
        let t = crate::tiller_iroh::parse_ticket(
            r#"{"v":2,"name":"box","host_id":"abc","code":"C","addr":{"id":"x","addrs":[]},"ssh":{"host":"100.64.0.5","port":2222,"user":"jo"}}"#,
        )
        .unwrap();
        let h = TillerHost::from_ticket(&t);
        assert_eq!(h.ssh_target(), "jo@100.64.0.5");
        assert_eq!(h.port(), 2222);
        assert_eq!(h.route_label(), "iroh · jo@100.64.0.5");
        assert_eq!(h.relay, "");
        assert!(h.ssh_args(true).contains(&"BatchMode=yes".to_string()));
        assert_eq!(h.ssh_args(false).last().unwrap(), DEFAULT_HELPER);
        let ssh_only = TillerHost { transport: Transport::Ssh, ..h.clone() };
        assert_eq!(ssh_only.route_label(), "jo@100.64.0.5");
        // Hosts saved while WebRTC existed read as iroh.
        let old: TillerHost = toml::from_str("name = \"b\"\ntransport = \"webrtc\"").unwrap();
        assert_eq!(old.transport, Transport::Iroh);
    }

    #[test]
    fn layout_helpers() {
        let l = json!({"windows":[{"active":false,"panes":[{"id":1,"active":true}]},{"active":true,"panes":[{"id":4,"active":false},{"id":7,"active":true}]}]});
        assert_eq!(active_pane(&l), Some(7));
        assert!(has_pane(&l, 4));
        assert!(!has_pane(&l, 9));
    }

    /// A fake tillerd: answers each request with `reply(method, params)`,
    /// reports what it was asked, and answers pings while `pong` says so.
    fn fake(
        reply: impl Fn(&str, &Value) -> Value + Send + 'static,
        pong: Arc<std::sync::atomic::AtomicBool>,
    ) -> (Link, mpsc::UnboundedReceiver<Incoming>, mpsc::UnboundedReceiver<(String, Value)>) {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let (link, rx) = Link::over(cr, cw);
        let (seen_tx, seen) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            loop {
                let mut len = [0u8; 4];
                if sr.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
                if sr.read_exact(&mut buf).await.is_err() {
                    return;
                }
                match buf[0] {
                    KIND_JSON => {
                        let v: Value = serde_json::from_slice(&buf[1..]).unwrap();
                        let m = v["m"].as_str().unwrap().to_string();
                        let r = json!({"t":"res","id":v["id"],"ok":true,"r":reply(&m, &v["p"])});
                        let _ = seen_tx.send((m, v["p"].clone()));
                        let _ = sw.write_all(&frame(KIND_JSON, r.to_string().as_bytes())).await;
                    }
                    KIND_PING if pong.load(Ordering::Relaxed) => {
                        let _ = sw.write_all(&frame(KIND_PONG, &buf[1..])).await;
                    }
                    _ => {}
                }
            }
        });
        (link, rx, seen)
    }

    #[tokio::test]
    async fn calls_send_what_the_protocol_says() {
        let (link, _rx, mut seen) = fake(
            |m, p| match m {
                "agents.list" => json!({"agents":[{"session_id":"s1","state":"waiting","pane":3}]}),
                "approvals.list" => json!({"approvals":[{"id":"a1","tool":"Bash","summary":"ls"}]}),
                "approvals.mode" => json!({"mode": p["mode"].as_str().unwrap_or("phone")}),
                "usage.get" => json!({"sessions":[{"session_id":"s1","cost_usd":1.5}],"rate_limits":{"five_hour":{"used_percentage":9}}}),
                "chat.subscribe" | "chat.history" => json!({"items":[{"uuid":"u","role":"user","kind":"text","text":"hi"}]}),
                "files.list" => json!({"path":"/home/jo","entries":[{"name":"src","dir":true},{"name":"a.txt","size":3}]}),
                "files.read" => json!({"data":"aGk=","size":2,"truncated":false}),
                "files.write" => json!({"path": p["path"]}),
                "files.stat" => json!({"name":"a.txt","size":3}),
                "git.status" => json!({"branch":"main","files":[{"path":"a","x":".","y":"M"}]}),
                "git.diff" | "git.show" => json!({"diff":"diff --git a/a b/a"}),
                "git.log" => json!({"commits":[{"hash":"abc","short":"abc","subject":"first"}]}),
                "runs.start" => json!({"id":"r1"}),
                "runs.list" => json!({"runs":[{"id":"r1","running":true}]}),
                "runs.get" => json!({"run":{"id":"r1","exit_code":0},"output":"ok\n"}),
                "window.new" => json!({"window":"@4","pane":9}),
                "sessions.new" => json!({"name": p["name"]}),
                "sessions.attach" => json!({"session":"main","windows":[{"id":"@1","active":true,"panes":[{"id":2,"active":true}]}]}),
                "screen.list" => json!({"displays":[{"id":"1","primary":true}],"control":true}),
                _ => json!({}),
            },
            Arc::new(true.into()),
        );
        macro_rules! asked {
            ($m:expr, $p:expr) => {{
                let (m, p) = seen.recv().await.unwrap();
                assert_eq!(m, $m);
                assert_eq!(p, $p, "{}", $m);
            }};
        }
        let a = link.agents().await.unwrap();
        assert_eq!((a[0].state, a[0].pane), (AgentState::Waiting, Some(3)));
        asked!("agents.list", json!({}));
        assert_eq!(link.approvals().await.unwrap()[0].tool, "Bash");
        asked!("approvals.list", json!({}));
        link.decide("a1", Decision::Deny, Some("not that")).await.unwrap();
        asked!("approvals.decide", json!({"id":"a1","decision":"deny","message":"not that"}));
        link.decide("a1", Decision::Allow, None).await.unwrap();
        asked!("approvals.decide", json!({"id":"a1","decision":"allow"}));
        assert_eq!(link.approval_mode(None).await.unwrap(), ApprovalMode::Device);
        asked!("approvals.mode", json!({}));
        assert_eq!(link.approval_mode(Some(ApprovalMode::Terminal)).await.unwrap(), ApprovalMode::Terminal);
        asked!("approvals.mode", json!({"mode":"off"}));
        let (u, rl) = link.usage().await.unwrap();
        assert_eq!((u[0].cost_usd, rl.unwrap().five_hour.unwrap().used_pct), (1.5, 9.0));
        asked!("usage.get", json!({}));
        assert_eq!(link.chat_subscribe("s1", 400).await.unwrap()[0].text, "hi");
        asked!("chat.subscribe", json!({"session_id":"s1","limit":400}));
        link.chat_history("s1", 50).await.unwrap();
        asked!("chat.history", json!({"session_id":"s1","limit":50}));
        link.chat_send("s1", "go on").await.unwrap();
        asked!("chat.send", json!({"session_id":"s1","text":"go on"}));
        link.chat_interrupt("s1").await.unwrap();
        asked!("chat.interrupt", json!({"session_id":"s1"}));
        link.chat_unsubscribe("s1").await.unwrap();
        asked!("chat.unsubscribe", json!({"session_id":"s1"}));

        let l = link.files_list("~", true).await.unwrap();
        assert_eq!((l.path.as_str(), l.entries.len(), l.entries[0].dir), ("/home/jo", 2, true));
        asked!("files.list", json!({"path":"~","hidden":true}));
        assert_eq!(link.files_read("/a", 1024).await.unwrap().text().as_deref(), Some("hi"));
        asked!("files.read", json!({"path":"/a","max":1024}));
        assert_eq!(link.files_write("/b", b"hi", false, true).await.unwrap(), "/b");
        asked!("files.write", json!({"path":"/b","data":"aGk=","append":false,"mkdirs":true}));
        assert_eq!(link.files_stat("/a").await.unwrap().size, 3);
        asked!("files.stat", json!({"path":"/a"}));
        link.files_rename("/a", "/c").await.unwrap();
        asked!("files.rename", json!({"from":"/a","to":"/c"}));
        link.files_delete("/c", true).await.unwrap();
        asked!("files.delete", json!({"path":"/c","recursive":true}));
        link.files_mkdir("/d").await.unwrap();
        asked!("files.mkdir", json!({"path":"/d"}));

        assert_eq!(link.git_status("/w").await.unwrap().files[0].mark(), 'M');
        asked!("git.status", json!({"cwd":"/w"}));
        assert!(link.git_diff("/w", Some("a"), true).await.unwrap().starts_with("diff --git"));
        asked!("git.diff", json!({"cwd":"/w","path":"a","staged":true}));
        link.git_diff("/w", None, false).await.unwrap();
        asked!("git.diff", json!({"cwd":"/w","staged":false}));
        assert_eq!(link.git_log("/w", 60).await.unwrap()[0].subject, "first");
        asked!("git.log", json!({"cwd":"/w","limit":60}));
        link.git_show("/w", "abc").await.unwrap();
        asked!("git.show", json!({"cwd":"/w","rev":"abc"}));

        assert_eq!(link.runs_start("/w", "make", Some("build")).await.unwrap(), "r1");
        asked!("runs.start", json!({"cwd":"/w","cmd":"make","name":"build"}));
        assert!(link.runs().await.unwrap()[0].running);
        asked!("runs.list", json!({}));
        let (run, out) = link.run_get("r1").await.unwrap();
        assert_eq!((run.exit_code, out.as_str()), (Some(0), "ok\n"));
        asked!("runs.get", json!({"id":"r1"}));
        link.run_kill("r1").await.unwrap();
        asked!("runs.kill", json!({"id":"r1"}));

        assert_eq!(link.sessions_new("work", Some("/w"), None).await.unwrap(), "work");
        asked!("sessions.new", json!({"name":"work","cwd":"/w"}));
        link.sessions_kill("work").await.unwrap();
        asked!("sessions.kill", json!({"name":"work"}));
        assert_eq!(link.attach("main", 80, 24).await.unwrap().active_window().unwrap().id, "@1");
        asked!("sessions.attach", json!({"name":"main","cols":80,"rows":24}));
        assert_eq!(link.window_new("main", None, Some("htop"), Some("top")).await.unwrap(), ("@4".into(), Some(9)));
        asked!("window.new", json!({"session":"main","cmd":"htop","name":"top"}));
        link.window_select("@4").await.unwrap();
        asked!("window.select", json!({"window":"@4"}));
        link.window_rename("@4", "logs").await.unwrap();
        asked!("window.rename", json!({"window":"@4","name":"logs"}));
        link.window_kill("@4").await.unwrap();
        asked!("window.kill", json!({"window":"@4"}));
        link.pane_zoom(9).await.unwrap();
        asked!("pane.zoom", json!({"pane":9}));
        link.pane_paste(9, "ls", true).await.unwrap();
        asked!("pane.paste", json!({"pane":9,"text":"ls","enter":true}));
        link.client_state(false).await.unwrap();
        asked!("client.state", json!({"foreground":false}));
        assert!(link.screen_support().await.unwrap().control);
        asked!("screen.list", json!({}));
    }

    #[tokio::test(start_paused = true)]
    async fn keepalive_hangs_up_on_a_silent_host() {
        let pong = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (link, mut rx, _seen) = fake(|_, _| json!({}), pong.clone());
        link.keep_alive();
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert_eq!(link.closed(), None);
        assert!(link.latency().is_some());
        // The host stops answering, as one that lost its network would.
        pong.store(false, Ordering::Relaxed);
        let lost = tokio::time::Instant::now();
        assert_eq!(link.wait_closed().await, "no response from host");
        let took = lost.elapsed();
        assert!(took >= PONG_DEADLINE - PING_EVERY && took <= PONG_DEADLINE + PING_EVERY, "{took:?}");
        assert!(rx.recv().await.is_none());
        assert!(link.call("agents.list", json!({})).await.unwrap_err().to_string().contains("no response"));
    }

    #[tokio::test(start_paused = true)]
    async fn probe_checks_at_once() {
        let pong = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let (link, _rx, _seen) = fake(|_, _| json!({}), pong.clone());
        link.probe();
        tokio::time::sleep(PROBE_DEADLINE * 2).await;
        assert_eq!(link.closed(), None);
        pong.store(false, Ordering::Relaxed);
        let t = tokio::time::Instant::now();
        link.probe();
        assert_eq!(link.wait_closed().await, "no response from host");
        assert!(t.elapsed() <= PROBE_DEADLINE + Duration::from_millis(100));
    }

    #[tokio::test]
    async fn close_fails_what_waits() {
        // A host that never answers requests.
        let (client, _server) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client);
        let (link, mut rx) = Link::over(cr, cw);
        let l = link.clone();
        let waiting = tokio::spawn(async move { l.call("sessions.list", json!({})).await });
        tokio::task::yield_now().await;
        link.close("gone");
        assert_eq!(waiting.await.unwrap().unwrap_err().to_string(), "gone");
        assert!(rx.recv().await.is_none());
        assert_eq!(link.closed().as_deref(), Some("gone"));
    }

    #[tokio::test]
    async fn talks_the_protocol() {
        // A fake tillerd on the other end of an in-memory pipe.
        let (client, server) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let (link, mut rx) = Link::over(cr, cw);
        assert_eq!(link.route(), None);
        tokio::spawn(async move {
            loop {
                let mut len = [0u8; 4];
                if sr.read_exact(&mut len).await.is_err() {
                    return;
                }
                let mut buf = vec![0u8; u32::from_be_bytes(len) as usize];
                sr.read_exact(&mut buf).await.unwrap();
                match buf[0] {
                    KIND_JSON => {
                        let v: Value = serde_json::from_slice(&buf[1..]).unwrap();
                        let r = match v["m"].as_str().unwrap() {
                            "sessions.list" => json!({"t":"res","id":v["id"],"ok":true,"r":{"sessions":[{"name":"main","windows":2}]}}),
                            _ => json!({"t":"res","id":v["id"],"ok":false,"err":{"code":"bad_request","msg":"nope"}}),
                        };
                        sw.write_all(&frame(KIND_JSON, r.to_string().as_bytes())).await.unwrap();
                        let ev = json!({"t":"evt","seq":1,"e":"agent.state","d":{"state":"working"}});
                        sw.write_all(&frame(KIND_JSON, ev.to_string().as_bytes())).await.unwrap();
                    }
                    KIND_PANE_IN => {
                        // Echo typed bytes back as output of the same pane.
                        sw.write_all(&frame(KIND_PANE_OUT, &buf[1..])).await.unwrap();
                    }
                    _ => {}
                }
            }
        });
        let s = sessions(&link).await.unwrap();
        assert_eq!(s[0].name, "main");
        assert_eq!(s[0].windows, 2);
        assert!(link.call("nope", json!({})).await.unwrap_err().to_string().contains("nope"));
        link.input(12, b"ls\r");
        let mut saw_event = false;
        loop {
            match rx.recv().await.unwrap() {
                Incoming::Event { name, .. } => saw_event |= name == "agent.state",
                Incoming::PaneOut { pane, data } => {
                    assert_eq!((pane, data.as_slice()), (12, &b"ls\r"[..]));
                    break;
                }
            }
        }
        assert!(saw_event);
    }
}
