//! `pitwall tiller-pane`: one tmux session on a Tiller host, shown in this
//! terminal. A pitwall card runs it the way an SSH session card runs `ssh`,
//! so the daemon's terminal, scrollback and tiling all work as usual.
//!
//! Typed keys reach the pane with tmux's send-keys, so tmux's own key
//! bindings never see them. Ctrl-B is handled here instead, with tmux's
//! letters for the window commands.

use std::io::Write;
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use pitwall_core::tiller::{self, Incoming, Layout, Link, TillerHost};
use serde_json::json;
use tokio::io::AsyncReadExt;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;

const PREFIX: u8 = 0x02;
const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";

/// Restores the terminal however we leave.
struct Raw;

impl Drop for Raw {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// How a connection ended.
enum End {
    /// The session or pane is gone, or the user left: stop.
    Done(String),
    /// The connection dropped: connect again.
    Lost(String),
}

/// A question on the bottom line, waiting for its answer.
enum Ask {
    Kill(String),
    Rename(String, String),
}

struct View {
    session: String,
    pane: u32,
    /// Show whatever pane is active, so window commands from anywhere move
    /// this card along. False when started on one pane.
    follow: bool,
    layout: Layout,
    prefix: bool,
    ask: Option<Ask>,
    /// A paste in progress, between the bracketed-paste markers.
    paste: Option<Vec<u8>>,
}

fn size() -> (u16, u16) {
    crossterm::terminal::size().unwrap_or((120, 40))
}

/// Writes `text` over the bottom line, in reverse video, and puts the
/// cursor back. The pane's next snapshot paints over it.
fn status(out: &mut std::io::Stdout, text: &str) {
    let (cols, rows) = size();
    let text: String = text.chars().take(cols as usize).collect();
    let _ = write!(out, "\x1b7\x1b[{rows};1H\x1b[7m\x1b[2K{text}\x1b[0m\x1b8");
    let _ = out.flush();
}

pub async fn pane(host: TillerHost, session: &str, pane: Option<u32>) -> Result<()> {
    // This runs in a terminal, so ssh could ask for a password or a host key
    // here. With iroh to use instead, don't let it stop at a prompt.
    let batch = !host.addr.is_empty();
    eprintln!("Connecting to {} ({})…", host.name, host.route_label());
    // The pitwall window says whether someone is looking; a card alone
    // doesn't, so the host still pushes to the phone when nobody is.
    let (link, rx) = Link::connect_as(&host, batch, false).await?;
    if let Some(r) = link.route() {
        eprintln!("Connected to {} · {}", host.name, r.label());
    }
    let mut out = std::io::stdout();
    let mut view = View {
        session: session.to_string(),
        pane: pane.unwrap_or(0),
        follow: pane.is_none(),
        layout: Layout::default(),
        prefix: false,
        ask: None,
        paste: None,
    };
    attach(&link, &mut view).await?;

    let _raw = crossterm::terminal::enable_raw_mode().map(|_| Raw);
    // Clear the "Connecting" line; the pane's snapshot paints the rest.
    let _ = out.write_all(b"\x1b[H\x1b[2J");
    let _ = out.flush();

    // One reader for the whole run; connections come and go under it.
    let (keys_tx, mut keys) = mpsc::unbounded_channel::<Vec<u8>>();
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 4096];
        while let Ok(n) = stdin.read(&mut buf).await {
            if n == 0 || keys_tx.send(buf[..n].to_vec()).is_err() {
                break;
            }
        }
    });
    let mut net = pitwall_core::tiller_iroh::network_events();
    let mut winch = signal(SignalKind::window_change())?;

    let (mut link, mut rx) = (link, rx);
    let reason = loop {
        link.keep_alive();
        match session_loop(&link, &mut rx, &mut view, &mut keys, &mut net, &mut winch, &mut out).await {
            End::Done(r) => break r,
            End::Lost(why) => {
                link.close(&why);
                match reconnect(&host, batch, &why, &mut keys, &mut net, &mut out).await {
                    Some((l, r)) => {
                        (link, rx) = (l, r);
                        let _ = out.write_all(b"\x1b[H\x1b[2J");
                        if let Err(e) = attach(&link, &mut view).await {
                            break format!("{e:#}");
                        }
                    }
                    None => break why,
                }
            }
        }
    };
    drop(_raw);
    let _ = link.call("sessions.detach", json!({"name": session})).await;
    eprintln!("\r\n[{reason}]");
    Ok(())
}

/// Attaches at this terminal's size and picks the pane to show. The host
/// sends a fresh snapshot of each pane after.
async fn attach(link: &Link, v: &mut View) -> Result<()> {
    let (cols, rows) = size();
    v.layout = link.attach(&v.session, cols, rows).await?;
    if v.follow {
        let w = v.layout.active_window().ok_or_else(|| anyhow!("{} has no windows", v.session))?;
        v.pane = w.active_pane().ok_or_else(|| anyhow!("{} has no panes", v.session))?.id;
    } else if v.layout.window_of(v.pane).is_none() {
        bail!("pane {} isn't in {}", v.pane, v.session);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn session_loop(
    link: &Link,
    rx: &mut mpsc::UnboundedReceiver<Incoming>,
    v: &mut View,
    keys: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    net: &mut tokio::sync::broadcast::Receiver<()>,
    winch: &mut tokio::signal::unix::Signal,
    out: &mut std::io::Stdout,
) -> End {
    loop {
        tokio::select! {
            m = rx.recv() => match m {
                None => return End::Lost(link.closed().unwrap_or_else(|| "tillerd closed the connection".into())),
                Some(Incoming::PaneOut { pane, data }) if pane == v.pane => {
                    if out.write_all(&data).and_then(|_| out.flush()).is_err() {
                        return End::Done("terminal closed".into());
                    }
                }
                Some(Incoming::Event { name, data }) => match name.as_str() {
                    "tmux.layout" if data["session"] == v.session.as_str() => {
                        v.layout = serde_json::from_value(data).unwrap_or_default();
                        let shown = if v.follow {
                            v.layout.active_window().and_then(|w| w.active_pane()).map(|p| p.id)
                        } else {
                            v.layout.window_of(v.pane).map(|_| v.pane)
                        };
                        match shown {
                            None => return End::Done("the pane closed".into()),
                            Some(p) if p != v.pane => {
                                v.pane = p;
                                let _ = out.write_all(b"\x1b[H\x1b[2J");
                                let l = link.clone();
                                tokio::spawn(async move { l.pane_snapshot(p).await });
                            }
                            Some(_) => {}
                        }
                    }
                    "tmux.exit" if data["session"] == v.session.as_str() => {
                        return End::Done(format!("the session ended ({})", data["reason"].as_str().unwrap_or("exit")));
                    }
                    _ => {}
                },
                Some(_) => {}
            },
            k = keys.recv() => match k {
                None => return End::Done("terminal closed".into()),
                Some(k) => {
                    if let Some(end) = typed(link, v, &k, out) {
                        return end;
                    }
                }
            },
            _ = winch.recv() => {
                let (c, r) = size();
                let (l, s) = (link.clone(), v.session.clone());
                tokio::spawn(async move {
                    let _ = l.call("sessions.resize", json!({"name": s, "cols": c, "rows": r})).await;
                });
            }
            // The network moved or the machine woke: find out now whether
            // the connection survived, not in fifteen seconds.
            Ok(()) = net.recv() => link.probe(),
        }
    }
}

/// Handles what was typed: pastes, the prefix commands, an answer to a
/// question; anything else goes to the pane.
fn typed(link: &Link, v: &mut View, k: &[u8], out: &mut std::io::Stdout) -> Option<End> {
    if let Some(ask) = v.ask.take() {
        return answer(link, v, ask, k, out);
    }
    let mut rest = k;
    while !rest.is_empty() {
        if let Some(buf) = &mut v.paste {
            match find(rest, PASTE_END) {
                Some(i) => {
                    buf.extend_from_slice(&rest[..i]);
                    let text = String::from_utf8_lossy(buf).into_owned();
                    v.paste = None;
                    let (l, p) = (link.clone(), v.pane);
                    tokio::spawn(async move { l.pane_paste(p, &text, false).await });
                    rest = &rest[i + PASTE_END.len()..];
                    continue;
                }
                None => {
                    buf.extend_from_slice(rest);
                    return None;
                }
            }
        }
        if v.prefix {
            v.prefix = false;
            let (c, tail) = (rest[0], &rest[1..]);
            if let Some(end) = command(link, v, c, out) {
                return Some(end);
            }
            rest = tail;
            continue;
        }
        // Up to the next thing handled here, straight to the pane.
        let paste = find(rest, PASTE_START);
        let prefix = rest.iter().position(|b| *b == PREFIX);
        match (paste, prefix) {
            (Some(i), p) if p.is_none_or(|p| i < p) => {
                send(link, v.pane, &rest[..i]);
                v.paste = Some(Vec::new());
                rest = &rest[i + PASTE_START.len()..];
            }
            (_, Some(p)) => {
                send(link, v.pane, &rest[..p]);
                v.prefix = true;
                rest = &rest[p + 1..];
            }
            _ => {
                send(link, v.pane, rest);
                break;
            }
        }
    }
    None
}

fn send(link: &Link, pane: u32, data: &[u8]) {
    if !data.is_empty() {
        link.input(pane, data);
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// Ctrl-B, then `c`.
fn command(link: &Link, v: &mut View, c: u8, out: &mut std::io::Stdout) -> Option<End> {
    let windows = v.layout.windows.clone();
    let cur = v.layout.window_of(v.pane).cloned();
    let at = cur.as_ref().and_then(|w| windows.iter().position(|x| x.id == w.id)).unwrap_or(0);
    let select = |w: &tiller::Window| {
        let (l, id) = (link.clone(), w.id.clone());
        tokio::spawn(async move { l.window_select(&id).await });
    };
    let cwd = cur.as_ref().and_then(|w| w.active_pane()).map(|p| p.cwd.clone()).unwrap_or_default();
    match c {
        PREFIX => send(link, v.pane, &[PREFIX]),
        b'c' => {
            let (l, s) = (link.clone(), v.session.clone());
            tokio::spawn(async move { l.window_new(&s, Some(&cwd), None, None).await });
        }
        b'n' | b'p' if !windows.is_empty() => {
            let n = windows.len();
            let i = if c == b'n' { (at + 1) % n } else { (at + n - 1) % n };
            select(&windows[i]);
        }
        b'0'..=b'9' => {
            if let Some(w) = windows.iter().find(|w| w.index == (c - b'0') as u32) {
                select(w);
            }
        }
        b'z' => {
            let (l, p) = (link.clone(), v.pane);
            tokio::spawn(async move { l.pane_zoom(p).await });
        }
        b'&' => {
            if let Some(w) = cur {
                status(out, &format!(" Close window {} ({})? y/n ", w.index, w.name));
                v.ask = Some(Ask::Kill(w.id));
            }
        }
        b',' => {
            if let Some(w) = cur {
                status(out, &format!(" Rename window {}: ", w.index));
                v.ask = Some(Ask::Rename(w.id, String::new()));
            }
        }
        b'w' => {
            let list: Vec<String> = windows
                .iter()
                .map(|w| format!("{}:{}{}", w.index, w.name, if Some(&w.id) == cur.as_ref().map(|c| &c.id) { "*" } else { "" }))
                .collect();
            status(out, &format!(" {}   (Ctrl-B then 0-9 n p c , & z d) ", list.join("  ")));
            let (l, p) = (link.clone(), v.pane);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(3)).await;
                l.pane_snapshot(p).await
            });
        }
        b'd' => return Some(End::Done("detached".into())),
        _ => {}
    }
    None
}

fn answer(link: &Link, v: &mut View, ask: Ask, k: &[u8], out: &mut std::io::Stdout) -> Option<End> {
    let repaint = |l: &Link, p: u32| {
        let l = l.clone();
        tokio::spawn(async move { l.pane_snapshot(p).await });
    };
    match ask {
        Ask::Kill(id) => {
            if k.first() == Some(&b'y') {
                let l = link.clone();
                tokio::spawn(async move { l.window_kill(&id).await });
            }
            repaint(link, v.pane);
        }
        Ask::Rename(id, mut name) => {
            for &b in k {
                match b {
                    b'\r' | b'\n' => {
                        if !name.trim().is_empty() {
                            let l = link.clone();
                            let n = name.trim().to_string();
                            tokio::spawn(async move { l.window_rename(&id, &n).await });
                        }
                        repaint(link, v.pane);
                        return None;
                    }
                    0x1b | 0x03 => {
                        repaint(link, v.pane);
                        return None;
                    }
                    0x7f | 0x08 => {
                        name.pop();
                    }
                    b if b >= 0x20 => name.push(b as char),
                    _ => {}
                }
            }
            let idx = v.layout.windows.iter().find(|w| w.id == id).map_or(0, |w| w.index);
            status(out, &format!(" Rename window {idx}: {name}"));
            v.ask = Some(Ask::Rename(id, name));
        }
    }
    None
}

/// Connects again after `why`, waiting longer each time up to 30 s and
/// trying at once when the network changes. None when the user gives up
/// with Ctrl-C.
async fn reconnect(
    host: &TillerHost,
    batch: bool,
    why: &str,
    keys: &mut mpsc::UnboundedReceiver<Vec<u8>>,
    net: &mut tokio::sync::broadcast::Receiver<()>,
    out: &mut std::io::Stdout,
) -> Option<(Link, mpsc::UnboundedReceiver<Incoming>)> {
    let mut attempt = 0u32;
    let mut last = why.to_string();
    loop {
        let wait = Duration::from_secs(1u64 << attempt.min(5)).min(Duration::from_secs(30));
        status(out, &format!(" Connection lost: {last}. Reconnecting in {} s… (Ctrl-C to stop) ", wait.as_secs()));
        let deadline = tokio::time::sleep(wait);
        tokio::pin!(deadline);
        loop {
            tokio::select! {
                _ = &mut deadline => break,
                Ok(()) = net.recv() => break,
                k = keys.recv() => match k {
                    Some(k) if k.contains(&0x03) => return None,
                    None => return None,
                    _ => {}
                },
            }
        }
        status(out, " Reconnecting… ");
        match Link::connect_as(host, batch, false).await {
            Ok(l) => return Some(l),
            Err(e) => {
                last = format!("{e:#}").lines().last().unwrap_or("").to_string();
                attempt += 1;
            }
        }
    }
}
