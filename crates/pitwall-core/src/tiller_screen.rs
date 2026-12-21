//! Watching a Tiller host's screen (Tiller's docs/PROTOCOL.md, "Remote
//! desktop"). A screen gets a stream of its own on the host's iroh
//! connection, started with `screen.open` where a session would say `hello`.
//! The host sends H.264 pictures, decoded here with openh264 on a thread of
//! their own, and takes mouse and key events back as INPUT frames.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{mpsc, watch};

use crate::tiller::{frame, Link, KIND_JSON, KIND_PING, KIND_PONG, MAX_FRAME};

pub const KIND_VIDEO: u8 = 0x07;
pub const KIND_INPUT: u8 = 0x08;

/// Called from other threads when there's something new to show.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// A display the host can share, from `screen.list`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Display {
    pub id: String,
    pub name: String,
    /// In pixels, as captured.
    pub width: u32,
    pub height: u32,
    /// Pixels per point.
    pub scale: f32,
    pub primary: bool,
}

/// The `screen.list` result.
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct Displays {
    pub displays: Vec<Display>,
    /// Whether the host may take mouse and keys at all.
    pub control: bool,
}

/// `screen.open` params.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Open {
    /// Empty for the primary display.
    pub display: String,
    /// The host scales the picture down to fit; 0 for no limit.
    pub max_width: u32,
    pub max_height: u32,
    pub fps: u32,
    /// 0 lets the host pick from the size.
    pub kbps: u32,
    pub control: bool,
}

impl Default for Open {
    fn default() -> Open {
        Open { display: String::new(), max_width: 0, max_height: 0, fps: 30, kbps: 0, control: true }
    }
}

/// The `screen.open` result, and `screen.size` when the picture changes size.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Opened {
    pub display: String,
    /// Of the video, after the host scaled it.
    pub width: u32,
    pub height: u32,
    pub codec: String,
    /// Whether the host takes this viewer's input.
    pub control: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// One INPUT frame. Positions are fractions of the display from the top
/// left; keys are `KeyboardEvent.code` names, so they're physical keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "k", rename_all = "lowercase")]
pub enum Input {
    Move { x: f64, y: f64 },
    Button { b: Button, down: bool, x: f64, y: f64 },
    /// Lines, positive down and right; points when `pixels`.
    Scroll {
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
        #[serde(default)]
        pixels: bool,
    },
    Key { code: String, down: bool },
    Text { text: String },
}

/// A decoded picture, RGBA with opaque alpha.
#[derive(Debug, Clone, PartialEq)]
pub struct Picture {
    pub number: u32,
    pub pts_us: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    pub received: u64,
    pub decoded: u64,
    /// Decoded but replaced by a newer one before the viewer took it.
    pub replaced: u64,
    /// Not decoded: after an error or a backlog, until a keyframe.
    pub skipped: u64,
    pub errors: u64,
    pub keyframes_asked: u64,
}

/// `screen.list` on a session the caller already has.
pub async fn list(link: &Link) -> Result<Displays> {
    let r = link.call("screen.list", json!({})).await?;
    Ok(serde_json::from_value(r)?)
}

/// One connection to a host, kept by a viewer so that switching displays
/// or reopening doesn't dial again.
pub struct Remote {
    conn: iroh::endpoint::Connection,
}

impl Remote {
    /// `relay` is the host's own relay from its pairing code, or "".
    pub async fn connect(addr: &str, relay: &str) -> Result<Remote> {
        Ok(Remote { conn: crate::tiller_iroh::connect(addr, relay).await? })
    }

    pub fn is_open(&self) -> bool {
        self.conn.close_reason().is_none()
    }

    pub fn route(&self) -> Option<crate::tiller_iroh::Route> {
        crate::tiller_iroh::Route::of(&self.conn)
    }

    /// `screen.list`, on a short session of its own.
    pub async fn displays(&self) -> Result<Displays> {
        let (send, recv) = self.conn.open_bi().await.map_err(|e| anyhow!("iroh: {e}"))?;
        list_over(recv, send).await
    }

    pub async fn open(&self, open: &Open, wake: Wake) -> Result<Screen> {
        let (send, recv) = self.conn.open_bi().await.map_err(|e| anyhow!("iroh: {e}"))?;
        Screen::over(recv, send, open, wake).await
    }
}

/// hello, then `screen.list`, then the stream is finished. A [Link] would
/// keep the session open until the host hung up.
pub async fn list_over<R, W>(mut r: R, mut w: W) -> Result<Displays>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    call(&mut r, &mut w, 1, "hello", json!({"client": "pitwall", "version": crate::VERSION, "last_seq": 0})).await?;
    let d = call(&mut r, &mut w, 2, "screen.list", json!({})).await?;
    let _ = w.shutdown().await;
    Ok(serde_json::from_value(d)?)
}

async fn call<R, W>(r: &mut R, w: &mut W, id: u64, method: &str, params: Value) -> Result<Value>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let req = json!({"t": "req", "id": id, "m": method, "p": params});
    w.write_all(&frame(KIND_JSON, req.to_string().as_bytes())).await?;
    w.flush().await?;
    let wait = async {
        loop {
            let Some((kind, body)) = read_frame(r).await? else {
                bail!("tillerd closed the connection");
            };
            if kind == KIND_PING {
                w.write_all(&frame(KIND_PONG, &body)).await?;
                continue;
            }
            let Some(v) = json_of(kind, &body) else { continue };
            if v["t"] == "res" && v["id"] == id {
                return result_of(&v);
            }
        }
    };
    // Long enough for the host to ask its user for permission.
    tokio::time::timeout(Duration::from_secs(30), wait).await.map_err(|_| anyhow!("{method}: no answer from tillerd"))?
}

fn json_of(kind: u8, body: &[u8]) -> Option<Value> {
    (kind == KIND_JSON).then(|| serde_json::from_slice(body).ok()).flatten()
}

fn result_of(v: &Value) -> Result<Value> {
    if v["ok"] == true {
        Ok(v["r"].clone())
    } else {
        bail!("{}", v["err"]["msg"].as_str().unwrap_or("request failed"))
    }
}

/// The next frame as (kind, payload), or None at the end of the stream.
async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<(u8, Vec<u8>)>> {
    let mut len = [0u8; 4];
    match r.read_exact(&mut len).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let len = u32::from_be_bytes(len) as usize;
    if len == 0 || len > MAX_FRAME {
        bail!("bad frame length {len}");
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf).await?;
    let kind = buf.remove(0);
    Ok(Some((kind, buf)))
}

/// A VIDEO payload: `u32 frame number | u8 flags | u64 pts µs | H.264`.
struct Packet {
    number: u32,
    keyframe: bool,
    pts_us: u64,
    h264: Vec<u8>,
}

impl Packet {
    fn parse(mut body: Vec<u8>) -> Option<Packet> {
        if body.len() < 13 {
            return None;
        }
        let number = u32::from_be_bytes(body[0..4].try_into().ok()?);
        let keyframe = body[4] & 1 == 1;
        let pts_us = u64::from_be_bytes(body[5..13].try_into().ok()?);
        body.drain(..13);
        Some(Packet { number, keyframe, pts_us, h264: body })
    }
}

/// How far decoding may fall behind before it skips ahead to a keyframe.
const BACKLOG: usize = 8;

struct Shared {
    picture: Mutex<Option<Picture>>,
    opened: Mutex<Opened>,
    closed: Mutex<Option<String>>,
    received: AtomicU64,
    decoded: AtomicU64,
    replaced: AtomicU64,
    skipped: AtomicU64,
    errors: AtomicU64,
    keyframes_asked: AtomicU64,
    backlog: AtomicUsize,
    next_id: AtomicU64,
    out: mpsc::UnboundedSender<Vec<u8>>,
    wake: Wake,
}

impl Shared {
    fn request(&self, method: &str) {
        let id = self.next_id.fetch_add(1, Relaxed);
        let req = json!({"t": "req", "id": id, "m": method, "p": {}});
        let _ = self.out.send(frame(KIND_JSON, req.to_string().as_bytes()));
    }

    fn ask_keyframe(&self) {
        self.keyframes_asked.fetch_add(1, Relaxed);
        self.request("screen.keyframe");
    }

    /// The first reason sticks: the host's own goes first, just before the
    /// stream ends.
    fn set_closed(&self, why: String) {
        self.closed.lock().unwrap().get_or_insert(why);
        (self.wake)();
    }

    fn put(&self, p: Picture) {
        if self.picture.lock().unwrap().replace(p).is_some() {
            self.replaced.fetch_add(1, Relaxed);
        }
        self.decoded.fetch_add(1, Relaxed);
        (self.wake)();
    }
}

/// A screen being watched. Dropping it closes the stream.
pub struct Screen {
    shared: Arc<Shared>,
    closing: watch::Sender<bool>,
}

impl Screen {
    /// Starts a screen stream on `r`/`w`, a fresh bidirectional stream.
    pub async fn over<R, W>(mut r: R, mut w: W, open: &Open, wake: Wake) -> Result<Screen>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let opened = call(&mut r, &mut w, 1, "screen.open", serde_json::to_value(open)?).await?;
        let opened: Opened = serde_json::from_value(opened)?;
        if !opened.codec.is_empty() && opened.codec != "h264" {
            bail!("the host sends {} video, which pitwall can't show", opened.codec);
        }

        let (out, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            while let Some(f) = out_rx.recv().await {
                if w.write_all(&f).await.is_err() || w.flush().await.is_err() {
                    break;
                }
            }
            let _ = w.shutdown().await;
        });

        let shared = Arc::new(Shared {
            picture: Mutex::default(),
            opened: Mutex::new(opened),
            closed: Mutex::default(),
            received: AtomicU64::new(0),
            decoded: AtomicU64::new(0),
            replaced: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            keyframes_asked: AtomicU64::new(0),
            backlog: AtomicUsize::new(0),
            next_id: AtomicU64::new(2),
            out,
            wake,
        });
        let (closing, closing_rx) = watch::channel(false);
        let (video, video_rx) = std::sync::mpsc::channel();
        let s = shared.clone();
        std::thread::Builder::new().name("tiller-screen-decode".into()).spawn(move || decode_loop(video_rx, &s))?;
        tokio::spawn(read_loop(r, shared.clone(), video, closing_rx));
        Ok(Screen { shared, closing })
    }

    /// The newest picture since the last call, if there is one.
    pub fn picture(&self) -> Option<Picture> {
        self.shared.picture.lock().unwrap().take()
    }

    /// The display and video size, updated by `screen.size`.
    pub fn opened(&self) -> Opened {
        self.shared.opened.lock().unwrap().clone()
    }

    /// Why the stream ended, once it has.
    pub fn closed(&self) -> Option<String> {
        self.shared.closed.lock().unwrap().clone()
    }

    pub fn stats(&self) -> Stats {
        let s = &self.shared;
        Stats {
            received: s.received.load(Relaxed),
            decoded: s.decoded.load(Relaxed),
            replaced: s.replaced.load(Relaxed),
            skipped: s.skipped.load(Relaxed),
            errors: s.errors.load(Relaxed),
            keyframes_asked: s.keyframes_asked.load(Relaxed),
        }
    }

    pub fn input(&self, i: &Input) {
        if let Ok(body) = serde_json::to_vec(i) {
            let _ = self.shared.out.send(frame(KIND_INPUT, &body));
        }
    }

    pub fn keyframe(&self) {
        self.shared.ask_keyframe();
    }

    /// Asks the host to end the stream.
    pub fn close(&self) {
        if !self.closing.send_replace(true) {
            self.shared.request("screen.close");
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        self.close();
    }
}

async fn read_loop<R: AsyncRead + Unpin>(
    mut r: R,
    shared: Arc<Shared>,
    video: std::sync::mpsc::Sender<Packet>,
    mut closing: watch::Receiver<bool>,
) {
    // A host that never answers screen.close would hold the connection open.
    let give_up = async move {
        let _ = closing.wait_for(|c| *c).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
    };
    tokio::pin!(give_up);
    let why = loop {
        let f = tokio::select! {
            f = read_frame(&mut r) => f,
            _ = &mut give_up => break "closed".to_string(),
        };
        match f {
            Ok(Some((KIND_VIDEO, body))) => {
                let Some(p) = Packet::parse(body) else { continue };
                shared.received.fetch_add(1, Relaxed);
                shared.backlog.fetch_add(1, Relaxed);
                if video.send(p).is_err() {
                    break "the decoder stopped".into();
                }
            }
            Ok(Some((KIND_PING, body))) => {
                let _ = shared.out.send(frame(KIND_PONG, &body));
            }
            Ok(Some((kind, body))) => {
                let Some(v) = json_of(kind, &body) else { continue };
                if v["t"] != "evt" {
                    continue;
                }
                match v["e"].as_str() {
                    Some("screen.size") => {
                        if let Ok(o) = serde_json::from_value::<Opened>(v["d"].clone()) {
                            *shared.opened.lock().unwrap() = o;
                            (shared.wake)();
                        }
                    }
                    Some("screen.closed") => {
                        shared.set_closed(v["d"]["reason"].as_str().unwrap_or("the host stopped sharing").into());
                    }
                    _ => {}
                }
            }
            Ok(None) => break "the host ended the stream".into(),
            Err(e) => break format!("{e:#}"),
        }
    };
    shared.set_closed(why);
}

fn decode_loop(rx: std::sync::mpsc::Receiver<Packet>, shared: &Shared) {
    let mut dec = match openh264::decoder::Decoder::new() {
        Ok(d) => d,
        Err(e) => return shared.set_closed(format!("couldn't start the H.264 decoder: {e}")),
    };
    // Pictures after a bad one are built on garbage, so nothing is decoded
    // until the keyframe asked for arrives.
    let mut broken = false;
    while let Ok(p) = rx.recv() {
        let behind = shared.backlog.fetch_sub(1, Relaxed).saturating_sub(1);
        if !p.keyframe && (broken || behind > BACKLOG) {
            if !broken {
                broken = true;
                shared.ask_keyframe();
            }
            shared.skipped.fetch_add(1, Relaxed);
            continue;
        }
        match dec.decode(&p.h264) {
            Ok(Some(yuv)) => {
                use openh264::formats::YUVSource;
                broken = false;
                let (w, h) = yuv.dimensions();
                let mut rgba = vec![0u8; w * h * 4];
                yuv.write_rgba8(&mut rgba);
                shared.put(Picture { number: p.number, pts_us: p.pts_us, width: w as u32, height: h as u32, rgba });
            }
            Ok(None) => broken &= !p.keyframe,
            Err(_) => {
                shared.errors.fetch_add(1, Relaxed);
                // Once per bad run, and again for a keyframe that fails too.
                if !broken || p.keyframe {
                    shared.ask_keyframe();
                }
                broken = true;
            }
        }
    }
}

/// A screen with no host behind it: a made-up desktop drawn and encoded
/// here, for the GUI's screenshot harness and the tests.
#[doc(hidden)]
pub mod demo {
    use super::*;
    use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, UsageType};
    use openh264::formats::{RgbSliceU8, YUVBuffer};

    pub fn displays() -> Displays {
        let d = |id: &str, name: &str, width, height, scale, primary| Display {
            id: id.into(),
            name: name.into(),
            width,
            height,
            scale,
            primary,
        };
        Displays {
            displays: vec![d("1", "Built-in Display", 1920, 1200, 2.0, true), d("2", "Studio Display", 2560, 1440, 1.0, false)],
            control: true,
        }
    }

    /// The largest even size of `w`×`h`'s shape within the limits.
    pub fn fit(w: u32, h: u32, max_w: u32, max_h: u32) -> (u32, u32) {
        let mut s = 1f64;
        if max_w > 0 {
            s = s.min(max_w as f64 / w as f64);
        }
        if max_h > 0 {
            s = s.min(max_h as f64 / h as f64);
        }
        let even = |v: f64| ((v as u32) & !1).max(16);
        (even(w as f64 * s), even(h as f64 * s))
    }

    pub fn encoder() -> Result<Encoder> {
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(6_000_000))
            .max_frame_rate(FrameRate::from_hz(15.0))
            .usage_type(UsageType::ScreenContentRealTime)
            .skip_frames(false);
        Ok(Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?)
    }

    /// RGB, `w`×`h`, as (keyframe, Annex B).
    pub fn encode(enc: &mut Encoder, rgb: &[u8], w: u32, h: u32) -> Result<(bool, Vec<u8>)> {
        let yuv = YUVBuffer::from_rgb8_source(RgbSliceU8::new(rgb, (w as usize, h as usize)));
        let out = enc.encode(&yuv)?;
        let key = matches!(out.frame_type(), openh264::encoder::FrameType::IDR | openh264::encoder::FrameType::I);
        Ok((key, out.to_vec()))
    }

    fn rect(rgb: &mut [u8], w: u32, h: u32, (x0, y0, x1, y1): (f32, f32, f32, f32), c: [u8; 3]) {
        let (wf, hf) = (w as f32, h as f32);
        let (x0, x1) = ((x0 * wf) as u32, ((x1 * wf) as u32).min(w));
        let (y0, y1) = ((y0 * hf) as u32, ((y1 * hf) as u32).min(h));
        for y in y0..y1 {
            let row = (y * w) as usize * 3;
            for x in x0..x1 {
                rgb[row + x as usize * 3..][..3].copy_from_slice(&c);
            }
        }
    }

    /// A desktop: wallpaper, a document window, a terminal and a dock.
    pub fn desktop(w: u32, h: u32) -> Vec<u8> {
        let mut rgb = vec![0u8; (w * h * 3) as usize];
        for y in 0..h {
            let t = y as f32 / h as f32;
            let c = [(24.0 + 40.0 * t) as u8, (64.0 - 20.0 * t) as u8, (92.0 + 30.0 * t) as u8];
            for x in 0..w {
                rgb[((y * w + x) * 3) as usize..][..3].copy_from_slice(&c);
            }
        }
        rect(&mut rgb, w, h, (0.0, 0.0, 1.0, 0.03), [28, 29, 31]);
        rect(&mut rgb, w, h, (0.08, 0.10, 0.58, 0.72), [236, 236, 234]);
        rect(&mut rgb, w, h, (0.08, 0.10, 0.58, 0.15), [212, 212, 208]);
        for (i, c) in [[236, 95, 90], [240, 161, 60], [140, 208, 92]].into_iter().enumerate() {
            let x = 0.095 + i as f32 * 0.018;
            rect(&mut rgb, w, h, (x, 0.118, x + 0.01, 0.132), c);
        }
        for i in 0..9 {
            let y = 0.20 + i as f32 * 0.05;
            let len = [0.42, 0.38, 0.45, 0.30, 0.40, 0.44, 0.26, 0.41, 0.35][i];
            rect(&mut rgb, w, h, (0.11, y, 0.11 + len, y + 0.018), [150, 150, 146]);
        }
        rect(&mut rgb, w, h, (0.52, 0.30, 0.94, 0.86), [21, 22, 23]);
        rect(&mut rgb, w, h, (0.52, 0.30, 0.94, 0.34), [45, 48, 50]);
        for i in 0..8 {
            let y = 0.38 + i as f32 * 0.055;
            let len = [0.20, 0.32, 0.14, 0.27, 0.36, 0.18, 0.30, 0.10][i];
            rect(&mut rgb, w, h, (0.54, y, 0.54 + len, y + 0.02), [43, 196, 174]);
        }
        rect(&mut rgb, w, h, (0.30, 0.91, 0.70, 0.98), [52, 54, 58]);
        for i in 0..8 {
            let x = 0.315 + i as f32 * 0.048;
            let c = [[236, 95, 90], [240, 161, 60], [140, 208, 92], [43, 196, 174], [90, 140, 230], [170, 110, 220], [230, 230, 230], [120, 120, 120]][i];
            rect(&mut rgb, w, h, (x, 0.922, x + 0.036, 0.968), c);
        }
        rgb
    }

    /// The pointer, as a small arrow at (x, y) in fractions.
    fn pointer(rgb: &mut [u8], w: u32, h: u32, x: f64, y: f64) {
        let (px, py) = ((x * w as f64) as i64, (y * h as f64) as i64);
        let size = (h / 40).max(8) as i64;
        for dy in 0..size {
            for dx in 0..=dy / 2 + 1 {
                let (xx, yy) = (px + dx, py + dy);
                if xx < 0 || yy < 0 || xx >= w as i64 || yy >= h as i64 {
                    continue;
                }
                let edge = dx == 0 || dx == dy / 2 + 1 || dy == size - 1;
                let c = if edge { [0, 0, 0] } else { [255, 255, 255] };
                rgb[((yy as u32 * w + xx as u32) * 3) as usize..][..3].copy_from_slice(&c);
            }
        }
    }

    /// Opens a demo screen.
    pub async fn open(open: &Open, wake: Wake) -> Result<Screen> {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (cr, cw) = tokio::io::split(client);
        let (sr, sw) = tokio::io::split(server);
        tokio::spawn(async move {
            let _ = serve(sr, sw).await;
        });
        Screen::over(cr, cw, open, wake).await
    }

    async fn serve<R, W>(mut r: R, mut w: W) -> Result<()>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin,
    {
        let Some((_, body)) = read_frame(&mut r).await? else { return Ok(()) };
        let req: Value = serde_json::from_slice(&body)?;
        let open: Open = serde_json::from_value(req["p"].clone()).unwrap_or_default();
        let all = displays();
        let d = all.displays.iter().find(|d| d.id == open.display).unwrap_or(&all.displays[0]).clone();
        let (vw, vh) = fit(d.width, d.height, open.max_width, open.max_height);
        let opened = Opened { display: d.id.clone(), width: vw, height: vh, codec: "h264".into(), control: open.control };
        let res = json!({"t": "res", "id": req["id"], "ok": true, "r": opened});
        w.write_all(&frame(KIND_JSON, res.to_string().as_bytes())).await?;

        // The viewer's pointer is drawn into the picture, as a real host's is.
        let (tx, mut rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok(Some(f)) = read_frame(&mut r).await {
                if tx.send(f).is_err() {
                    break;
                }
            }
        });
        let mut enc = encoder()?;
        let base = desktop(vw, vh);
        let (mut px, mut py) = (0.45, 0.42);
        let (mut n, mut dirty) = (0u32, true);
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        loop {
            tokio::select! {
                f = rx.recv() => {
                    let Some((kind, body)) = f else { return Ok(()) };
                    if kind == KIND_INPUT {
                        if let Ok(Input::Move { x, y } | Input::Button { x, y, .. }) = serde_json::from_slice(&body) {
                            (px, py, dirty) = (x, y, true);
                        }
                    } else if let Some(v) = json_of(kind, &body) {
                        let res = json!({"t": "res", "id": v["id"], "ok": true, "r": {}});
                        w.write_all(&frame(KIND_JSON, res.to_string().as_bytes())).await?;
                        match v["m"].as_str() {
                            Some("screen.keyframe") => enc.force_intra_frame(),
                            Some("screen.close") => {
                                let ev = json!({"t": "evt", "seq": 0, "e": "screen.closed", "d": {"reason": "the client closed it"}});
                                w.write_all(&frame(KIND_JSON, ev.to_string().as_bytes())).await?;
                                return Ok(w.shutdown().await?);
                            }
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    // A real host sends nothing while the screen is still.
                    if !std::mem::take(&mut dirty) && n > 0 {
                        continue;
                    }
                    let mut rgb = base.clone();
                    pointer(&mut rgb, vw, vh, px, py);
                    let (key, h264) = encode(&mut enc, &rgb, vw, vh)?;
                    w.write_all(&video_frame(n, key, n as u64 * 100_000, &h264)).await?;
                    n += 1;
                }
            }
        }
    }

    pub fn video_frame(n: u32, keyframe: bool, pts_us: u64, h264: &[u8]) -> Vec<u8> {
        let mut p = Vec::with_capacity(13 + h264.len());
        p.extend_from_slice(&n.to_be_bytes());
        p.push(keyframe as u8);
        p.extend_from_slice(&pts_us.to_be_bytes());
        p.extend_from_slice(h264);
        frame(KIND_VIDEO, &p)
    }
}

#[cfg(test)]
mod tests {
    use super::demo::{desktop, encode, encoder, video_frame};
    use super::*;
    use tokio::io::{ReadHalf, WriteHalf};
    use tokio::sync::Notify;

    type HostR = ReadHalf<tokio::io::DuplexStream>;
    type HostW = WriteHalf<tokio::io::DuplexStream>;

    fn waker() -> (Wake, Arc<Notify>) {
        let n = Arc::new(Notify::new());
        let n2 = n.clone();
        (Arc::new(move || n2.notify_one()), n)
    }

    async fn until<T>(n: &Notify, mut check: impl FnMut() -> Option<T>) -> T {
        let end = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = check() {
                return v;
            }
            if tokio::time::timeout_at(end, n.notified()).await.is_err() {
                panic!("timed out");
            }
        }
    }

    /// The next JSON request from the client, skipping input frames into `inputs`.
    async fn next_request(r: &mut HostR, inputs: &mut Vec<String>) -> Value {
        loop {
            let f = tokio::time::timeout(Duration::from_secs(10), read_frame(r)).await.expect("no request");
            let (kind, body) = f.unwrap().expect("stream ended");
            match kind {
                KIND_INPUT => inputs.push(String::from_utf8(body).unwrap()),
                KIND_JSON => return serde_json::from_slice(&body).unwrap(),
                _ => {}
            }
        }
    }

    async fn send(w: &mut HostW, v: Value) {
        w.write_all(&frame(KIND_JSON, v.to_string().as_bytes())).await.unwrap();
    }

    fn pixel(p: &Picture, x: f32, y: f32) -> [u8; 3] {
        let (x, y) = ((x * p.width as f32) as usize, (y * p.height as f32) as usize);
        let i = (y * p.width as usize + x) * 4;
        [p.rgba[i], p.rgba[i + 1], p.rgba[i + 2]]
    }

    fn near(a: [u8; 3], b: [u8; 3]) -> bool {
        a.iter().zip(b).all(|(a, b)| a.abs_diff(b) <= 14)
    }

    async fn opened(max: (u32, u32)) -> (Screen, Arc<Notify>, HostR, HostW) {
        let (client, server) = tokio::io::duplex(1 << 20);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let (wake, n) = waker();
        let open = Open { max_width: max.0, max_height: max.1, ..Default::default() };
        let host = async {
            let req = next_request(&mut sr, &mut vec![]).await;
            assert_eq!(req["m"], "screen.open");
            assert_eq!(req["p"]["max_width"], max.0);
            assert_eq!(req["p"]["fps"], 30);
            assert_eq!(req["p"]["control"], true);
            let r = json!({"display": "main", "width": 320, "height": 240, "codec": "h264", "control": true});
            send(&mut sw, json!({"t": "res", "id": req["id"], "ok": true, "r": r})).await;
        };
        let (screen, ()) = tokio::join!(Screen::over(cr, cw, &open, wake), host);
        (screen.unwrap(), n, sr, sw)
    }

    #[tokio::test]
    async fn watches_a_screen() {
        let (screen, n, mut sr, mut sw) = opened((640, 480)).await;
        assert_eq!((screen.opened().width, screen.opened().height), (320, 240));

        let mut enc = encoder().unwrap();
        let base = desktop(320, 240);
        let (key, h264) = encode(&mut enc, &base, 320, 240).unwrap();
        assert!(key, "the first picture is a keyframe");
        sw.write_all(&video_frame(0, true, 0, &h264)).await.unwrap();
        let p = until(&n, || screen.picture()).await;
        assert_eq!((p.number, p.width, p.height), (0, 320, 240));
        assert!(near(pixel(&p, 0.3, 0.68), [236, 236, 234]), "{:?}", pixel(&p, 0.3, 0.68));
        assert!(near(pixel(&p, 0.8, 0.83), [21, 22, 23]), "{:?}", pixel(&p, 0.8, 0.83));

        // A damaged picture: the client asks for a keyframe and shows
        // nothing more until it comes.
        let mut moved = base.clone();
        moved[..320 * 3 * 40].fill(200);
        let (_, mut bad) = encode(&mut enc, &moved, 320, 240).unwrap();
        let mid = bad.len() / 2;
        for b in &mut bad[8..mid] {
            *b ^= 0x5a;
        }
        sw.write_all(&video_frame(1, false, 1, &bad)).await.unwrap();
        let mut inputs = vec![];
        let req = next_request(&mut sr, &mut inputs).await;
        assert_eq!(req["m"], "screen.keyframe");
        assert!(screen.stats().errors >= 1);
        let (key, h264) = encode(&mut enc, &base, 320, 240).unwrap();
        assert!(!key);
        sw.write_all(&video_frame(2, false, 2, &h264)).await.unwrap();
        enc.force_intra_frame();
        let (key, h264) = encode(&mut enc, &moved, 320, 240).unwrap();
        assert!(key);
        sw.write_all(&video_frame(3, true, 3, &h264)).await.unwrap();
        let p = until(&n, || screen.picture()).await;
        assert_eq!(p.number, 3);
        assert!(near(pixel(&p, 0.5, 0.05), [200, 200, 200]), "{:?}", pixel(&p, 0.5, 0.05));
        let s = screen.stats();
        assert_eq!((s.skipped, s.keyframes_asked), (1, 1), "{s:?}");

        // The host's display changed size: screen.size, then a keyframe.
        let size = json!({"display": "main", "width": 640, "height": 360, "codec": "h264", "control": true});
        send(&mut sw, json!({"t": "evt", "seq": 0, "e": "screen.size", "d": size})).await;
        let (key, h264) = encode(&mut enc, &desktop(640, 360), 640, 360).unwrap();
        assert!(key);
        sw.write_all(&video_frame(4, true, 4, &h264)).await.unwrap();
        let p = until(&n, || screen.picture()).await;
        assert_eq!((p.number, p.width, p.height), (4, 640, 360));
        assert_eq!(screen.opened().width, 640);

        for i in [
            Input::Move { x: 0.25, y: 0.5 },
            Input::Button { b: Button::Left, down: true, x: 0.25, y: 0.5 },
            Input::Scroll { dx: 0.0, dy: 3.0, pixels: false },
            Input::Scroll { dx: 1.5, dy: -24.5, pixels: true },
            Input::Key { code: "KeyA".into(), down: true },
            Input::Text { text: "héllo".into() },
        ] {
            screen.input(&i);
        }
        screen.close();
        let req = next_request(&mut sr, &mut inputs).await;
        assert_eq!(req["m"], "screen.close");
        assert_eq!(
            inputs,
            [
                r#"{"k":"move","x":0.25,"y":0.5}"#,
                r#"{"k":"button","b":"left","down":true,"x":0.25,"y":0.5}"#,
                r#"{"k":"scroll","dx":0.0,"dy":3.0,"pixels":false}"#,
                r#"{"k":"scroll","dx":1.5,"dy":-24.5,"pixels":true}"#,
                r#"{"k":"key","code":"KeyA","down":true}"#,
                r#"{"k":"text","text":"héllo"}"#,
            ]
        );
        send(&mut sw, json!({"t": "res", "id": req["id"], "ok": true, "r": {}})).await;
        send(&mut sw, json!({"t": "evt", "seq": 0, "e": "screen.closed", "d": {"reason": "the client closed it"}})).await;
        sw.shutdown().await.unwrap();
        let why = until(&n, || screen.closed()).await;
        assert_eq!(why, "the client closed it");

        // Dropping the screen finishes its side of the stream.
        drop(screen);
        let end = tokio::time::timeout(Duration::from_secs(5), async {
            while read_frame(&mut sr).await.unwrap().is_some() {}
        });
        end.await.expect("the client's side of the stream stayed open");
    }

    #[tokio::test]
    async fn a_refusal_is_an_error() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let host = async {
            let req = next_request(&mut sr, &mut vec![]).await;
            let err = json!({"code": "denied", "msg": "pair this device first"});
            send(&mut sw, json!({"t": "res", "id": req["id"], "ok": false, "err": err})).await;
        };
        let open = Open::default();
        let (r, ()) = tokio::join!(Screen::over(cr, cw, &open, waker().0), host);
        assert_eq!(r.err().unwrap().to_string(), "pair this device first");
    }

    #[tokio::test]
    async fn lists_displays_on_a_short_session() {
        let (client, server) = tokio::io::duplex(1 << 16);
        let (cr, cw) = tokio::io::split(client);
        let (mut sr, mut sw) = tokio::io::split(server);
        let host = async {
            let hello = next_request(&mut sr, &mut vec![]).await;
            assert_eq!(hello["m"], "hello");
            assert_eq!(hello["p"]["last_seq"], 0);
            send(&mut sw, json!({"t": "res", "id": hello["id"], "ok": true, "r": {"seq": 9}})).await;
            send(&mut sw, json!({"t": "evt", "seq": 10, "e": "agent.state", "d": {}})).await;
            let list = next_request(&mut sr, &mut vec![]).await;
            assert_eq!(list["m"], "screen.list");
            let r = json!({"displays": [{"id": "1", "name": "Built-in", "width": 3024, "height": 1964, "scale": 2.0, "primary": true}], "control": false});
            send(&mut sw, json!({"t": "res", "id": list["id"], "ok": true, "r": r})).await;
            // Then the client is done with the session.
            assert!(read_frame(&mut sr).await.unwrap().is_none());
        };
        let (d, ()) = tokio::join!(list_over(cr, cw), host);
        let d = d.unwrap();
        assert!(!d.control);
        assert_eq!((d.displays[0].name.as_str(), d.displays[0].scale), ("Built-in", 2.0));
    }

    #[tokio::test]
    async fn the_demo_draws_the_pointer_where_it_is_moved() {
        let (wake, n) = waker();
        let open = Open { max_width: 800, max_height: 800, ..Default::default() };
        let screen = demo::open(&open, wake).await.unwrap();
        assert_eq!((screen.opened().width, screen.opened().height), (800, 500));
        let p = until(&n, || screen.picture()).await;
        assert_eq!((p.width, p.height), (800, 500));
        screen.input(&Input::Move { x: 0.02, y: 0.5 });
        let p = until(&n, || screen.picture().filter(|p| p.number > 0)).await;
        // Just inside the arrow's tip, which is white.
        assert!(near(pixel(&p, 0.0215, 0.515), [255, 255, 255]), "{:?}", pixel(&p, 0.0215, 0.515));
        screen.close();
        assert_eq!(until(&n, || screen.closed()).await, "the client closed it");
    }

    #[test]
    fn fits_within_limits() {
        assert_eq!(demo::fit(1920, 1200, 0, 0), (1920, 1200));
        assert_eq!(demo::fit(1920, 1200, 1000, 1000), (1000, 624));
        assert_eq!(demo::fit(1920, 1200, 3000, 601), (960, 600));
    }
}

/// Watches a real tillerd's screen and saves the first picture. View only:
/// nothing here moves the host's mouse or types on it. Run with
/// `TILLER_TICKET=tiller://... SCREEN_SHOT=/tmp/screen.bmp cargo test -p pitwall-core
/// live_screen -- --ignored --nocapture`, with PITWALL_HOME somewhere disposable
/// since pairing saves the host's key there.
#[cfg(test)]
mod live {
    use super::*;
    use crate::tiller::TillerHost;

    fn save_bmp(path: &str, p: &Picture) -> std::io::Result<()> {
        let (w, h) = (p.width as usize, p.height as usize);
        let row = (w * 3).div_ceil(4) * 4;
        let mut out = Vec::with_capacity(54 + row * h);
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&((54 + row * h) as u32).to_le_bytes());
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
                let i = (y * w + x) * 4;
                out.extend_from_slice(&[p.rgba[i + 2], p.rgba[i + 1], p.rgba[i]]);
            }
            out.extend(std::iter::repeat_n(0, row - w * 3));
        }
        std::fs::write(path, out)
    }

    #[tokio::test]
    #[ignore = "needs a running tillerd that can share its screen"]
    async fn live_screen() {
        let ticket = std::env::var("TILLER_TICKET").expect("TILLER_TICKET");
        let t = crate::tiller_iroh::parse_ticket(&ticket).unwrap();
        let h = TillerHost::from_ticket(&t);
        drop(crate::tiller::Link::pair(&h, &t.code).await.unwrap());
        let started = std::time::Instant::now();
        let remote = Remote::connect(&h.addr, &h.relay).await.unwrap();
        println!("displays: {:?}", remote.displays().await);
        let n = Arc::new(tokio::sync::Notify::new());
        let n2 = n.clone();
        let open = Open { max_width: 1600, max_height: 1000, control: false, ..Default::default() };
        let screen = remote.open(&open, Arc::new(move || n2.notify_one())).await.unwrap();
        println!("opened {:?} after {:?}", screen.opened(), started.elapsed());
        let p = loop {
            if let Some(p) = screen.picture() {
                break p;
            }
            assert!(screen.closed().is_none(), "{:?}", screen.closed());
            let wait = tokio::time::timeout(Duration::from_secs(15), n.notified());
            wait.await.expect("no picture in 15 s");
        };
        let lit = p.rgba.chunks(4).filter(|px| px[..3].iter().any(|&c| c > 16)).count();
        let lit = lit * 100 / (p.rgba.len() / 4);
        println!("first picture {}x{} after {:?}, {lit}% not black", p.width, p.height, started.elapsed());
        if let Ok(path) = std::env::var("SCREEN_SHOT") {
            save_bmp(&path, &p).unwrap();
        }
        tokio::time::sleep(Duration::from_secs(3)).await;
        screen.close();
        let why = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                if let Some(why) = screen.closed() {
                    break why;
                }
                n.notified().await;
            }
        })
        .await
        .expect("the host didn't end the stream");
        println!("closed: {why}; {:?}", screen.stats());
    }
}
