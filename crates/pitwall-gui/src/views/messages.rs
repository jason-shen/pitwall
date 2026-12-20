//! What a project's agents said to each other through `pitwall tell`, and a
//! box to say something to them yourself, addressed with `@id`.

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
    let mut agents: Vec<(String, String)> = app
        .tasks
        .values()
        .filter(|t| is_agent(t) && !matches!(t.status, TaskStatus::Exited { .. }))
        .filter(|t| app.project_of(t) == root)
        .map(|t| (t.id.clone(), t.agent.clone()))
        .collect();
    agents.sort();
    if agents.is_empty() {
        ui.label(RichText::new(tr("No agent is running in this project to write to.")).small().color(FAINT));
        return;
    }
    let ids: Vec<String> = agents.iter().map(|(id, _)| id.clone()).collect();
    let mut send = false;
    ui.horizontal(|ui| {
        let edit = egui::TextEdit::singleline(&mut app.msg_ui.draft)
            .hint_text(if ids.len() == 1 {
                tr("Message this agent")
            } else {
                tr("@agent and your message")
            })
            .desired_width((ui.available_width() - 70.0).max(80.0));
        let out = egui::CompletionPopup::new(ui.make_persistent_id(("message-draft", side))).show(
            ui,
            edit,
            |q| {
                let Some(typed) = q.word.strip_prefix('@') else {
                    return vec![];
                };
                let typed = typed.to_ascii_lowercase();
                let mut hits: Vec<&(String, String)> =
                    agents.iter().filter(|(id, _)| id.contains(&typed)).collect();
                hits.sort_by_key(|(id, _)| !id.starts_with(&typed));
                hits.into_iter()
                    .map(|(id, agent)| {
                        egui::Suggestion::new(format!("@{id} ")).content(id.clone()).description(agent.clone())
                    })
                    .collect()
            },
        );
        let edit = &out.text_edit.response;
        // Enter that picked an agent from the list was taken by the popup.
        let enter = out.accepted.is_none() && edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        let ready = message(&app.msg_ui.draft, &ids).is_some();
        let clicked = ui.add_enabled(ready, egui::Button::new(tr("Send"))).clicked();
        send = ready && (enter || clicked);
        if enter {
            edit.request_focus();
        }
    });

    let note = match message(&app.msg_ui.draft, &ids) {
        Some((to, _)) => trf!("To {names}", names = to.join(", ")),
        None if ids.len() > 1 => tr("Type @ to pick who gets it. Name more than one to send it to each.").to_string(),
        None => String::new(),
    };
    if !note.is_empty() {
        ui.label(RichText::new(note).small().color(FAINT));
    }
    if send {
        let draft = std::mem::take(&mut app.msg_ui.draft);
        if let Some((to, text)) = message(&draft, &ids) {
            for id in to {
                acts.push(Action::SendMessage(id, text.clone()));
            }
        }
    }
}

fn name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

/// The agents a draft names with `@id`, in the order named, once each.
/// The @ has to start a word, so an email address doesn't count.
fn mentioned(text: &str, ids: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for word in text.split_whitespace() {
        let Some(rest) = word.strip_prefix('@') else { continue };
        let name = &rest[..rest.find(|c| !name_char(c)).unwrap_or(rest.len())];
        if let Some(id) = ids.iter().find(|id| id.eq_ignore_ascii_case(name)) {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
    }
    out
}

/// Who a draft goes to and what they're sent. The @names it opens with
/// address it and are taken off; one further in stays, as the agent is
/// being told about another. With a single agent running, no @ is needed.
fn message(draft: &str, ids: &[String]) -> Option<(Vec<String>, String)> {
    let mut to = mentioned(draft, ids);
    if to.is_empty() && ids.len() == 1 {
        to = ids.to_vec();
    }
    let mut rest = draft.trim_start();
    while let Some(after) = rest.strip_prefix('@') {
        let n = after.find(|c| !name_char(c)).unwrap_or(after.len());
        if n == 0 || !ids.iter().any(|id| id.eq_ignore_ascii_case(&after[..n])) {
            break;
        }
        rest = after[n..].trim_start_matches([',', ':']).trim_start();
    }
    let text = rest.trim().to_string();
    (!to.is_empty() && !text.is_empty()).then_some((to, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn leading_names_address_the_message() {
        let a = ids(&["reviewer", "tests", "server"]);
        let (to, text) = message("@reviewer, @tests: check the login fix", &a).unwrap();
        assert_eq!(to, ids(&["reviewer", "tests"]));
        assert_eq!(text, "check the login fix");
    }

    #[test]
    fn a_name_further_in_stays_in_the_text() {
        let a = ids(&["reviewer", "tests"]);
        let (to, text) = message("@reviewer ask @tests what failed", &a).unwrap();
        assert_eq!(to, ids(&["reviewer", "tests"]));
        assert_eq!(text, "ask @tests what failed");
    }

    #[test]
    fn unknown_names_and_emails_send_to_nobody() {
        let a = ids(&["reviewer", "tests"]);
        assert!(message("@nobody hello", &a).is_none());
        assert!(message("mail me at jo@reviewer.dev", &a).is_none());
        assert!(message("@reviewer", &a).is_none());
        assert_eq!(mentioned("@Reviewer @reviewer hi", &a), ids(&["reviewer"]));
    }

    #[test]
    fn a_lone_agent_needs_no_name() {
        let a = ids(&["reviewer"]);
        assert_eq!(message("look at main.rs", &a), Some((a.clone(), "look at main.rs".into())));
    }
}
