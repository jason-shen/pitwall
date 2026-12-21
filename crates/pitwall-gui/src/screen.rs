//! A Tiller host's screen in a window of its own. While the window has focus
//! and Control is on, the mouse and keys go to the host.

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use egui::{
    Align, Align2, Color32, CornerRadius, Event, FontId, Frame, Key, Layout, Margin, Modifiers,
    Pos2, Rect, RichText, Sense, Ui, ViewportId,
};
use pitwall_core::tiller_screen::{
    self as ts, Button, Displays, Input, Open, Opened, Remote, Screen, Wake,
};

use crate::i18n::{tr, trf};
use crate::theme::c;

#[derive(Clone)]
pub enum Source {
    /// A host's iroh address, and its own relay or "".
    Iroh(String, String),
    /// The made-up desktop, for the screenshot harness.
    #[cfg_attr(not(debug_assertions), allow(dead_code))]
    Demo,
}

enum Phase {
    Connecting,
    Live,
    Ended(String),
}

enum Act {
    /// A new stream on the same connection.
    Reopen,
    /// Dial again if the connection is gone.
    Reconnect,
}

pub type Shared = Arc<Mutex<Viewer>>;

pub struct Viewer {
    pub host: String,
    pub id: ViewportId,
    source: Source,
    rt: tokio::runtime::Handle,
    phase: Phase,
    remote: Option<Arc<Remote>>,
    pub screen: Option<Screen>,
    opened: Opened,
    displays: Option<Displays>,
    display: String,
    /// What the user picked; the host may still refuse.
    pub control: bool,
    refused: bool,
    /// The picture area in pixels, and what the open stream was asked for.
    want: [u32; 2],
    asked: [u32; 2],
    resized: Option<Instant>,
    texture: Option<egui::TextureHandle>,
    video: Option<Rect>,
    /// Stretch the picture over the whole window instead of keeping its shape.
    pub fill: bool,
    /// Set when the user flips `fill`, so the app can keep it for next time.
    pub fill_changed: bool,
    /// The picture size the window was last shaped to, so it's done once per
    /// size and the user can resize freely after.
    shaped: Option<[usize; 2]>,
    keys: InputMap,
    forwarding: bool,
    attempt: u64,
    fps: (Instant, u32, u32),
    pub closed: bool,
}

impl Viewer {
    pub fn new(host: &str, source: Source, rt: tokio::runtime::Handle) -> Shared {
        Arc::new(Mutex::new(Viewer {
            host: host.into(),
            id: ViewportId::from_hash_of(("tiller-screen", host)),
            source,
            rt,
            phase: Phase::Connecting,
            remote: None,
            screen: None,
            opened: Opened::default(),
            displays: None,
            display: String::new(),
            control: true,
            refused: false,
            want: [0, 0],
            asked: [0, 0],
            resized: None,
            texture: None,
            video: None,
            fill: false,
            fill_changed: false,
            shaped: None,
            keys: InputMap::default(),
            forwarding: false,
            attempt: 0,
            fps: (Instant::now(), 0, 0),
            closed: false,
        }))
    }

    pub fn title(&self) -> String {
        trf!("Screen · {name}", name = self.host)
    }

    pub fn close(&mut self) {
        self.stop_input();
        self.screen = None;
        self.closed = true;
    }

    fn stop_input(&mut self) {
        let mut out = vec![];
        self.keys.release_all(&mut out);
        self.send(&out);
        self.forwarding = false;
    }

    fn send(&self, inputs: &[Input]) {
        if let Some(s) = &self.screen {
            for i in inputs {
                s.input(i);
            }
        }
    }

    fn connect(&mut self, ctx: &egui::Context, me: Weak<Mutex<Viewer>>, redial: bool) {
        self.stop_input();
        self.screen = None;
        self.attempt += 1;
        self.phase = Phase::Connecting;
        self.asked = self.want;
        self.resized = None;
        let open = Open {
            display: self.display.clone(),
            max_width: self.want[0],
            max_height: self.want[1],
            control: self.control,
            ..Default::default()
        };
        let remote = self.remote.clone().filter(|r| !redial && r.is_open());
        let list = self.displays.is_none();
        let (source, attempt, id) = (self.source.clone(), self.attempt, self.id);
        let ctx = ctx.clone();
        let c2 = ctx.clone();
        let wake: Wake = Arc::new(move || c2.request_repaint_of(id));
        self.rt.spawn(async move {
            // The list and the connection outlive a refused open: the
            // picker and the Control switch still need them.
            let (remote, displays, r) = match source {
                Source::Demo => {
                    let r = ts::demo::open(&open, wake).await;
                    (None, Some(ts::demo::displays()), r)
                }
                Source::Iroh(addr, relay) => {
                    let remote = match remote {
                        Some(r) => Ok(r),
                        None => Remote::connect(&addr, &relay).await.map(Arc::new),
                    };
                    match remote {
                        Ok(remote) => {
                            let displays = async {
                                if list {
                                    remote.displays().await.ok()
                                } else {
                                    None
                                }
                            };
                            let (displays, r) = tokio::join!(displays, remote.open(&open, wake));
                            (Some(remote), displays, r)
                        }
                        Err(e) => (None, None, Err(e)),
                    }
                }
            };
            let Some(me) = me.upgrade() else { return };
            let mut s = me.lock().unwrap();
            if s.attempt != attempt || s.closed {
                return;
            }
            if remote.is_some() {
                s.remote = remote;
            }
            if displays.is_some() {
                s.displays = displays;
            }
            match r {
                Ok(screen) => {
                    s.opened = screen.opened();
                    s.refused = open.control && !s.opened.control;
                    s.display = s.opened.display.clone();
                    s.screen = Some(screen);
                    s.phase = Phase::Live;
                }
                Err(e) => s.phase = Phase::Ended(format!("{e:#}")),
            }
            ctx.request_repaint_of(id);
        });
    }

    /// Takes the newest picture, and notices the stream ending.
    fn poll(&mut self, ctx: &egui::Context) {
        let Some(screen) = &self.screen else { return };
        if let Some(p) = screen.picture() {
            let img = egui::ColorImage::from_rgba_premultiplied(
                [p.width as usize, p.height as usize],
                &p.rgba,
            );
            match &mut self.texture {
                Some(t) => t.set(img, egui::TextureOptions::LINEAR),
                None => {
                    self.texture =
                        Some(ctx.load_texture("tiller-screen", img, egui::TextureOptions::LINEAR))
                }
            }
            self.fps.1 += 1;
        }
        if self.fps.0.elapsed() >= Duration::from_secs(1) {
            self.fps = (Instant::now(), 0, self.fps.1);
        }
        self.opened = screen.opened();
        if let Some(why) = screen.closed() {
            self.stop_input();
            self.screen = None;
            self.phase = Phase::Ended(why);
        }
    }

    fn can_control(&self) -> bool {
        !self.refused && self.displays.as_ref().is_none_or(|d| d.control)
    }

    /// The display's points per point of the picture on screen, so a
    /// trackpad scroll moves the host's content as far as the fingers went.
    fn scroll_scale(&self, video: Rect) -> f32 {
        let d = self
            .displays
            .as_ref()
            .and_then(|d| d.displays.iter().find(|d| d.id == self.opened.display));
        match d {
            Some(d) if d.scale > 0.0 && video.width() > 0.0 => {
                d.width as f32 / d.scale / video.width()
            }
            _ => 1.0,
        }
    }
}

/// The viewer window's contents, called by egui whenever it repaints.
pub fn show(ui: &mut Ui, v: &Shared) {
    let ctx = ui.ctx().clone();
    let me = Arc::downgrade(v);
    let mut guard = v.lock().unwrap();
    let s = &mut *guard;
    if ui.input(|i| i.viewport().close_requested()) {
        s.close();
        ctx.request_repaint_of(ViewportId::ROOT);
        return;
    }
    s.poll(&ctx);
    forward_input(ui, s);

    let mut act = None;
    egui::Panel::top("screen-bar")
        .exact_size(40.0)
        .resizable(false)
        .frame(
            Frame::new()
                .fill(c::SIDEBAR)
                .inner_margin(Margin::symmetric(10, 0)),
        )
        .show(ui, |ui| toolbar(ui, s, &mut act));
    egui::CentralPanel::default()
        .frame(Frame::new().fill(c::SIDEBAR))
        .show(ui, |ui| stage(ui, s, &mut act));
    shape_window(&ctx, s);

    if s.attempt == 0 && s.want[0] > 0 {
        s.connect(&ctx, me, false);
    } else if let Some(a) = act {
        s.connect(&ctx, me, matches!(a, Act::Reconnect));
    }
    if matches!(s.phase, Phase::Live) {
        // Keeps the frame rate readout honest when the picture stops.
        ctx.request_repaint_after(Duration::from_secs(1));
    }
}

fn toolbar(ui: &mut Ui, s: &mut Viewer, act: &mut Option<Act>) {
    ui.horizontal_centered(|ui| {
        if let Some(d) = s.displays.as_ref().filter(|d| d.displays.len() > 1) {
            let name = |d: &ts::Display| {
                if d.name.is_empty() {
                    d.id.clone()
                } else {
                    d.name.clone()
                }
            };
            // Before anything opened, the one asked for, or the primary.
            let current = d
                .displays
                .iter()
                .find(|d| d.id == s.opened.display)
                .or_else(|| d.displays.iter().find(|d| d.id == s.display))
                .or_else(|| d.displays.iter().find(|d| d.primary))
                .map(name)
                .unwrap_or_default();
            let mut pick = s.display.clone();
            egui::ComboBox::from_id_salt(("screen-display", &s.host))
                .selected_text(current)
                .show_ui(ui, |ui| {
                    for d in &d.displays {
                        ui.selectable_value(&mut pick, d.id.clone(), name(d));
                    }
                });
            if pick != s.display {
                s.display = pick;
                *act = Some(Act::Reopen);
            }
        }
        let can = s.can_control();
        let mut on = s.control && can;
        let tip = if can {
            tr("Send your mouse and keys to this computer")
        } else {
            tr("This host doesn't take control")
        };
        let r = ui
            .add_enabled(can, egui::Checkbox::new(&mut on, tr("Control")))
            .on_hover_text(tip)
            .on_disabled_hover_text(tip);
        if r.changed() {
            s.control = on;
            if matches!(s.phase, Phase::Live) && s.opened.control != on {
                *act = Some(Act::Reopen);
            }
        }
        if ui
            .checkbox(&mut s.fill, tr("Fill"))
            .on_hover_text(tr("Stretch the picture over the whole window"))
            .changed()
        {
            s.fill_changed = true;
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button(tr("Reconnect")).clicked() {
                *act = Some(Act::Reconnect);
            }
            // Why it ended is on the picture, with its own Reconnect.
            let mut text = match &s.phase {
                Phase::Connecting => tr("Connecting…").to_string(),
                Phase::Live if s.texture.is_none() => tr("Waiting for the picture…").to_string(),
                // A host sends nothing while its screen is still.
                Phase::Live if s.fps.2 == 0 => format!("{}×{}", s.opened.width, s.opened.height),
                Phase::Live => format!("{}×{} · {} fps", s.opened.width, s.opened.height, s.fps.2),
                Phase::Ended(_) => String::new(),
            };
            // Read every frame (it repaints at least once a second while
            // live), since iroh can move from a relay to a direct path.
            let route = s.remote.as_ref().and_then(|r| r.route());
            if let (Phase::Live, Some(r)) = (&s.phase, route) {
                text = format!("{text} · {}", crate::tiller::route_text(&r));
            }
            ui.add(egui::Label::new(RichText::new(text).small().color(c::TEXT_DIM)).truncate());
        });
    });
}

fn stage(ui: &mut Ui, s: &mut Viewer, act: &mut Option<Act>) {
    let area = ui.max_rect();
    let ppp = ui.ctx().pixels_per_point();
    s.want = [
        (area.width() * ppp).round() as u32,
        (area.height() * ppp).round() as u32,
    ];
    s.video = s.texture.as_ref().map(|t| if s.fill { snap(area, ppp) } else { fit(area, t.size_vec2(), ppp) });
    let painter = ui.painter_at(area);
    if let (Some(t), Some(r)) = (&s.texture, s.video) {
        let uv = Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0));
        painter.image(t.id(), r, uv, Color32::WHITE);
    }
    // Focusable, so the toolbar's widgets never hold the keyboard while
    // keys go to the host.
    let id = egui::Id::unique("screen-video");
    let r = ui.interact(s.video.unwrap_or(area), id, Sense::click_and_drag());
    if s.forwarding {
        r.request_focus();
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            )
        });
        if !s.keys.preedit.is_empty() {
            composing(ui, s.video.unwrap_or(area), &s.keys.preedit);
        }
    }
    let note = match &s.phase {
        Phase::Connecting if s.texture.is_none() => Some(tr("Connecting…").to_string()),
        Phase::Live if s.texture.is_none() => Some(tr("Waiting for the picture…").to_string()),
        _ => None,
    };
    if let Some(note) = note {
        painter.text(
            area.center(),
            Align2::CENTER_CENTER,
            note,
            FontId::proportional(14.0),
            c::TEXT_DIM,
        );
    }
    if let Phase::Ended(why) = &s.phase {
        if let Some(r) = s.video {
            painter.rect_filled(r, 0.0, Color32::from_black_alpha(150));
        }
        egui::Area::new(egui::Id::unique("screen-ended"))
            .pivot(Align2::CENTER_CENTER)
            .fixed_pos(area.center())
            .show(ui.ctx(), |ui| {
                Frame::new()
                    .fill(c::CARD)
                    .stroke((1.0, c::BORDER))
                    .corner_radius(CornerRadius::same(8))
                    .inner_margin(Margin::same(16))
                    .show(ui, |ui| {
                        ui.set_max_width((area.width() - 64.0).clamp(160.0, 380.0));
                        ui.vertical_centered(|ui| {
                            ui.add(egui::Label::new(RichText::new(why).color(c::TEXT)).wrap());
                            ui.add_space(8.0);
                            if ui.button(tr("Reconnect")).clicked() {
                                *act = Some(Act::Reconnect);
                            }
                        });
                    });
            });
    }
    reopen_if_resized(ui, s, act);
}

/// A window made much bigger or smaller gets a stream sized to it, once it
/// has stopped changing.
fn reopen_if_resized(ui: &Ui, s: &mut Viewer, act: &mut Option<Act>) {
    let o = &s.opened;
    if !matches!(s.phase, Phase::Live) || o.width == 0 || o.height == 0 || s.asked[0] == 0 {
        s.resized = None;
        return;
    }
    let scale = (s.want[0] as f32 / o.width as f32).min(s.want[1] as f32 / o.height as f32);
    // The host scaled it to what we asked, so asking for more would help.
    let held_back = o.width + 16 >= s.asked[0] || o.height + 16 >= s.asked[1];
    if scale < 0.8 || (scale > 1.25 && held_back) {
        let since = *s.resized.get_or_insert_with(Instant::now);
        if since.elapsed() >= Duration::from_millis(700) {
            *act = Some(Act::Reopen);
        } else {
            ui.ctx().request_repaint_after(Duration::from_millis(750));
        }
    } else {
        s.resized = None;
    }
}

/// `size` letterboxed into `area`, on whole pixels so it stays sharp.
fn fit(area: Rect, size: egui::Vec2, ppp: f32) -> Rect {
    let scale = (area.width() / size.x).min(area.height() / size.y);
    snap(Rect::from_center_size(area.center(), size * scale), ppp)
}

fn snap(r: Rect, ppp: f32) -> Rect {
    let snap = |p: Pos2| Pos2::new((p.x * ppp).round() / ppp, (p.y * ppp).round() / ppp);
    Rect::from_min_max(snap(r.min), snap(r.max))
}

/// When a picture of a new size arrives, gives the window its shape so there
/// are no bars. Keeps the width and changes the height, unless that won't
/// fit on the monitor. A maximized or full-screen window is left alone.
fn shape_window(ctx: &egui::Context, s: &mut Viewer) {
    let Some(t) = &s.texture else { return };
    let size = t.size();
    if s.shaped == Some(size) || s.fill {
        return;
    }
    let (inner, monitor, big) = ctx.input(|i| {
        let v = i.viewport();
        (v.inner_rect.map(|r| r.size()), v.monitor_size, v.maximized.unwrap_or(false) || v.fullscreen.unwrap_or(false))
    });
    let Some(inner) = inner else { return };
    s.shaped = Some(size);
    if big {
        return;
    }
    if let Some(want) = shaped_size(inner, egui::vec2(size[0] as f32, size[1] as f32), monitor) {
        ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(want));
    }
}

/// The window size whose picture area (below the 40-point toolbar) has the
/// picture's shape, or None when it already has it.
fn shaped_size(inner: egui::Vec2, picture: egui::Vec2, monitor: Option<egui::Vec2>) -> Option<egui::Vec2> {
    const BAR: f32 = 40.0;
    let aspect = picture.x / picture.y;
    let mut w = inner.x;
    let mut h = w / aspect;
    // Leave room for the menu bar and the window's title.
    if let Some(m) = monitor.filter(|m| h + BAR > m.y - 100.0) {
        h = m.y - 100.0 - BAR;
        w = h * aspect;
    }
    let want = egui::vec2(w.round(), (h + BAR).round());
    ((want - inner).length() > 2.0).then_some(want)
}

/// What an input method is putting together, before it's committed.
fn composing(ui: &Ui, video: Rect, text: &str) {
    let p = ui.painter();
    let font = FontId::proportional(16.0);
    let galley = p.layout_no_wrap(text.to_string(), font, c::TEXT);
    let at = Pos2::new(
        video.center().x - galley.size().x / 2.0,
        video.bottom() - galley.size().y - 28.0,
    );
    let r = Rect::from_min_size(at, galley.size()).expand2(egui::vec2(10.0, 6.0));
    p.rect_filled(r, CornerRadius::same(6), c::CARD.gamma_multiply(0.95));
    p.galley(at, galley, c::TEXT);
    p.line_segment(
        [
            r.left_bottom() + egui::vec2(10.0, -4.0),
            r.right_bottom() + egui::vec2(-10.0, -4.0),
        ],
        (1.0, c::ACCENT),
    );
}

fn forward_input(ui: &mut Ui, s: &mut Viewer) {
    let (focused, mac) = (ui.input(|i| i.focused), ui.ctx().os().is_mac());
    let on = matches!(s.phase, Phase::Live)
        && s.control
        && s.opened.control
        && focused
        && s.video.is_some();
    if !on {
        if s.forwarding {
            s.stop_input();
        }
        return;
    }
    s.forwarding = true;
    s.keys.mac = mac;
    let video = s.video.unwrap_or(Rect::NOTHING);
    let events = ui.input(|i| i.events.clone());
    let mut out = vec![];
    s.keys
        .events(&events, video, s.scroll_scale(video), &mut out);
    s.send(&out);
    // The host's own pointer is in the picture, a moment behind, so ours
    // would show as a second one.
    if ui.input(|i| i.pointer.hover_pos()).is_some_and(|p| video.contains(p)) {
        ui.ctx().set_cursor_icon(egui::CursorIcon::None);
    }
    // Nothing in this window gets the keys meanwhile.
    ui.input_mut(|i| i.events.retain(|e| !is_keyboard(e)));
    // Lets the system's input method run, with its candidates by the pointer.
    let at = s.keys.pointer.unwrap_or(video.center());
    ui.ctx().output_mut(|o| {
        o.ime = Some(egui::output::IMEOutput {
            purpose: egui::IMEPurpose::Normal,
            rect: video,
            cursor_rect: Rect::from_min_size(at, egui::vec2(1.0, 18.0)),
            should_interrupt_composition: false,
        })
    });
}

fn is_keyboard(e: &Event) -> bool {
    matches!(
        e,
        Event::Key { .. }
            | Event::Text(_)
            | Event::Ime(_)
            | Event::Paste(_)
            | Event::Copy
            | Event::Cut
    )
}

const LETTER_KEYS: [Key; 26] = {
    use Key::*;
    [
        A, B, C, D, E, F, G, H, I, J, K, L, M, N, O, P, Q, R, S, T, U, V, W, X, Y, Z,
    ]
};
const DIGIT_KEYS: [Key; 10] = {
    use Key::*;
    [Num0, Num1, Num2, Num3, Num4, Num5, Num6, Num7, Num8, Num9]
};

/// The `KeyboardEvent.code` of a physical key.
pub fn code(k: Key) -> Option<&'static str> {
    use Key::*;
    const LETTERS: [&str; 26] = [
        "KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK",
        "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV",
        "KeyW", "KeyX", "KeyY", "KeyZ",
    ];
    const DIGITS: [&str; 10] = [
        "Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8",
        "Digit9",
    ];
    const FS: [&str; 24] = [
        "F1", "F2", "F3", "F4", "F5", "F6", "F7", "F8", "F9", "F10", "F11", "F12", "F13", "F14",
        "F15", "F16", "F17", "F18", "F19", "F20", "F21", "F22", "F23", "F24",
    ];
    let fs = [
        F1, F2, F3, F4, F5, F6, F7, F8, F9, F10, F11, F12, F13, F14, F15, F16, F17, F18, F19, F20,
        F21, F22, F23, F24,
    ];
    if let Some(i) = LETTER_KEYS.iter().position(|&x| x == k) {
        return Some(LETTERS[i]);
    }
    if let Some(i) = DIGIT_KEYS.iter().position(|&x| x == k) {
        return Some(DIGITS[i]);
    }
    if let Some(i) = fs.iter().position(|&x| x == k) {
        return Some(FS[i]);
    }
    Some(match k {
        ArrowDown => "ArrowDown",
        ArrowLeft => "ArrowLeft",
        ArrowRight => "ArrowRight",
        ArrowUp => "ArrowUp",
        Escape => "Escape",
        Tab => "Tab",
        Backspace => "Backspace",
        Enter => "Enter",
        Space => "Space",
        Insert => "Insert",
        Delete => "Delete",
        Home => "Home",
        End => "End",
        PageUp => "PageUp",
        PageDown => "PageDown",
        Copy => "Copy",
        Cut => "Cut",
        Paste => "Paste",
        // The shifted names only turn up when there's no physical key, and
        // then they're where a US keyboard has them.
        Comma => "Comma",
        Period => "Period",
        Semicolon | Colon => "Semicolon",
        Quote => "Quote",
        Backtick => "Backquote",
        Minus => "Minus",
        Equals => "Equal",
        Backslash | Pipe => "Backslash",
        Slash | Questionmark => "Slash",
        OpenBracket | OpenCurlyBracket => "BracketLeft",
        CloseBracket | CloseCurlyBracket => "BracketRight",
        Exclamationmark => "Digit1",
        // egui only reports a physical Plus for the keypad's.
        Plus => "NumpadAdd",
        IntlBackslash => "IntlBackslash",
        ShiftLeft => "ShiftLeft",
        ShiftRight => "ShiftRight",
        ControlLeft => "ControlLeft",
        ControlRight => "ControlRight",
        AltLeft => "AltLeft",
        AltRight => "AltRight",
        SuperLeft => "MetaLeft",
        SuperRight => "MetaRight",
        CapsLock => "CapsLock",
        NumLock => "NumLock",
        ScrollLock => "ScrollLock",
        PrintScreen => "PrintScreen",
        Pause => "Pause",
        Menu => "ContextMenu",
        Fn => "Fn",
        Help => "Help",
        Eject => "Eject",
        Power => "Power",
        Sleep => "Sleep",
        BrowserBack => "BrowserBack",
        BrowserForward => "BrowserForward",
        BrowserRefresh => "BrowserRefresh",
        BrowserSearch => "BrowserSearch",
        BrowserHome => "BrowserHome",
        BrowserFavorites => "BrowserFavorites",
        BrowserStop => "BrowserStop",
        MediaPlayPause => "MediaPlayPause",
        MediaTrackNext => "MediaTrackNext",
        MediaTrackPrevious => "MediaTrackPrevious",
        MediaStop => "MediaStop",
        AudioVolumeMute => "AudioVolumeMute",
        AudioVolumeDown => "AudioVolumeDown",
        AudioVolumeUp => "AudioVolumeUp",
        LaunchMail => "LaunchMail",
        LaunchApp1 => "LaunchApp1",
        LaunchApp2 => "LaunchApp2",
        _ => return None,
    })
}

/// Shift, Control, Alt and Meta, as (left, right) codes.
const KINDS: [(&str, &str); 4] = [
    ("ShiftLeft", "ShiftRight"),
    ("ControlLeft", "ControlRight"),
    ("AltLeft", "AltRight"),
    ("MetaLeft", "MetaRight"),
];

fn kind_of(code: &str) -> Option<usize> {
    KINDS.iter().position(|(l, r)| *l == code || *r == code)
}

/// Whether egui's modifiers say a kind is held. They only show Meta on a Mac.
fn held(m: &Modifiers, kind: usize, mac: bool) -> Option<bool> {
    match kind {
        0 => Some(m.shift),
        1 => Some(m.ctrl),
        2 => Some(m.alt),
        _ => mac.then_some(m.mac_cmd),
    }
}

/// The character a key types with no modifiers, where it's the same on most
/// layouts. Alt plus one of these is a shortcut on Linux.
fn plain_char(k: Key) -> Option<char> {
    use Key::*;
    if let Some(i) = LETTER_KEYS.iter().position(|&x| x == k) {
        return Some((b'a' + i as u8) as char);
    }
    if let Some(i) = DIGIT_KEYS.iter().position(|&x| x == k) {
        return Some((b'0' + i as u8) as char);
    }
    Some(match k {
        Space => ' ',
        Minus => '-',
        Equals => '=',
        Plus => '+',
        OpenBracket => '[',
        CloseBracket => ']',
        OpenCurlyBracket => '{',
        CloseCurlyBracket => '}',
        Backslash => '\\',
        Pipe => '|',
        Semicolon => ';',
        Colon => ':',
        Quote => '\'',
        Backtick => '`',
        Comma => ',',
        Period => '.',
        Slash => '/',
        Questionmark => '?',
        Exclamationmark => '!',
        _ => return None,
    })
}

/// Keys that type a character, as opposed to Enter, arrows, F-keys and so on.
fn types(k: Key) -> bool {
    use Key::*;
    plain_char(k).is_some() || matches!(k, IntlBackslash)
}

struct Held {
    code: &'static str,
    /// Down on the host.
    sent: bool,
    /// Pressed with something else, so letting go isn't a tap.
    used: bool,
}

/// Turns the window's egui events into input for the host.
///
/// Keys go as physical keys, so shortcuts and games work and the host's
/// layout decides what they type. What a key typed goes as text instead when
/// that can't be right: a character outside ASCII (ö on a German keyboard,
/// an accent from a dead key, an input method's commit, a paste), or one
/// Option made on a Mac. Every key press goes one way or the other, never
/// both, so nothing is typed twice.
///
/// Modifiers are held back until something uses them. A Mac's Option is how
/// é gets typed, and Cmd-Tab away from the window shouldn't press Meta on the
/// host; a modifier pressed and let go on its own still goes, as a tap.
#[derive(Default)]
pub struct InputMap {
    pub mac: bool,
    down: Vec<&'static str>,
    /// Pressed keys that went as text or not at all; their release is dropped.
    swallowed: Vec<Key>,
    mods: Vec<Held>,
    /// The modifiers egui last reported, for Copy and Cut, which carry none.
    current: Modifiers,
    /// A typing key just made no text: a dead key, whose accent comes with
    /// whatever the next key types.
    dead: bool,
    skip_text: bool,
    buttons: Vec<Button>,
    /// Where the pointer is in the window, when it's over the picture.
    pub pointer: Option<Pos2>,
    last: Option<(f64, f64)>,
    moved: Option<(f64, f64)>,
    scroll: Option<(f64, f64, bool, Modifiers)>,
    pub preedit: String,
}

impl InputMap {
    pub fn events(&mut self, events: &[Event], video: Rect, px_scale: f32, out: &mut Vec<Input>) {
        let at = |p: Pos2| {
            let f = (p - video.min) / video.size();
            (f.x.clamp(0.0, 1.0) as f64, f.y.clamp(0.0, 1.0) as f64)
        };
        for (i, e) in events.iter().enumerate() {
            match e {
                Event::PointerMoved(p) => {
                    self.pointer = video.contains(*p).then_some(*p);
                    if self.pointer.is_some() || !self.buttons.is_empty() {
                        self.moved = Some(at(*p));
                    }
                }
                Event::PointerGone => self.pointer = None,
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    modifiers,
                } => {
                    let b = match button {
                        egui::PointerButton::Primary => Button::Left,
                        egui::PointerButton::Secondary => Button::Right,
                        egui::PointerButton::Middle => Button::Middle,
                        _ => continue,
                    };
                    let (x, y) = at(*pos);
                    if *pressed && video.contains(*pos) {
                        self.flush(out);
                        self.use_mods(Some(modifiers), out);
                        out.push(Input::Button {
                            b,
                            down: true,
                            x,
                            y,
                        });
                        self.buttons.push(b);
                        self.last = Some((x, y));
                    } else if !*pressed && self.buttons.contains(&b) {
                        self.flush(out);
                        self.buttons.retain(|&o| o != b);
                        out.push(Input::Button {
                            b,
                            down: false,
                            x,
                            y,
                        });
                        self.last = Some((x, y));
                    }
                }
                Event::MouseWheel {
                    unit,
                    delta,
                    modifiers,
                    ..
                } if self.pointer.is_some() => {
                    let (dx, dy, pixels) = match unit {
                        egui::MouseWheelUnit::Point => {
                            (delta.x * px_scale, delta.y * px_scale, true)
                        }
                        egui::MouseWheelUnit::Line => (delta.x, delta.y, false),
                        egui::MouseWheelUnit::Page => (delta.x * 10.0, delta.y * 10.0, false),
                    };
                    if self.scroll.is_some_and(|s| s.2 != pixels) {
                        self.flush(out);
                    }
                    self.flush_move(out);
                    // egui's deltas move the content; the host's scroll the view.
                    let s = self.scroll.get_or_insert((0.0, 0.0, pixels, *modifiers));
                    s.0 -= dx as f64;
                    s.1 -= dy as f64;
                    s.3 = *modifiers;
                }
                Event::ModifiersChanged(m) => {
                    self.current = *m;
                    self.let_go_of_mods(m, out);
                }
                Event::Key {
                    key,
                    physical_key,
                    pressed,
                    modifiers,
                    ..
                } => {
                    self.current = *modifiers;
                    let k = physical_key.unwrap_or(*key);
                    let Some(code) = code(k) else { continue };
                    if kind_of(code).is_some() {
                        self.modifier(code, *pressed, out);
                    } else if !*pressed {
                        self.release(k, code, out);
                    } else {
                        let text = match events.get(i + 1) {
                            Some(Event::Text(t)) => Some(t.as_str()),
                            _ => None,
                        };
                        // AltGr types characters on Linux without egui calling it Alt.
                        let alt = modifiers.alt || self.mods.iter().any(|h| h.code == "AltRight");
                        if as_key(
                            *key,
                            k,
                            text,
                            modifiers.ctrl || modifiers.command || modifiers.mac_cmd,
                            alt,
                            self.dead,
                        ) {
                            self.dead = false;
                            self.skip_text = text.is_some();
                            self.press(code, Some(modifiers), out);
                        } else {
                            self.dead = text.is_none();
                            if !self.swallowed.contains(&k) {
                                self.swallowed.push(k);
                            }
                            self.mods.iter_mut().for_each(|m| m.used = true);
                        }
                    }
                }
                Event::Text(t) => {
                    if !std::mem::take(&mut self.skip_text) {
                        self.text(t, out);
                    }
                }
                Event::Paste(t) => self.text(t, out),
                Event::Ime(egui::ImeEvent::Preedit { text, .. }) => self.preedit = text.clone(),
                Event::Ime(egui::ImeEvent::Commit(t)) => {
                    self.preedit.clear();
                    self.text(t, out);
                }
                // ⌘C and ⌘X reach egui as these, with no key press.
                Event::Copy | Event::Cut => {
                    let (k, code) = if matches!(e, Event::Copy) {
                        (Key::C, "KeyC")
                    } else {
                        (Key::X, "KeyX")
                    };
                    let m = self.current;
                    self.press(code, Some(&m), out);
                    self.release(k, code, out);
                }
                _ => {}
            }
        }
        self.flush(out);
    }

    /// Lets go of everything held on the host: the window lost focus, or
    /// Control went off. No taps for modifiers that never went.
    pub fn release_all(&mut self, out: &mut Vec<Input>) {
        self.flush(out);
        let (x, y) = self.last.unwrap_or((0.5, 0.5));
        for b in self.buttons.drain(..) {
            out.push(Input::Button {
                b,
                down: false,
                x,
                y,
            });
        }
        for code in self.down.drain(..) {
            out.push(Input::Key {
                code: code.into(),
                down: false,
            });
        }
        for m in self.mods.drain(..).filter(|m| m.sent) {
            out.push(Input::Key {
                code: m.code.into(),
                down: false,
            });
        }
        self.swallowed.clear();
        self.preedit.clear();
        self.skip_text = false;
        self.dead = false;
        self.pointer = None;
    }

    fn flush_move(&mut self, out: &mut Vec<Input>) {
        if let Some((x, y)) = self.moved.take() {
            if self.last != Some((x, y)) {
                out.push(Input::Move { x, y });
                self.last = Some((x, y));
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<Input>) {
        self.flush_move(out);
        if let Some((dx, dy, pixels, m)) = self.scroll.take() {
            if dx != 0.0 || dy != 0.0 {
                self.use_mods(Some(&m), out);
                out.push(Input::Scroll { dx, dy, pixels });
            }
        }
    }

    fn text(&mut self, t: &str, out: &mut Vec<Input>) {
        if t.is_empty() {
            return;
        }
        self.flush(out);
        self.mods.iter_mut().for_each(|m| m.used = true);
        out.push(Input::Text { text: t.into() });
    }

    fn press(&mut self, code: &'static str, m: Option<&Modifiers>, out: &mut Vec<Input>) {
        self.flush(out);
        self.use_mods(m, out);
        out.push(Input::Key {
            code: code.into(),
            down: true,
        });
        if !self.down.contains(&code) {
            self.down.push(code);
        }
    }

    fn release(&mut self, k: Key, code: &'static str, out: &mut Vec<Input>) {
        if let Some(i) = self.swallowed.iter().position(|&s| s == k) {
            self.swallowed.remove(i);
        } else if let Some(i) = self.down.iter().position(|&d| d == code) {
            self.flush(out);
            self.down.remove(i);
            out.push(Input::Key {
                code: code.into(),
                down: false,
            });
        }
    }

    fn modifier(&mut self, code: &'static str, pressed: bool, out: &mut Vec<Input>) {
        let i = self.mods.iter().position(|m| m.code == code);
        match (pressed, i) {
            (true, None) => self.mods.push(Held {
                code,
                sent: false,
                used: false,
            }),
            (false, Some(i)) => {
                let m = self.mods.remove(i);
                self.flush(out);
                if !m.sent && !m.used {
                    out.push(Input::Key {
                        code: code.into(),
                        down: true,
                    });
                }
                if m.sent || !m.used {
                    out.push(Input::Key {
                        code: code.into(),
                        down: false,
                    });
                }
            }
            _ => {}
        }
    }

    /// Before a key, click or scroll: the host gets the modifiers held here,
    /// including ones pressed before the window had focus.
    fn use_mods(&mut self, m: Option<&Modifiers>, out: &mut Vec<Input>) {
        if let Some(m) = m {
            for (kind, (left, _)) in KINDS.iter().enumerate() {
                let Some(on) = held(m, kind, self.mac) else {
                    continue;
                };
                let have = self.mods.iter().any(|h| kind_of(h.code) == Some(kind));
                if on && !have {
                    self.mods.push(Held {
                        code: left,
                        sent: false,
                        used: false,
                    });
                } else if !on && have {
                    self.drop_kind(kind, false, out);
                }
            }
        }
        for h in &mut self.mods {
            if !h.sent {
                out.push(Input::Key {
                    code: h.code.into(),
                    down: true,
                });
                h.sent = true;
            }
            h.used = true;
        }
    }

    /// egui says a kind of modifier isn't held any more, though its key's
    /// release may not have come.
    fn let_go_of_mods(&mut self, m: &Modifiers, out: &mut Vec<Input>) {
        for kind in 0..KINDS.len() {
            if held(m, kind, self.mac) == Some(false) {
                self.drop_kind(kind, true, out);
            }
        }
    }

    fn drop_kind(&mut self, kind: usize, tap: bool, out: &mut Vec<Input>) {
        let gone: Vec<&'static str> = self
            .mods
            .iter()
            .filter(|h| kind_of(h.code) == Some(kind))
            .map(|h| h.code)
            .collect();
        for code in gone {
            if tap {
                self.modifier(code, false, out);
            } else if let Some(i) = self.mods.iter().position(|h| h.code == code) {
                if self.mods.remove(i).sent {
                    out.push(Input::Key {
                        code: code.into(),
                        down: false,
                    });
                }
            }
        }
    }
}

/// Whether a key press goes to the host as the key, or (if it typed
/// anything) as its text. `key` is egui's logical key, `physical` where it
/// is on the keyboard.
fn as_key(
    key: Key,
    physical: Key,
    text: Option<&str>,
    shortcut: bool,
    alt: bool,
    after_dead: bool,
) -> bool {
    if shortcut || !types(physical) {
        return true;
    }
    match text {
        // A dead key, or one an input method took: what it makes comes later.
        None => false,
        // A dead ^ then Space types ^, which the Space key alone wouldn't.
        Some(_) if after_dead => false,
        Some(t) if !t.is_ascii() => false,
        // ⌥L is @ on a German Mac; Alt-F on Linux types f and means File.
        Some(t) if alt => {
            let mut c = t.chars();
            matches!((c.next(), c.next(), plain_char(key)), (Some(a), None, Some(b)) if a.to_ascii_lowercase() == b)
        }
        Some(_) => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{pos2, vec2, MouseWheelUnit};

    fn key(k: Key, pressed: bool, m: Modifiers) -> Event {
        Event::Key {
            key: k,
            physical_key: Some(k),
            pressed,
            repeat: false,
            modifiers: m,
        }
    }

    /// A key whose logical key differs from where it is (a German ö sits
    /// where a US keyboard has ;, and egui has no Key for ö).
    fn key_at(logical: Key, physical: Key, pressed: bool, m: Modifiers) -> Event {
        Event::Key {
            key: logical,
            physical_key: Some(physical),
            pressed,
            repeat: false,
            modifiers: m,
        }
    }

    fn text(t: &str) -> Event {
        Event::Text(t.into())
    }

    fn run(map: &mut InputMap, events: &[Event]) -> Vec<String> {
        let mut out = vec![];
        let video = Rect::from_min_size(pos2(100.0, 50.0), vec2(400.0, 200.0));
        map.events(events, video, 2.0, &mut out);
        out.iter()
            .map(|i| serde_json::to_string(i).unwrap())
            .collect()
    }

    fn k(code: &str, down: bool) -> String {
        format!(r#"{{"k":"key","code":"{code}","down":{down}}}"#)
    }

    fn t(text: &str) -> String {
        format!(r#"{{"k":"text","text":"{text}"}}"#)
    }

    const NONE: Modifiers = Modifiers::NONE;
    const SHIFT: Modifiers = Modifiers::SHIFT;
    const ALT: Modifiers = Modifiers::ALT;

    #[test]
    fn plain_letters_go_as_keys_and_their_text_is_dropped() {
        let mut m = InputMap::default();
        let got = run(
            &mut m,
            &[key(Key::A, true, NONE), text("a"), key(Key::A, false, NONE)],
        );
        assert_eq!(got, [k("KeyA", true), k("KeyA", false)]);
        // Shift goes down with the key it changes, and up after.
        let got = run(
            &mut m,
            &[
                key(Key::ShiftLeft, true, NONE),
                Event::ModifiersChanged(SHIFT),
                key(Key::A, true, SHIFT),
                text("A"),
                key(Key::A, false, SHIFT),
                key(Key::ShiftLeft, false, SHIFT),
                Event::ModifiersChanged(NONE),
            ],
        );
        assert_eq!(
            got,
            [
                k("ShiftLeft", true),
                k("KeyA", true),
                k("KeyA", false),
                k("ShiftLeft", false)
            ]
        );
    }

    #[test]
    fn a_held_key_repeats_once_per_repeat() {
        let mut m = InputMap::default();
        let held = Event::Key {
            key: Key::A,
            physical_key: Some(Key::A),
            pressed: true,
            repeat: true,
            modifiers: NONE,
        };
        let got = run(
            &mut m,
            &[
                key(Key::A, true, NONE),
                text("a"),
                held.clone(),
                text("a"),
                held,
                text("a"),
                key(Key::A, false, NONE),
            ],
        );
        assert_eq!(
            got,
            [
                k("KeyA", true),
                k("KeyA", true),
                k("KeyA", true),
                k("KeyA", false)
            ]
        );
    }

    #[test]
    fn letters_outside_ascii_go_as_text_only() {
        let mut m = InputMap::default();
        // ö on a German keyboard, then Ö with Shift: no stray ; or Shift.
        let got = run(
            &mut m,
            &[
                key_at(Key::Semicolon, Key::Semicolon, true, NONE),
                text("ö"),
                key_at(Key::Semicolon, Key::Semicolon, false, NONE),
                key(Key::ShiftLeft, true, NONE),
                Event::ModifiersChanged(SHIFT),
                key_at(Key::Semicolon, Key::Semicolon, true, SHIFT),
                text("Ö"),
                key_at(Key::Semicolon, Key::Semicolon, false, SHIFT),
                key(Key::ShiftLeft, false, SHIFT),
                Event::ModifiersChanged(NONE),
            ],
        );
        assert_eq!(got, [t("ö"), t("Ö")]);
    }

    #[test]
    fn a_dead_key_sends_only_what_it_made() {
        // ⌥E then E on a Mac, without an input method: é and nothing else,
        // and no Alt on the host.
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(
            &mut m,
            &[
                key(Key::AltLeft, true, NONE),
                Event::ModifiersChanged(ALT),
                key(Key::E, true, ALT),
                key(Key::E, false, ALT),
                key(Key::AltLeft, false, ALT),
                Event::ModifiersChanged(NONE),
                key(Key::E, true, NONE),
                text("é"),
                key(Key::E, false, NONE),
            ],
        );
        assert_eq!(got, [t("é")]);
        // A dead ^ on a French keyboard, then Space: just the ^.
        let got = run(
            &mut m,
            &[
                key(Key::OpenBracket, true, NONE),
                key(Key::OpenBracket, false, NONE),
                key(Key::Space, true, NONE),
                text("^"),
                key(Key::Space, false, NONE),
            ],
        );
        assert_eq!(got, [t("^")]);
        // Escape after a dead key goes as Escape.
        let got = run(
            &mut m,
            &[
                key(Key::OpenBracket, true, NONE),
                key(Key::OpenBracket, false, NONE),
                key(Key::Escape, true, NONE),
                key(Key::A, true, NONE),
                text("a"),
            ],
        );
        assert_eq!(got, [k("Escape", true), k("KeyA", true)]);
    }

    #[test]
    fn an_input_method_commits_text() {
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(
            &mut m,
            &[Event::Ime(egui::ImeEvent::Preedit {
                text: "にほ".into(),
                active_range_chars: None,
            })],
        );
        assert!(got.is_empty());
        assert_eq!(m.preedit, "にほ");
        let got = run(
            &mut m,
            &[
                Event::Ime(egui::ImeEvent::Commit("日本".into())),
                key(Key::Enter, false, NONE),
            ],
        );
        assert_eq!(
            got,
            [t("日本")],
            "the Enter that committed it was never pressed on the host"
        );
        assert!(m.preedit.is_empty());
    }

    #[test]
    fn option_letters_on_a_mac_are_typing_and_alt_letters_on_linux_are_shortcuts() {
        // ⌥L on a German Mac types @.
        let mut mac = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(
            &mut mac,
            &[
                key(Key::AltLeft, true, NONE),
                key(Key::L, true, ALT),
                text("@"),
                key(Key::L, false, ALT),
                key(Key::AltLeft, false, ALT),
            ],
        );
        assert_eq!(got, [t("@")]);
        // Alt-F on Linux: the menu, not an f.
        let mut linux = InputMap::default();
        let got = run(
            &mut linux,
            &[
                key(Key::AltLeft, true, NONE),
                key(Key::F, true, ALT),
                text("f"),
                key(Key::F, false, ALT),
                key(Key::AltLeft, false, ALT),
            ],
        );
        assert_eq!(
            got,
            [
                k("AltLeft", true),
                k("KeyF", true),
                k("KeyF", false),
                k("AltLeft", false)
            ]
        );
        // AltGr-Q is @ on a German Linux keyboard, and egui doesn't call it Alt.
        let got = run(
            &mut linux,
            &[
                key(Key::AltRight, true, NONE),
                key(Key::Q, true, NONE),
                text("@"),
                key(Key::Q, false, NONE),
                key(Key::AltRight, false, NONE),
            ],
        );
        assert_eq!(got, [t("@")]);
    }

    #[test]
    fn shortcuts_go_as_keys() {
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let cmd = Modifiers::MAC_CMD | Modifiers::COMMAND;
        // ⌘C reaches egui as Copy with no key press, then the C's release.
        let got = run(
            &mut m,
            &[
                key(Key::SuperLeft, true, NONE),
                Event::ModifiersChanged(cmd),
                Event::Copy,
                key(Key::C, false, cmd),
                key(Key::Z, true, cmd),
                key(Key::Z, false, cmd),
                key(Key::SuperLeft, false, cmd),
                Event::ModifiersChanged(NONE),
            ],
        );
        assert_eq!(
            got,
            [
                k("MetaLeft", true),
                k("KeyC", true),
                k("KeyC", false),
                k("KeyZ", true),
                k("KeyZ", false),
                k("MetaLeft", false)
            ]
        );
        // Control-C for a terminal, from a Mac: a key, though egui gives no text.
        let got = run(
            &mut m,
            &[
                key(Key::ControlLeft, true, NONE),
                key(Key::C, true, Modifiers::CTRL),
                key(Key::C, false, Modifiers::CTRL),
                key(Key::ControlLeft, false, Modifiers::CTRL),
            ],
        );
        assert_eq!(
            got,
            [
                k("ControlLeft", true),
                k("KeyC", true),
                k("KeyC", false),
                k("ControlLeft", false)
            ]
        );
        // Shift with the arrows.
        let got = run(
            &mut m,
            &[
                key(Key::ShiftRight, true, NONE),
                key(Key::ArrowLeft, true, SHIFT),
                key(Key::ArrowLeft, false, SHIFT),
                key(Key::ShiftRight, false, SHIFT),
            ],
        );
        assert_eq!(
            got,
            [
                k("ShiftRight", true),
                k("ArrowLeft", true),
                k("ArrowLeft", false),
                k("ShiftRight", false)
            ]
        );
    }

    #[test]
    fn a_paste_is_typed() {
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(&mut m, &[Event::Paste("cd ~/src\nls".into())]);
        assert_eq!(got, [r#"{"k":"text","text":"cd ~/src\nls"}"#]);
    }

    #[test]
    fn a_modifier_on_its_own_is_a_tap() {
        // Super alone opens GNOME's overview.
        let mut m = InputMap::default();
        let got = run(
            &mut m,
            &[
                key(Key::SuperLeft, true, NONE),
                key(Key::SuperLeft, false, NONE),
            ],
        );
        assert_eq!(got, [k("MetaLeft", true), k("MetaLeft", false)]);
        // On a Mac the modifiers can say it's gone before the key does.
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(
            &mut m,
            &[
                key(Key::SuperLeft, true, NONE),
                Event::ModifiersChanged(NONE),
                key(Key::SuperLeft, false, NONE),
            ],
        );
        assert_eq!(got, [k("MetaLeft", true), k("MetaLeft", false)]);
    }

    #[test]
    fn modifiers_held_before_focus_still_go_and_stray_releases_dont() {
        let mut m = InputMap::default();
        let got = run(
            &mut m,
            &[
                key(Key::B, false, NONE),
                key(Key::A, true, SHIFT),
                text("A"),
            ],
        );
        assert_eq!(got, [k("ShiftLeft", true), k("KeyA", true)]);
        // Losing focus lets go of everything that went down.
        let mut out = vec![];
        m.release_all(&mut out);
        let got: Vec<String> = out
            .iter()
            .map(|i| serde_json::to_string(i).unwrap())
            .collect();
        assert_eq!(got, [k("KeyA", false), k("ShiftLeft", false)]);
    }

    #[test]
    fn leaving_the_window_mid_shortcut_presses_nothing() {
        // ⌘-Tab: Meta never reaches the host, so there's nothing to let go of.
        let mut m = InputMap {
            mac: true,
            ..Default::default()
        };
        let got = run(&mut m, &[key(Key::SuperLeft, true, NONE)]);
        assert!(got.is_empty());
        let mut out = vec![];
        m.release_all(&mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn the_pointer() {
        let mut m = InputMap::default();
        // Outside the picture: nothing. Inside: one move per frame, the last.
        let got = run(&mut m, &[Event::PointerMoved(pos2(20.0, 20.0))]);
        assert!(got.is_empty());
        let got = run(
            &mut m,
            &[
                Event::PointerMoved(pos2(150.0, 60.0)),
                Event::PointerMoved(pos2(200.0, 100.0)),
            ],
        );
        assert_eq!(got, [r#"{"k":"move","x":0.25,"y":0.25}"#]);
        let press = Event::PointerButton {
            pos: pos2(300.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: SHIFT,
        };
        let release = Event::PointerButton {
            pos: pos2(900.0, 150.0),
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: NONE,
        };
        let got = run(
            &mut m,
            &[press, Event::PointerMoved(pos2(900.0, 150.0)), release],
        );
        assert_eq!(
            got,
            [
                k("ShiftLeft", true),
                r#"{"k":"button","b":"left","down":true,"x":0.5,"y":0.5}"#.into(),
                // Dragged off the picture: the release still goes, at its edge.
                r#"{"k":"move","x":1.0,"y":0.5}"#.into(),
                r#"{"k":"button","b":"left","down":false,"x":1.0,"y":0.5}"#.into(),
            ]
        );
        // Shift was down before the window had focus, so only the modifiers
        // say when it's let go.
        assert_eq!(
            run(&mut m, &[Event::ModifiersChanged(NONE)]),
            [k("ShiftLeft", false)]
        );
        // A release with no press here (the press was on the toolbar).
        let got = run(
            &mut m,
            &[Event::PointerButton {
                pos: pos2(300.0, 150.0),
                button: egui::PointerButton::Secondary,
                pressed: false,
                modifiers: NONE,
            }],
        );
        assert!(got.is_empty());
    }

    #[test]
    fn scrolling() {
        let mut m = InputMap::default();
        let wheel = |unit, dy| Event::MouseWheel {
            unit,
            delta: vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
            modifiers: NONE,
        };
        // Not over the picture: nothing.
        assert!(run(&mut m, &[wheel(MouseWheelUnit::Line, -1.0)]).is_empty());
        run(&mut m, &[Event::PointerMoved(pos2(300.0, 150.0))]);
        // A wheel notch down: the content moves up, the view scrolls down.
        assert_eq!(
            run(
                &mut m,
                &[
                    wheel(MouseWheelUnit::Line, -1.0),
                    wheel(MouseWheelUnit::Line, -2.0)
                ]
            ),
            [r#"{"k":"scroll","dx":0.0,"dy":3.0,"pixels":false}"#]
        );
        // A trackpad, in points, scaled to the host's.
        assert_eq!(
            run(&mut m, &[wheel(MouseWheelUnit::Point, 12.25)]),
            [r#"{"k":"scroll","dx":0.0,"dy":-24.5,"pixels":true}"#]
        );
    }

    #[test]
    fn codes() {
        assert_eq!(code(Key::A), Some("KeyA"));
        assert_eq!(code(Key::Num7), Some("Digit7"));
        assert_eq!(code(Key::F12), Some("F12"));
        assert_eq!(code(Key::Backtick), Some("Backquote"));
        assert_eq!(code(Key::Equals), Some("Equal"));
        assert_eq!(code(Key::OpenBracket), Some("BracketLeft"));
        assert_eq!(code(Key::SuperRight), Some("MetaRight"));
        assert_eq!(code(Key::Menu), Some("ContextMenu"));
        assert_eq!(code(Key::F30), None);
    }

    #[test]
    fn fits_the_picture_in_the_window() {
        let area = Rect::from_min_size(pos2(0.0, 40.0), vec2(1000.0, 500.0));
        let r = fit(area, vec2(1920.0, 1080.0), 2.0);
        assert_eq!((r.width(), r.center().y), (889.0, 290.0));
        assert_eq!(r.height(), 500.0);
        let r = fit(area, vec2(400.0, 400.0), 1.0);
        assert_eq!((r.min.x, r.width()), (250.0, 500.0));
    }

    #[test]
    fn shapes_the_window_to_the_picture() {
        let hd = vec2(1920.0, 1080.0);
        // Keeps the width: 1200 wide needs 675 of picture plus the toolbar.
        assert_eq!(shaped_size(vec2(1200.0, 780.0), hd, Some(vec2(2560.0, 1440.0))), Some(vec2(1200.0, 715.0)));
        // Already the right shape.
        assert_eq!(shaped_size(vec2(1200.0, 715.0), hd, None), None);
        // Too tall for the monitor, so the height is capped and the width follows.
        assert_eq!(shaped_size(vec2(1600.0, 600.0), hd, Some(vec2(1440.0, 900.0))), Some(vec2(1351.0, 800.0)));
    }
}
