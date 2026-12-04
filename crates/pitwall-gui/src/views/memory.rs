//! A project's memory: what agents are handed and what they learned, to
//! review, pin, rewrite and forget.

use super::*;
use pitwall_core::proto::{Memory, MemoryEdit, MemoryKind, MemoryStatus};

const KINDS: [MemoryKind; 5] = [
    MemoryKind::Fact,
    MemoryKind::Decision,
    MemoryKind::Convention,
    MemoryKind::Gotcha,
    MemoryKind::Note,
];

pub fn kind_label(k: MemoryKind) -> &'static str {
    match k {
        MemoryKind::Decision => tr("decision"),
        MemoryKind::Convention => tr("convention"),
        MemoryKind::Gotcha => tr("gotcha"),
        MemoryKind::Fact => tr("fact"),
        MemoryKind::Handoff => tr("handoff"),
        MemoryKind::Note => tr("note"),
    }
}

/// How many learned memories wait for review, once they've been fetched.
pub fn to_review(app: &App, root: &str) -> usize {
    app.memories
        .get(root)
        .and_then(|m| m.list.as_ref().ok())
        .map(|v| {
            v.iter()
                .filter(|m| m.status == MemoryStatus::Candidate)
                .count()
        })
        .unwrap_or(0)
}

pub fn body(
    ui: &mut Ui,
    app: &mut App,
    side: usize,
    rect: Rect,
    item: &str,
    acts: &mut Vec<Action>,
) {
    let root = app.item_dir(item).display().to_string();
    let connected = app.client.is_some();
    let list = match app.memories_of(&root) {
        Some(m) => m.list.clone(),
        None if !connected => Err(tr("Not connected to the pitwall daemon").to_string()),
        None => Err(tr("The pitwall daemon running now is an older build, without project memory. Restart it from the banner in the sidebar; agents resume where they were.").to_string()),
    };
    let r = rect.shrink2(vec2(12.0, 10.0));
    let r = Rect::from_min_size(r.min, vec2(r.width().min(760.0), r.height()));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("card-memory", side))
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    );
    let ui = &mut child;
    let list = match list {
        Ok(v) => v,
        Err(e) => {
            ui.label(RichText::new(e).color(MUTED));
            return;
        }
    };

    add_box(ui, app, side, &root, acts);
    ui.add_space(8.0);
    ui.add(
        egui::TextEdit::singleline(&mut app.mem_ui.query)
            .hint_text(tr("Search memories"))
            .desired_width(f32::INFINITY),
    );
    ui.add_space(6.0);

    let words: Vec<String> = app
        .mem_ui
        .query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
    let shown: Vec<Memory> = list
        .into_iter()
        .filter(|m| {
            let hay = format!(
                "{} {} {} {}",
                m.text,
                m.paths.join(" "),
                m.kind.label(),
                m.source
            )
            .to_lowercase();
            words.iter().all(|w| hay.contains(w.as_str()))
        })
        .collect();
    let of = |f: &dyn Fn(&Memory) -> bool| -> Vec<Memory> {
        shown.iter().filter(|m| f(m)).cloned().collect()
    };
    let review = of(&|m| m.status == MemoryStatus::Candidate);
    let handoffs = of(&|m| m.status == MemoryStatus::Active && m.kind == MemoryKind::Handoff);
    let pinned =
        of(&|m| m.status == MemoryStatus::Active && m.pinned && m.kind != MemoryKind::Handoff);
    let rest =
        of(&|m| m.status == MemoryStatus::Active && !m.pinned && m.kind != MemoryKind::Handoff);
    let archived = of(&|m| m.status == MemoryStatus::Archived);

    egui::ScrollArea::vertical()
        .id_salt(("memory-scroll", side))
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if shown.is_empty() {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(if words.is_empty() {
                        tr("Nothing remembered for this project yet. Agents add to it with `pitwall remember`, and it learns from their sessions.")
                    } else {
                        tr("No memory matches that.")
                    })
                    .color(MUTED),
                );
                return;
            }
            let groups: [(&str, &str, &Vec<Memory>); 4] = [
                (
                    tr("To review"),
                    tr("Learned from sessions. Keep what a later session should know; discard the rest."),
                    &review,
                ),
                (
                    tr("Pinned"),
                    tr("Every session in this project is handed these."),
                    &pinned,
                ),
                (
                    tr("Where branches left off"),
                    tr("A session on the branch is handed its handoff."),
                    &handoffs,
                ),
                (
                    tr("Memories"),
                    tr("Handed to an agent when what you type matches, or found with `pitwall recall`."),
                    &rest,
                ),
            ];
            for (title, hint, v) in groups {
                if v.is_empty() {
                    continue;
                }
                section(ui, title, v.len(), hint);
                for m in v {
                    row(ui, app, &root, m, acts);
                }
                ui.add_space(10.0);
            }
            if !archived.is_empty() {
                let label = format!(
                    "{} {}  {}",
                    if app.mem_ui.show_archived { "▾" } else { "▸" },
                    tr("Archived"),
                    archived.len()
                );
                if ui
                    .add(egui::Button::new(RichText::new(label).color(MUTED)).frame(false))
                    .clicked()
                {
                    app.mem_ui.show_archived = !app.mem_ui.show_archived;
                }
                if app.mem_ui.show_archived {
                    for m in &archived {
                        row(ui, app, &root, m, acts);
                    }
                }
            }
        });
}

fn add_box(ui: &mut Ui, app: &mut App, side: usize, root: &str, acts: &mut Vec<Action>) {
    let edit = ui.add(
        egui::TextEdit::multiline(&mut app.mem_ui.draft)
            .hint_text(tr("Something agents should know about this project"))
            .desired_rows(2)
            .desired_width(f32::INFINITY),
    );
    let submit_key =
        edit.has_focus() && ui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter));
    let mut add = false;
    ui.horizontal(|ui| {
        let kind = app.mem_ui.kind.unwrap_or(MemoryKind::Fact);
        egui::ComboBox::from_id_salt(("memory-kind", side))
            .selected_text(kind_label(kind))
            .show_ui(ui, |ui| {
                for k in KINDS {
                    ui.selectable_value(&mut app.mem_ui.kind, Some(k), kind_label(k));
                }
            });
        ui.checkbox(&mut app.mem_ui.pin, tr("Pin"))
            .on_hover_text(tr("Hand it to every session, not only when it matches"));
        let ready = !app.mem_ui.draft.trim().is_empty();
        add = ui
            .add_enabled(ready, egui::Button::new(tr("Add  ⌘↵")))
            .clicked();
    });
    if (add || submit_key) && !app.mem_ui.draft.trim().is_empty() {
        acts.push(Action::Remember {
            root: root.to_string(),
            text: app.mem_ui.draft.trim().to_string(),
            kind: app.mem_ui.kind.unwrap_or(MemoryKind::Fact),
            pinned: app.mem_ui.pin,
        });
        app.mem_ui.draft.clear();
        app.mem_ui.pin = false;
    }
}

fn section(ui: &mut Ui, title: &str, n: usize, hint: &str) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(title).strong().color(TEXT));
        ui.label(RichText::new(n.to_string()).small().color(MUTED));
    });
    ui.label(RichText::new(hint).small().color(FAINT));
    ui.add_space(4.0);
}

fn row(ui: &mut Ui, app: &mut App, root: &str, m: &Memory, acts: &mut Vec<Action>) {
    let edit = |e: MemoryEdit| Action::EditMemory(m.id, e);
    Frame::new()
        .fill(PANEL_2)
        .corner_radius(6.0)
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                let color = match m.kind {
                    MemoryKind::Gotcha => AMBER,
                    MemoryKind::Decision | MemoryKind::Convention => ACCENT,
                    _ => MUTED,
                };
                ui.label(RichText::new(kind_label(m.kind)).small().color(color));
                if m.pinned {
                    ui.label(RichText::new(tr("pinned")).small().color(ACCENT));
                }
                ui.label(RichText::new(format!("#{}", m.id)).small().color(FAINT));
            });
            let editing = app
                .mem_ui
                .editing
                .as_ref()
                .is_some_and(|(id, _)| *id == m.id);
            if editing {
                let mut save = false;
                if let Some((_, text)) = app.mem_ui.editing.as_mut() {
                    let r = ui.add(
                        egui::TextEdit::multiline(text)
                            .desired_rows(2)
                            .desired_width(f32::INFINITY),
                    );
                    save = r.has_focus()
                        && ui.input(|i| i.modifiers.command && i.key_pressed(Key::Enter));
                }
                ui.horizontal(|ui| {
                    save |= ui.button(tr("Save")).clicked();
                    if ui.button(tr("Cancel")).clicked() {
                        app.mem_ui.editing = None;
                    }
                });
                if save {
                    if let Some((_, text)) = app.mem_ui.editing.take() {
                        if text.trim() != m.text {
                            acts.push(edit(MemoryEdit {
                                text: Some(text),
                                ..Default::default()
                            }));
                        }
                    }
                }
            } else {
                ui.add(egui::Label::new(RichText::new(&m.text).color(TEXT)).wrap());
            }

            let mut meta = vec![];
            if !m.paths.is_empty() {
                meta.push(m.paths.join(", "));
            }
            if let Some(b) = &m.branch {
                meta.push(trf!("branch {b}", b = b));
            }
            if m.project.is_empty() {
                meta.push(tr("all projects").to_string());
            } else if m.project != root && std::path::Path::new(root).starts_with(&m.project) {
                // From a project this one is cloned inside.
                if let Some(n) = std::path::Path::new(&m.project).file_name() {
                    meta.push(trf!("from {name}", name = n.to_string_lossy()));
                }
            }
            meta.push(m.source.clone());
            meta.push(trf!("{t} ago", t = ago(m.updated)));
            ui.label(RichText::new(meta.join(" · ")).small().color(MUTED));
            if m.stale {
                ui.label(
                    RichText::new(tr(
                        "Possibly out of date: its files changed since it was written.",
                    ))
                    .small()
                    .color(AMBER),
                );
            }

            if editing {
                return;
            }
            ui.horizontal(|ui| {
                let small = |s: &str| egui::Button::new(RichText::new(s).small()).frame(false);
                match m.status {
                    MemoryStatus::Candidate => {
                        if ui.add(small(tr("Keep"))).clicked() {
                            acts.push(edit(MemoryEdit {
                                status: Some(MemoryStatus::Active),
                                ..Default::default()
                            }));
                        }
                    }
                    MemoryStatus::Active if m.kind != MemoryKind::Handoff => {
                        let pin = if m.pinned { tr("Unpin") } else { tr("Pin") };
                        if ui.add(small(pin)).clicked() {
                            acts.push(edit(MemoryEdit {
                                pinned: Some(!m.pinned),
                                ..Default::default()
                            }));
                        }
                    }
                    MemoryStatus::Archived if ui.add(small(tr("Restore"))).clicked() => {
                        acts.push(edit(MemoryEdit {
                            status: Some(MemoryStatus::Active),
                            ..Default::default()
                        }));
                    }
                    _ => {}
                }
                if m.stale
                    && ui
                        .add(small(tr("Still true")))
                        .on_hover_text(tr("Checked: it holds for the project as it is now"))
                        .clicked()
                {
                    acts.push(edit(MemoryEdit {
                        confirm: true,
                        ..Default::default()
                    }));
                }
                if ui.add(small(tr("Edit"))).clicked() {
                    app.mem_ui.editing = Some((m.id, m.text.clone()));
                }
                if m.status == MemoryStatus::Active
                    && ui
                        .add(small(tr("Archive")))
                        .on_hover_text(tr("Keep it, but stop handing it to agents"))
                        .clicked()
                {
                    acts.push(edit(MemoryEdit {
                        status: Some(MemoryStatus::Archived),
                        ..Default::default()
                    }));
                }
                // Two clicks: nothing brings a forgotten memory back.
                let sure = app.mem_ui.forgetting == Some(m.id);
                let label = match (m.status, sure) {
                    (_, true) => tr("Forget for good?"),
                    (MemoryStatus::Candidate, false) => tr("Discard"),
                    _ => tr("Forget"),
                };
                if ui
                    .add(egui::Button::new(RichText::new(label).small().color(RED)).frame(false))
                    .clicked()
                {
                    if sure || m.status == MemoryStatus::Candidate {
                        app.mem_ui.forgetting = None;
                        acts.push(Action::ForgetMemory(m.id));
                    } else {
                        app.mem_ui.forgetting = Some(m.id);
                    }
                }
            });
        });
    ui.add_space(6.0);
}
