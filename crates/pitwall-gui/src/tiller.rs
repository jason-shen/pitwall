//! The Tiller tab: machines running tillerd, with their tmux sessions opened
//! as terminal cards. A card runs `pitwall tiller-pane`, the way an SSH
//! session card runs `ssh`, so the daemon treats it as any other terminal.

use std::collections::HashMap;
use std::path::PathBuf;

use pitwall_core::proto::{NewTask, Request, Response};
use pitwall_core::tiller::{self, Link, Route, Session, TillerHost};
use pitwall_core::tiller_iroh;
use serde_json::json;

use crate::app::{App, Reply};
use crate::i18n::{tr, trf};
use crate::net::Ev;

/// The pseudo-project Tiller cards belong to, as SSH sessions have "ssh:".
pub const TILLER_PROJECT: &str = "tiller:";

#[derive(Default)]
pub struct TillerUi {
    pub hosts: HashMap<String, HostView>,
    /// A pairing code being pasted, while the add form is open.
    pub form: Option<String>,
    /// A pasted code is being redeemed with its host.
    pub pairing: bool,
    /// A new session's name being typed, per host.
    pub new_session: HashMap<String, String>,
    /// Hosts' screens, each in a window of its own.
    pub screens: Vec<crate::screen::Shared>,
}

#[derive(Default, Clone)]
pub struct HostView {
    pub loading: bool,
    pub error: Option<String>,
    pub sessions: Vec<Session>,
    pub loaded: bool,
    /// How the last refresh reached the host. The row keeps no link open,
    /// so this is as of then.
    pub route: Option<Route>,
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

impl App {
    fn tiller_host(&self, name: &str) -> Option<TillerHost> {
        self.settings
            .tiller_hosts
            .iter()
            .find(|h| h.name == name)
            .cloned()
    }

    /// Fetches a host's sessions in the background.
    pub fn tiller_refresh(&mut self, name: &str) {
        let Some(h) = self.tiller_host(name) else {
            return;
        };
        let v = self.tiller.hosts.entry(name.to_string()).or_default();
        if v.loading {
            return;
        }
        v.loading = true;
        let (tx, ctx, host) = (self.tx.clone(), self.ctx.clone(), name.to_string());
        self.rt.spawn(async move {
            // Batch mode: there's no terminal here for ssh to ask in.
            let r = async {
                let (link, _rx) = Link::connect(&h, true).await?;
                let sessions = tiller::sessions(&link).await?;
                anyhow::Ok((sessions, link.route()))
            }
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Ev::Reply(Reply::TillerSessions { host, result: r }));
            ctx.request_repaint();
        });
    }

    pub fn tiller_sessions_loaded(
        &mut self,
        host: String,
        result: Result<(Vec<Session>, Option<Route>), String>,
    ) {
        let v = self.tiller.hosts.entry(host).or_default();
        v.loading = false;
        v.loaded = true;
        match result {
            Ok((s, route)) => {
                v.sessions = s;
                v.route = route;
                v.error = None;
            }
            Err(e) => {
                v.route = None;
                v.error = Some(e);
            }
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
            cmd.extend([
                "--ssh".into(),
                sh_quote(&h.ssh_target()),
                "--port".into(),
                h.port().to_string(),
            ]);
        }
        if let Some(helper) = h.helper.as_deref().filter(|s| !s.trim().is_empty()) {
            cmd.extend(["--helper".into(), sh_quote(helper)]);
        }
        if !h.addr.is_empty() {
            cmd.extend([
                "--addr".into(),
                sh_quote(&h.addr),
                "--transport".into(),
                h.transport.as_str().into(),
            ]);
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
        let Some(h) = self.tiller_host(host) else {
            return;
        };
        let name = self
            .tiller
            .new_session
            .remove(host)
            .unwrap_or_default()
            .trim()
            .to_string();
        if name.is_empty() {
            return;
        }
        let (tx, ctx, hname) = (self.tx.clone(), self.ctx.clone(), host.to_string());
        self.rt.spawn(async move {
            let r = async {
                let (link, _rx) = Link::connect(&h, true).await?;
                link.call("sessions.new", json!({"name": name})).await?;
                anyhow::Ok(name)
            }
            .await
            .map_err(|e| format!("{e:#}"));
            let _ = tx.send(Ev::Reply(Reply::TillerSessionStarted {
                host: hname,
                result: r,
            }));
            ctx.request_repaint();
        });
    }

    pub fn tiller_session_started(&mut self, host: String, result: Result<String, String>) {
        match result {
            Ok(session) => {
                self.tiller_open(&host, &session);
                self.tiller.hosts.entry(host.clone()).or_default().loading = false;
                self.tiller_refresh(&host);
            }
            Err(e) => self.notify(e, true),
        }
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
            let r = Link::pair(&h, &ticket.code).await.map(|_| h).map_err(|e| format!("{e:#}"));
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
        self.tiller_save_host(TillerHost {
            name,
            local: true,
            ..Default::default()
        });
    }

    fn tiller_save_host(&mut self, h: TillerHost) {
        let hosts = &mut self.settings.tiller_hosts;
        let same = |x: &TillerHost| {
            (!h.host_id.is_empty() && x.host_id == h.host_id)
                || (h.local && x.local)
                || x.name == h.name
        };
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
        self.tiller_refresh(&name);
    }

    /// Shows the host's screen, or brings its window forward.
    pub fn tiller_screen(&mut self, name: &str) {
        if let Some(v) = self
            .tiller
            .screens
            .iter()
            .find(|v| v.lock().unwrap().host == name)
        {
            let id = v.lock().unwrap().id;
            self.ctx
                .send_viewport_cmd_to(id, egui::ViewportCommand::Focus);
            return;
        }
        let Some(h) = self.tiller_host(name).filter(|h| !h.addr.is_empty()) else {
            return;
        };
        let source = crate::screen::Source::Iroh(h.addr);
        let v = crate::screen::Viewer::new(name, source, self.rt.handle().clone());
        self.tiller.screens.push(v);
    }

    /// The made-up desktop, for the screenshot harness.
    #[cfg(debug_assertions)]
    pub fn tiller_screen_demo(&mut self) {
        let v = crate::screen::Viewer::new(
            "demo",
            crate::screen::Source::Demo,
            self.rt.handle().clone(),
        );
        self.tiller.screens.push(v);
    }

    /// Keeps each screen's window open; egui drops a viewport that isn't
    /// shown in a pass.
    pub fn show_screens(&mut self, ctx: &egui::Context) {
        self.tiller.screens.retain(|v| !v.lock().unwrap().closed);
        for v in &self.tiller.screens {
            let (id, title) = {
                let s = v.lock().unwrap();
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
        self.tiller.hosts.remove(name);
        self.notify(
            tr("Removed. Its open cards keep running until you close them."),
            false,
        );
    }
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
