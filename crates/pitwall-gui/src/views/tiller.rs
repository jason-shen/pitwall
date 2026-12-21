//! The TILLER part of the sidebar: machines running tillerd, each with its
//! connection, its agents, files, git and activity, and its tmux sessions.
//! Shown when Settings → Tiller hosts is on.

use egui::{Align, Key, Layout, RichText, TextEdit, Ui};
use pitwall_core::proto::TaskStatus;

use super::{Action, AMBER, GREEN, MUTED, PANEL_2, RED, SEL, TEXT};
use crate::app::{App, Child, Target};
use crate::i18n::{tr, trf};
use crate::tiller::{host_item, Phase, View};

/// The `+` on the sidebar's tab row while Tiller is showing.
pub fn add_button(ui: &mut Ui, acts: &mut Vec<Action>) {
    let plus = ui
        .add(egui::Button::new(RichText::new("+").color(MUTED)).frame(false))
        .on_hover_text(tr("Add a Tiller host"));
    egui::Popup::menu(&plus).show(|ui| {
        if ui.button(tr("Paste a pairing code…")).clicked() {
            acts.push(Action::TillerForm);
            ui.close();
        }
        if ui.button(tr("This machine")).clicked() {
            acts.push(Action::TillerAddLocal);
            ui.close();
        }
    });
}

/// One of a host's rows, drawn as a project's Changes and Files rows are.
#[allow(clippy::too_many_arguments)]
fn row(
    ui: &mut Ui,
    app: &App,
    host: &str,
    view: View,
    icon: &str,
    label: &str,
    right: Option<(String, egui::Color32)>,
    acts: &mut Vec<Action>,
) {
    let target = Target { item: host_item(host), child: Child::Tiller(view) };
    let on = app.cards.contains(&target);
    let (rect, r) = ui.allocate_exact_size(egui::vec2(ui.available_width(), 24.0), egui::Sense::click());
    let p = ui.painter();
    if on {
        p.rect_filled(rect, 5.0, SEL);
    } else if r.hovered() {
        p.rect_filled(rect, 5.0, PANEL_2);
    }
    let y = rect.center().y;
    p.text(
        egui::pos2(rect.left() + 10.0, y),
        egui::Align2::CENTER_CENTER,
        icon,
        egui::FontId::monospace(12.0),
        MUTED,
    );
    p.text(
        egui::pos2(rect.left() + 24.0, y),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.0),
        if on { TEXT } else { MUTED },
    );
    if let Some((txt, c)) = right {
        p.text(egui::pos2(rect.right() - 6.0, y), egui::Align2::RIGHT_CENTER, txt, egui::FontId::monospace(11.0), c);
    }
    if r.clicked() {
        acts.push(Action::Show(target));
    }
}

pub fn section(ui: &mut Ui, app: &mut App, acts: &mut Vec<Action>) {
    if app.tiller.form.is_some() {
        form(ui, app, acts);
        ui.add_space(10.0);
    }
    if app.settings.tiller_hosts.is_empty() {
        if app.tiller.form.is_none() {
            ui.label(
                RichText::new(tr("No Tiller hosts yet. Run `tillerd pair` on a machine running tillerd, then + → Paste a pairing code."))
                    .small()
                    .color(MUTED),
            );
        }
        return;
    }
    let hosts = app.settings.tiller_hosts.clone();
    for h in &hosts {
        let Some(st) = app.tiller_state(&h.name) else { continue };
        let (phase, route, latency, screen, sessions, agents, waiting, running) = {
            let s = st.lock().unwrap();
            let link = s.link.as_ref();
            (
                s.phase.clone(),
                link.and_then(|l| l.route()),
                link.and_then(|l| l.latency()),
                s.screen.is_some(),
                s.sessions.clone(),
                s.agents.values().filter(|a| a.state != pitwall_core::tiller::AgentState::Ended).count(),
                s.waiting(),
                s.runs.iter().filter(|r| r.running).count(),
            )
        };
        ui.horizontal(|ui| {
            let (dot, tip) = match &phase {
                Phase::Connected => (GREEN, tr("Connected").to_string()),
                Phase::Connecting => (AMBER, tr("Connecting…").to_string()),
                Phase::Reconnecting(why) => (AMBER, why.clone()),
            };
            ui.label(RichText::new("●").small().color(dot)).on_hover_text(tip);
            ui.label(RichText::new(&h.name).strong().color(TEXT));
            // Once reached, how; the configured way to reach it goes in the tip.
            let how = match &route {
                Some(r) => {
                    let mut t = crate::tiller::route_text(r);
                    if let Some(l) = latency {
                        t.push_str(&format!(" · {} ms", l.as_millis()));
                    }
                    t
                }
                None => h.route_label(),
            };
            ui.add(egui::Label::new(RichText::new(how).small().color(MUTED)).truncate())
                .on_hover_text(h.route_label());
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let remove = ui
                    .add(egui::Button::new(RichText::new("✕").small().color(MUTED)).frame(false))
                    .on_hover_text(tr("Remove this host"));
                if remove.clicked() {
                    acts.push(Action::TillerRemove(h.name.clone()));
                }
                let refresh = ui
                    .add(egui::Button::new(RichText::new("⟳").small().color(MUTED)).frame(false))
                    .on_hover_text(if phase == Phase::Connected { tr("Refresh") } else { tr("Reconnect now") });
                if refresh.clicked() {
                    acts.push(Action::TillerRefresh(h.name.clone()));
                }
                // The screen comes over iroh only, from hosts that can share it.
                if !h.addr.is_empty() && screen {
                    // nf-md-monitor
                    let screen = ui
                        .add(
                            egui::Button::new(
                                RichText::new('\u{f0379}'.to_string()).font(crate::theme::icon_font(13.0)).color(MUTED),
                            )
                            .frame(false),
                        )
                        .on_hover_text(tr("Show this host's screen"));
                    if screen.clicked() {
                        acts.push(Action::TillerScreen(h.name.clone()));
                    }
                }
            });
        });
        match &phase {
            Phase::Connecting => {
                ui.label(RichText::new(tr("Connecting…")).small().color(MUTED));
            }
            Phase::Reconnecting(why) => {
                ui.add(egui::Label::new(RichText::new(trf!("Reconnecting… {why}", why = why)).small().color(RED)).wrap());
            }
            Phase::Connected => {}
        }
        if phase != Phase::Connected && sessions.is_empty() {
            ui.add_space(10.0);
            continue;
        }
        let agents_right = if waiting > 0 {
            Some((trf!("{n} waiting", n = waiting), AMBER))
        } else {
            (agents > 0).then(|| (agents.to_string(), MUTED))
        };
        row(ui, app, &h.name, View::Agents, "✦", tr("Agents"), agents_right, acts);
        row(ui, app, &h.name, View::Files, "▤", tr("Files"), None, acts);
        row(ui, app, &h.name, View::Git, "±", tr("Git"), None, acts);
        let runs_right = (running > 0).then(|| (trf!("{n} running", n = running), AMBER));
        row(ui, app, &h.name, View::Activity, "◷", tr("Activity"), runs_right, acts);
        for s in &sessions {
            let open = app.tasks.values().any(|t| {
                crate::tiller::is_tiller_dir(&t.cwd)
                    && t.name == format!("{} · {}", s.name, h.name)
                    && !matches!(t.status, TaskStatus::Exited { .. })
            });
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let dot = if open { GREEN } else { MUTED };
                ui.label(RichText::new("●").small().color(dot));
                let label = ui
                    .add(egui::Label::new(RichText::new(&s.name).color(TEXT)).sense(egui::Sense::click()))
                    .on_hover_text(trf!(
                        "{n} window(s) · {path}",
                        n = s.windows,
                        path = if s.path.is_empty() { "~" } else { s.path.as_str() }
                    ));
                if label.clicked() {
                    acts.push(Action::TillerOpen(h.name.clone(), s.name.clone()));
                }
                label.context_menu(|ui| {
                    if ui.button(tr("Open")).clicked() {
                        acts.push(Action::TillerOpen(h.name.clone(), s.name.clone()));
                        ui.close();
                    }
                    ui.separator();
                    if ui.button(RichText::new(tr("Kill session")).color(RED)).clicked() {
                        acts.push(Action::TillerKillSession(h.name.clone(), s.name.clone()));
                        ui.close();
                    }
                });
                if s.attached > 0 {
                    ui.label(RichText::new(tr("attached")).small().color(AMBER));
                }
            });
        }
        if phase == Phase::Connected {
            ui.horizontal(|ui| {
                ui.add_space(4.0);
                let name = app.tiller.new_session.entry(h.name.clone()).or_default();
                let edit = ui.add(
                    TextEdit::singleline(name)
                        .hint_text(tr("new session"))
                        .desired_width(ui.available_width() - 30.0),
                );
                let go = ui.add_enabled(!name.trim().is_empty(), egui::Button::new("+").small());
                if go.clicked() || (edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) && !name.trim().is_empty()) {
                    acts.push(Action::TillerNewSession(h.name.clone()));
                }
            });
            if !sessions.is_empty() {
                ui.label(
                    RichText::new(tr("In a session, Ctrl-B then c, n, p, 0-9, &, , or z works its windows as in tmux."))
                        .small()
                        .color(super::FAINT),
                );
            }
        }
        ui.add_space(10.0);
    }
}

fn form(ui: &mut Ui, app: &mut App, acts: &mut Vec<Action>) {
    ui.label(RichText::new(tr("Pairing code")).strong().color(TEXT));
    ui.label(
        RichText::new(tr("Run `tillerd pair` on the host and paste the code it shows. It works once, for ten minutes."))
            .small()
            .color(MUTED),
    );
    let text = app.tiller.form.get_or_insert_with(String::new);
    ui.add(
        TextEdit::multiline(text)
            .hint_text("tiller://pair?d=…")
            .desired_rows(4)
            .desired_width(f32::INFINITY)
            .code_editor(),
    );
    ui.horizontal(|ui| {
        let label = if app.tiller.pairing { tr("Pairing…") } else { tr("Add") };
        if ui.add_enabled(!app.tiller.pairing, egui::Button::new(label)).clicked() {
            acts.push(Action::TillerAdd);
        }
        if ui.button(tr("Cancel")).clicked() {
            app.tiller.form = None;
        }
    });
}
