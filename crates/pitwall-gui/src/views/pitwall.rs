//! The pit wall: every agent in every project on one screen. What each one
//! is doing and has changed, which ones talk to each other, and what they
//! did lately, so you can see who needs you without opening each in turn.

use std::collections::HashMap;

use super::*;
use crate::app::{Activity, Tone};
use egui::epaint::CubicBezierShape;
use egui::text::{LayoutJob, TextFormat, TextWrapping};
use pitwall_core::proto::ReviewState;

const CARD_W: f32 = 330.0;
const CARD_H: f32 = 150.0;
const GAP: f32 = 14.0;
/// A message this recent sends a dot down the line between its two agents.
const PULSE_SECS: i64 = 20;

pub fn draw(ui: &mut Ui, app: &App, rect: Rect, acts: &mut Vec<Action>) {
    let mut agents: Vec<&TaskInfo> = app
        .tasks
        .values()
        .filter(|t| !crate::editors::is_editor_task(&t.id) && is_agent(t))
        .collect();
    agents.sort_by_cached_key(|t| (urgency(t), app.project_of(t), t.created_unix));

    let head = Rect::from_min_size(rect.min, vec2(rect.width(), 30.0));
    header(ui, app, &agents, head, acts);
    let body = Rect::from_min_max(pos2(rect.left(), head.bottom() + 10.0), rect.max);
    // The feed goes down the side when there's room for cards beside it.
    let (cards, feed_r) = if body.width() >= 1100.0 {
        let w = 320.0;
        (
            Rect::from_min_max(body.min, pos2(body.right() - w - GAP, body.bottom())),
            Rect::from_min_max(pos2(body.right() - w, body.top()), body.max),
        )
    } else {
        let h = (body.height() * 0.3).clamp(120.0, 220.0);
        (
            Rect::from_min_max(body.min, pos2(body.right(), body.bottom() - h - GAP)),
            Rect::from_min_max(pos2(body.left(), body.bottom() - h), body.max),
        )
    };
    if agents.is_empty() {
        empty(ui, cards, acts);
    } else {
        grid(ui, app, &agents, cards, acts);
    }
    feed(ui, app, feed_r, acts);
}

fn findings(t: &TaskInfo) -> bool {
    t.review
        .as_ref()
        .is_some_and(|r| r.state == ReviewState::Findings)
}

/// Waiting on an answer, a command to approve, or a review to decide on.
fn blocked(t: &TaskInfo) -> bool {
    t.pending_approvals > 0 || matches!(t.status, TaskStatus::Waiting { .. }) || findings(t)
}

fn header(ui: &mut Ui, app: &App, agents: &[&TaskInfo], r: Rect, acts: &mut Vec<Action>) {
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("pit-wall-head")
            .max_rect(r)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let ui = &mut c;
    ui.label(RichText::new(tr("PIT WALL")).strong().size(15.0).color(TEXT));
    ui.add_space(8.0);
    let n = |f: &dyn Fn(&TaskInfo) -> bool| agents.iter().filter(|t| f(t)).count();
    let working = n(&|t| matches!(t.status, TaskStatus::Running) && !blocked(t));
    let need = n(&blocked);
    let done = n(&|t| matches!(t.status, TaskStatus::Idle) && t.attention && !blocked(t));
    let reviewing = n(&|t| {
        t.review
            .as_ref()
            .is_some_and(|r| r.state == ReviewState::Reviewing)
    });
    let chips = [
        (need, trf!("{n} need you", n = need), AMBER),
        (working, trf!("{n} working", n = working), GREEN),
        (reviewing, trf!("{n} reviewing", n = reviewing), MUTED),
        (done, trf!("{n} done", n = done), ACCENT),
    ];
    for (count, text, color) in chips {
        if count > 0 {
            chip(ui, &text, color);
        }
    }
    if agents.is_empty() {
        ui.label(RichText::new(tr("no agents running")).color(MUTED));
    }
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui
            .button(tr("Back to the cards"))
            .on_hover_text(crate::keys::hint("pit_wall"))
            .clicked()
        {
            acts.push(Action::PitWall(false));
        }
        let (files, add, del) = agents
            .iter()
            .filter_map(|t| app.diffstats.get(&t.id))
            .fold((0, 0, 0), |s, d| (s.0 + d.0, s.1 + d.1, s.2 + d.2));
        let g = ui.fonts_mut(|f| f.layout_job(diffstat(files, add, del, 12.0)));
        // Dropped before it would run into the counts on a narrow window.
        if files > 0 && ui.available_width() > g.size().x + 16.0 {
            ui.add_space(8.0);
            ui.label(g)
                .on_hover_text(tr("Changed so far, across every agent on a branch of its own"));
        }
    });
}

fn chip(ui: &mut Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(color.gamma_multiply(0.14))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(Margin::symmetric(8, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).color(color));
        });
}

fn diffstat(files: usize, add: usize, del: usize, size: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let f = |c| TextFormat::simple(FontId::monospace(size), c);
    let files = if files == 1 {
        tr("1 file").to_string()
    } else {
        trf!("{files} files", files = files)
    };
    job.append(&format!("{files} "), 0.0, f(FAINT));
    job.append(&format!("+{add} "), 0.0, f(GREEN.gamma_multiply(0.8)));
    job.append(&format!("−{del}"), 0.0, f(RED.gamma_multiply(0.8)));
    job
}

fn empty(ui: &mut Ui, r: Rect, acts: &mut Vec<Action>) {
    let mut c = ui.new_child(egui::UiBuilder::new().id_salt("pit-wall-empty").max_rect(r));
    c.vertical_centered(|ui| {
        ui.add_space(r.height() * 0.3);
        ui.label(RichText::new(tr("No agents running")).size(18.0).color(TEXT));
        ui.add_space(6.0);
        ui.label(
            RichText::new(tr(
                "Agents from every project show up here, the ones typed into a terminal too.",
            ))
            .color(MUTED),
        );
        ui.add_space(14.0);
        if ui.button(RichText::new(tr("✦ New agent")).size(14.5)).clicked() {
            acts.push(Action::NewAgent);
        }
    });
}

fn grid(ui: &mut Ui, app: &App, agents: &[&TaskInfo], r: Rect, acts: &mut Vec<Action>) {
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("pit-wall-grid")
            .max_rect(r)
            .layout(Layout::top_down(Align::Min)),
    );
    ScrollArea::vertical()
        .id_salt("pit-wall-scroll")
        .auto_shrink([false, false])
        .show(&mut c, |ui| {
            let w = ui.available_width();
            let cols = (((w + GAP) / (CARD_W + GAP)).floor() as usize).clamp(1, agents.len());
            // Two agents shouldn't stretch across a whole wide window.
            let cw = ((w - GAP * (cols - 1) as f32) / cols as f32).min(CARD_W * 1.4);
            let rows = agents.len().div_ceil(cols);
            let h = rows as f32 * (CARD_H + GAP) - GAP;
            let (area, _) = ui.allocate_exact_size(vec2(w, h), Sense::hover());
            let rects: HashMap<&str, Rect> = agents
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let at = vec2((i % cols) as f32 * (cw + GAP), (i / cols) as f32 * (CARD_H + GAP));
                    (t.id.as_str(), Rect::from_min_size(area.min + at, vec2(cw, CARD_H)))
                })
                .collect();
            let pointer = ui.input(|i| i.pointer.hover_pos());
            let hovered = rects
                .iter()
                .find(|(_, r)| pointer.is_some_and(|p| r.contains(p)))
                .map(|(id, _)| *id);
            for t in agents {
                card(ui, app, t, rects[t.id.as_str()], acts);
            }
            links(ui, app, agents, &rects, hovered);
        });
}

/// Text on one line, cut short with … to fit `width`.
fn line(ui: &Ui, at: egui::Pos2, width: f32, s: &str, font: FontId, color: Color32) {
    let mut job = LayoutJob::simple_singleline(one_line(s), font, color);
    job.wrap = TextWrapping::truncate_at_width(width.max(10.0));
    let g = ui.fonts_mut(|f| f.layout_job(job));
    ui.painter().galley(at, g, color);
}

fn card(ui: &mut Ui, app: &App, t: &TaskInfo, r: Rect, acts: &mut Vec<Action>) {
    let resp = ui
        .interact(r, Id::unique(("pit-wall-card", &t.id)), Sense::click())
        .on_hover_text(tr("Open it"));
    let approval = app.approvals.values().find(
        |a| matches!(&a.source, ApprovalSource::Task { task_id, .. } if *task_id == t.id),
    );
    let exited = matches!(t.status, TaskStatus::Exited { .. });
    let needs = blocked(t) || approval.is_some();
    let p = ui.painter();
    p.rect_filled(r, 10.0, if resp.hovered() { SEL } else { PANEL_2 });
    let edge = if needs {
        Stroke::new(1.5, AMBER.gamma_multiply(0.75))
    } else if matches!(t.status, TaskStatus::Running) {
        Stroke::new(1.0, GREEN.gamma_multiply(0.35))
    } else {
        Stroke::new(1.0, Color32::from_white_alpha(14))
    };
    p.rect_stroke(r, 10.0, edge, egui::StrokeKind::Inside);
    let root = app.project_of(t);
    p.rect_filled(
        Rect::from_min_size(r.min + vec2(0.0, 14.0), vec2(3.0, r.height() - 28.0)),
        1.5,
        project_color(&root),
    );

    let inner = r.shrink2(vec2(14.0, 10.0));
    let x = inner.left();
    let mut y = inner.top();

    // Status, name and project; how long it has been going on the right.
    let (mark, color) = status_mark(t, app.frame);
    p.text(pos2(x, y + 1.0), Align2::LEFT_TOP, mark, FontId::monospace(13.0), color);
    let age = ui.fonts_mut(|f| {
        f.layout_no_wrap(ago(t.created_unix), FontId::proportional(11.5), FAINT)
    });
    let age_w = age.size().x;
    p.galley(pos2(inner.right() - age_w, y + 2.0), age, FAINT);
    let mut job = LayoutJob::default();
    job.append(
        &app.label(t),
        0.0,
        TextFormat::simple(FontId::proportional(14.0), if exited { MUTED } else { TEXT }),
    );
    job.append(
        &format!("  {}", project_title(app, &root)),
        0.0,
        TextFormat::simple(FontId::proportional(12.0), MUTED),
    );
    job.wrap = TextWrapping::truncate_at_width(inner.width() - 20.0 - age_w - 8.0);
    let g = ui.fonts_mut(|f| f.layout_job(job));
    p.galley(pos2(x + 18.0, y), g, TEXT);
    y += 24.0;

    // Which agent, its state, and its review: the review chip opens it.
    let mut chips = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("pit-wall-chips", &t.id))
            .max_rect(Rect::from_min_size(pos2(x, y), vec2(inner.width(), 20.0)))
            .layout(Layout::left_to_right(Align::Center)),
    );
    chips.spacing_mut().item_spacing.x = 6.0;
    let kind = agent_kind(t).unwrap_or("agent");
    chips.label(RichText::new(kind).monospace().size(11.5).color(MUTED));
    let (state, state_c) = state_label(t);
    chips.label(RichText::new(state).size(11.5).color(state_c));
    if t.auto {
        chips.label(RichText::new(tr("auto")).size(11.5).color(AMBER));
    }
    if t.host.is_some() {
        chips.label(RichText::new(tr("remote")).size(11.5).color(ACCENT));
    }
    if let Some(rv) = &t.review {
        review_chip(&mut chips, &t.id, rv, acts);
    }
    y += 26.0;

    // What it's on: what it's stuck on first, then its brief or title.
    let brief = t
        .brief
        .as_ref()
        .and_then(|b| app.brief_entry(std::path::Path::new(b)));
    let (what, what_c) = match (&t.status, approval) {
        (_, Some(a)) => (
            trf!("wants to run: {command}", command = one_line(&a.command)),
            AMBER,
        ),
        (TaskStatus::Waiting { reason }, _) => (reason.clone(), AMBER),
        _ if findings(t) => (tr("the reviewer found things to fix").to_string(), AMBER),
        _ => match (&brief, &t.title, &t.branch) {
            (Some(b), _, _) if b.steps > 0 => {
                (format!("✎ {} · {}/{}", b.title, b.done, b.steps), TEXT)
            }
            (Some(b), _, _) => (format!("✎ {}", b.title), TEXT),
            (None, Some(title), _) => (title.clone(), TEXT),
            (None, None, Some(branch)) => (trf!("on {branch}", branch = branch), MUTED),
            _ => (String::new(), MUTED),
        },
    };
    line(ui, pos2(x, y), inner.width(), &what, FontId::proportional(13.0), what_c);
    y += 22.0;

    // The last line on its screen.
    if !t.preview.trim().is_empty() {
        line(
            ui,
            pos2(x, y),
            inner.width(),
            t.preview.trim(),
            FontId::monospace(11.5),
            FAINT,
        );
    }

    // What it has changed and who it has talked to; answers on the right.
    let foot = Rect::from_min_max(pos2(x, inner.bottom() - 24.0), inner.max);
    let talked = app
        .messages
        .iter()
        .flatten()
        .filter(|m| m.at_unix >= t.created_unix)
        .filter(|m| m.to == t.id || m.from.as_deref() == Some(t.id.as_str()))
        .count();
    let mut f = ui.new_child(
        egui::UiBuilder::new()
            .id_salt(("pit-wall-foot", &t.id))
            .max_rect(foot)
            .layout(Layout::left_to_right(Align::Center)),
    );
    f.style_mut().interaction.selectable_labels = false;
    match app.diffstats.get(&t.id).filter(|s| s.0 > 0) {
        Some(&(files, add, del)) => {
            let g = f.fonts_mut(|fo| fo.layout_job(diffstat(files, add, del, 11.5)));
            f.label(g);
        }
        None if t.branch.is_some() => {
            f.label(RichText::new(tr("no changes yet")).size(11.5).color(FAINT));
        }
        None => {}
    }
    if talked > 0 {
        f.label(RichText::new(format!("✉ {talked}")).size(11.5).color(FAINT))
            .on_hover_text(tr("Messages with other agents"));
    }
    f.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if let Some(a) = approval {
            if ui.button(RichText::new(tr("Reject")).size(12.0)).clicked() {
                acts.push(Action::Decide(a.id, false));
            }
            if ui
                .button(RichText::new(tr("Approve")).size(12.0).color(AMBER))
                .on_hover_ui(|ui| {
                    ui.label(RichText::new(&a.command).monospace());
                })
                .clicked()
            {
                acts.push(Action::Decide(a.id, true));
            }
        } else if matches!(t.status, TaskStatus::Waiting { .. }) {
            // Right to left, so the first choice ends up leftmost.
            for (k, label) in t.choices.iter().take(3).rev() {
                if ui
                    .button(RichText::new(format!("{k} {}", clip(label, 14))).size(12.0))
                    .on_hover_text(label)
                    .clicked()
                {
                    acts.push(Action::Answer(t.id.clone(), k.as_bytes().to_vec()));
                }
            }
        }
    });

    if resp.clicked() {
        acts.push(Action::OpenTerm(t.id.clone()));
    }
}

/// Where a line between two cards leaves and arrives, and its two control
/// points: out of the facing sides, side by side or one above the other.
fn ends(a: Rect, b: Rect) -> [egui::Pos2; 4] {
    let d = b.center() - a.center();
    if d.x.abs() * a.height() >= d.y.abs() * a.width() {
        let s = d.x.signum();
        let p0 = pos2(if s > 0.0 { a.right() } else { a.left() }, a.center().y);
        let p3 = pos2(if s > 0.0 { b.left() } else { b.right() }, b.center().y);
        let k = ((p3.x - p0.x).abs() * 0.5).max(30.0) * s;
        [p0, p0 + vec2(k, 0.0), p3 - vec2(k, 0.0), p3]
    } else {
        let s = d.y.signum();
        let p0 = pos2(a.center().x, if s > 0.0 { a.bottom() } else { a.top() });
        let p3 = pos2(b.center().x, if s > 0.0 { b.top() } else { b.bottom() });
        let k = ((p3.y - p0.y).abs() * 0.5).max(30.0) * s;
        [p0, p0 + vec2(0.0, k), p3 - vec2(0.0, k), p3]
    }
}

fn bezier(p: &[egui::Pos2; 4], t: f32) -> egui::Pos2 {
    let u = 1.0 - t;
    let w = [u * u * u, 3.0 * u * u * t, 3.0 * u * t * t, t * t * t];
    pos2(
        p.iter().zip(w).map(|(p, w)| p.x * w).sum(),
        p.iter().zip(w).map(|(p, w)| p.y * w).sum(),
    )
}

/// A line between each two agents that have messaged each other, with how
/// many messages. Ids get reused, so only messages since both started count.
fn links(
    ui: &Ui,
    app: &App,
    agents: &[&TaskInfo],
    rects: &HashMap<&str, Rect>,
    hovered: Option<&str>,
) {
    let born: HashMap<&str, i64> = agents.iter().map(|t| (t.id.as_str(), t.created_unix)).collect();
    let mut pairs: HashMap<(&str, &str), (usize, i64)> = HashMap::new();
    for m in app.messages.iter().flatten() {
        let Some(from) = m.from.as_deref() else {
            continue;
        };
        let (Some((&a, &ba)), Some((&b, &bb))) =
            (born.get_key_value(from), born.get_key_value(m.to.as_str()))
        else {
            continue;
        };
        if a == b || m.at_unix < ba.max(bb) {
            continue;
        }
        let e = pairs.entry(if a < b { (a, b) } else { (b, a) }).or_default();
        e.0 += 1;
        e.1 = e.1.max(m.at_unix);
    }
    let p = ui.painter();
    let now = now_unix();
    for ((a, b), (n, last)) in pairs {
        let pts = ends(rects[a], rects[b]);
        let lit = hovered.is_some_and(|h| h == a || h == b);
        let color = ACCENT.gamma_multiply(if lit { 0.95 } else { 0.5 });
        p.add(CubicBezierShape::from_points_stroke(
            pts,
            false,
            Color32::TRANSPARENT,
            Stroke::new(if lit { 2.0 } else { 1.5 }, color),
        ));
        p.circle_filled(pts[0], 3.0, color);
        p.circle_filled(pts[3], 3.0, color);
        if now - last < PULSE_SECS {
            let t = (ui.input(|i| i.time) * 0.7).fract() as f32;
            p.circle_filled(bezier(&pts, t), 4.0, ACCENT);
            ui.ctx().request_repaint();
        }
        // Small enough to sit in the gap between two cards side by side.
        let g = ui.fonts_mut(|f| {
            f.layout_no_wrap(format!("✉ {n}"), FontId::proportional(11.0), color)
        });
        let pill = Rect::from_center_size(bezier(&pts, 0.5), g.size() + vec2(10.0, 4.0));
        p.rect_filled(pill, 8.0, PANEL);
        p.rect_stroke(pill, 8.0, Stroke::new(1.0, color), egui::StrokeKind::Inside);
        p.galley(pill.min + vec2(6.0, 2.0), g, color);
    }
}

fn feed(ui: &mut Ui, app: &App, r: Rect, acts: &mut Vec<Action>) {
    ui.painter().rect_filled(r, 10.0, PANEL);
    ui.painter().rect_stroke(
        r,
        10.0,
        Stroke::new(1.0, Color32::from_white_alpha(10)),
        egui::StrokeKind::Inside,
    );
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("pit-wall-feed")
            .max_rect(r.shrink2(vec2(12.0, 10.0)))
            .layout(Layout::top_down(Align::Min)),
    );
    let ui = &mut c;
    section_label(ui, tr("ACTIVITY"));
    ui.add_space(4.0);
    ScrollArea::vertical()
        .id_salt("pit-wall-feed-scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            // A row is only as tall as its text; the default leaves a feed
            // of one-liners mostly gaps.
            ui.spacing_mut().interact_size.y = 16.0;
            ui.spacing_mut().item_spacing.y = 5.0;
            if app.activity.is_empty() {
                ui.label(
                    RichText::new(tr("Nothing yet. What agents do from now on shows up here: turns ending, commands to approve, reviews and messages."))
                        .small()
                        .color(FAINT),
                );
            }
            for a in app.activity.iter().rev() {
                row(ui, app, a, acts);
            }
        });
}

fn row(ui: &mut Ui, app: &App, a: &Activity, acts: &mut Vec<Action>) {
    let color = match a.tone {
        Tone::Plain => MUTED,
        Tone::Good => GREEN,
        Tone::Warn => AMBER,
        Tone::Bad => RED,
    };
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(vec2(30.0, 16.0), Sense::hover());
        ui.painter().text(
            r.left_center(),
            Align2::LEFT_CENTER,
            ago(a.at),
            FontId::monospace(11.0),
            FAINT,
        );
        let live = a.id.as_ref().filter(|id| app.tasks.contains_key(*id));
        let who = RichText::new(&a.who).strong().size(12.5).color(TEXT);
        match live {
            Some(id) => {
                if ui
                    .add(egui::Label::new(who).sense(Sense::click()))
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(tr("Open"))
                    .clicked()
                {
                    acts.push(Action::OpenTerm(id.clone()));
                }
            }
            None => {
                ui.label(who);
            }
        }
        ui.add(egui::Label::new(RichText::new(one_line(&a.text)).size(12.5).color(color)).truncate());
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_leave_from_the_sides_that_face_each_other() {
        let a = Rect::from_min_size(pos2(0.0, 0.0), vec2(300.0, 150.0));
        let beside = Rect::from_min_size(pos2(320.0, 0.0), vec2(300.0, 150.0));
        let [p0, _, _, p3] = ends(a, beside);
        assert_eq!((p0.x, p3.x), (300.0, 320.0));
        let below = Rect::from_min_size(pos2(0.0, 170.0), vec2(300.0, 150.0));
        let [p0, _, _, p3] = ends(below, a);
        assert_eq!((p0.y, p3.y), (170.0, 150.0));
    }

    #[test]
    fn the_curve_runs_from_end_to_end() {
        let pts = [pos2(0.0, 0.0), pos2(10.0, 0.0), pos2(20.0, 10.0), pos2(30.0, 10.0)];
        assert_eq!(bezier(&pts, 0.0), pts[0]);
        assert_eq!(bezier(&pts, 1.0), pts[3]);
    }
}
