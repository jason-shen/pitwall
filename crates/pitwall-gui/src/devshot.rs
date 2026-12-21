//! Debug builds only: `PITWALL_SHOT=/tmp/shot` steps through the screens listed in
//! `PITWALL_SHOT_STEPS` (empty, terminal, changes, files, memory, messages, open:<id>, reviewask:<id>, askbranch:<dir>, file:<path>, bar[:query], settings, newagent, approval, toast, join:<pane>:<tab>, separate:<pane>, connect:<hosts>, fleet:<hosts>:<command>, addremote:<addr>[:<name>], saveremote, group:<name>, move:<remote>:<group>, remove:<remote>, projects, remotes, keystab, tillertab, tillerform, tillerlocal:<helper>, tilleropen:<session>, tillerview:<view>[:<arg>], screen:<host>, screendemo, screenoff, screenfill, screenpoint:<x>:<y>, screensize:WxH, screenclose, scheme:<name>, termfile:<path>, closefile, welcome, tour:<n>, lang:<code>, keypw:<pw>, addkey:<name>:<service>:<secret>, reveal:<pw>, startreview, auto, drop:<path>, split, select, size:WxH, pitwall, explain, wait:<secs>, workflows, newflow, flowprompt:<text>, flowmodel:<model>, flowfit, flowrun, fakerun), saves a BMP of the
//! window after each, then quits. Steps starting `screen` shoot the newest
//! screen viewer's window instead. Lets UI changes be checked without screen
//! recording permission.

use std::time::{Duration, Instant};

use crate::app::{App, Child};

pub struct DevShot {
    prefix: String,
    steps: Vec<String>,
    next: usize,
    at: Instant,
    /// A key to feed in with the next frame's input, with ⌘ (and ⇧ if true).
    pub key: Option<(egui::Key, bool)>,
    /// Text to type in with the next frame's input, then Enter.
    pub typed: Option<String>,
    /// A file to drop on the window with the next frame's input.
    pub dropped: Option<std::path::PathBuf>,
    /// Set by the screenshot callback once the file is written.
    waiting: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// Whether a terminal was started for the steps to work in.
    primed: bool,
    /// The pit wall's made-up fleet is showing. The real diffstats poll
    /// would wipe its numbers, so they go back in every frame.
    fleet: bool,
}

impl DevShot {
    pub fn from_env() -> Option<DevShot> {
        let prefix = std::env::var("PITWALL_SHOT").ok()?;
        let steps = std::env::var("PITWALL_SHOT_STEPS")
            .unwrap_or_else(|_| "terminal,changes,files,file:README.md,bar,settings,split".into())
            .split(',')
            .map(str::to_string)
            .collect();
        Some(DevShot {
            prefix,
            steps,
            next: 0,
            at: Instant::now() + Duration::from_secs(4),
            waiting: None,
            primed: false,
            fleet: false,
            key: None,
            typed: None,
            dropped: None,
        })
    }

    pub fn tick(&mut self, ctx: &egui::Context, app: &mut App) {
        ctx.request_repaint_after(Duration::from_millis(100));
        if self.fleet {
            fake_stats(app);
        }
        if let Some(done) = &self.waiting {
            if !done.load(std::sync::atomic::Ordering::Relaxed) {
                return;
            }
            self.waiting = None;
            self.at = Instant::now() + Duration::from_millis(1500);
        }
        if Instant::now() < self.at || app.client.is_none() {
            return;
        }
        // A fresh PITWALL_HOME is a first run; only the welcome steps want it.
        if !self.primed
            && !self
                .steps
                .iter()
                .any(|s| s == "welcome" || s.starts_with("tour:"))
        {
            app.onboard = None;
        }
        // The app opens nothing at launch; most steps want a terminal to act
        // on. A first step of `empty` shoots the app as it starts.
        if !std::mem::replace(&mut self.primed, true)
            && app.tabs.is_empty()
            && self.steps.first().map(String::as_str) != Some("empty")
        {
            app.new_shell();
            self.at = Instant::now() + Duration::from_millis(1500);
            return;
        }
        let Some(step) = self.steps.get(self.next).cloned() else {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        };
        if self.at.elapsed() < Duration::from_millis(1500) && !step.starts_with('@') {
            // Apply the step, then give it time to load before capturing.
            match step.split_once(':') {
                Some(("agent", spec)) => {
                    // agent:<kind>:<name>, in the launch folder, no worktree.
                    if let Some((kind, name)) = spec.split_once(':') {
                        let dir = app.ctx_dir();
                        app.create_task(kind.into(), name.into(), None, false, dir);
                    }
                }
                Some(("type", text)) => self.typed = Some(text.to_string()),
                Some(("pick", n)) => {
                    if let (Some(f), Ok(n)) = (app.new_form.as_mut(), n.parse()) {
                        f.template = n;
                    }
                }
                Some(("brief", p)) => app.open_brief(std::path::Path::new(p)),
                Some(("finish", p)) => app.finish_brief(std::path::Path::new(p)),
                Some(("handoff", p)) => app.hand_off_brief(std::path::Path::new(p)),
                Some(("edtop", n)) => {
                    let cur = app.cur;
                    if let (Some(it), Ok(n)) = (app.tabs.get_mut(cur), n.parse::<usize>()) {
                        let f = it.file;
                        if let Some(e) = it.files.get_mut(f) {
                            app.md_mode
                                .insert(e.path.clone(), crate::app::MdMode::Preview);
                            e.scroll_y = n;
                        }
                    }
                }
                Some(("capture", id)) => {
                    app.capturing = crate::keys::COMMANDS
                        .iter()
                        .find(|c| c.id == id)
                        .map(|c| c.id)
                }
                Some(("tile", id)) => app.tile_beside(id, app.active),
                // size:WxH resizes the window, to see terminals reflow.
                Some(("size", wh)) => {
                    if let Some((w, h)) = wh.split_once('x') {
                        if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                                w, h,
                            )));
                        }
                    }
                }
                Some(("chord", k)) => self.key = egui::Key::from_name(k).map(|k| (k, true)),
                Some(("cmd", k)) => self.key = egui::Key::from_name(k).map(|k| (k, false)),
                Some(("file", f)) => app.open_file(f, Some(1)),
                Some(("open", id)) => app.open_item(id),
                // The branch dialog a terminal agent gets, for the repo `dir`.
                Some(("askbranch", dir)) => {
                    if app.ask_branch.is_none() {
                        let id = app.tasks.keys().next().cloned().unwrap_or_default();
                        app.ask_branch = Some(crate::app::AskBranch {
                            id,
                            repo: dir.into(),
                            name: "fix-login".into(),
                            problem: None,
                            focus_set: true,
                            review: app.review_choice(),
                        });
                    }
                }
                // A review of `id`'s work waiting on you, without running one.
                Some(("reviewask", id)) => {
                    if app.review_asks.is_empty() {
                        if let Some(t) = app.tasks.get_mut(id) {
                            t.review = Some(pitwall_core::proto::ReviewInfo {
                                state: pitwall_core::proto::ReviewState::Findings,
                                round: 1,
                                auto: false,
                                path: Some("/tmp/review-1.md".into()),
                                note: None,
                            });
                            app.review_asks.push(crate::app::ReviewAsk {
                                id: id.to_string(),
                                path: "/tmp/review-1.md".into(),
                                text: SAMPLE_REVIEW.into(),
                            });
                        }
                    }
                }
                // As if the path was clicked in the focused terminal.
                Some(("termfile", f)) => {
                    if let Some(id) = app.target().map(|t| t.item.clone()) {
                        crate::views::apply(
                            app,
                            crate::views::Action::OpenFileFromTerm(id, f.into(), None),
                        );
                    }
                }
                Some(("rename", name)) => {
                    if let Some(id) = app.target().map(|t| t.item.clone()) {
                        app.renaming = Some((id, name.to_string()));
                    }
                }
                Some(("newagent", task)) => app.open_new_agent(task),
                // join:<pane>:<tab>, by task name: drop one tab onto another.
                Some(("join", names)) => {
                    let id = |n: &str| {
                        app.tasks
                            .values()
                            .find(|t| t.name == n)
                            .map(|t| t.id.clone())
                    };
                    if let Some((p, h)) = names.split_once(':') {
                        if let (Some(p), Some(h)) = (id(p), id(h)) {
                            app.join_tab(&p, &h, None);
                        }
                    }
                }
                // review:<task id or name>: as if its brief had just been finished.
                Some(("review", name)) => {
                    let pick = app
                        .tasks
                        .get(name)
                        .or_else(|| app.tasks.values().find(|t| t.name == name));
                    if let Some(id) = pick.map(|t| t.id.clone()) {
                        app.open_review(&id);
                    }
                }
                Some(("separate", name)) => {
                    if let Some(p) = app
                        .tasks
                        .values()
                        .find(|t| t.name == name)
                        .map(|t| t.id.clone())
                    {
                        app.separate(&p);
                    }
                }
                Some(("drop", path)) => self.dropped = Some(path.into()),
                // A tillerd on this machine, run with the given helper.
                Some(("tillerlocal", helper)) => {
                    app.settings.tiller = true;
                    app.settings.sidebar_tab = crate::settings::SidebarTab::Tiller;
                    app.settings.tiller_hosts = vec![pitwall_core::tiller::TillerHost {
                        name: "local".into(),
                        local: true,
                        helper: Some(helper.into()),
                        ..Default::default()
                    }];
                }
                Some(("tilleropen", session)) => app.tiller_open("local", session),
                // tillerview:agents|chat:<session id>|files[:<root>]|file:<path>|git[:<dir>]|activity
                Some(("tillerview", rest)) => {
                    use crate::tiller::View;
                    let (v, arg) = rest.split_once(':').unwrap_or((rest, ""));
                    let hu = app.tiller.ui.entry("local".into()).or_default();
                    let view = match v {
                        "chat" => View::Chat(arg.into()),
                        "files" => {
                            if !arg.is_empty() {
                                hu.root = arg.into();
                                hu.root_edit = arg.into();
                            }
                            View::Files
                        }
                        "file" => View::File(arg.into()),
                        "git" => {
                            if !arg.is_empty() {
                                hu.git_cwd = arg.into();
                                app.tiller_git_load("local", arg);
                            }
                            View::Git
                        }
                        "activity" => View::Activity,
                        _ => View::Agents,
                    };
                    app.show(crate::app::Target {
                        item: crate::tiller::host_item("local"),
                        child: Child::Tiller(view),
                    });
                }
                Some(("screen", host)) => {
                    if app.tiller.screens.is_empty() {
                        app.tiller_screen(host);
                    }
                }
                Some(("screenpoint", xy)) => {
                    if let (Some(v), Some((x, y))) = (app.tiller.screens.last(), xy.split_once(':'))
                    {
                        if let (Some(s), Ok(x), Ok(y)) =
                            (&v.lock().unwrap().screen, x.parse(), y.parse())
                        {
                            s.input(&pitwall_core::tiller_screen::Input::Move { x, y });
                        }
                    }
                }
                Some(("screensize", wh)) => {
                    let id = app.tiller.screens.last().map(|v| v.lock().unwrap().id);
                    if let (Some(id), Some((w, h))) = (id, wh.split_once('x')) {
                        if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                            ctx.send_viewport_cmd_to(
                                id,
                                egui::ViewportCommand::InnerSize(egui::vec2(w, h)),
                            );
                        }
                    }
                }
                Some(("scheme", name)) => app.settings.scheme = name.to_string(),
                Some(("group", name)) => {
                    app.new_group();
                    if let Some((old, _)) = app.renaming_group.clone() {
                        app.rename_group(&old, name);
                    }
                }
                Some(("move", spec)) => {
                    if let Some((host, group)) = spec.rsplit_once(':') {
                        app.refresh_hosts(true);
                        app.move_remote(host, Some(group).filter(|g| !g.is_empty()));
                    }
                }
                Some(("remove", host)) => {
                    app.refresh_hosts(true);
                    app.ask_remove_remote(host);
                }
                Some(("keypw", pw)) => {
                    app.api_ui.setup_pw = pw.to_string();
                    app.api_ui.setup_confirm = pw.to_string();
                    app.keys_setup();
                }
                Some(("addkey", spec)) => {
                    let mut it = spec.splitn(3, ':');
                    let (name, service, secret) = (
                        it.next().unwrap_or(""),
                        it.next().unwrap_or(""),
                        it.next().unwrap_or(""),
                    );
                    app.keys_open_editor(None);
                    if let Some(e) = app.api_ui.editor.as_mut() {
                        e.name = name.into();
                        e.service = service.into();
                        e.secret = secret.into();
                    }
                    app.keys_save_editor();
                }
                Some(("reveal", pw)) => {
                    if let Some(id) = app.api_keys.keys.first().map(|k| k.id.clone()) {
                        app.keys_request(crate::apikeys::Action::Reveal(id));
                        if let Some(p) = app.api_ui.prompt.as_mut() {
                            p.password = pw.to_string();
                        }
                        app.keys_submit_prompt();
                    }
                }
                Some(("addremote", spec)) => {
                    let (addr, name) = spec.split_once(':').unwrap_or((spec, ""));
                    app.open_remote_form(None, None);
                    if let Some(f) = app.remote_form.as_mut() {
                        f.addr = addr.to_string();
                        f.name = name.to_string();
                        f.user = "ubuntu".into();
                        f.tags = "lab".into();
                    }
                }
                Some(("connect", sel)) => {
                    app.refresh_hosts(true);
                    app.connect_all(sel);
                }
                Some(("fleet", spec)) => {
                    app.refresh_hosts(true);
                    let (sel, cmd) = spec.split_once(':').unwrap_or((spec, "uptime"));
                    app.open_fleet(sel);
                    if let Some(f) = app.fleet.as_mut() {
                        f.command = cmd.to_string();
                    }
                    app.run_fleet(false);
                }
                Some(("newproject", dir)) => {
                    app.open_new_project();
                    if let Some(f) = app.new_form.as_mut() {
                        f.dir = dir.to_string();
                        f.name = "Voice Agent".into();
                        f.name_edited = true;
                    }
                }
                Some(("tour", n)) => {
                    app.onboard = Some(crate::views::Onboard::Tour(n.parse().unwrap_or(0)))
                }
                Some(("lang", code)) => app.settings.language = code.to_string(),
                // wait:<secs> holds the next shot, for something slow like Explain.
                Some(("wait", secs)) => {
                    self.at = Instant::now() + Duration::from_secs(secs.parse().unwrap_or(30));
                    self.steps[self.next] = format!("@{step}");
                    return;
                }
                Some(("flowprompt", text)) => {
                    if let Some(w) = app.flow.edit.as_mut() {
                        for n in w.nodes.iter_mut() {
                            if let pitwall_core::workflow::Step::Agent(a) = &mut n.step {
                                a.prompt = text.to_string();
                                a.dir = std::env::current_dir()
                                    .map(|d| d.display().to_string())
                                    .unwrap_or_default();
                            }
                        }
                    }
                }
                Some(("flowmodel", m)) => {
                    if let Some(w) = app.flow.edit.as_mut() {
                        for n in w.nodes.iter_mut() {
                            if let pitwall_core::workflow::Step::Agent(a) = &mut n.step {
                                a.model = m.to_string();
                            }
                        }
                    }
                }
                Some(("bar", q)) => {
                    app.bar = Some(crate::app::CmdBar {
                        query: q.to_string(),
                        ..Default::default()
                    })
                }
                _ => match step.as_str() {
                    "alldiff" => app.show_main(crate::app::MainSrc::Changes {
                        path: None,
                        mode: pitwall_core::git::DiffMode::Unstaged,
                    }),
                    "explain" => {
                        if app.explaining.is_empty() {
                            app.explain_diff();
                        }
                    }
                    "workflows" => app.open_workflows(true),
                    "newflow" => {
                        app.open_workflows(true);
                        app.new_workflow();
                    }
                    "flowrun" => app.run_workflow(1, false),
                    "flowfit" => app.flow.refit(),
                    "fakerun" => fake_run(app),
                    "pitwall" => {
                        fake_fleet(app);
                        self.fleet = true;
                    }
                    "welcome" => app.onboard = Some(crate::views::Onboard::Language),
                    "closefile" => {
                        if let Some(crate::app::Target {
                            item,
                            child: Child::File(p),
                        }) = app.target().cloned()
                        {
                            crate::views::apply(app, crate::views::Action::CloseFile(item, p));
                        }
                    }
                    "changes" => app.toggle_child(Child::Changes),
                    "files" => app.toggle_child(Child::Files),
                    "memory" => app.toggle_child(Child::Memory),
                    // Applied every frame of the step, so not a toggle.
                    "messages" => {
                        if app.target().is_some_and(|t| t.child != Child::Messages) {
                            app.toggle_child(Child::Messages)
                        }
                    }
                    "saveremote" => app.save_remote_form(false),
                    "projects" => app.settings.sidebar_tab = crate::settings::SidebarTab::Projects,
                    "remotes" => app.settings.sidebar_tab = crate::settings::SidebarTab::Remotes,
                    "keystab" => app.settings.sidebar_tab = crate::settings::SidebarTab::Keys,
                    "tillertab" => {
                        app.settings.tiller = true;
                        app.settings.sidebar_tab = crate::settings::SidebarTab::Tiller;
                    }
                    "tillerform" => app.tiller.form = Some(String::new()),
                    "screendemo" => {
                        if app.tiller.screens.is_empty() {
                            app.tiller_screen_demo();
                        }
                    }
                    "screenoff" => {
                        if let Some(v) = app.tiller.screens.last() {
                            v.lock().unwrap().control = false;
                        }
                    }
                    "screenfill" => {
                        if let Some(v) = app.tiller.screens.last() {
                            v.lock().unwrap().fill = true;
                        }
                    }
                    "screenclose" => {
                        if let Some(v) = app.tiller.screens.last() {
                            if let Some(s) = &v.lock().unwrap().screen {
                                s.close();
                            }
                        }
                    }
                    "terminal" => {
                        app.bar = None;
                        app.new_form = None;
                        app.settings_ui = None;
                        app.renaming = None;
                        if let Some(id) = app.target().map(|t| t.item.clone()) {
                            app.open_item(&id);
                        }
                    }
                    "bar" => app.bar = Some(Default::default()),
                    "settings" => {
                        app.bar = None;
                        app.settings_ui = Some(Default::default());
                    }
                    "newcard" => app.new_terminal_card(),
                    // Lines 5 to 8 of the open file, to see a selection drawn.
                    "select" => {
                        let cur = app.cur;
                        if let Some(it) = app.tabs.get_mut(cur) {
                            let f = it.file;
                            if let Some(e) = it.files.get_mut(f) {
                                e.anchor = Some((4.min(e.lines.len() - 1), 2));
                                e.cy = 7.min(e.lines.len() - 1);
                                e.cx = 6.min(e.lines[e.cy].chars().count());
                            }
                        }
                    }
                    "newbrief" => app.open_new_brief(),
                    // A brief-sized task, to see the form stay on screen.
                    "newagent" => app.open_new_agent(&"A step of a long brief.\n".repeat(80)),
                    // A long command waiting on approval, with a toast beside it.
                    "approval" => {
                        use pitwall_core::proto::{Approval, ApprovalSource, Tier};
                        let task_id = app.target().map(|t| t.item.clone()).unwrap_or_default();
                        let command = r##"# Rebuild the release and push it to the staging box
set -euo pipefail
VERSION="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
for target in aarch64-apple-darwin x86_64-apple-darwin; do
  cargo build --release --target "$target" -p pitwall-gui
done
lipo -create target/*/release/pitwall-gui -output dist/pitwall-gui
if [ -n "${DEPLOY_HOST:-}" ]; then
  rsync -az --delete dist/ "deploy@$DEPLOY_HOST:/opt/pitwall/$VERSION/"
  ssh "deploy@$DEPLOY_HOST" 'sudo systemctl restart pitwall && echo restarted'
fi
cat > dist/NOTES.md <<EOF
Pitwall $VERSION built on $(date +%F)
EOF
grep -c "warning" build.log | xargs -I{} echo "{} warnings""##
                            .to_string();
                        app.approvals.insert(
                            9001,
                            Approval {
                                id: 9001,
                                source: ApprovalSource::Task {
                                    task_id,
                                    tool: "Bash".into(),
                                },
                                command,
                                tier: Tier::Mutating,
                                reason: "writes outside the worktree".into(),
                                created_unix: 0,
                            },
                        );
                        app.notify("agent: finished its turn", false);
                    }
                    "toast" => app.notify(crate::i18n::trf!("Copied {n} lines", n = 12), false),
                    // The project's Review button (twice, to see the reviewer reused).
                    "startreview" | "startreview2" => {
                        let root = app.project.clone().unwrap_or_default();
                        app.start_review(&root);
                    }
                    "auto" => {
                        if let Some(id) = app.target().map(|t| t.item.clone()) {
                            app.set_auto(&id, true);
                        }
                    }
                    "keys" => app.show_keys = true,
                    "submit" => app.submit_form(),
                    "swap" => app.swap_cards(0, 1),
                    "companion" => {
                        if let Some(id) = app.target().map(|t| t.item.clone()) {
                            app.new_companion(&id);
                        }
                    }
                    "broadcast" => app.broadcast = true,
                    "split" => {
                        app.settings_ui = None;
                        app.toggle_split();
                    }
                    _ => {}
                },
            }
            self.steps[self.next] = format!("@{step}");
            self.at = Instant::now() + Duration::from_millis(2500);
            return;
        }
        let name = step.trim_start_matches('@').replace([':', '/', '.'], "_");
        self.next += 1;
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.waiting = Some(done.clone());
        let path = format!("{}-{name}.bmp", self.prefix);
        let shot = move |img: std::sync::Arc<egui::ColorImage>| {
            if let Err(e) = save_bmp(&path, &img) {
                eprintln!("devshot: {path}: {e}");
            }
            done.store(true, std::sync::atomic::Ordering::Relaxed);
        };
        let viewer = app.tiller.screens.last().map(|v| v.lock().unwrap().id);
        match viewer.filter(|_| name.starts_with("screen")) {
            Some(id) => ctx.send_viewport_cmd_to(
                id,
                egui::ViewportCommand::Screenshot(egui::ScreenshotCallback::new(shot)),
            ),
            None => ctx.request_screenshot(shot),
        }
    }
}

fn save_bmp(path: &str, img: &egui::ColorImage) -> std::io::Result<()> {
    let [w, h] = img.size;
    let row = w * 3;
    let pad = (4 - row % 4) % 4;
    let data_len = (row + pad) * h;
    let mut out = Vec::with_capacity(54 + data_len);
    out.extend_from_slice(b"BM");
    out.extend_from_slice(&((54 + data_len) as u32).to_le_bytes());
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&54u32.to_le_bytes());
    out.extend_from_slice(&40u32.to_le_bytes());
    out.extend_from_slice(&(w as i32).to_le_bytes());
    out.extend_from_slice(&(h as i32).to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&24u16.to_le_bytes());
    out.extend_from_slice(&[0; 24]);
    for y in (0..h).rev() {
        for x in 0..w {
            let c = img.pixels[y * w + x];
            out.extend_from_slice(&[c.b(), c.g(), c.r()]);
        }
        out.extend(std::iter::repeat_n(0, pad));
    }
    std::fs::write(path, out)
}

/// What a Finder drop hands egui: just a path, and no pointer position.
#[derive(Debug)]
pub struct Dropped(pub std::path::PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }

    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

/// A made-up fleet for the pit wall: agents in every state across two
/// projects, talking to each other, with things changed and a command to
/// approve. Applied every frame of the step, so it only adds to the feed once.
fn fake_fleet(app: &mut App) {
    use pitwall_core::proto::{
        AgentMessage, Approval, ApprovalSource, ReviewInfo, ReviewState, TaskStatus, Tier,
    };
    let Some(base) = app.tasks.values().next().cloned() else {
        return;
    };
    let now = pitwall_core::now_unix();
    let dir = base.cwd.clone();
    let other = format!("{}/../inkterm", dir);
    let fleet = [
        ("fix-resume", "claude", &dir, TaskStatus::Running, Some("Offer agy back after a restart"), 12, "Editing crates/pitwall/src/daemon/task.rs", None),
        ("review-loop", "codex", &dir, TaskStatus::Idle, Some("Review every agent's work"), 31, "› Wrote review-2.md", Some((ReviewState::Findings, 2))),
        ("docs-site", "agy", &dir, TaskStatus::Running, Some("Website copy for the pit wall"), 7, "Reading website/index.html", Some((ReviewState::Reviewing, 1))),
        ("export-pdf", "claude", &other, TaskStatus::Waiting { reason: "Do you want to make this edit to export.rs?".into() }, Some("Export notes to PDF"), 18, "❯ 1. Yes  2. Yes, and don't ask again  3. No", None),
        ("search-index", "gemini", &other, TaskStatus::Idle, Some("Faster full-text search"), 44, "Done. All 212 tests pass.", Some((ReviewState::Passed, 1))),
        ("deploy", "codex", &other, TaskStatus::Running, Some("Release script for the Linux box"), 5, "Running cargo zigbuild --release", None),
    ];
    for (i, (name, kind, cwd, status, title, mins, preview, review)) in fleet.into_iter().enumerate() {
        let mut t = base.clone();
        t.id = format!("{kind}-{}", i + 1);
        t.name = name.into();
        t.agent = kind.into();
        t.cwd = cwd.clone();
        t.worktree = Some(cwd.clone());
        t.branch = Some(format!("pitwall/{name}"));
        t.attention = matches!(status, TaskStatus::Waiting { .. }) || matches!(status, TaskStatus::Idle);
        t.turn_done = matches!(status, TaskStatus::Idle);
        t.status = status;
        t.title = title.map(str::to_string);
        t.created_unix = now - mins * 60;
        t.last_activity_unix = now;
        t.preview = preview.into();
        t.pending_approvals = u32::from(name == "deploy");
        t.choices = if name == "export-pdf" {
            vec![("1".into(), "Yes".into()), ("2".into(), "Yes, and don't ask again".into()), ("3".into(), "No".into())]
        } else {
            vec![]
        };
        t.auto = name == "fix-resume";
        t.review = review.map(|(state, round)| ReviewInfo { state, round, auto: false, path: None, note: None });
        app.tasks.insert(t.id.clone(), t);
    }
    fake_stats(app);
    app.approvals.insert(
        9002,
        Approval {
            id: 9002,
            source: ApprovalSource::Task { task_id: "codex-6".into(), tool: "Bash".into() },
            command: "rsync -az dist/ deploy@box:/opt/inkterm/".into(),
            tier: Tier::Mutating,
            reason: "writes to another machine".into(),
            created_unix: now,
        },
    );
    let msg = |from: &str, to: &str, ago: i64, text: &str| AgentMessage {
        at_unix: now - ago,
        from: Some(from.into()),
        to: to.into(),
        text: text.into(),
        from_dir: None,
        to_dir: None,
    };
    app.messages = Some(vec![
        msg("claude-1", "codex-2", 600, "Does the review need the transcript path?"),
        msg("codex-2", "claude-1", 540, "Yes, take it from the Stop hook payload."),
        msg("agy-3", "claude-1", 5, "Which shortcut opens the pit wall?"),
        msg("claude-5", "codex-6", 300, "Index is built, ship it."),
    ]);
    if app.activity.is_empty() {
        use crate::app::Tone;
        for (id, who, text, tone) in [
            ("codex-6", "deploy", "started codex", Tone::Plain),
            ("claude-5", "search-index", "its work passed review", Tone::Good),
            ("claude-5", "search-index", "→ deploy: Index is built, ship it.", Tone::Plain),
            ("codex-2", "review-loop", "finished its turn", Tone::Good),
            ("codex-2", "review-loop", "review 2 found things to fix", Tone::Warn),
            ("claude-4", "export-pdf", "Do you want to make this edit to export.rs?", Tone::Warn),
            ("agy-3", "docs-site", "the reviewer is checking its work", Tone::Plain),
            ("codex-6", "deploy", "wants to run: rsync -az dist/ deploy@box:/opt/inkterm/", Tone::Warn),
        ] {
            app.push_activity(Some(id.into()), who.into(), text.into(), tone);
        }
    }
    app.pit_wall = true;
}

/// A finished run of the workflow on screen, without spending a model call.
fn fake_run(app: &mut App) {
    use pitwall_core::workflow::{Run, StepRun, StepState};
    let Some(w) = app.flow.edit.clone() else { return };
    let now = pitwall_core::now_unix();
    let brief = "1. Lab ships a 2M-token context model, priced under the last one. https://example.com/a\n\
                 2. Seed round for a terminal-first IDE closes at $12M. https://example.com/b\n\
                 3. EU publishes the final text of its AI code of practice. https://example.com/c\n\
                 4. Open-weights coder model tops two public benchmarks. https://example.com/d\n\
                 5. Cloud GPU prices fall a third since summer. https://example.com/e";
    let steps = w
        .order_from(1)
        .into_iter()
        .map(|node| StepRun {
            node,
            state: StepState::Done,
            output: if node == 1 { String::new() } else { brief.to_string() },
            started: now - 140,
            finished: now - 95,
        })
        .collect();
    let run = Run {
        id: 9999,
        workflow: w.id.clone(),
        started: now - 140,
        finished: now - 95,
        scheduled: true,
        steps,
    };
    app.workflow_ran(run);
}

fn fake_stats(app: &mut App) {
    let stats = [(6, 142, 38), (4, 410, 12), (2, 36, 9), (3, 88, 20), (9, 512, 140), (1, 14, 2)];
    let kinds = ["claude", "codex", "agy", "claude", "gemini", "codex"];
    for (i, (kind, s)) in kinds.iter().zip(stats).enumerate() {
        app.diffstats.insert(format!("{kind}-{}", i + 1), s);
    }
}

const SAMPLE_REVIEW: &str = "# `add()` subtracts, and the requested test is missing

The change creates `add.py` with an `add(a, b)` function. It doesn't do what was asked: the function returns the difference instead of the sum, and there is no test.

## Findings

1. **`add.py:2`: wrong operator.** `return a - b` gives the difference, so `add(2, 3)` returns `-1`. Change it to `return a + b`.
2. **Missing test.** The user asked for a test and none was added. Add `test_add.py` asserting `add(2, 3) == 5`.
";
