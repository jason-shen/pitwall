//! Workflows on a canvas: a trigger, agents and outputs, joined by lines
//! dragged between them. The daemon keeps and runs them; this edits a copy
//! and saves it a moment after you stop changing it.
//!
//! Each step is an Area on a layer transformed by the pan and zoom, so its
//! widgets scale and take input where they're drawn. The grid, the lines
//! and the ports are painted under them on the stage's own layer.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::*;
use egui::emath::TSTransform;
use egui::{Pos2, Vec2};
use egui::epaint::CubicBezierShape;
use pitwall_core::proto::{Request, Response};
use pitwall_core::workflow::{
    AgentStep, Book, Edge, Freq, Node, Output, Run, Schedule, Step, StepRun, StepState, Trigger,
    Workflow, EVERY_DAY, WEEKDAYS, WEEKENDS,
};

use crate::app::Reply;

const NODE_W: f32 = 360.0;
const HEAD_H: f32 = 24.0;
const PORT_R: f32 = 8.0;
/// How far a port sits out from the side of its step.
const PORT_OUT: f32 = 20.0;
const SAVE_AFTER: Duration = Duration::from_millis(700);
const REFETCH: Duration = Duration::from_secs(30);
const BAR_H: f32 = 32.0;

#[derive(Default)]
pub struct FlowUi {
    pub open: bool,
    pub book: Option<Book>,
    pub fetching: bool,
    fetched: Option<Instant>,
    /// The workflow on the canvas, as you've changed it.
    pub edit: Option<Workflow>,
    /// As the daemon last had it, to tell when there's something to save.
    saved: Option<Workflow>,
    /// Last frame's copy, to see when you change something.
    seen: Option<Workflow>,
    changed: Option<Instant>,
    /// Pan and zoom for each workflow, kept while the window is open.
    views: HashMap<String, (Vec2, f32)>,
    /// How big each step was drawn, in canvas units.
    sizes: HashMap<u32, Vec2>,
    /// A line being dragged out of this step.
    linking: Option<u32>,
    selected: Option<u32>,
    /// Steps whose output is shown in full.
    expanded: HashSet<u32>,
    renaming: Option<String>,
    /// Saves sent and not answered yet, and how many were ever sent. A
    /// fetch the daemon may have answered before a save landed would put
    /// the old copy back over your edit.
    saving: u32,
    saves: u64,
    fetch_from: (u64, bool),
    /// Fitted before the steps were drawn, when their heights were guesses.
    refit: bool,
}

impl FlowUi {
    fn current(&self) -> Option<&str> {
        self.edit.as_ref().map(|w| w.id.as_str())
    }

    /// Fit the canvas to the steps again the next time it's drawn.
    pub fn refit(&mut self) {
        if let Some(id) = self.current().map(str::to_string) {
            self.views.remove(&id);
        }
    }

    fn dirty(&self) -> bool {
        self.edit.is_some() && self.edit != self.saved
    }

    /// Show `w`, dropping unsaved changes to the one before.
    fn show(&mut self, w: Option<Workflow>) {
        self.saved = w.clone();
        self.seen = w.clone();
        self.edit = w;
        self.changed = None;
        self.sizes.clear();
        self.selected = None;
        self.linking = None;
        self.expanded.clear();
        self.renaming = None;
    }

    /// The daemon's copy came: keep yours if you've changed it since.
    fn sync(&mut self) {
        let cur = self.current().map(str::to_string);
        let dirty = self.dirty();
        let stale = self.fetch_from.1 || self.saving > 0 || self.saves != self.fetch_from.0;
        let Some(book) = &mut self.book else { return };
        if let (true, Some(w)) = (stale, &self.saved) {
            match book.workflows.iter_mut().find(|x| x.id == w.id) {
                Some(x) => *x = w.clone(),
                None => book.workflows.push(w.clone()),
            }
        }
        let theirs = cur
            .as_deref()
            .and_then(|id| book.workflows.iter().find(|w| w.id == id))
            .cloned();
        let first = book.workflows.first().cloned();
        match theirs {
            Some(w) if dirty => self.saved = Some(w),
            // Not saved yet, or still on its way: it's yours, not gone.
            None if self.edit.is_some() => self.saved = None,
            Some(w) => {
                self.saved = Some(w.clone());
                self.seen = Some(w.clone());
                self.edit = Some(w);
            }
            None => self.show(first),
        }
    }

    fn runs_of<'a>(&'a self, id: &'a str) -> impl DoubleEndedIterator<Item = &'a Run> + 'a {
        self.book
            .iter()
            .flat_map(|b| b.runs.iter())
            .filter(move |r| r.workflow == id)
    }

    fn running(&self, id: &str) -> bool {
        self.runs_of(id).any(|r| r.running())
    }

    /// The latest run that got to this step.
    fn last_step<'a>(&'a self, id: &'a str, node: u32) -> Option<(&'a Run, &'a StepRun)> {
        self.runs_of(id)
            .rev()
            .find_map(|r| r.step(node).map(|s| (r, s)))
    }
}

impl App {
    pub fn open_workflows(&mut self, on: bool) {
        self.flow.open = on;
        if on {
            self.pit_wall = false;
            self.fetch_workflows();
        } else {
            self.save_workflow_now();
        }
    }

    pub fn fetch_workflows(&mut self) {
        if self.flow.fetching || !self.daemon_has_memory() {
            return;
        }
        self.flow.fetching = true;
        self.flow.fetch_from = (self.flow.saves, self.flow.saving > 0);
        self.call(Request::Workflows, |r| {
            Some(Reply::Workflows(r.and_then(|r| match r {
                Response::Workflows(b) => Ok(b),
                _ => Err("the daemon answered something else".into()),
            })))
        });
    }

    pub fn got_workflows(&mut self, r: Result<Book, String>) {
        self.flow.fetching = false;
        self.flow.fetched = Some(Instant::now());
        match r {
            Ok(b) => {
                self.flow.book = Some(b);
                self.flow.sync();
            }
            Err(e) => self.notify(trf!("couldn't load the workflows: {e}", e = e), true),
        }
    }

    /// A run moved on. Says so when it ends, and in the pit wall's feed.
    pub fn workflow_ran(&mut self, run: Run) {
        let name = self
            .flow
            .book
            .as_ref()
            .and_then(|b| b.workflows.iter().find(|w| w.id == run.workflow))
            .map(|w| w.name.clone())
            .unwrap_or_else(|| run.workflow.clone());
        let ended = !run.running();
        let failed = run.failed();
        if let Some(b) = &mut self.flow.book {
            match b.runs.iter_mut().find(|r| r.id == run.id) {
                Some(r) => *r = run,
                None => b.runs.push(run),
            }
        }
        if ended {
            let (text, tone) = if failed {
                (tr("workflow failed").to_string(), crate::app::Tone::Bad)
            } else {
                (tr("workflow finished").to_string(), crate::app::Tone::Good)
            };
            self.push_activity(None, name.clone(), text, tone);
            if failed {
                self.notify(trf!("{name} failed", name = name), true);
            }
        }
    }

    fn save_workflow_now(&mut self) {
        let Some(w) = self.flow.edit.clone().filter(|_| self.flow.dirty()) else {
            return;
        };
        self.flow.saved = Some(w.clone());
        self.flow.changed = None;
        if let Some(b) = &mut self.flow.book {
            match b.workflows.iter_mut().find(|x| x.id == w.id) {
                Some(x) => *x = w.clone(),
                None => b.workflows.push(w.clone()),
            }
        }
        self.send_saved(vec![Request::SaveWorkflow(w)]);
    }

    fn send_saved(&mut self, reqs: Vec<Request>) {
        let saves = reqs.iter().any(|r| matches!(r, Request::SaveWorkflow(_)));
        if saves {
            self.flow.saving += 1;
            self.flow.saves += 1;
        }
        self.call_seq(reqs, move |r| {
            saves
                .then(|| Reply::WorkflowSaved(r.clone().map(|_| ())))
                .or_else(|| failed(r))
        });
    }

    pub(crate) fn workflow_saved(&mut self, r: Result<(), String>) {
        self.flow.saving = self.flow.saving.saturating_sub(1);
        if let Err(e) = r {
            self.notify(e, true);
        }
    }

    /// Saved first, on the same request chain, so the run is of what's on
    /// the canvas.
    pub(crate) fn run_workflow(&mut self, node: u32, only: bool) {
        let Some(id) = self.flow.current().map(str::to_string) else {
            return;
        };
        let mut reqs = vec![];
        if let Some(w) = self.flow.edit.clone().filter(|_| self.flow.dirty()) {
            self.flow.saved = Some(w.clone());
            self.flow.changed = None;
            reqs.push(Request::SaveWorkflow(w));
        }
        reqs.push(Request::RunWorkflow { id, node, only });
        self.send_saved(reqs);
    }

    pub(crate) fn new_workflow(&mut self) {
        let n = self.flow.book.as_ref().map_or(0, |b| b.workflows.len()) + 1;
        let id = format!("wf-{}-{n}", pitwall_core::now_unix());
        let dir = self
            .project
            .clone()
            .filter(|p| !p.is_empty() && std::path::Path::new(p).is_dir())
            .unwrap_or_else(|| "~".into());
        let agent = headless_agents(self).into_iter().next().unwrap_or_else(|| "claude".into());
        let w = Workflow::starter(id, trf!("Workflow {n}", n = n), dir, agent);
        self.save_workflow_now();
        self.flow.show(Some(w.clone()));
        // Unsaved until now, so it goes over at once.
        self.flow.saved = None;
        self.save_workflow_now();
    }
}

fn failed(r: Result<Response, String>) -> Option<Reply> {
    r.err().map(Reply::WorkflowFailed)
}

/// The agents that can run without a window.
fn headless_agents(app: &App) -> Vec<String> {
    let mut v: Vec<String> = app
        .cfg
        .agents
        .iter()
        .filter(|(_, a)| {
            std::path::Path::new(&a.command)
                .file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| matches!(f, "claude" | "codex" | "agy"))
        })
        .map(|(k, _)| k.clone())
        .collect();
    // Claude first: it's the one most people have.
    v.sort_by_key(|k| (k != "claude", k.clone()));
    v
}

fn models_for(agent: &str) -> &'static [&'static str] {
    match agent {
        "claude" => &["opus", "sonnet", "haiku", "fable"],
        _ => &[],
    }
}

/// What a step on the canvas asked for, done once drawing is over.
enum Do {
    Run(u32, bool),
    Stop,
    Remove(u32),
    Link(u32, u32),
    Unlink(Edge),
    Add(Step),
    PickFolder(u32),
    Open(String),
    New,
    Delete,
    Fit,
    Zoom(f32),
}

pub fn draw(ui: &mut Ui, app: &mut App, rect: Rect, acts: &mut Vec<Action>) {
    if app.flow.book.is_none() || app.flow.fetched.is_some_and(|t| t.elapsed() > REFETCH) {
        app.fetch_workflows();
    }
    let mut todo = vec![];
    let head = Rect::from_min_size(rect.min, vec2(rect.width(), BAR_H));
    let foot = Rect::from_min_max(pos2(rect.left(), rect.bottom() - BAR_H), rect.max);
    // The steps are clipped to the canvas, so nothing slides under the bars.
    let canvas = Rect::from_min_max(
        pos2(rect.left(), head.bottom() + 6.0),
        pos2(rect.right(), foot.top() - 6.0),
    );
    header(ui, app, head, &mut todo, acts);
    if !app.daemon_has_memory() {
        empty(ui, canvas, tr("Workflows need the daemon from this version. Quit pitwall and open it again."), None);
        return;
    }
    if app.flow.edit.is_none() {
        let wait = app.flow.book.is_none();
        let say = if wait {
            tr("Loading the workflows…")
        } else {
            tr("A workflow runs agents on a schedule or when you ask, and sends you what they wrote.")
        };
        if empty(ui, canvas, say, (!wait).then(|| tr("New workflow"))) {
            todo.push(Do::New);
        }
    } else {
        let zoom = board(ui, app, canvas, &mut todo);
        footer(ui, foot, zoom, &mut todo);
    }
    for d in todo {
        act(app, d, canvas);
    }
    // Saved once you've stopped for a moment, and not mid-drag.
    let flow = &mut app.flow;
    if flow.edit != flow.seen {
        flow.seen = flow.edit.clone();
        flow.changed = Some(Instant::now());
    }
    let dragging = ui.input(|i| i.pointer.any_down());
    if flow.dirty() && !dragging && flow.changed.is_some_and(|t| t.elapsed() >= SAVE_AFTER) {
        app.save_workflow_now();
    } else if flow.dirty() {
        ui.ctx().request_repaint_after(SAVE_AFTER);
    }
}

fn act(app: &mut App, d: Do, canvas: Rect) {
    match d {
        Do::Run(node, only) => app.run_workflow(node, only),
        Do::Stop => {
            if let Some(id) = app.flow.current().map(str::to_string) {
                app.call(Request::StopWorkflow { id }, failed);
            }
        }
        Do::New => app.new_workflow(),
        Do::Open(id) => {
            app.save_workflow_now();
            let w = app
                .flow
                .book
                .as_ref()
                .and_then(|b| b.workflows.iter().find(|w| w.id == id))
                .cloned();
            app.flow.show(w);
        }
        Do::Delete => {
            let Some(id) = app.flow.current().map(str::to_string) else {
                return;
            };
            if let Some(b) = &mut app.flow.book {
                b.workflows.retain(|w| w.id != id);
                b.runs.retain(|r| r.workflow != id);
            }
            app.flow.show(None);
            app.flow.sync();
            app.call(Request::DeleteWorkflow { id }, failed);
        }
        Do::Fit => fit(&mut app.flow, canvas),
        Do::Zoom(by) => {
            let Some(id) = app.flow.current().map(str::to_string) else {
                return;
            };
            let (pan, zoom) = app.flow.views.get(&id).copied().unwrap_or((Vec2::ZERO, 1.0));
            let z = (zoom * by).clamp(0.3, 2.0);
            // Around the middle of the canvas.
            let mid = canvas.size() / 2.0;
            let world = (mid - pan) / zoom;
            app.flow.views.insert(id, (mid - world * z, z));
        }
        Do::PickFolder(node) => {
            let typed = match app.flow.edit.as_ref().and_then(|w| w.node(node)).map(|n| &n.step) {
                Some(Step::Agent(a)) => a.dir.clone(),
                _ => return,
            };
            if let Some(p) = super::pick_folder(&typed) {
                if let Some(Step::Agent(a)) = app
                    .flow
                    .edit
                    .as_mut()
                    .and_then(|w| w.node_mut(node))
                    .map(|n| &mut n.step)
                {
                    a.dir = p.display().to_string();
                }
            }
        }
        d => {
            let Some(w) = app.flow.edit.as_mut() else { return };
            match d {
                Do::Remove(n) => {
                    w.remove(n);
                    app.flow.selected = None;
                }
                Do::Link(a, b) => match w.link_problem(a, b) {
                    None => w.edges.push(Edge { from: a, to: b }),
                    Some(why) => app.notify(tr(why), true),
                },
                Do::Unlink(e) => w.edges.retain(|x| *x != e),
                Do::Add(step) => {
                    let id = w.next_id();
                    let (pan, zoom) = app.flow.views.get(&w.id).copied().unwrap_or((Vec2::ZERO, 1.0));
                    // In the middle of what's on screen, nudged so a second
                    // one doesn't land on the first.
                    let mid = (canvas.size() / 2.0 - pan) / zoom;
                    let nudge = (w.nodes.len() % 5) as f32 * 24.0;
                    w.nodes.push(Node {
                        id,
                        x: mid.x - NODE_W / 2.0 + nudge,
                        y: mid.y - 80.0 + nudge,
                        step,
                    });
                    app.flow.selected = Some(id);
                }
                _ => {}
            }
        }
    }
}

/// Everything on the canvas in view, no bigger than life size.
fn fit(flow: &mut FlowUi, canvas: Rect) {
    let Some(w) = &flow.edit else { return };
    let mut bb = Rect::NOTHING;
    for n in &w.nodes {
        let size = flow.sizes.get(&n.id).copied().unwrap_or(vec2(NODE_W, 200.0));
        bb = bb.union(Rect::from_min_size(pos2(n.x, n.y), size));
    }
    if !bb.is_positive() {
        flow.views.insert(w.id.clone(), (Vec2::ZERO, 1.0));
        return;
    }
    let bb = bb.expand(PORT_OUT + 40.0);
    let zoom = (canvas.width() / bb.width())
        .min(canvas.height() / bb.height())
        .clamp(0.3, 1.0);
    let pan = canvas.size() / 2.0 - bb.center().to_vec2() * zoom;
    flow.views.insert(w.id.clone(), (pan, zoom));
}

fn empty(ui: &mut Ui, r: Rect, say: &str, button: Option<&str>) -> bool {
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("flow-empty")
            .max_rect(r)
            .layout(Layout::top_down(Align::Center)),
    );
    c.add_space((r.height() / 2.0 - 60.0).max(20.0));
    c.label(RichText::new("⟿").size(34.0).color(FAINT));
    c.add_space(6.0);
    c.add(egui::Label::new(RichText::new(say).color(MUTED)).wrap());
    c.add_space(10.0);
    button.is_some_and(|b| c.button(b).clicked())
}

fn header(ui: &mut Ui, app: &mut App, r: Rect, todo: &mut Vec<Do>, acts: &mut Vec<Action>) {
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("flow-head")
            .max_rect(r)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let ui = &mut c;
    ui.label(RichText::new(tr("WORKFLOWS")).strong().size(15.0).color(TEXT));
    ui.add_space(6.0);
    let list: Vec<(String, String, bool)> = app
        .flow
        .book
        .iter()
        .flat_map(|b| b.workflows.iter())
        .map(|w| (w.id.clone(), w.name.clone(), w.paused))
        .collect();
    let cur = app.flow.current().map(str::to_string);
    let picked = app.flow.edit.as_ref().map(|w| w.name.clone());
    let label = match &picked {
        Some(name) => format!("▦ {name}  ⌄"),
        None => trf!("▦ All workflows {n}  ⌄", n = list.len()),
    };
    ui.menu_button(label, |ui| {
        for (id, name, paused) in &list {
            let mut text = RichText::new(name);
            if *paused {
                text = text.color(MUTED);
            }
            if ui.selectable_label(cur.as_deref() == Some(id), text).clicked() {
                todo.push(Do::Open(id.clone()));
                ui.close();
            }
        }
        if !list.is_empty() {
            ui.separator();
        }
        if ui.button(tr("+ New workflow")).clicked() {
            todo.push(Do::New);
            ui.close();
        }
    });
    let running = cur.as_deref().is_some_and(|id| app.flow.running(id));
    if let Some(w) = app.flow.edit.as_mut() {
        // Renamed in place: the name is the button until you click it.
        match &mut app.flow.renaming {
            Some(text) => {
                let r = ui.add(TextEdit::singleline(text).desired_width(200.0));
                r.request_focus();
                let enter = ui.input(|i| i.key_pressed(Key::Enter));
                if r.lost_focus() || enter {
                    if !text.trim().is_empty() {
                        w.name = text.trim().to_string();
                    }
                    app.flow.renaming = None;
                }
            }
            None => {
                if ui
                    .small_button("✎")
                    .on_hover_text(tr("Rename the workflow"))
                    .clicked()
                {
                    app.flow.renaming = Some(w.name.clone());
                }
            }
        }
        let schedules = w.triggers().any(|(_, t)| matches!(t, Trigger::Schedule(_)));
        if schedules {
            let (text, tip) = if w.paused {
                (tr("▶ Resume schedule"), tr("Its schedules fire again"))
            } else {
                (tr("❚❚ Pause schedule"), tr("Its schedules stop firing; Run now still works"))
            };
            if ui.small_button(text).on_hover_text(tip).clicked() {
                w.paused = !w.paused;
            }
        }
        if running {
            chip(ui, tr("running"), GREEN);
            if ui.small_button(tr("■ Stop")).clicked() {
                todo.push(Do::Stop);
            }
        }
    }
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        if ui
            .button(tr("Back to the cards"))
            .on_hover_text(crate::keys::hint("workflows"))
            .clicked()
        {
            acts.push(Action::Workflows(false));
        }
        if app.flow.edit.is_some() {
            ui.menu_button("…", |ui| {
                if ui.button(tr("Delete this workflow")).clicked() {
                    todo.push(Do::Delete);
                    ui.close();
                }
            });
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

/// "in 3h 12m", from a time to come.
fn until(at: i64) -> String {
    let s = (at - pitwall_core::now_unix()).max(0);
    let (d, h, m) = (s / 86400, s % 86400 / 3600, s % 3600 / 60);
    if d > 0 {
        trf!("in {d}d {h}h", d = d, h = h)
    } else if h > 0 {
        trf!("in {h}h {m}m", h = h, m = m)
    } else {
        trf!("in {m}m", m = m.max(1))
    }
}

/// "2m ago", from a time gone.
fn ago(at: i64) -> String {
    let s = (pitwall_core::now_unix() - at).max(0);
    if s < 60 {
        tr("just now").to_string()
    } else if s < 3600 {
        trf!("{m}m ago", m = s / 60)
    } else if s < 86400 {
        trf!("{h}h ago", h = s / 3600)
    } else {
        trf!("{d}d ago", d = s / 86400)
    }
}

fn board(ui: &mut Ui, app: &mut App, canvas: Rect, todo: &mut Vec<Do>) -> f32 {
    let id = app.flow.current().unwrap_or_default().to_string();
    if !app.flow.views.contains_key(&id) || app.flow.refit {
        // Heights aren't known until the steps are drawn once; fit again then.
        app.flow.refit = !app.flow.views.contains_key(&id);
        fit(&mut app.flow, canvas);
        ui.ctx().request_repaint();
    }
    let (pan, zoom) = app.flow.views.get(&id).copied().unwrap_or((Vec2::ZERO, 1.0));
    let to_screen = TSTransform::new(canvas.min.to_vec2() + pan, zoom);

    let bg = ui.interact(canvas, ui.scope_id().with("flow-canvas"), Sense::click_and_drag());
    let painter = ui.painter_at(canvas);
    painter.rect_filled(canvas, CornerRadius::same(10), theme::c::SIDEBAR);
    grid(&painter, canvas, pan, zoom);

    // Read before the steps are drawn: drawing them can't change it.
    let projects = app.project_roots();
    let agents = headless_agents(app);
    let mut w = app.flow.edit.take().expect("board is only drawn with a workflow");
    let running = app.flow.running(&w.id);
    let status: HashMap<u32, (Run, StepRun)> = w
        .nodes
        .iter()
        .filter_map(|n| {
            app.flow
                .last_step(&w.id, n.id)
                .map(|(r, s)| (n.id, (r.clone(), s.clone())))
        })
        .collect();
    let next: HashMap<u32, i64> = app
        .flow
        .book
        .iter()
        .flat_map(|b| b.next.iter())
        .filter(|n| n.workflow == w.id && !w.paused)
        .map(|n| (n.node, n.at))
        .collect();

    let ports = |sizes: &HashMap<u32, Vec2>, n: &Node| {
        let size = sizes.get(&n.id).copied().unwrap_or(vec2(NODE_W, 160.0));
        let y = n.y + HEAD_H + (size.y - HEAD_H) / 2.0;
        (
            to_screen * pos2(n.x - PORT_OUT, y),
            to_screen * pos2(n.x + NODE_W + PORT_OUT, y),
        )
    };

    // Lines, under everything else.
    let pointer = ui.input(|i| i.pointer.hover_pos());
    let over_canvas = pointer.is_some_and(|p| canvas.contains(p))
        && pointer.and_then(|p| ui.ctx().layer_id_at(p)) == Some(ui.layer_id());
    for e in w.edges.clone() {
        let (Some(a), Some(b)) = (w.node(e.from), w.node(e.to)) else { continue };
        let from = ports(&app.flow.sizes, a).1;
        let to = ports(&app.flow.sizes, b).0;
        let live = status
            .get(&e.to)
            .is_some_and(|(r, s)| r.running() && s.state == StepState::Running);
        let pts = curve(from, to, zoom).flatten(Some(0.5));
        let near = over_canvas
            && pointer.is_some_and(|p| pts.windows(2).any(|s| seg_dist(p, s[0], s[1]) < 7.0));
        let color = if live {
            GREEN
        } else if near {
            TEXT
        } else {
            MUTED.gamma_multiply(0.8)
        };
        painter.extend(egui::Shape::dashed_line(
            &pts,
            Stroke::new(1.6 * zoom.max(0.6), color),
            6.0 * zoom,
            5.0 * zoom,
        ));
        if near {
            let mid = pts[pts.len() / 2];
            let r = Rect::from_center_size(mid, Vec2::splat(18.0));
            let x = ui.interact(r, ui.scope_id().with(("unlink", e.from, e.to)), Sense::click());
            painter.circle_filled(mid, 9.0, if x.hovered() { RED } else { theme::c::CARD_HOVER });
            painter.text(mid, Align2::CENTER_CENTER, "×", FontId::proportional(13.0), TEXT);
            if x.on_hover_text(tr("Take this line out")).clicked() {
                todo.push(Do::Unlink(e));
            }
        }
    }

    // Ports, and dragging a new line out of one.
    let mut drop_on = None;
    for n in &w.nodes {
        let (inp, out) = ports(&app.flow.sizes, n);
        let r = (PORT_R * zoom).max(5.0);
        if !matches!(n.step, Step::Trigger(_)) {
            let hot = app.flow.linking.is_some_and(|f| f != n.id)
                && pointer.is_some_and(|p| p.distance(inp) < r * 2.5);
            port(&painter, inp, r, hot);
            if hot {
                drop_on = Some(n.id);
            }
        }
        if !matches!(n.step, Step::Output(_)) {
            let resp = ui
                .interact(
                    Rect::from_center_size(out, Vec2::splat(r * 2.6)),
                    ui.scope_id().with(("out-port", n.id)),
                    Sense::drag(),
                )
                .on_hover_cursor(egui::CursorIcon::Crosshair)
                .on_hover_text(tr("Drag to the next step"));
            port(&painter, out, r, resp.hovered() || app.flow.linking == Some(n.id));
            if resp.drag_started() {
                app.flow.linking = Some(n.id);
            }
        }
    }
    if let Some(from) = app.flow.linking {
        let start = w.node(from).map(|n| ports(&app.flow.sizes, n).1);
        if let (Some(start), Some(p)) = (start, pointer) {
            painter.add(curve(start, p, zoom));
            // Dropped on a step rather than its port still joins them.
            if drop_on.is_none() {
                drop_on = w
                    .nodes
                    .iter()
                    .find(|n| {
                        let size = app.flow.sizes.get(&n.id).copied().unwrap_or_default();
                        (to_screen * Rect::from_min_size(pos2(n.x, n.y), size)).contains(p)
                    })
                    .map(|n| n.id)
                    .filter(|&n| n != from);
            }
        }
        if ui.input(|i| i.pointer.any_released()) {
            if let Some(to) = drop_on {
                todo.push(Do::Link(from, to));
            }
            app.flow.linking = None;
        }
    }

    // The steps, each on its own transformed layer above the canvas.
    let parent = ui.layer_id();
    let clip = to_screen.inverse() * canvas;
    let wf_name = w.name.clone();
    let mut layers = vec![parent];
    for n in w.nodes.iter_mut() {
        let area = egui::Area::new(Id::unique(("flow-node", &id, n.id)))
            .order(egui::Order::Background)
            .current_pos(pos2(n.x, n.y))
            .movable(false)
            .constrain(false)
            .show(ui.ctx(), |ui| {
                ui.set_clip_rect(clip);
                ui.set_width(NODE_W);
                let st = status.get(&n.id);
                let ctx = StepCtx {
                    wf_name: &wf_name,
                    projects: &projects,
                    agents: &agents,
                    running,
                    status: st,
                    next: next.get(&n.id).copied(),
                    selected: app.flow.selected == Some(n.id),
                    expanded: app.flow.expanded.contains(&n.id),
                };
                step(ui, n, &ctx, todo, &mut app.flow)
            });
        let layer = area.response.layer_id;
        ui.ctx().set_transform_layer(layer, to_screen);
        ui.ctx().set_sublayer(parent, layer);
        layers.push(layer);
        app.flow.sizes.insert(n.id, area.response.rect.size());
    }

    // Pan with the trackpad or by dragging the background; pinch or ⌘
    // scroll to zoom. A scroll a step's output used up isn't panned with.
    let (mut pan, mut zoom2) = (pan, zoom);
    let mine = pointer.is_some_and(|p| canvas.contains(p))
        && pointer
            .and_then(|p| ui.ctx().layer_id_at(p))
            .is_some_and(|l| layers.contains(&l));
    if bg.dragged() && app.flow.linking.is_none() {
        pan += bg.drag_delta();
    }
    if mine {
        let (scroll, pinch) = ui.input(|i| (i.smooth_scroll_delta, i.zoom_delta()));
        if pinch != 1.0 {
            if let Some(p) = pointer {
                let local = p - canvas.min;
                let world = (local - pan) / zoom2;
                zoom2 = (zoom2 * pinch).clamp(0.3, 2.0);
                pan = local - world * zoom2;
            }
        } else {
            pan += scroll;
        }
    }
    if bg.clicked() {
        app.flow.selected = None;
        ui.memory_mut(|m| m.stop_text_input());
    }
    if bg.double_clicked() {
        todo.push(Do::Fit);
    }
    app.flow.views.insert(id.clone(), (pan, zoom2));
    // Backspace takes out the step you picked, unless you're typing.
    if let Some(sel) = app.flow.selected {
        let typing = ui.memory(|m| m.focused().is_some());
        if !typing && ui.input(|i| i.key_pressed(Key::Delete) || i.key_pressed(Key::Backspace)) {
            todo.push(Do::Remove(sel));
        }
    }
    app.flow.edit = Some(w);
    zoom2
}

fn port(p: &egui::Painter, at: Pos2, r: f32, hot: bool) {
    p.circle_filled(at, r, if hot { ACCENT.gamma_multiply(0.5) } else { theme::c::CARD_HOVER });
    p.circle_stroke(at, r, Stroke::new(1.5, if hot { ACCENT } else { ACCENT.gamma_multiply(0.55) }));
}

fn curve(a: Pos2, b: Pos2, zoom: f32) -> CubicBezierShape {
    let bend = ((b.x - a.x).abs() / 2.0).max(60.0 * zoom);
    CubicBezierShape::from_points_stroke(
        [a, pos2(a.x + bend, a.y), pos2(b.x - bend, b.y), b],
        false,
        Color32::TRANSPARENT,
        Stroke::new(1.6, ACCENT.gamma_multiply(0.8)),
    )
}

fn seg_dist(p: Pos2, a: Pos2, b: Pos2) -> f32 {
    let ab = b - a;
    let t = ((p - a).dot(ab) / ab.length_sq().max(1e-3)).clamp(0.0, 1.0);
    p.distance(a + ab * t)
}

fn grid(p: &egui::Painter, r: Rect, pan: Vec2, zoom: f32) {
    // Sparser when zoomed out, so there aren't thousands of dots.
    let mut step = 24.0 * zoom;
    while step < 14.0 {
        step *= 2.0;
    }
    let origin = r.min + pan;
    let x0 = origin.x + ((r.left() - origin.x) / step).ceil() * step;
    let y0 = origin.y + ((r.top() - origin.y) / step).ceil() * step;
    let dot = FAINT.gamma_multiply(0.35);
    let mut y = y0;
    while y < r.bottom() {
        let mut x = x0;
        while x < r.right() {
            p.circle_filled(pos2(x, y), 0.9, dot);
            x += step;
        }
        y += step;
    }
}

fn footer(ui: &mut Ui, bar: Rect, zoom: f32, todo: &mut Vec<Do>) {
    let mut c = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("flow-foot")
            .max_rect(bar)
            .layout(Layout::left_to_right(Align::Center)),
    );
    let ui = &mut c;
    if ui.small_button("−").on_hover_text(tr("Zoom out")).clicked() {
        todo.push(Do::Zoom(1.0 / 1.25));
    }
    ui.label(RichText::new(format!("{:.0}%", zoom * 100.0)).size(12.0).color(MUTED));
    if ui.small_button("+").on_hover_text(tr("Zoom in")).clicked() {
        todo.push(Do::Zoom(1.25));
    }
    if ui
        .small_button("⛶")
        .on_hover_text(tr("Fit everything in view (or double-click the canvas)"))
        .clicked()
    {
        todo.push(Do::Fit);
    }
    ui.add_space(10.0);
    ui.label(
        RichText::new(tr("Drag a step by its label, and from a ● to the next step to join them."))
            .size(12.0)
            .color(FAINT),
    );
    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
        ui.menu_button(RichText::new(tr("+ Add step")).strong(), |ui| {
            let add: [(&str, Step); 5] = [
                (
                    tr("⏰ Schedule"),
                    Step::Trigger(Trigger::Schedule(Schedule {
                        freq: Freq::Daily,
                        days: EVERY_DAY,
                        hour: 9,
                        minute: 0,
                    })),
                ),
                (tr("▷ Run by hand"), Step::Trigger(Trigger::Manual)),
                (tr("✦ Agent"), Step::Agent(AgentStep::default())),
                (
                    tr("🔔 Notification"),
                    Step::Output(Output::Notify {
                        title: String::new(),
                        body: String::new(),
                    }),
                ),
                (
                    tr("📄 Write to a file"),
                    Step::Output(Output::File {
                        path: String::new(),
                        append: true,
                    }),
                ),
            ];
            for (label, s) in add {
                if ui.button(label).clicked() {
                    todo.push(Do::Add(s));
                    ui.close();
                }
            }
        });
    });
}

struct StepCtx<'a> {
    wf_name: &'a str,
    projects: &'a [String],
    agents: &'a [String],
    running: bool,
    status: Option<&'a (Run, StepRun)>,
    next: Option<i64>,
    selected: bool,
    expanded: bool,
}

fn step(ui: &mut Ui, n: &mut Node, c: &StepCtx, todo: &mut Vec<Do>, flow: &mut FlowUi) {
    let (icon, title) = match &n.step {
        Step::Trigger(_) => ("⚡", tr("Trigger")),
        Step::Agent(_) => ("✦", tr("Agent")),
        Step::Output(_) => ("➤", tr("Output")),
    };
    // The label over the card is the handle you move it by.
    let (head, drag) = ui.allocate_exact_size(vec2(NODE_W, HEAD_H), Sense::click_and_drag());
    ui.painter().text(
        pos2(head.left() + 4.0, head.center().y),
        Align2::LEFT_CENTER,
        format!("{icon}  {title}"),
        FontId::proportional(13.0),
        if c.selected { TEXT } else { MUTED },
    );
    if let Some((run, s)) = c.status {
        let (text, color) = state_text(run, s);
        ui.painter().text(
            pos2(head.right() - 4.0, head.center().y),
            Align2::RIGHT_CENTER,
            text,
            FontId::proportional(12.0),
            color,
        );
    }
    let drag = drag.on_hover_cursor(egui::CursorIcon::Grab);
    if drag.dragged() {
        let d = drag.drag_delta();
        n.x += d.x;
        n.y += d.y;
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    if drag.clicked() || drag.drag_started() {
        flow.selected = Some(n.id);
    }
    let id = n.id;
    drag.context_menu(|ui| {
        if ui.button(tr("Run this step")).clicked() {
            todo.push(Do::Run(id, true));
            ui.close();
        }
        if ui.button(tr("Delete step")).clicked() {
            todo.push(Do::Remove(id));
            ui.close();
        }
    });

    let border = if c.selected {
        ACCENT.gamma_multiply(0.7)
    } else {
        theme::c::BORDER
    };
    Frame::new()
        .fill(theme::c::CARD)
        .stroke(Stroke::new(1.0, border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.set_width(NODE_W - 20.0);
            ui.spacing_mut().item_spacing.y = 8.0;
            match &mut n.step {
                Step::Trigger(t) => trigger(ui, id, t, c, todo),
                Step::Agent(a) => agent(ui, id, a, c, todo),
                Step::Output(o) => output(ui, id, o, c, todo),
            }
            if let Some((_, s)) = c.status {
                result(ui, id, s, c.expanded, flow);
            }
        });
}

fn state_text(run: &Run, s: &StepRun) -> (String, Color32) {
    match s.state {
        StepState::Waiting => (tr("waiting").to_string(), MUTED),
        StepState::Running => {
            let secs = (pitwall_core::now_unix() - s.started).max(0);
            (trf!("● running {s}s", s = secs), GREEN)
        }
        StepState::Done => (format!("✓ {}", ago(s.finished.max(run.started))), GREEN.gamma_multiply(0.8)),
        StepState::Failed => (format!("✗ {}", ago(s.finished.max(run.started))), RED),
        StepState::Skipped => (tr("skipped").to_string(), FAINT),
    }
}

fn run_button(ui: &mut Ui, text: &str, enabled: bool) -> bool {
    let b = egui::Button::new(RichText::new(text).size(14.0).strong().color(theme::c::BG))
        .fill(TEXT)
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(ui.available_width(), 32.0));
    ui.add_enabled(enabled, b).clicked()
}

fn trigger(ui: &mut Ui, id: u32, t: &mut Trigger, c: &StepCtx, todo: &mut Vec<Do>) {
    let is_schedule = matches!(t, Trigger::Schedule(_));
    let label = if is_schedule { tr("⏰ Schedule") } else { tr("▷ Run by hand") };
    egui::ComboBox::from_id_salt(("trigger-kind", id))
        .selected_text(RichText::new(label).strong())
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            if ui.selectable_label(is_schedule, tr("⏰ Schedule")).clicked() && !is_schedule {
                *t = Trigger::Schedule(Schedule {
                    freq: Freq::Daily,
                    days: EVERY_DAY,
                    hour: 9,
                    minute: 0,
                });
            }
            if ui.selectable_label(!is_schedule, tr("▷ Run by hand")).clicked() {
                *t = Trigger::Manual;
            }
        });
    match t {
        Trigger::Schedule(s) => {
            ui.horizontal(|ui| {
                egui::ComboBox::from_id_salt(("freq", id))
                    .selected_text(if s.freq == Freq::Daily { tr("Daily") } else { tr("Hourly") })
                    .width(70.0)
                    .show_ui(ui, |ui| {
                        ui.selectable_value(&mut s.freq, Freq::Daily, tr("Daily"));
                        ui.selectable_value(&mut s.freq, Freq::Hourly, tr("Hourly"));
                    });
                ui.label(RichText::new(tr("on")).color(MUTED));
                egui::ComboBox::from_id_salt(("days", id))
                    .selected_text(days_text(s.days))
                    .width(100.0)
                    .show_ui(ui, |ui| {
                        for (mask, text) in [
                            (EVERY_DAY, tr("Every day")),
                            (WEEKDAYS, tr("Weekdays")),
                            (WEEKENDS, tr("Weekends")),
                        ] {
                            ui.selectable_value(&mut s.days, mask, text);
                        }
                        ui.separator();
                        for (i, d) in DAY_NAMES.iter().enumerate() {
                            ui.selectable_value(&mut s.days, 1 << i, tr(d));
                        }
                    });
                ui.label(RichText::new(tr("at")).color(MUTED));
                let two = |v: f64, _| format!("{:02}", v as i64);
                if s.freq == Freq::Daily {
                    ui.add(egui::DragValue::new(&mut s.hour).range(0..=23).custom_formatter(two));
                    ui.label(":");
                } else {
                    ui.label(RichText::new(":").color(MUTED));
                }
                ui.add(egui::DragValue::new(&mut s.minute).range(0..=59).custom_formatter(two));
            });
            if let Some(at) = c.next {
                ui.label(
                    RichText::new(trf!("next run {when}", when = until(at)))
                        .size(12.0)
                        .color(FAINT),
                );
            }
        }
        Trigger::Manual => {
            ui.label(
                RichText::new(tr("Runs when you press Run now."))
                    .size(12.0)
                    .color(FAINT),
            );
        }
    }
    if c.running {
        if run_button(ui, tr("■ Stop"), true) {
            todo.push(Do::Stop);
        }
    } else if run_button(ui, tr("Run now ▷"), true) {
        todo.push(Do::Run(id, false));
    }
}

const DAY_NAMES: [&str; 7] = [
    "Mondays",
    "Tuesdays",
    "Wednesdays",
    "Thursdays",
    "Fridays",
    "Saturdays",
    "Sundays",
];

fn days_text(mask: u8) -> String {
    match mask {
        EVERY_DAY => tr("Every day").to_string(),
        WEEKDAYS => tr("Weekdays").to_string(),
        WEEKENDS => tr("Weekends").to_string(),
        m if m.count_ones() == 1 => tr(DAY_NAMES[m.trailing_zeros() as usize]).to_string(),
        _ => tr("Some days").to_string(),
    }
}

fn agent(ui: &mut Ui, id: u32, a: &mut AgentStep, c: &StepCtx, todo: &mut Vec<Do>) {
    let r = ui.add(
        TextEdit::multiline(&mut a.prompt)
            .hint_text(tr("What should the agent do? {input} stands for what the step before it wrote; without it, that goes at the end."))
            .desired_rows(4)
            .desired_width(f32::INFINITY),
    );
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(tr("Reads files and the web; changes nothing."))
                .size(11.5)
                .color(FAINT),
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .small_button("{ }")
                .on_hover_text(tr("Put in {input}: what the step before it wrote"))
                .clicked()
            {
                if !a.prompt.is_empty() && !a.prompt.ends_with(char::is_whitespace) {
                    a.prompt.push(' ');
                }
                a.prompt.push_str("{input}");
                r.request_focus();
            }
        });
    });
    ui.horizontal(|ui| {
        let folder = if a.dir.trim().is_empty() || a.dir.trim() == "~" {
            tr("home folder").to_string()
        } else {
            short_dir(&a.dir)
        };
        egui::ComboBox::from_id_salt(("dir", id))
            .selected_text(format!("▤ {folder}"))
            .width(130.0)
            .show_ui(ui, |ui| {
                for p in c.projects {
                    ui.selectable_value(&mut a.dir, p.clone(), short_dir(p))
                        .on_hover_text(p);
                }
                ui.selectable_value(&mut a.dir, "~".into(), tr("home folder"));
                ui.separator();
                if ui.button(tr("Choose a folder…")).clicked() {
                    todo.push(Do::PickFolder(id));
                }
            })
            .response
            .on_hover_text(trf!("Runs in {dir}", dir = a.dir));
        let name = if a.agent.is_empty() { "claude".to_string() } else { a.agent.clone() };
        egui::ComboBox::from_id_salt(("agent", id))
            .selected_text(name.clone())
            .width(70.0)
            .show_ui(ui, |ui| {
                for ag in c.agents {
                    ui.selectable_value(&mut a.agent, ag.clone(), ag);
                }
            });
        let model = if a.model.trim().is_empty() {
            tr("default model").to_string()
        } else {
            a.model.clone()
        };
        egui::ComboBox::from_id_salt(("model", id))
            .selected_text(model)
            .width(ui.available_width() - 8.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(&mut a.model, String::new(), tr("default model"));
                for m in models_for(&name) {
                    ui.selectable_value(&mut a.model, m.to_string(), *m);
                }
                ui.separator();
                ui.add(
                    TextEdit::singleline(&mut a.model)
                        .hint_text(tr("or type a model"))
                        .desired_width(150.0),
                );
            });
    });
    let busy = c.status.is_some_and(|(r, s)| r.running() && s.state == StepState::Running);
    if run_button(ui, tr("Run step ▷"), !c.running && !busy) {
        todo.push(Do::Run(id, true));
    }
}

fn short_dir(p: &str) -> String {
    std::path::Path::new(p)
        .file_name()
        .map(|f| f.to_string_lossy().to_string())
        .unwrap_or_else(|| p.to_string())
}

fn output(ui: &mut Ui, id: u32, o: &mut Output, c: &StepCtx, todo: &mut Vec<Do>) {
    let notify = matches!(o, Output::Notify { .. });
    egui::ComboBox::from_id_salt(("out-kind", id))
        .selected_text(
            RichText::new(if notify { tr("🔔 Notification") } else { tr("📄 Write to a file") }).strong(),
        )
        .width(ui.available_width())
        .show_ui(ui, |ui| {
            if ui.selectable_label(notify, tr("🔔 Notification")).clicked() && !notify {
                *o = Output::Notify {
                    title: String::new(),
                    body: String::new(),
                };
            }
            if ui.selectable_label(!notify, tr("📄 Write to a file")).clicked() && notify {
                *o = Output::File {
                    path: String::new(),
                    append: true,
                };
            }
        });
    let field = |ui: &mut Ui, label: &str, text: &mut String, hint: &str| {
        ui.horizontal(|ui| {
            ui.add_sized(
                vec2(50.0, 20.0),
                egui::Label::new(RichText::new(label).color(MUTED)),
            );
            ui.add(TextEdit::singleline(text).hint_text(hint).desired_width(f32::INFINITY));
        });
    };
    match o {
        Output::Notify { title, body } => {
            field(ui, tr("Title"), title, c.wf_name);
            ui.add(
                TextEdit::multiline(body)
                    .hint_text(tr("Sends the input when empty"))
                    .desired_rows(2)
                    .desired_width(f32::INFINITY),
            );
        }
        Output::File { path, append } => {
            field(ui, tr("File"), path, "~/notes/brief.md");
            ui.horizontal(|ui| {
                ui.radio_value(append, true, tr("Add to the end, dated"));
                ui.radio_value(append, false, tr("Replace it"));
            });
        }
    }
    if run_button(ui, tr("Run ▷"), !c.running) {
        todo.push(Do::Run(id, true));
    }
}

/// What the step wrote last time, or why it failed.
fn result(ui: &mut Ui, id: u32, s: &StepRun, expanded: bool, flow: &mut FlowUi) {
    let text = s.output.trim();
    if text.is_empty() || !matches!(s.state, StepState::Done | StepState::Failed) {
        return;
    }
    let failed = s.state == StepState::Failed;
    ui.separator();
    ui.horizontal(|ui| {
        let label = if failed { tr("Why it failed") } else { tr("What it wrote") };
        let arrow = if expanded { "▾" } else { "▸" };
        if ui
            .add(egui::Label::new(RichText::new(format!("{arrow} {label}")).size(12.0).color(MUTED)).sense(Sense::click()))
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .clicked()
        {
            if expanded {
                flow.expanded.remove(&id);
            } else {
                flow.expanded.insert(id);
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.small_button(tr("Copy")).clicked() {
                ui.ctx().copy_text(text.to_string());
            }
        });
    });
    let color = if failed { RED } else { TEXT };
    if expanded {
        ScrollArea::vertical()
            .id_salt(("flow-out", id))
            .max_height(260.0)
            .show(ui, |ui| {
                ui.add(egui::Label::new(RichText::new(text).size(12.5).color(color)).selectable(true).wrap());
            });
    } else {
        let first: String = text.lines().take(3).collect::<Vec<_>>().join("\n");
        let more = text.lines().count() > 3;
        ui.add(
            egui::Label::new(RichText::new(if more { format!("{first}\n…") } else { first }).size(12.5).color(color))
                .wrap(),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_counts_as_near_only_close_to_it() {
        let (a, b) = (pos2(0.0, 0.0), pos2(100.0, 0.0));
        assert!(seg_dist(pos2(50.0, 3.0), a, b) < 7.0);
        assert!(seg_dist(pos2(50.0, 30.0), a, b) > 7.0);
        // Past the end, measured to the end.
        assert!((seg_dist(pos2(110.0, 0.0), a, b) - 10.0).abs() < 1e-3);
    }

    #[test]
    fn days_read_as_words() {
        assert_eq!(days_text(EVERY_DAY), "Every day");
        assert_eq!(days_text(WEEKDAYS), "Weekdays");
        assert_eq!(days_text(1 << 2), "Wednesdays");
        assert_eq!(days_text(0b101), "Some days");
    }
}
