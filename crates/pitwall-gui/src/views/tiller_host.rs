//! A Tiller host's cards: its agents with their approvals, usage and
//! transcripts; its files; a repository's changes and history; and commands
//! run in the background. They read what the host's connection keeps (see
//! crate::tiller) and draw the way the local cards do.

use super::*;
use crate::tiller::{FileOp, GitDiff, HostState, HostUi, Naming, Phase, View};
use pitwall_core::tiller::{self as tl, Agent, AgentState, Approval, ApprovalMode, Decision};

/// Things to do once the host's state is let go: they lock it themselves.
type Todo = Vec<Box<dyn FnOnce(&mut App)>>;

/// A file's colours: per line, runs of (colour, length).
type Highlight = std::sync::Arc<Vec<Vec<((u8, u8, u8), usize)>>>;

pub fn label(v: &View) -> String {
    match v {
        View::Agents => tr("Agents").into(),
        View::Chat(_) => tr("Chat").into(),
        View::Files => tr("Files").into(),
        View::File(p) => tl::base_name(p).to_string(),
        View::Git => tr("Git").into(),
        View::Activity => tr("Activity").into(),
    }
}

/// A column no wider than reads well, as the Messages card has.
fn column(ui: &mut Ui, rect: Rect, salt: impl std::hash::Hash + std::fmt::Debug, max: f32) -> Ui {
    let r = rect.shrink2(vec2(12.0, 10.0));
    let r = Rect::from_min_size(r.min, vec2(r.width().min(max), r.height()));
    ui.new_child(
        egui::UiBuilder::new()
            .id_salt(salt)
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    )
}

fn centered(ui: &mut Ui, rect: Rect, text: &str) {
    ui.painter().text(rect.center(), Align2::CENTER_CENTER, text, FontId::proportional(13.0), MUTED);
}

pub fn body(ui: &mut Ui, app: &mut App, side: usize, rect: Rect, host: &str, view: &View, acts: &mut Vec<Action>) {
    let Some(st) = app.tiller_state(host) else {
        return centered(ui, rect, tr("This host was removed"));
    };
    let phase = st.lock().unwrap().phase.clone();
    match phase {
        Phase::Connected => {}
        Phase::Connecting => return centered(ui, rect, &trf!("Connecting to {host}…", host = host)),
        Phase::Reconnecting(why) => {
            let mut c = column(ui, rect, ("tiller-down", side), 640.0);
            c.add_space(rect.height() * 0.3);
            c.label(RichText::new(trf!("{host} isn't connected. Reconnecting…", host = host)).color(MUTED));
            c.add(egui::Label::new(RichText::new(why).small().color(RED)).wrap());
            if c.button(tr("Reconnect now")).clicked() {
                acts.push(Action::TillerRefresh(host.to_string()));
            }
            return;
        }
    }
    let mut hu = app.tiller.ui.remove(host).unwrap_or_default();
    let mut todo: Todo = vec![];
    {
        let s = st.lock().unwrap();
        match view {
            View::Agents => agents(ui, side, rect, host, &s, &mut todo, acts),
            View::Chat(sid) => chat(ui, side, rect, host, sid, &s, &mut hu, &mut todo, acts),
            View::Files => files(ui, side, rect, host, &s, &mut hu, &mut todo, acts),
            View::File(p) => file(ui, app, side, rect, host, p, &s, &mut hu, &mut todo),
            View::Git => git(ui, app, side, rect, host, &s, &mut hu, &mut todo),
            View::Activity => activity(ui, side, rect, host, &s, &mut hu, &mut todo),
        }
    }
    app.tiller.ui.insert(host.to_string(), hu);
    for t in todo {
        t(app);
    }
}

fn show(host: &str, v: View) -> Action {
    Action::Show(Target { item: crate::tiller::host_item(host), child: Child::Tiller(v) })
}

// ── agents ──────────────────────────────────────────────────────────────

fn state_chip(ui: &mut Ui, s: AgentState) {
    let (text, c) = match s {
        AgentState::Working => (tr("working"), GREEN),
        AgentState::Waiting => (tr("waiting"), AMBER),
        AgentState::Idle => (tr("idle"), MUTED),
        AgentState::Ended => (tr("ended"), FAINT),
    };
    ui.label(RichText::new("●").small().color(c));
    ui.label(RichText::new(text).small().color(c));
}

/// A thin bar for how much of something is used.
fn meter(ui: &mut Ui, label: &str, pct: f64, note: Option<String>) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).small().color(MUTED));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if let Some(n) = note {
                ui.label(RichText::new(n).small().color(FAINT));
            }
            ui.label(RichText::new(format!("{:.0}%", pct)).small().color(TEXT));
        });
    });
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
    let p = ui.painter();
    p.rect_filled(r, 2.0, Color32::from_white_alpha(16));
    let f = (pct / 100.0).clamp(0.0, 1.0) as f32;
    let c = if pct >= 90.0 {
        RED
    } else if pct >= 70.0 {
        AMBER
    } else {
        ACCENT
    };
    p.rect_filled(Rect::from_min_size(r.min, vec2(r.width() * f, r.height())), 2.0, c);
}

fn resets(at: Option<i64>) -> Option<String> {
    let left = at? - now_unix();
    (left > 0).then(|| {
        let s = match left {
            0..=3599 => format!("{}m", left / 60),
            3600..=86399 => format!("{}h {}m", left / 3600, left % 3600 / 60),
            _ => format!("{}d {}h", left / 86400, left % 86400 / 3600),
        };
        trf!("resets in {time}", time = s)
    })
}

/// What an approval would run, as the tool put it.
fn approval_text(a: &Approval) -> String {
    let i = &a.input;
    for k in ["command", "file_path", "path", "url", "pattern"] {
        if let Some(s) = i[k].as_str() {
            return s.to_string();
        }
    }
    if a.summary.is_empty() {
        serde_json::to_string_pretty(i).unwrap_or_default()
    } else {
        a.summary.clone()
    }
}

fn approval_card(ui: &mut Ui, host: &str, a: &Approval, todo: &mut Todo) {
    Frame::new()
        .fill(theme::c::INPUT)
        .stroke(Stroke::new(1.0, AMBER.gamma_multiply(0.45)))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            approval_body(ui, host, a, "card", todo);
        });
}

/// Whether an approval's buttons take clicks yet. One that turns up as the
/// window comes to the front, or under a pointer on its way to something
/// else, would otherwise be answered by a click meant for that.
fn armed(ui: &Ui, a: &Approval, place: &str) -> bool {
    let (now, focused) = ui.input(|i| (i.time, i.viewport().focused.unwrap_or(true)));
    let pass = ui.ctx().cumulative_pass_nr();
    // When something started, restarted if it wasn't so last frame.
    let since = |id: Id, on: bool| {
        ui.data_mut(|d| {
            let (start, last) = d.get_temp::<(f64, u64)>(id).unwrap_or((now, pass));
            let start = if !on || last + 1 < pass { now } else { start };
            d.insert_temp(id, (start, pass));
            now - start
        })
    };
    let focus = since(Id::unique("tiller-approval-focus"), focused);
    let shown = since(Id::unique(("tiller-approval-shown", &a.id, place)), true);
    let ok = focused && focus >= 0.4 && shown >= 0.6;
    if !ok {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
    }
    ok
}

fn approval_body(ui: &mut Ui, host: &str, a: &Approval, place: &str, todo: &mut Todo) {
    let armed = armed(ui, a, place);
    ui.horizontal(|ui| {
        ui.label(RichText::new("●").color(AMBER));
        ui.label(RichText::new(trf!("Allow {tool}?", tool = a.tool)).strong().color(TEXT));
        let left = a.expires - now_unix();
        if a.expires > 0 && left > 0 {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(RichText::new(format!("{}:{:02}", left / 60, left % 60)).small().color(MUTED));
            });
        }
    });
    if !a.summary.is_empty() && a.summary != approval_text(a) {
        ui.add(egui::Label::new(RichText::new(&a.summary).color(MUTED)).wrap());
    }
    ScrollArea::vertical()
        .id_salt(("tiller-approval", &a.id))
        .max_height(180.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.add(egui::Label::new(RichText::new(approval_text(a)).monospace().color(TEXT)).wrap());
        });
    if !a.cwd.is_empty() {
        ui.label(RichText::new(&a.cwd).small().color(FAINT));
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let decide = |todo: &mut Todo, d: Decision| {
            let (h, id) = (host.to_string(), a.id.clone());
            todo.push(Box::new(move |app: &mut App| app.tiller_decide(&h, &id, d)));
        };
        let allow = egui::Button::new(
            RichText::new(format!("{}  {}", tr("Allow"), crate::keys::hint("approve")))
                .color(theme::c::ON_ACCENT)
                .strong(),
        )
        .fill(GREEN);
        if ui.add_enabled(armed, allow).clicked() {
            decide(todo, Decision::Allow);
        }
        let deny = egui::Button::new(RichText::new(format!("{}  {}", tr("Deny"), crate::keys::hint("reject"))).color(RED));
        if ui.add_enabled(armed, deny).clicked() {
            decide(todo, Decision::Deny);
        }
        if ui
            .add_enabled(armed, egui::Button::new(tr("Answer in terminal")))
            .on_hover_text(tr("Hand the prompt back to the agent's terminal"))
            .clicked()
        {
            decide(todo, Decision::Ask);
        }
    });
}

#[allow(clippy::too_many_arguments)]
fn agents(ui: &mut Ui, side: usize, rect: Rect, host: &str, s: &HostState, todo: &mut Todo, acts: &mut Vec<Action>) {
    let mut c = column(ui, rect, ("tiller-agents", side), 760.0);
    let ui = &mut c;
    ScrollArea::vertical()
        .id_salt(("tiller-agents-scroll", side))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                section_label(ui, tr("APPROVALS"));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    for (m, l) in [(ApprovalMode::Device, tr("Here")), (ApprovalMode::Terminal, tr("In terminal"))] {
                        if ui.selectable_label(s.mode == m, l).clicked() && s.mode != m {
                            let h = host.to_string();
                            todo.push(Box::new(move |app: &mut App| app.tiller_set_mode(&h, m)));
                        }
                    }
                });
            });
            ui.label(
                RichText::new(if s.mode == ApprovalMode::Device {
                    tr("Claude Code's permission prompts wait for an answer here, in the Tiller app and in its notifications.")
                } else {
                    tr("Permission prompts appear in the terminal as usual.")
                })
                .small()
                .color(FAINT),
            );
            ui.add_space(6.0);
            for a in &s.approvals {
                approval_card(ui, host, a, todo);
                ui.add_space(6.0);
            }
            if let Some(l) = &s.limits {
                ui.add_space(6.0);
                section_label(ui, tr("PLAN USAGE"));
                if let Some(f) = &l.five_hour {
                    meter(ui, tr("5-hour limit"), f.used_pct, resets(f.resets_at));
                    ui.add_space(4.0);
                }
                if let Some(w) = &l.seven_day {
                    meter(ui, tr("Weekly limit"), w.used_pct, resets(w.resets_at));
                }
            }
            ui.add_space(10.0);
            section_label(ui, tr("AGENTS"));
            let list = s.agent_list();
            if list.is_empty() {
                ui.label(
                    RichText::new(tr("No agent sessions yet. They show up once an agent starts on the host, after `tillerd agents connect` has connected its CLI."))
                        .small()
                        .color(MUTED),
                );
            }
            for a in &list {
                agent_row(ui, host, a, acts);
                ui.add_space(4.0);
            }
        });
}

fn agent_row(ui: &mut Ui, host: &str, a: &Agent, acts: &mut Vec<Action>) {
    let r = Frame::new()
        .fill(PANEL_2)
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                state_chip(ui, a.state);
                ui.add(egui::Label::new(RichText::new(a.heading()).strong().color(TEXT)).truncate());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.label(RichText::new(ago(a.updated)).small().color(FAINT));
                });
            });
            let mut parts = vec![a.label().to_string(), a.project.clone()];
            if !a.model.is_empty() {
                parts.push(a.model.clone());
            }
            if !a.tool.is_empty() && a.state == AgentState::Working {
                parts.push(trf!("using {tool}", tool = a.tool));
            }
            ui.label(RichText::new(parts.join(" · ")).small().color(MUTED));
            if !a.last_message.is_empty() {
                ui.add(egui::Label::new(RichText::new(clip(&a.last_message, 300)).small().color(TEXT)).wrap());
            }
            if let Some(u) = &a.usage {
                if u.context_used_pct > 0.0 {
                    meter(ui, tr("Context"), u.context_used_pct, None);
                }
                if u.cost_usd > 0.0 {
                    ui.label(
                        RichText::new(format!("${:.2} · +{} −{}", u.cost_usd, u.lines_added, u.lines_removed))
                            .small()
                            .color(FAINT),
                    );
                }
            }
        })
        .response
        .interact(Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    if r.clicked() {
        acts.push(show(host, View::Chat(a.session_id.clone())));
    }
}

// ── chat ────────────────────────────────────────────────────────────────

#[allow(clippy::too_many_arguments)]
fn chat(
    ui: &mut Ui,
    side: usize,
    rect: Rect,
    host: &str,
    sid: &str,
    s: &HostState,
    hu: &mut HostUi,
    todo: &mut Todo,
    acts: &mut Vec<Action>,
) {
    if !s.chats.contains_key(sid) {
        let (h, sid) = (host.to_string(), sid.to_string());
        todo.push(Box::new(move |app: &mut App| app.tiller_watch_chat(&h, &sid)));
    }
    let Some(a) = s.agents.get(sid).cloned() else {
        return centered(ui, rect, tr("This agent session is gone"));
    };
    let mut c = column(ui, rect, ("tiller-chat", side), 860.0);
    let ui = &mut c;
    ui.horizontal(|ui| {
        state_chip(ui, a.state);
        let mut t = a.heading().to_string();
        if !a.model.is_empty() {
            t = format!("{t} · {}", a.model);
        }
        // Right to left, so the heading added last gets what's left over and
        // is cut short there instead of running under the buttons.
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            // The session the agent's pane is in: the one whose folder holds
            // the agent's, the deepest if several do.
            let session = s
                .sessions
                .iter()
                .filter(|x| !x.path.is_empty() && a.cwd.starts_with(&x.path))
                .max_by_key(|x| x.path.len())
                .map(|x| x.name.clone());
            if let (Some(_), Some(sess)) = (a.pane, session) {
                if ui.small_button(tr("Open terminal")).clicked() {
                    acts.push(Action::TillerOpen(host.to_string(), sess));
                }
            }
            ui.checkbox(&mut hu.thinking, RichText::new(tr("thinking")).small());
            if let Some(u) = a.usage.as_ref().filter(|u| u.context_used_pct > 0.0) {
                ui.label(RichText::new(trf!("context {pct}%", pct = u.context_used_pct.round())).small().color(MUTED));
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(t).strong().color(TEXT)).truncate());
            });
        });
    });
    ui.add_space(4.0);
    let approvals: Vec<&Approval> = s.approvals.iter().filter(|x| x.session_id == sid).collect();
    let compose_h = 64.0 + approvals.len() as f32 * 150.0;
    let chat = s.chats.get(sid);
    ScrollArea::vertical()
        .id_salt(("tiller-chat-scroll", side, sid))
        .auto_shrink([false, false])
        .max_height((ui.available_height() - compose_h).max(80.0))
        .stick_to_bottom(true)
        .show(ui, |ui| match chat.map(|c| &c.value) {
            None | Some(None) => {
                ui.label(RichText::new(tr("Loading…")).color(MUTED));
            }
            Some(Some(Err(e))) => {
                ui.label(RichText::new(tr("Chat unavailable")).color(MUTED));
                ui.label(RichText::new(e).small().color(RED));
            }
            Some(Some(Ok(chat))) => {
                let shown: Vec<&tl::ChatItem> =
                    chat.items.iter().filter(|i| hu.thinking || i.kind != "thinking").collect();
                if shown.is_empty() {
                    ui.label(RichText::new(tr("No messages yet")).color(MUTED));
                }
                for it in shown {
                    chat_item(ui, it, chat.result(it));
                    ui.add_space(6.0);
                }
            }
        });
    for ap in approvals {
        approval_card(ui, host, ap, todo);
    }
    ui.add_space(6.0);
    let draft = hu.drafts.entry(sid.to_string()).or_default();
    let mut send = false;
    ui.horizontal(|ui| {
        let hint = if a.pane.is_none() {
            tr("Agent is not in tmux: open its terminal").to_string()
        } else {
            trf!("Message {agent}…", agent = a.label())
        };
        let working = a.state == AgentState::Working;
        let w = ui.available_width() - if working { 150.0 } else { 70.0 };
        let edit = ui.add_enabled(
            a.pane.is_some(),
            egui::TextEdit::singleline(draft).hint_text(hint).desired_width(w.max(80.0)),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let ready = !draft.trim().is_empty() && a.pane.is_some();
        let clicked = ui.add_enabled(ready, egui::Button::new(tr("Send"))).clicked();
        send = ready && (clicked || enter);
        if enter {
            edit.request_focus();
        }
        if working
            && ui
                .button(RichText::new(tr("Interrupt")).color(AMBER))
                .on_hover_text(tr("Esc in the agent's terminal"))
                .clicked()
        {
            let (h, sid) = (host.to_string(), sid.to_string());
            todo.push(Box::new(move |app: &mut App| app.tiller_interrupt(&h, &sid)));
        }
    });
    if send {
        let text = std::mem::take(draft).trim().to_string();
        let (h, sid) = (host.to_string(), sid.to_string());
        todo.push(Box::new(move |app: &mut App| app.tiller_chat_send(&h, &sid, text)));
    }
}

fn chat_item(ui: &mut Ui, it: &tl::ChatItem, result: Option<&tl::ChatItem>) {
    match it.kind.as_str() {
        "tool_use" => {
            let (name, summary) = it.tool.as_ref().map_or(("", ""), |t| (t.name.as_str(), t.summary.as_str()));
            let err = result.is_some_and(|r| r.is_error);
            // A collapsing header won't cut its title short, and a long path
            // there widens the whole transcript past the card.
            let result = result.filter(|r| !r.text.is_empty());
            let id = Id::unique(("tiller-tool", &it.uuid, it.tool_id()));
            let open: bool = ui.data(|d| d.get_temp(id)).unwrap_or(false);
            let arrow = match (result.is_some(), open) {
                (false, _) => "  ",
                (true, false) => "▸ ",
                (true, true) => "▾ ",
            };
            let head = RichText::new(format!("{arrow}⚙ {name}  {summary}"))
                .small()
                .monospace()
                .color(if err { RED } else { MUTED });
            let label = egui::Label::new(head).truncate();
            let resp = if result.is_some() {
                ui.add(label.sense(Sense::click())).on_hover_cursor(egui::CursorIcon::PointingHand)
            } else {
                ui.add(label)
            };
            if resp.clicked() {
                ui.data_mut(|d| d.insert_temp(id, !open));
            }
            if let (Some(r), true) = (result, open) {
                ui.add(
                    egui::Label::new(
                        RichText::new(clip(&r.text, 4000))
                            .small()
                            .monospace()
                            .color(if r.is_error { RED } else { TEXT }),
                    )
                    .wrap(),
                );
            }
        }
        "thinking" => {
            ui.add(egui::Label::new(RichText::new(&it.text).italics().small().color(FAINT)).wrap());
        }
        _ if it.role == "user" => {
            Frame::new()
                .fill(SEL)
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(10, 6))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(&it.text).color(TEXT)).wrap());
                });
        }
        _ if it.role == "system" => {
            ui.add(egui::Label::new(RichText::new(&it.text).small().color(FAINT)).wrap());
        }
        _ => {
            ui.add(egui::Label::new(RichText::new(&it.text).color(TEXT)).wrap());
        }
    }
}

// ── files ───────────────────────────────────────────────────────────────

fn human(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KB", n as f64 / 1024.0),
        1_048_576..1_073_741_824 => format!("{:.1} MB", n as f64 / 1_048_576.0),
        _ => format!("{:.1} GB", n as f64 / 1_073_741_824.0),
    }
}

#[allow(clippy::too_many_arguments)]
fn files(
    ui: &mut Ui,
    side: usize,
    rect: Rect,
    host: &str,
    s: &HostState,
    hu: &mut HostUi,
    todo: &mut Todo,
    acts: &mut Vec<Action>,
) {
    if hu.root.is_empty() {
        hu.root = "~".into();
        hu.root_edit = "~".into();
    }
    let root = hu.root.clone();
    if !s.dirs.contains_key(&root) {
        let (h, r, hidden) = (host.to_string(), root.clone(), hu.hidden);
        todo.push(Box::new(move |app: &mut App| app.tiller_list(&h, &r, hidden)));
    }
    let mut c = column(ui, rect, ("tiller-files", side), 620.0);
    let ui = &mut c;
    let resolved = s.dirs.get(&root).and_then(|d| d.ok()).map(|l| l.path.clone()).unwrap_or(root.clone());
    let mut go: Option<String> = None;
    ui.horizontal(|ui| {
        if ui.small_button("↑").on_hover_text(tr("Up")).clicked() {
            go = Some(tl::parent(&resolved));
        }
        let edit = ui.add(
            egui::TextEdit::singleline(&mut hu.root_edit)
                .font(egui::TextStyle::Monospace)
                .desired_width(ui.available_width() - 70.0),
        );
        if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            go = Some(hu.root_edit.trim().to_string());
        }
        if ui.small_button("⟳").on_hover_text(tr("Refresh")).clicked() {
            let (h, hidden) = (host.to_string(), hu.hidden);
            let dirs: Vec<String> = s.dirs.keys().cloned().collect();
            todo.push(Box::new(move |app: &mut App| {
                for d in dirs {
                    app.tiller_list(&h, &d, hidden);
                }
            }));
        }
    });
    ui.horizontal(|ui| {
        if ui.checkbox(&mut hu.hidden, RichText::new(tr("Hidden files")).small()).changed() {
            let (h, hidden) = (host.to_string(), hu.hidden);
            let dirs: Vec<String> = s.dirs.keys().cloned().collect();
            todo.push(Box::new(move |app: &mut App| {
                for d in dirs {
                    app.tiller_list(&h, &d, hidden);
                }
            }));
        }
        if ui.small_button(tr("+ File")).clicked() {
            hu.naming = Some(Naming::NewFile(resolved.clone(), String::new()));
        }
        if ui.small_button(tr("+ Folder")).clicked() {
            hu.naming = Some(Naming::NewFolder(resolved.clone(), String::new()));
        }
    });
    if let Some(n) = hu.naming.clone() {
        naming_bar(ui, host, n, hu, todo);
    }
    if let Some(p) = go.filter(|p| !p.is_empty()) {
        hu.root = p.clone();
        hu.root_edit = p.clone();
        hu.open_dirs.clear();
        let (h, hidden) = (host.to_string(), hu.hidden);
        todo.push(Box::new(move |app: &mut App| app.tiller_list(&h, &p, hidden)));
        return;
    }
    ui.add_space(4.0);
    let d = s.dirs.get(&root);
    if let Some(e) = d.and_then(|d| d.err()) {
        ui.label(RichText::new(tr("Cannot open folder")).color(MUTED));
        ui.label(RichText::new(e).small().color(RED));
        return;
    }
    if d.and_then(|d| d.ok()).is_none() {
        ui.label(RichText::new(tr("Loading…")).color(MUTED));
        return;
    }
    // The tree, flattened: each open folder's entries under it.
    let mut rows: Vec<(usize, String, tl::FileEntry)> = vec![];
    fn walk(s: &HostState, hu: &HostUi, dir: &str, depth: usize, rows: &mut Vec<(usize, String, tl::FileEntry)>) {
        let Some(l) = s.dirs.get(dir).and_then(|d| d.ok()) else { return };
        let mut entries = l.entries.clone();
        entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
        for e in entries {
            let path = tl::join(&l.path, &e.name);
            let open = e.dir && hu.open_dirs.contains(&path);
            rows.push((depth, path.clone(), e));
            if open {
                walk(s, hu, &path, depth + 1, rows);
            }
        }
    }
    walk(s, hu, &root, 0, &mut rows);
    if rows.is_empty() {
        ui.label(RichText::new(tr("Empty folder")).color(MUTED));
    }
    ScrollArea::vertical()
        .id_salt(("tiller-files-scroll", side))
        .auto_shrink([false, false])
        .show_rows(ui, 22.0, rows.len(), |ui, range| {
            for (depth, path, e) in &rows[range] {
                let open = e.dir && hu.open_dirs.contains(path);
                let mark = (!e.dir).then(|| (human(e.size), FAINT));
                let resp = tree_row(ui, *depth, e.dir, open, &e.name, mark).on_hover_text(path);
                if resp.clicked() {
                    if e.dir {
                        if open {
                            hu.open_dirs.remove(path);
                        } else {
                            hu.open_dirs.insert(path.clone());
                            if !s.dirs.contains_key(path) {
                                let (h, p, hidden) = (host.to_string(), path.clone(), hu.hidden);
                                todo.push(Box::new(move |app: &mut App| app.tiller_list(&h, &p, hidden)));
                            }
                        }
                    } else {
                        acts.push(show(host, View::File(path.clone())));
                    }
                }
                resp.context_menu(|ui| {
                    if !e.dir && ui.button(tr("Open")).clicked() {
                        acts.push(show(host, View::File(path.clone())));
                        ui.close();
                    }
                    if e.dir && ui.button(tr("Open here")).clicked() {
                        hu.root = path.clone();
                        hu.root_edit = path.clone();
                        hu.open_dirs.clear();
                        let (h, p, hidden) = (host.to_string(), path.clone(), hu.hidden);
                        todo.push(Box::new(move |app: &mut App| app.tiller_list(&h, &p, hidden)));
                        ui.close();
                    }
                    if e.dir && ui.button(tr("Show in Git")).clicked() {
                        hu.git_cwd = path.clone();
                        let (h, p) = (host.to_string(), path.clone());
                        todo.push(Box::new(move |app: &mut App| app.tiller_git_load(&h, &p)));
                        acts.push(show(host, View::Git));
                        ui.close();
                    }
                    if ui.button(tr("Copy path")).clicked() {
                        acts.push(Action::Copy(path.clone()));
                        ui.close();
                    }
                    if ui.button(tr("Rename…")).clicked() {
                        hu.naming = Some(Naming::Rename(path.clone(), e.name.clone()));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(RichText::new(tr("Delete…")).color(RED)).clicked() {
                        hu.naming = Some(Naming::Delete(path.clone(), e.dir));
                        ui.close();
                    }
                });
            }
        });
}

/// The bar that asks for a name, or to be sure about a delete.
fn naming_bar(ui: &mut Ui, host: &str, n: Naming, hu: &mut HostUi, todo: &mut Todo) {
    let (label, mut text, danger) = match &n {
        Naming::NewFile(_, t) => (tr("New file").to_string(), t.clone(), false),
        Naming::NewFolder(_, t) => (tr("New folder").to_string(), t.clone(), false),
        Naming::Rename(p, t) => (trf!("Rename {name}", name = tl::base_name(p)), t.clone(), false),
        Naming::Delete(p, _) => (trf!("Delete {name}?", name = tl::base_name(p)), String::new(), true),
    };
    let mut done = false;
    let mut ok = false;
    Frame::new()
        .fill(PANEL_2)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(label).small().color(if danger { RED } else { MUTED }));
            ui.horizontal(|ui| {
                if !danger {
                    let edit = ui.add(egui::TextEdit::singleline(&mut text).desired_width(ui.available_width() - 130.0));
                    edit.request_focus();
                    if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                        ok = true;
                    }
                }
                let go = if danger { RichText::new(tr("Delete")).color(RED) } else { RichText::new(tr("OK")) };
                ok |= ui.button(go).clicked();
                done |= ui.button(tr("Cancel")).clicked() || ui.input(|i| i.key_pressed(Key::Escape));
            });
        });
    let name = text.trim().to_string();
    hu.naming = match n {
        Naming::NewFile(d, _) => Some(Naming::NewFile(d, text)),
        Naming::NewFolder(d, _) => Some(Naming::NewFolder(d, text)),
        Naming::Rename(p, _) => Some(Naming::Rename(p, text)),
        d @ Naming::Delete(..) => Some(d),
    };
    if done {
        hu.naming = None;
        return;
    }
    if !ok || (!danger && name.is_empty()) {
        return;
    }
    let op = match hu.naming.take() {
        Some(Naming::NewFile(d, _)) => (d.clone(), FileOp::Create(tl::join(&d, &name))),
        Some(Naming::NewFolder(d, _)) => (d.clone(), FileOp::Mkdir(tl::join(&d, &name))),
        Some(Naming::Rename(p, _)) => {
            let d = tl::parent(&p);
            (d.clone(), FileOp::Rename(p, tl::join(&d, &name)))
        }
        Some(Naming::Delete(p, dir)) => (tl::parent(&p), FileOp::Delete(p, dir)),
        None => return,
    };
    let h = host.to_string();
    todo.push(Box::new(move |app: &mut App| app.tiller_files_op(&h, &op.0, op.1)));
}

#[allow(clippy::too_many_arguments)]
fn file(
    ui: &mut Ui,
    app: &mut App,
    side: usize,
    rect: Rect,
    host: &str,
    path: &str,
    s: &HostState,
    hu: &mut HostUi,
    todo: &mut Todo,
) {
    if !s.files.contains_key(path) {
        let (h, p) = (host.to_string(), path.to_string());
        todo.push(Box::new(move |app: &mut App| app.tiller_open_file(&h, &p, false)));
    }
    let mut c = column(ui, rect, ("tiller-file", side), f32::INFINITY);
    let ui = &mut c;
    let f = s.files.get(path);
    let editing = hu.edits.contains_key(path);
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let text = f.and_then(|f| f.ok()).and_then(|v| v.text.clone().filter(|_| !v.truncated));
            if editing {
                if ui.button(tr("Cancel")).clicked() {
                    hu.edits.remove(path);
                }
                if ui.button(RichText::new(tr("Save")).strong()).clicked() {
                    if let Some(t) = hu.edits.get(path).cloned() {
                        let (h, p) = (host.to_string(), path.to_string());
                        todo.push(Box::new(move |app: &mut App| app.tiller_save_file(&h, &p, t)));
                    }
                }
            } else if let Some(t) = text {
                if ui.button(tr("Edit")).clicked() {
                    hu.edits.insert(path.to_string(), t);
                }
            }
            if !editing && ui.small_button("⟳").on_hover_text(tr("Reload")).clicked() {
                let (h, p) = (host.to_string(), path.to_string());
                todo.push(Box::new(move |app: &mut App| app.tiller_open_file(&h, &p, true)));
            }
            if let Some(v) = f.and_then(|f| f.ok()) {
                ui.label(RichText::new(human(v.size)).small().color(FAINT));
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(path).monospace().size(11.5).color(MUTED)).truncate());
            });
        });
    });
    ui.add_space(4.0);
    let Some(f) = f else { return };
    if let Some(e) = f.err() {
        ui.label(RichText::new(tr("Cannot open file")).color(MUTED));
        ui.label(RichText::new(e).small().color(RED));
        return;
    }
    let Some(v) = f.ok() else {
        ui.label(RichText::new(tr("Loading…")).color(MUTED));
        return;
    };
    let Some(text) = &v.text else {
        ui.label(RichText::new(trf!("Binary file · {size}", size = human(v.size))).color(MUTED));
        return;
    };
    if v.truncated {
        ui.label(RichText::new(trf!("Showing the first {n}; the file is {size}.", n = human(text.len() as u64), size = human(v.size))).small().color(AMBER));
    }
    let font = theme::term_font(app.settings.font_size - 0.5);
    if let Some(buf) = hu.edits.get_mut(path) {
        ScrollArea::both()
            .id_salt(("tiller-file-edit", side))
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(buf)
                        .font(font.clone())
                        .code_editor()
                        .desired_width(f32::INFINITY)
                        .desired_rows(40),
                );
            });
        return;
    }
    let ext = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("").to_string();
    let theme_name = app.cfg.tui.theme.clone();
    // Highlighting a big file every frame would stall drawing; it's worked
    // out once per load.
    let key = Id::unique(("tiller-hl", host, path, text.len()));
    let runs: Highlight = match ui.data(|d| d.get_temp(key)) {
        Some(r) => r,
        None => {
            let r = if text.len() < (1 << 20) {
                pitwall_core::editor::highlight_code(text, &ext, &theme_name)
            } else {
                vec![]
            };
            let r = std::sync::Arc::new(r);
            ui.data_mut(|d| d.insert_temp(key, r.clone()));
            r
        }
    };
    let lines: Vec<&str> = text.split('\n').collect();
    let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 1.0;
    let gutter = format!("{}", lines.len()).len().max(3);
    ScrollArea::both()
        .id_salt(("tiller-file-view", side))
        .auto_shrink([false, false])
        .show_rows(ui, row_h, lines.len(), |ui, range| {
            for i in range {
                let line = lines[i].replace('\t', "    ");
                let mut job = egui::text::LayoutJob::default();
                job.append(&format!("{:>gutter$}  ", i + 1), 0.0, egui::TextFormat::simple(font.clone(), FAINT));
                let mut at = 0;
                let raw = lines[i];
                if raw.contains('\t') {
                    job.append(&line, 0.0, egui::TextFormat::simple(font.clone(), TEXT));
                } else {
                    for &((r, g, b), len) in runs.get(i).into_iter().flatten() {
                        let end = (at + len).min(raw.len());
                        if end > at && raw.is_char_boundary(at) && raw.is_char_boundary(end) {
                            job.append(&raw[at..end], 0.0, egui::TextFormat::simple(font.clone(), Color32::from_rgb(r, g, b)));
                        }
                        at = end;
                    }
                    if at < raw.len() {
                        job.append(&raw[at..], 0.0, egui::TextFormat::simple(font.clone(), TEXT));
                    }
                }
                ui.add(egui::Label::new(job).extend());
            }
        });
}

// ── git ─────────────────────────────────────────────────────────────────

/// Folders worth offering as the repository: where agents and sessions are.
fn repo_choices(s: &HostState) -> Vec<String> {
    let mut v: Vec<String> = s.agents.values().map(|a| a.cwd.clone()).chain(s.sessions.iter().map(|x| x.path.clone())).collect();
    v.retain(|p| !p.is_empty());
    v.sort();
    v.dedup();
    v
}

#[allow(clippy::too_many_arguments)]
fn git(ui: &mut Ui, app: &mut App, side: usize, rect: Rect, host: &str, s: &HostState, hu: &mut HostUi, todo: &mut Todo) {
    if hu.git_cwd.is_empty() {
        hu.git_cwd = repo_choices(s).into_iter().next().unwrap_or_else(|| "~".into());
    }
    if s.git.cwd != hu.git_cwd && s.git.status.value.is_none() && s.git.cwd.is_empty() {
        let (h, c) = (host.to_string(), hu.git_cwd.clone());
        todo.push(Box::new(move |app: &mut App| app.tiller_git_load(&h, &c)));
    }
    let body = rect.shrink2(vec2(6.0, 6.0));
    // Side by side when there's room; stacked in a narrow card, as the
    // local git view does.
    let (left, main) = if body.width() >= 640.0 {
        let w = (body.width() * 0.38).clamp(260.0, 440.0);
        let left = Rect::from_min_max(body.min, pos2(body.min.x + w, body.max.y));
        (left, Rect::from_min_max(pos2(left.max.x + 4.0, body.min.y), body.max))
    } else {
        let h = (body.height() * 0.45).max(220.0).min(body.height() - 120.0);
        let top = Rect::from_min_max(body.min, pos2(body.max.x, body.min.y + h));
        (top, Rect::from_min_max(pos2(body.min.x, top.max.y + 4.0), body.max))
    };
    // Repository and status.
    let status_r = Rect::from_min_size(left.min, vec2(left.width(), 112.0));
    let inner = gitview::frame_for(ui, status_r, tr("Repository"), false);
    let mut c = ui.new_child(egui::UiBuilder::new().id_salt(("tiller-git-repo", side)).max_rect(inner).layout(Layout::top_down(Align::Min)));
    let mut load: Option<String> = None;
    c.horizontal(|ui| {
        let edit = ui.add(
            egui::TextEdit::singleline(&mut hu.git_cwd)
                .font(egui::TextStyle::Monospace)
                .desired_width(ui.available_width() - 76.0),
        );
        if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            load = Some(hu.git_cwd.trim().to_string());
        }
        let pick = ui.small_button("▾").on_hover_text(tr("Folders agents and sessions are in"));
        egui::Popup::menu(&pick).show(|ui| {
            for p in repo_choices(s) {
                if ui.button(RichText::new(&p).monospace()).clicked() {
                    load = Some(p);
                    ui.close();
                }
            }
        });
        if ui.small_button("⟳").on_hover_text(tr("Refresh")).clicked() {
            load = Some(hu.git_cwd.trim().to_string());
        }
    });
    match &s.git.status.value {
        Some(Ok((st, _))) => {
            let mut t = format!("⎇ {}", st.branch);
            if let Some(u) = &st.upstream {
                t.push_str(&format!(" → {u}"));
            }
            if st.ahead > 0 {
                t.push_str(&format!("  ↑{}", st.ahead));
            }
            if st.behind > 0 {
                t.push_str(&format!("  ↓{}", st.behind));
            }
            c.label(RichText::new(t).color(TEXT));
            c.label(
                RichText::new(if st.files.is_empty() { tr("Working tree clean").to_string() } else { trf!("{n} files", n = st.files.len()) })
                    .small()
                    .color(MUTED),
            );
        }
        Some(Err(e)) => {
            c.label(RichText::new(tr("Not a git repository?")).color(MUTED));
            c.add(egui::Label::new(RichText::new(e).small().color(RED)).truncate());
        }
        None => {
            c.label(RichText::new(tr("Loading…")).color(MUTED));
        }
    }
    if let Some(p) = load.filter(|p| !p.is_empty()) {
        hu.git_cwd = p.clone();
        hu.git_sel = None;
        let h = host.to_string();
        todo.push(Box::new(move |app: &mut App| app.tiller_git_load(&h, &p)));
    }
    let rest = Rect::from_min_max(pos2(left.min.x, status_r.max.y + 4.0), left.max);
    let files_r = Rect::from_min_max(rest.min, pos2(rest.max.x, rest.min.y + rest.height() * 0.5 - 2.0));
    let commits_r = Rect::from_min_max(pos2(rest.min.x, files_r.max.y + 4.0), rest.max);
    let pick = |hu: &mut HostUi, todo: &mut Todo, key: String, what: GitDiff| {
        hu.git_sel = Some(key);
        let h = host.to_string();
        todo.push(Box::new(move |app: &mut App| app.tiller_git_diff(&h, what)));
    };
    let list_row = |ui: &mut Ui, on: bool, mark: Option<(char, Color32)>, text: &str, right: &str| -> egui::Response {
        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::click());
        let p = ui.painter();
        if on {
            p.rect_filled(r, 3.0, SEL);
        } else if resp.hovered() {
            p.rect_filled(r, 3.0, PANEL_2);
        }
        let mut x = r.left() + 4.0;
        if let Some((m, c)) = mark {
            p.text(pos2(x, r.center().y), Align2::LEFT_CENTER, m, FontId::monospace(12.0), c);
            x += 16.0;
        }
        p.with_clip_rect(r.shrink2(vec2(0.0, 0.0)).with_max_x(r.right() - 60.0)).text(
            pos2(x, r.center().y),
            Align2::LEFT_CENTER,
            text,
            FontId::proportional(12.5),
            if on { TEXT } else { MUTED },
        );
        p.text(pos2(r.right() - 4.0, r.center().y), Align2::RIGHT_CENTER, right, FontId::monospace(11.0), FAINT);
        resp
    };
    let inner = gitview::frame_for(ui, files_r, tr("Changed files"), false);
    let mut fc = ui.new_child(egui::UiBuilder::new().id_salt(("tiller-git-files", side)).max_rect(inner).layout(Layout::top_down(Align::Min)));
    fc.set_clip_rect(inner);
    if let Some(Ok((st, log))) = &s.git.status.value {
        ScrollArea::vertical().id_salt(("tiller-git-files-scroll", side)).auto_shrink([false, false]).show(&mut fc, |ui| {
            if !st.files.is_empty() {
                for (staged, label) in [(false, tr("All unstaged changes")), (true, tr("All staged changes"))] {
                    let key = format!("all:{staged}");
                    if list_row(ui, hu.git_sel.as_deref() == Some(&key), None, label, "").clicked() {
                        pick(hu, todo, key, GitDiff::All(staged));
                    }
                }
            }
            for f in &st.files {
                let m = f.mark();
                let c = match m {
                    'M' => AMBER,
                    'A' | 'U' => GREEN,
                    'D' => RED,
                    _ => MUTED,
                };
                let key = format!("file:{}", f.path);
                let right = if f.staged() && !f.unstaged() { tr("staged") } else { "" };
                let resp = list_row(ui, hu.git_sel.as_deref() == Some(&key), Some((m, c)), &f.path, right);
                let resp = match &f.orig {
                    Some(o) => resp.on_hover_text(trf!("from {path}", path = o)),
                    None => resp,
                };
                if resp.clicked() {
                    let staged = f.staged() && !f.unstaged();
                    pick(hu, todo, key, GitDiff::File(f.path.clone(), staged));
                }
            }
        });
        let inner = gitview::frame_for(ui, commits_r, tr("Commits"), false);
        let mut cc = ui.new_child(egui::UiBuilder::new().id_salt(("tiller-git-log", side)).max_rect(inner).layout(Layout::top_down(Align::Min)));
        cc.set_clip_rect(inner);
        ScrollArea::vertical().id_salt(("tiller-git-log-scroll", side)).auto_shrink([false, false]).show(&mut cc, |ui| {
            for cm in log {
                let key = format!("commit:{}", cm.hash);
                let resp = list_row(ui, hu.git_sel.as_deref() == Some(&key), None, &format!("{}  {}", cm.short, cm.subject), &ago(cm.ts))
                    .on_hover_text(format!("{} · {}", cm.author, cm.subject));
                if resp.clicked() {
                    pick(hu, todo, key, GitDiff::Commit(cm.clone()));
                }
            }
        });
    } else {
        gitview::frame_for(ui, commits_r, tr("Commits"), false);
    }
    // The diff side.
    let (title, d) = match &s.git.diff {
        Some((t, d)) => (t.clone(), Some(d)),
        None => (String::new(), None),
    };
    let inner = gitview::frame_for(ui, main, if title.is_empty() { tr("Diff") } else { &title }, false);
    let mut mc = ui.new_child(egui::UiBuilder::new().id_salt(("tiller-git-diff", side)).max_rect(inner).layout(Layout::top_down(Align::Min)));
    mc.set_clip_rect(inner);
    match d.map(|d| &d.value) {
        None => {
            mc.label(RichText::new(tr("Select a change or commit")).color(MUTED));
        }
        Some(None) => {
            mc.label(RichText::new(tr("Loading…")).color(MUTED));
        }
        Some(Some(Err(e))) => {
            mc.label(RichText::new(e).color(RED));
        }
        Some(Some(Ok(p))) => diff_lines(&mut mc, app, side, p),
    }
}

/// A diff drawn as the local git view draws one.
fn diff_lines(ui: &mut Ui, app: &App, side: usize, d: &pitwall_core::git::ParsedDiff) {
    if d.lines.is_empty() {
        ui.label(RichText::new(tr("No changes")).color(MUTED));
        return;
    }
    let (a, rm) = d.files.iter().fold((0, 0), |acc, f| (acc.0 + f.1, acc.1 + f.2));
    ui.label(RichText::new(trf!("{files} file(s)  +{a} −{rm}", files = d.files.len(), a = a, rm = rm)).small().color(MUTED));
    let font = theme::term_font(app.settings.font_size - 0.5);
    let row_h = ui.fonts_mut(|f| f.row_height(&font)) + 1.0;
    ScrollArea::both()
        .id_salt(("tiller-git-main", side))
        .auto_shrink([false, false])
        .show_rows(ui, row_h, d.lines.len(), |ui, range| {
            let width = ui.available_width().max(800.0);
            for i in range {
                let l = &d.lines[i];
                let (rect, _) = ui.allocate_exact_size(vec2(width, row_h), Sense::hover());
                let (fg, bg) = gitview::line_colors(l.kind);
                let p = ui.painter();
                if let Some(b) = bg {
                    p.rect_filled(rect, 0.0, b);
                }
                let text = if l.kind == LineKind::FileHeader {
                    format!("━━ {}", l.file.clone().unwrap_or_default())
                } else {
                    l.text.replace('\t', "    ")
                };
                p.text(rect.min + vec2(8.0, 0.0), Align2::LEFT_TOP, text, font.clone(), fg);
            }
        });
}

// ── activity ────────────────────────────────────────────────────────────

fn activity(ui: &mut Ui, side: usize, rect: Rect, host: &str, s: &HostState, hu: &mut HostUi, todo: &mut Todo) {
    let mut c = column(ui, rect, ("tiller-runs", side), 900.0);
    let ui = &mut c;
    if hu.run_cwd.is_empty() {
        hu.run_cwd = if s.info.home.is_empty() { "~".into() } else { s.info.home.clone() };
    }
    section_label(ui, tr("RUN IN THE BACKGROUND"));
    let mut start = false;
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut hu.run_cwd).font(egui::TextStyle::Monospace).desired_width(180.0))
            .on_hover_text(tr("Where it runs"));
        let edit = ui.add(
            egui::TextEdit::singleline(&mut hu.run_cmd)
                .font(egui::TextStyle::Monospace)
                .hint_text(tr("command, e.g. npm test"))
                .desired_width((ui.available_width() - 60.0).max(80.0)),
        );
        start = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        start |= ui.add_enabled(!hu.run_cmd.trim().is_empty(), egui::Button::new(tr("Run ▷"))).clicked();
    });
    if start && !hu.run_cmd.trim().is_empty() {
        let (h, cwd, cmd) = (host.to_string(), hu.run_cwd.trim().to_string(), hu.run_cmd.trim().to_string());
        hu.run_cmd.clear();
        todo.push(Box::new(move |app: &mut App| app.tiller_run_start(&h, &cwd, &cmd)));
    }
    ui.add_space(8.0);
    if s.runs.is_empty() {
        ui.label(RichText::new(tr("No runs yet. Commands started here, or from the phone, show up with their output.")).small().color(MUTED));
        return;
    }
    // A run that just started is the one to watch.
    if hu.run_sel.is_none() {
        hu.run_sel = s.runs.iter().find(|r| r.running).or(s.runs.first()).map(|r| r.id.clone());
    }
    let list_h = (ui.available_height() * 0.35).clamp(80.0, 260.0);
    ScrollArea::vertical()
        .id_salt(("tiller-runs-list", side))
        .max_height(list_h)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            for r in &s.runs {
                let on = hu.run_sel.as_deref() == Some(&r.id);
                let (state, c) = match (r.running, r.exit_code) {
                    (true, _) => (tr("running").to_string(), AMBER),
                    (false, Some(0)) => (tr("done").to_string(), GREEN),
                    (false, Some(n)) => (trf!("exit {n}", n = n), RED),
                    (false, None) => (tr("ended").to_string(), MUTED),
                };
                let name = if r.name.is_empty() { &r.cmd } else { &r.name };
                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
                let p = ui.painter();
                if on {
                    p.rect_filled(rect, 4.0, SEL);
                } else if resp.hovered() {
                    p.rect_filled(rect, 4.0, PANEL_2);
                }
                p.text(rect.left_center() + vec2(8.0, 0.0), Align2::LEFT_CENTER, "●", FontId::proportional(10.0), c);
                p.with_clip_rect(rect.with_max_x(rect.right() - 120.0)).text(
                    rect.left_center() + vec2(22.0, 0.0),
                    Align2::LEFT_CENTER,
                    name,
                    FontId::monospace(12.0),
                    if on { TEXT } else { MUTED },
                );
                p.text(
                    rect.right_center() - vec2(8.0, 0.0),
                    Align2::RIGHT_CENTER,
                    format!("{state} · {}", ago(r.started)),
                    FontId::proportional(11.5),
                    c,
                );
                let resp = resp.on_hover_text(format!("{}\n{}", r.cmd, r.cwd));
                if resp.clicked() {
                    hu.run_sel = Some(r.id.clone());
                    let (h, id) = (host.to_string(), r.id.clone());
                    todo.push(Box::new(move |app: &mut App| app.tiller_run_load(&h, &id)));
                }
            }
        });
    ui.add_space(6.0);
    let Some(run) = hu.run_sel.as_ref().and_then(|id| s.runs.iter().find(|r| &r.id == id)) else { return };
    if !s.output.contains_key(&run.id) {
        let (h, id) = (host.to_string(), run.id.clone());
        todo.push(Box::new(move |app: &mut App| app.tiller_run_load(&h, &id)));
    }
    let out = s.output.get(&run.id).cloned().unwrap_or_default();
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if run.running && ui.button(RichText::new(tr("Stop")).color(RED)).clicked() {
                let (h, id) = (host.to_string(), run.id.clone());
                todo.push(Box::new(move |app: &mut App| app.tiller_run_kill(&h, &id)));
            }
            if ui.small_button(tr("Copy")).clicked() {
                ui.ctx().copy_text(out.clone());
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                ui.add(egui::Label::new(RichText::new(format!("$ {}", run.cmd)).monospace().color(TEXT)).truncate());
            });
        });
    });
    let sub = if run.running {
        trf!("Running in {dir}", dir = run.cwd)
    } else {
        trf!("Finished · exit {code} · {dir}", code = run.exit_code.map_or("?".into(), |c| c.to_string()), dir = run.cwd)
    };
    ui.label(RichText::new(sub).small().color(FAINT));
    Frame::new()
        .fill(theme::c::INPUT)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ScrollArea::both()
                .id_salt(("tiller-run-out", side, &run.id))
                .auto_shrink([false, false])
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.add(egui::Label::new(RichText::new(clip(&out, 200_000)).monospace().size(11.5).color(TEXT)).extend());
                });
        });
}

// ── approvals over the window ───────────────────────────────────────────

/// An approval waiting on a host, in the middle of the window as a local
/// one is, when no local one is showing. It doesn't block the window.
pub fn approval_panel(ctx: &egui::Context, app: &mut App) {
    if app.shown_approval().is_some() {
        return;
    }
    let Some((host, a)) = app.tiller_shown_approval() else { return };
    // A card on screen that already lists it answers it there.
    let item = crate::tiller::host_item(&host);
    let listed = app.cards.iter().any(|c| {
        c.item == item && matches!(&c.child, Child::Tiller(View::Agents) | Child::Tiller(View::Chat(_)))
            && !matches!(&c.child, Child::Tiller(View::Chat(s)) if *s != a.session_id)
    });
    if listed {
        return;
    }
    let total = app.tiller_approval_count();
    let who = app
        .tiller_state(&host)
        .and_then(|s| s.lock().unwrap().agents.get(&a.session_id).map(|g| format!("{} · {}", g.label(), g.heading())))
        .unwrap_or_else(|| tr("An agent").to_string());
    let screen = ctx.content_rect();
    let width = (screen.width() - 48.0).clamp(280.0, 640.0);
    let mut todo: Todo = vec![];
    let mut open_chat = false;
    egui::Area::new(Id::unique("tiller-approval-panel"))
        .anchor(Align2::CENTER_CENTER, vec2(0.0, 0.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            Frame::new()
                .fill(theme::c::PANEL)
                .stroke(Stroke::new(1.0, AMBER.gamma_multiply(0.45)))
                .corner_radius(CornerRadius::same(10))
                .shadow(ui.visuals().popup_shadow)
                .inner_margin(Margin::same(16))
                .show(ui, |ui| {
                    ui.set_width(width);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(trf!("{who} on {host}", who = who, host = host)).small().color(MUTED));
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if total > 1 {
                                ui.label(RichText::new(trf!("+{n} more", n = total - 1)).small().color(MUTED));
                            }
                            if ui.small_button(tr("view")).clicked() {
                                open_chat = true;
                            }
                        });
                    });
                    approval_body(ui, &host, &a, "panel", &mut todo);
                });
        });
    if open_chat {
        app.show(Target { item: crate::tiller::host_item(&host), child: Child::Tiller(View::Chat(a.session_id.clone())) });
    }
    for t in todo {
        t(app);
    }
}
