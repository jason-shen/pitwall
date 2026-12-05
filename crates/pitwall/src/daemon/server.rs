//! Unix-socket server: one connection per client, requests handled concurrently,
//! pushes (screen output, events) multiplexed onto the same stream.

use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use pitwall_core::proto::{
    ClientFrame, Memory, MemoryKind, MemoryStatus, Push, Request, Response, ServerFrame,
};
use pitwall_core::{hosts, paths, policy, wire};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;

use super::{fleet, hook, memory, ops, redact, Daemon};

pub async fn serve(d: Arc<Daemon>, sock: &Path) -> Result<()> {
    let listener = UnixListener::bind(sock)?;
    std::fs::set_permissions(sock, std::fs::Permissions::from_mode(0o600))?;
    loop {
        let (stream, _) = listener.accept().await?;
        let d = d.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_conn(d, stream).await {
                tracing::debug!("connection ended: {e:#}");
            }
        });
    }
}

struct Conn {
    id: u64,
    tx: mpsc::UnboundedSender<ServerFrame>,
    attached: Mutex<HashMap<String, JoinHandle<()>>>,
    subscription: Mutex<Option<JoinHandle<()>>>,
}

impl Conn {
    fn push(&self, p: Push) {
        let _ = self.tx.send(ServerFrame::Push(p));
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        for (_, h) in self.attached.lock().unwrap().drain() {
            h.abort();
        }
        if let Some(h) = self.subscription.lock().unwrap().take() {
            h.abort();
        }
    }
}

async fn handle_conn(d: Arc<Daemon>, stream: UnixStream) -> Result<()> {
    let (mut rd, mut wr) = stream.into_split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerFrame>();
    let writer = tokio::spawn(async move {
        while let Some(f) = rx.recv().await {
            if wire::write_frame(&mut wr, &f).await.is_err() {
                break;
            }
        }
    });
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let conn = Arc::new(Conn {
        id: NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        tx,
        attached: Mutex::new(HashMap::new()),
        subscription: Mutex::new(None),
    });

    while let Some(buf) = wire::read_raw(&mut rd).await? {
        let frame: ClientFrame = match wire::decode(&buf) {
            Ok(f) => f,
            Err(e) => {
                // A newer app or CLI asking for something this build doesn't
                // have. Hanging up would have it reconnect and ask again, so
                // answer it and keep the connection.
                #[derive(serde::Deserialize)]
                struct Id {
                    req: u64,
                }
                let Ok(Id { req }) = wire::decode::<Id>(&buf) else {
                    return Err(e);
                };
                let _ = conn.tx.send(ServerFrame::Reply {
                    req,
                    body: Response::Error(format!(
                        "this pitwall daemon ({}) doesn't know that request; restart it to run the version you installed",
                        pitwall_core::VERSION
                    )),
                });
                continue;
            }
        };
        let (d, conn) = (d.clone(), conn.clone());
        // Keystrokes must stay ordered, so handle Input inline; everything else concurrently.
        if matches!(frame.body, Request::Input { .. } | Request::Resize { .. }) {
            let body = handle(&d, &conn, frame.body)
                .await
                .unwrap_or_else(|e| Response::Error(format!("{e:#}")));
            let _ = conn.tx.send(ServerFrame::Reply {
                req: frame.req,
                body,
            });
            continue;
        }
        tokio::spawn(async move {
            let body = handle(&d, &conn, frame.body)
                .await
                .unwrap_or_else(|e| Response::Error(format!("{e:#}")));
            let _ = conn.tx.send(ServerFrame::Reply {
                req: frame.req,
                body,
            });
        });
    }
    drop(conn);
    writer.abort();
    Ok(())
}

async fn handle(d: &Arc<Daemon>, conn: &Arc<Conn>, req: Request) -> Result<Response> {
    Ok(match req {
        Request::Ping => Response::Pong {
            version: pitwall_core::VERSION.into(),
        },
        Request::Shutdown => {
            tokio::spawn(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let _ = nix_kill_self();
            });
            Response::Ok
        }
        Request::Subscribe => {
            let mut rx = d.events.subscribe();
            let c = conn.clone();
            let h = tokio::spawn(async move {
                loop {
                    match rx.recv().await {
                        Ok(p) => c.push(p),
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(_) => break,
                    }
                }
            });
            if let Some(old) = conn.subscription.lock().unwrap().replace(h) {
                old.abort();
            }
            Response::Ok
        }

        Request::ListTasks => Response::Tasks(d.list()),
        Request::NewTask(req) => Response::Task(d.new_task(req).await?),
        Request::Kill { id } => {
            let t = d.task(&id)?;
            t.kill();
            Response::Ok
        }
        Request::Remove { id, prune_worktree } => {
            match d.remove_task(&id, prune_worktree).await? {
                kept if kept.is_empty() => Response::Ok,
                kept => Response::Text(kept),
            }
        }

        Request::LendWorktree { id, dir } => {
            let t = d.task(&id)?;
            if t.agent != "shell" || t.host.is_some() {
                bail!("{id} isn't a terminal");
            }
            let dir = paths::expand(&dir);
            let mut name = None;
            if t.lent_for(&dir).is_none() {
                let root = pitwall_core::git::root(&dir).unwrap_or_else(|| dir.clone());
                match d.ask_branch(&id, &root).await? {
                    Some(None) => bail!("skipped"),
                    Some(n) => name = n,
                    None => {}
                }
            }
            let t2 = t.clone();
            let path = tokio::task::spawn_blocking(move || t2.lend_worktree(&dir, name.as_deref()))
                .await??;
            d.saved_changed(&t);
            Response::Text(path.display().to_string())
        }
        Request::NameWorktrees => {
            d.add_namer(conn.id, conn.tx.clone());
            Response::Ok
        }
        Request::WorktreeName { id, name } => {
            d.name_branch(&id, name)?;
            Response::Ok
        }
        Request::ReturnWorktree { id, quit } => {
            let t = d.task(&id)?;
            let t2 = t.clone();
            let kept = tokio::task::spawn_blocking(move || t2.return_worktree(quit)).await??;
            d.saved_changed(&t);
            if kept.is_empty() {
                Response::Ok
            } else {
                Response::Text(kept)
            }
        }

        Request::Attach {
            id,
            rows,
            cols,
            repaints,
        } => {
            let t = d.task(&id)?;
            if rows > 0 && cols > 0 {
                t.resize(rows, cols)?;
            }
            let (r, c, data, mut rx) = t.attach();
            conn.push(Push::Screen {
                id: t.id.clone(),
                rows: r,
                cols: c,
                data,
            });
            let c2 = conn.clone();
            let t2 = t.clone();
            let mut reflowed = t.reflowed.subscribe();
            reflowed.mark_unchanged();
            let h = tokio::spawn(async move {
                let resend = |rx: &mut broadcast::Receiver<Vec<u8>>| {
                    let (r, c, data, new_rx) = t2.attach();
                    *rx = new_rx;
                    c2.push(Push::Screen {
                        id: t2.id.clone(),
                        rows: r,
                        cols: c,
                        data,
                    });
                };
                loop {
                    tokio::select! {
                        got = rx.recv() => match got {
                            Ok(data) => c2.push(Push::Output {
                                id: t2.id.clone(),
                                data,
                            }),
                            Err(broadcast::error::RecvError::Lagged(_)) => resend(&mut rx),
                            Err(_) => break,
                        },
                        // Reflowed for a new size: once the resizing stops
                        // (a window being dragged sends many), the new screen.
                        changed = reflowed.changed(), if repaints => {
                            if changed.is_err() {
                                break;
                            }
                            loop {
                                tokio::select! {
                                    _ = tokio::time::sleep(Duration::from_millis(150)) => break,
                                    c = reflowed.changed() => if c.is_err() { break },
                                }
                            }
                            resend(&mut rx);
                        }
                    }
                }
            });
            if let Some(old) = conn.attached.lock().unwrap().insert(t.id.clone(), h) {
                old.abort();
            }
            Response::Task(t.info())
        }
        Request::Detach { id } => {
            if let Some(h) = conn.attached.lock().unwrap().remove(&id) {
                h.abort();
            }
            Response::Ok
        }
        Request::Input { id, data } => {
            let t = d.task(&id)?;
            {
                let mut st = t.state.lock().unwrap();
                st.had_input = true;
                if super::task::submits(&data) {
                    st.open_turn();
                }
            }
            // A program that isn't reading its input would block this write;
            // that shouldn't hold up a runtime thread.
            tokio::task::spawn_blocking(move || t.write(&data)).await??;
            Response::Ok
        }
        Request::Prompt { id, text, from } => {
            let t = d.task(&id)?;
            if from.as_deref() == Some(t.id.as_str()) {
                anyhow::bail!("{} is you", t.id);
            }
            // The Return would pick an option on a prompt it's waiting on.
            if matches!(
                t.info().status,
                pitwall_core::proto::TaskStatus::Waiting { .. }
            ) {
                anyhow::bail!("{} is waiting on a prompt; answer that first", t.id);
            }
            let line = pitwall_core::agents::message_line(from.as_deref(), &text);
            let _turn = t.typing.lock().await;
            t.state.lock().unwrap().open_turn();
            t.write(line.as_bytes())?;
            // A Return in the same write reads as part of a paste to TUIs
            // like Claude Code, which then don't submit it.
            tokio::time::sleep(Duration::from_millis(150)).await;
            // A permission prompt that came up in the meantime would take the
            // Return as "yes". Leave the text typed and say so instead.
            let info = t.info();
            if matches!(info.status, pitwall_core::proto::TaskStatus::Waiting { .. })
                || info.pending_approvals > 0
            {
                anyhow::bail!(
                    "{} started waiting on a prompt; the message is typed but not sent",
                    t.id
                );
            }
            t.write(b"\r")?;
            let to_dir = Some(home_of(&info));
            let from_dir = from
                .as_deref()
                .and_then(|f| d.task(f).ok())
                .map(|f| home_of(&f.info()));
            d.audit.log(serde_json::json!({
                "source": "agent", "event": "message", "from": from, "to": t.id, "text": text,
                "from_dir": from_dir, "to_dir": to_dir,
            }));
            d.emit(Push::Message {
                from,
                to: t.id.clone(),
                text,
                at_unix: chrono::Utc::now().timestamp(),
                from_dir,
                to_dir,
            });
            Response::Ok
        }
        Request::Messages { limit } => {
            let path = paths::audit_log();
            let list = tokio::task::spawn_blocking(move || super::audit::messages(&path, limit))
                .await?;
            Response::Messages(list)
        }
        Request::Brief { id, step, done } => {
            // Two ticks at once would each read the old file and one would
            // be lost; they take turns.
            static BRIEFS: std::sync::Mutex<()> = std::sync::Mutex::new(());
            let _turn = BRIEFS.lock().unwrap_or_else(|e| e.into_inner());
            let t = d.task(&id)?;
            let Some(path) = t.brief.clone() else {
                anyhow::bail!("{} wasn't handed a brief", t.id);
            };
            // The daemon writes it, not the agent: the brief is outside the
            // agent's worktree, where a sandboxed agent can't write.
            let text = std::fs::read_to_string(&path)?;
            let text = match step {
                Some(n) => {
                    let new =
                        pitwall_core::brief::set(&text, n, done).map_err(anyhow::Error::msg)?;
                    let tmp = format!("{path}.tmp");
                    std::fs::write(&tmp, &new)?;
                    std::fs::rename(&tmp, &path)?;
                    new
                }
                None => text,
            };
            Response::Text(pitwall_core::brief::listing(&text))
        }
        Request::Read { id, lines } => {
            Response::Text(d.task(&id)?.tail_text(lines.clamp(1, 500)).join("\n"))
        }
        Request::Resize { id, rows, cols } => {
            d.task(&id)?.resize(rows, cols)?;
            Response::Ok
        }

        Request::Snapshots { id } => {
            let t = d.task(&id)?;
            let list = tokio::task::spawn_blocking(move || match &t.snaps {
                Some(s) => s.list(),
                None => Ok(vec![]),
            })
            .await??;
            Response::Snapshots(list)
        }
        Request::TakeSnapshot { id, label } => {
            let t = d.task(&id)?;
            if t.snaps.is_none() {
                return Err(anyhow!("snapshots are not available for this task"));
            }
            let label = if label.trim().is_empty() {
                "manual checkpoint".to_string()
            } else {
                label
            };
            Response::Snapshot(d.snapshot(&t, label).await)
        }
        Request::Revert { id, snapshot } => {
            let t = d.task(&id)?;
            let t2 = t.clone();
            let info = tokio::task::spawn_blocking(move || {
                t2.snaps
                    .as_ref()
                    .ok_or_else(|| anyhow!("snapshots are not available for this task"))?
                    .restore(&snapshot)
            })
            .await??;
            t.state.lock().unwrap().snap_count = info.seq;
            d.audit.log(serde_json::json!({"source": "snapshot", "event": "revert", "task": t.id, "to": info.label}));
            d.emit(Push::SnapshotTaken {
                task: t.id.clone(),
                snapshot: info.clone(),
            });
            d.emit_task(&t);
            Response::Snapshot(Some(info))
        }
        Request::Diff { id, from, to } => {
            let t = d.task(&id)?;
            let text = tokio::task::spawn_blocking(move || {
                t.snaps
                    .as_ref()
                    .ok_or_else(|| anyhow!("snapshots are not available for this task"))?
                    .diff(from.as_deref(), to.as_deref())
            })
            .await??;
            Response::Diff(text)
        }

        Request::Approvals => Response::Approvals(d.approvals()),
        Request::Decide { id, allow } => {
            d.decide(id, allow)?;
            Response::Ok
        }
        Request::SetAuto { id, on } => {
            d.set_auto(&id, on)?;
            Response::Ok
        }
        Request::DismissResume { id } => {
            d.dismiss_resume(&id)?;
            Response::Ok
        }

        Request::Hook(h) => Response::Hook(hook::handle(d, h).await),
        Request::Classify { command } => {
            let c = policy::classify(&command, &d.cfg.policy);
            Response::Classified {
                tier: c.tier,
                decision: c.decision,
                reason: c.reason,
            }
        }

        Request::Hosts => Response::Hosts(fleet::host_infos(&hosts::current(&d.cfg.hosts))),
        Request::FleetRun {
            selector,
            command,
            confirmed,
        } => {
            let all = hosts::current(&d.cfg.hosts);
            let targets: Vec<_> = hosts::select(&all, &selector)
                .into_iter()
                .cloned()
                .collect();
            if targets.is_empty() {
                return Err(anyhow!("selector `{selector}` matches no hosts"));
            }
            let c = policy::classify(&command, &d.cfg.policy);
            let names: Vec<String> = targets.iter().map(|h| h.name.clone()).collect();
            let auto = c.decision == pitwall_core::proto::Decision::Allow;
            if !auto && !confirmed {
                return Ok(Response::NeedsConfirm {
                    tier: c.tier,
                    decision: c.decision,
                    reason: c.reason,
                    hosts: names,
                });
            }
            let results = fleet::run(&d.cfg, &targets, &command).await;
            d.audit.log(serde_json::json!({
                "source": "fleet", "hosts": names, "command": command, "tier": c.tier.label(),
                "decision": if auto { "auto" } else { "human-confirmed" },
                "exits": results.iter().map(|r| (r.host.clone(), r.exit)).collect::<Vec<_>>(),
            }));
            Response::Fleet(results)
        }
        Request::OpsAsk { question, selector } => {
            let session = ops::start(d.clone(), question, selector)?;
            Response::OpsStarted { session }
        }

        Request::Memories {
            dir,
            query,
            all,
            limit,
        } => {
            let k = keeper(d)?;
            let dir = paths::expand(&dir);
            let project = memory::project_of(&dir);
            let (k2, p2) = (k.clone(), project.clone());
            let list = tokio::task::spawn_blocking(move || -> Result<Vec<Memory>> {
                let sc = memory::scopes(&p2);
                let statuses: &[MemoryStatus] = if all {
                    &[
                        MemoryStatus::Active,
                        MemoryStatus::Candidate,
                        MemoryStatus::Archived,
                    ]
                } else {
                    &[MemoryStatus::Active]
                };
                let limit = if limit == 0 { 500 } else { limit.min(5000) };
                Ok(
                    match query.as_deref().map(str::trim).filter(|q| !q.is_empty()) {
                        Some(q) => {
                            let v: Vec<Memory> = k2
                                .store
                                .search(&sc, q, limit, statuses)?
                                .into_iter()
                                .map(|h| h.memory)
                                .collect();
                            let ids: Vec<i64> = v.iter().map(|m| m.id).collect();
                            k2.store.touch(&ids)?;
                            v
                        }
                        None => {
                            let mut v = k2.store.list(&sc, statuses)?;
                            v.truncate(limit);
                            v
                        }
                    },
                )
            })
            .await??;
            tokio::task::spawn_blocking(move || k.store.check_stale(&project));
            Response::Memories(list)
        }
        Request::Remember(draft) => {
            let k = keeper(d)?;
            // From a pitwall terminal the CLI can't tell you from an agent
            // you started in it; the daemon knows which the task is.
            let source = match draft.source.strip_prefix("task:") {
                Some(id) => match d.task(id) {
                    Ok(t) if t.agent != "shell" => format!("agent {id}"),
                    _ => "you".to_string(),
                },
                None => draft.source.clone(),
            };
            let (text, project) =
                tokio::task::spawn_blocking(move || -> Result<(String, String)> {
                    let dir = paths::expand(&draft.dir);
                    let project = memory::project_of(&dir);
                    let branch = if draft.kind == MemoryKind::Handoff {
                        Some(pitwall_core::git::current_branch(&dir).ok_or_else(|| {
                            anyhow!(
                                "a handoff is for a branch, and {} isn't on one",
                                dir.display()
                            )
                        })?)
                    } else {
                        None
                    };
                    let paths = memory::project_paths(&dir, &project, &draft.paths);
                    let commit = (!paths.is_empty())
                        .then(|| memory::head(&project))
                        .flatten();
                    let (m, again) = k.store.add(memory::New {
                        project: if draft.global {
                            String::new()
                        } else {
                            project.display().to_string()
                        },
                        kind: draft.kind,
                        text: redact::redact(&draft.text),
                        paths,
                        branch,
                        pinned: draft.pinned,
                        status: MemoryStatus::Active,
                        source,
                        commit,
                    })?;
                    let text = if again {
                        format!("#{} already says this; kept it", m.id)
                    } else {
                        format!("remembered #{}", m.id)
                    };
                    Ok((text, m.project))
                })
                .await??;
            d.emit(Push::MemoryChanged { project });
            Response::Text(text)
        }
        Request::EditMemory { id, edit } => {
            let k = keeper(d)?;
            let m = tokio::task::spawn_blocking(move || -> Result<Memory> {
                let old = k.store.get(id)?.ok_or_else(|| anyhow!("no memory #{id}"))?;
                let checked = edit.confirm || edit.text.is_some();
                let head = (checked && !old.project.is_empty())
                    .then(|| memory::head(Path::new(&old.project)))
                    .flatten();
                let mut edit = edit;
                edit.text = edit.text.map(|t| redact::redact(&t));
                k.store.edit(id, &edit, head)
            })
            .await??;
            d.emit(Push::MemoryChanged {
                project: m.project.clone(),
            });
            Response::Memory(m)
        }
        Request::ForgetMemory { id } => {
            let k = keeper(d)?;
            let m = tokio::task::spawn_blocking(move || k.store.forget(id)).await??;
            d.emit(Push::MemoryChanged { project: m.project });
            Response::Ok
        }
    })
}

fn keeper(d: &Daemon) -> Result<Arc<memory::Keeper>> {
    d.memory.clone().ok_or_else(|| {
        anyhow!(
            "project memory is off: [memory] enabled = false in {}, or its database didn't open (see {})",
            paths::config().display(),
            paths::daemon_log().display()
        )
    })
}

fn nix_kill_self() -> std::io::Result<()> {
    // SIGTERM ourselves so the normal shutdown path in `run` executes.
    let r = unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
    if r == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// The folder a task's work belongs to: its repo, or where it is now.
fn home_of(t: &pitwall_core::proto::TaskInfo) -> String {
    t.repo
        .clone()
        .or_else(|| t.live_cwd.clone())
        .unwrap_or_else(|| t.cwd.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use pitwall_core::config::Config;

    // A newer app sending this daemon a request it doesn't have used to get
    // the connection closed, and the app reconnected and asked again in a
    // loop with every terminal blank.
    #[tokio::test]
    async fn a_request_it_doesnt_know_is_answered_and_the_connection_kept() {
        let tmp = std::env::temp_dir().join(format!("pitwall-unknown-{}", std::process::id()));
        let _home = crate::daemon::test_home(&tmp.join("home"));
        let (snap_tx, _snap_rx) = mpsc::unbounded_channel();
        let d = Arc::new(Daemon::new(Config::default(), snap_tx));
        let (ours, theirs) = UnixStream::pair().unwrap();
        tokio::spawn(handle_conn(d, theirs));
        let (mut rd, mut wr) = ours.into_split();

        #[derive(serde::Serialize)]
        enum Later {
            FromLater { x: u32 },
        }
        #[derive(serde::Serialize)]
        struct Frame {
            req: u64,
            body: Later,
        }
        wire::write_frame(
            &mut wr,
            &Frame {
                req: 7,
                body: Later::FromLater { x: 1 },
            },
        )
        .await
        .unwrap();
        match wire::read_frame::<_, ServerFrame>(&mut rd).await.unwrap() {
            Some(ServerFrame::Reply {
                req: 7,
                body: Response::Error(_),
            }) => {}
            other => panic!("{other:?}"),
        }

        wire::write_frame(&mut wr, &ClientFrame { req: 8, body: Request::Ping })
            .await
            .unwrap();
        match wire::read_frame::<_, ServerFrame>(&mut rd).await.unwrap() {
            Some(ServerFrame::Reply { req: 8, body: Response::Pong { .. } }) => {}
            other => panic!("{other:?}"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
