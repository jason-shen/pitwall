//! What a project's agents said to each other through `pitwall tell`, and a
//! box to say something to one of them yourself.

use super::*;
use pitwall_core::proto::AgentMessage;

pub fn count(app: &App, root: &str) -> usize {
    app.messages_in(root).len()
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
    let r = rect.shrink2(vec2(12.0, 10.0));
    let r = Rect::from_min_size(r.min, vec2(r.width().min(760.0), r.height()));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("card-messages", side))
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    );
    let ui = &mut child;
    if app.client.is_none() {
        ui.label(RichText::new(tr("Not connected to the pitwall daemon")).color(MUTED));
        return;
    }
    if !app.daemon_has_memory() {
        ui.label(RichText::new(tr("The pitwall daemon running now is an older build, without messages. Restart it from the banner in the sidebar; agents resume where they were.")).color(MUTED));
        return;
    }
    if app.messages.is_none() {
        ui.label(RichText::new(tr("Loading…")).color(MUTED));
        return;
    }
    let list: Vec<AgentMessage> = app.messages_in(&root).into_iter().cloned().collect();

    // The box to write in stays at the bottom, under the conversation.
    let compose_h = 64.0;
    egui::ScrollArea::vertical()
        .id_salt(("messages-scroll", side))
        .auto_shrink([false, false])
        .max_height((ui.available_height() - compose_h).max(60.0))
        .stick_to_bottom(true)
        .show(ui, |ui| {
            if list.is_empty() {
                ui.add_space(12.0);
                ui.label(
                    RichText::new(tr("No messages yet. Agents here talk to each other with `pitwall tell`, and what they say shows up here. Ask one to check with another, or write to one below.")).color(MUTED),
                );
                return;
            }
            for m in &list {
                row(ui, app, m, acts);
                ui.add_space(8.0);
            }
        });
    ui.add_space(6.0);
    compose(ui, app, side, &root, acts);
}

fn row(ui: &mut Ui, app: &App, m: &AgentMessage, acts: &mut Vec<Action>) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        match m.from.as_deref() {
            Some(f) => name(ui, app, f, acts),
            None => {
                ui.label(RichText::new(tr("you")).strong().color(TEXT));
            }
        }
        ui.label(RichText::new("→").color(MUTED));
        name(ui, app, &m.to, acts);
        if m.at_unix > 0 {
            ui.label(RichText::new(ago(m.at_unix)).small().color(FAINT));
        }
    });
    ui.label(RichText::new(clip(&m.text, 1500)).color(TEXT));
}

/// An agent's id, which opens it when it's still around.
fn name(ui: &mut Ui, app: &App, id: &str, acts: &mut Vec<Action>) {
    let live = app.tasks.contains_key(id);
    let text = RichText::new(id).strong().color(if live { TEXT } else { MUTED });
    if !live {
        ui.label(text).on_hover_text(tr("No longer running"));
        return;
    }
    if ui
        .add(egui::Button::new(text).frame(false))
        .on_hover_text(tr("Open"))
        .clicked()
    {
        acts.push(Action::OpenTerm(id.to_string()));
    }
}

fn compose(ui: &mut Ui, app: &mut App, side: usize, root: &str, acts: &mut Vec<Action>) {
    let mut agents: Vec<String> = app
        .tasks
        .values()
        .filter(|t| is_agent(t) && !matches!(t.status, TaskStatus::Exited { .. }))
        .filter(|t| app.project_of(t) == root)
        .map(|t| t.id.clone())
        .collect();
    agents.sort();
    if agents.is_empty() {
        ui.label(RichText::new(tr("No agent is running in this project to write to.")).small().color(FAINT));
        return;
    }
    let to = match &app.msg_ui.to {
        Some(t) if agents.contains(t) => t.clone(),
        _ => agents[0].clone(),
    };
    let mut send = false;
    ui.horizontal(|ui| {
        let mut pick = to.clone();
        egui::ComboBox::from_id_salt(("message-to", side))
            .selected_text(&pick)
            .show_ui(ui, |ui| {
                for a in &agents {
                    ui.selectable_value(&mut pick, a.clone(), a);
                }
            });
        app.msg_ui.to = Some(pick);
        let edit = ui.add(
            egui::TextEdit::singleline(&mut app.msg_ui.draft)
                .hint_text(tr("Message this agent"))
                .desired_width((ui.available_width() - 70.0).max(80.0)),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let ready = !app.msg_ui.draft.trim().is_empty();
        let clicked = ui.add_enabled(ready, egui::Button::new(tr("Send"))).clicked();
        send = ready && (enter || clicked);
        if enter {
            edit.request_focus();
        }
    });
    if send {
        let text = std::mem::take(&mut app.msg_ui.draft).trim().to_string();
        let to = app.msg_ui.to.clone().unwrap_or(to);
        acts.push(Action::SendMessage(to, text));
    }
}
