//! Island - a Dynamic Island style recording overlay (Rust / egui), a 1:1 port of island.py
//!
//! Controls (global, work in any app):
//!   Hold Insert        -> the pill slides down; release -> it hides
//!   Shift + Insert     -> dock / undock the pill at the top (stays visible)
//!   Shift+Alt+Insert   -> open / close the settings bar under the pill
//!
//!   Ctrl + PageUp      -> start recording; while recording: pause / unpause
//!   Ctrl + PageDown    -> stop recording
//!
//! The blip on the left of the pill shows the state:
//!   idle       muted gray
//!   recording  red, slowly breathing
//!   paused     yellow, steady
//!
//! With the settings bar open:
//!   Bar layout: [ resolution | Quality + level | fps ]
//!   Click any of the three -> a dropdown opens, click an item
//!   Mouse wheel over a segment -> step that setting up / down
//!
//! The window never moves. Everything is drawn inside it and animated with
//! ease-in-out tweens; frames are paced by vsync, so it follows your refresh rate.

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

use std::f32::consts::PI;
use std::io::Write;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, pos2, vec2, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId,
    Galley, Painter, Pos2, Rect, Shape, Stroke, StrokeKind,
};

// ---------------------------------------------------------------- diagnostics
/// Write diagnostics to a file even in Windows release builds (where the console is hidden).
fn diagnostic_log_path() -> std::path::PathBuf {
    std::env::temp_dir().join("island-crash.log")
}

fn log_diagnostic(message: &str) {
    let path = diagnostic_log_path();
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{:?}] {message}", SystemTime::now());
    }
}

fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        log_diagnostic(&format!("PANIC: {info}\n{backtrace}"));
    }));
}

// ---------------------------------------------------------------- settings
const RESOLUTIONS: [&str; 4] = ["720P", "1080P", "1440P", "4K"];
const QUALITIES: [&str; 3] = ["Low", "Medium", "High"];
const FPS: [u32; 4] = [24, 30, 60, 120];

const FLASH_ON_CHANGE: bool = true; // briefly show the pill when recording state changes
const FLASH_SECONDS: f64 = 2.2;
const BREATH_PERIOD: f64 = 2.8; // seconds per breath of the recording blip

const TOP_MARGIN: f32 = 10.0;
const BARS: usize = 3; // waveform bars in the pill

const ACCENT: Color32 = Color32::from_rgb(255, 159, 10); // orange
const BLIP_IDLE: Color32 = Color32::from_rgb(120, 120, 128); // muted
const BLIP_REC: Color32 = Color32::from_rgb(255, 59, 48); // red
const BLIP_PAUSED: Color32 = Color32::from_rgb(255, 204, 10); // yellow

// window / layout (same numbers as the Python version)
const W: f32 = 480.0;
const H: f32 = 300.0;
const PILL_W: f32 = 152.0;
const PILL_H: f32 = 34.0;
const BAR_W: f32 = 420.0;
const BAR_H: f32 = 44.0;
const ROW_H: f32 = 30.0;

/// Qt point sizes at 96 dpi -> pixels (egui sizes are in px).
const fn pt(p: f32) -> f32 {
    p * 4.0 / 3.0
}

/// Cap height of Segoe UI as a fraction of the font size (used to center text optically).
const CAP: f32 = 0.70;

fn rgba(r: u8, g: u8, b: u8, a: u8) -> Color32 {
    Color32::from_rgba_unmultiplied(r, g, b, a)
}

fn white(a: u8) -> Color32 {
    rgba(255, 255, 255, a)
}

fn with_alpha(c: Color32, a: u8) -> Color32 {
    rgba(c.r(), c.g(), c.b(), a)
}

fn lerp_color(a: Color32, b: Color32, t: f32) -> Color32 {
    let l = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgb(l(a.r(), b.r()), l(a.g(), b.g()), l(a.b(), b.b()))
}

fn cr(radius: f32) -> CornerRadius {
    CornerRadius::same(radius.round().clamp(0.0, 255.0) as u8)
}

// ---------------------------------------------------------------- tween
/// Cubic ease-in-out: slow start, fast middle, slow end.
fn ease_in_out(p: f64) -> f64 {
    if p < 0.5 {
        4.0 * p * p * p
    } else {
        1.0 - (-2.0 * p + 2.0).powi(3) / 2.0
    }
}

/// Time-based eased value. Re-targetable mid-flight without jumping.
#[derive(Clone, Copy)]
struct Tween {
    x: f64,
    start: f64,
    target: f64,
    t0: f64,
    dur: f64,
    active: bool,
}

impl Tween {
    fn new(v: f64) -> Self {
        Self { x: v, start: v, target: v, t0: 0.0, dur: 0.3, active: false }
    }

    /// Ease from the current value to `target`. If `scaled`, a shorter trip
    /// (e.g. reversing halfway) takes proportionally less time.
    fn go(&mut self, target: f64, dur: f64, now: f64, scaled: bool) {
        self.start = self.x;
        self.target = target;
        self.t0 = now;
        let dist = (target - self.x).abs();
        self.dur = if scaled { dur * dist.clamp(0.25, 1.0) } else { dur };
        self.active = dist > 1e-6;
        if !self.active {
            self.x = target;
        }
    }

    fn snap(&mut self, v: f64) {
        self.x = v;
        self.start = v;
        self.target = v;
        self.active = false;
    }

    fn step(&mut self, now: f64) {
        if !self.active {
            return;
        }
        let p = if self.dur > 0.0 { (now - self.t0) / self.dur } else { 1.0 };
        if p >= 1.0 {
            self.x = self.target;
            self.active = false;
        } else {
            self.x = self.start + (self.target - self.start) * ease_in_out(p);
        }
    }
}

// ---------------------------------------------------------------- hotkeys
#[derive(Clone, Copy, Debug)]
enum Cmd {
    HoldDown,
    HoldUp,
    ToggleDock,
    ToggleSettings,
    RecToggle, // Ctrl+PageUp   : start / pause / resume
    RecStop,   // Ctrl+PageDown : stop
}

#[derive(PartialEq, Clone, Copy)]
enum InsertMode {
    None,
    Hold,
    Dock,
    Settings,
}

/// Global key hook (non-suppressing, like the `keyboard` library in the Python version).
fn spawn_hotkeys(tx: Sender<Cmd>, ctx: egui::Context) {
    use rdev::{EventType, Key};

    std::thread::spawn(move || {
        let (mut shift, mut alt, mut ctrl) = (false, false, false);
        let mut insert_down = false;
        let mut mode = InsertMode::None;
        let (mut pgup_held, mut pgdn_held) = (false, false);

        let send = {
            let tx = tx.clone();
            let ctx = ctx.clone();
            move |c: Cmd| {
                let _ = tx.send(c);
                ctx.request_repaint(); // wake the UI even when it's idle / hidden
            }
        };

        let result = rdev::listen(move |ev| match ev.event_type {
            EventType::KeyPress(key) => match key {
                Key::ShiftLeft | Key::ShiftRight => shift = true,
                Key::Alt | Key::AltGr => alt = true,
                Key::ControlLeft | Key::ControlRight => ctrl = true,
                Key::Insert => {
                    if insert_down {
                        return; // ignore key auto-repeat
                    }
                    insert_down = true;
                    if shift && alt {
                        mode = InsertMode::Settings;
                        send(Cmd::ToggleSettings);
                    } else if shift {
                        mode = InsertMode::Dock;
                        send(Cmd::ToggleDock);
                    } else {
                        mode = InsertMode::Hold;
                        send(Cmd::HoldDown);
                    }
                }
                Key::PageUp => {
                    if !pgup_held {
                        pgup_held = true;
                        if ctrl {
                            send(Cmd::RecToggle);
                        }
                    }
                }
                Key::PageDown => {
                    if !pgdn_held {
                        pgdn_held = true;
                        if ctrl {
                            send(Cmd::RecStop);
                        }
                    }
                }
                _ => {}
            },
            EventType::KeyRelease(key) => match key {
                Key::ShiftLeft | Key::ShiftRight => shift = false,
                Key::Alt | Key::AltGr => alt = false,
                Key::ControlLeft | Key::ControlRight => ctrl = false,
                Key::Insert => {
                    insert_down = false;
                    if mode == InsertMode::Hold {
                        send(Cmd::HoldUp);
                    }
                    mode = InsertMode::None;
                }
                Key::PageUp => pgup_held = false,
                Key::PageDown => pgdn_held = false,
                _ => {}
            },
            _ => {}
        });
        if let Err(e) = result {
            log_diagnostic(&format!("Global keyboard listener failed: {e:?}"));
        }
    });
}

// ---------------------------------------------------------------- drawing helpers
fn shadow(p: &Painter, rect: Rect, radius: f32, strength: f32) {
    for i in (1..=6).rev() {
        let i = i as f32;
        let r = Rect::from_min_max(
            pos2(rect.min.x - i, rect.min.y - i + 3.0),
            pos2(rect.max.x + i, rect.max.y + i + 3.0),
        );
        p.rect_filled(r, cr(radius + i), Color32::from_black_alpha((14.0 * strength) as u8));
    }
}

/// Vertical gradient inside a rounded rect (drawn as thin clipped bands).
fn grad_rounded(p: &Painter, rect: Rect, radius: f32, top: Color32, bottom: Color32) {
    let n = (rect.height() / 2.0).ceil().max(1.0) as usize;
    for k in 0..n {
        let t0 = k as f32 / n as f32;
        let t1 = (k + 1) as f32 / n as f32;
        let band = Rect::from_min_max(
            pos2(rect.min.x - 2.0, rect.min.y + rect.height() * t0),
            pos2(rect.max.x + 2.0, rect.min.y + rect.height() * t1),
        );
        let col = lerp_color(top, bottom, (t0 + t1) / 2.0);
        p.with_clip_rect(band.intersect(p.clip_rect()))
            .rect_filled(rect, cr(radius), col);
    }
}

fn baseline_of(g: &Galley) -> f32 {
    g.rows
        .first()
        .and_then(|r| r.row.glyphs.first().map(|gl| r.pos.y + gl.pos.y))
        .unwrap_or(0.0)
}

fn text_w(p: &Painter, font: &FontId, s: &str) -> f32 {
    p.layout_no_wrap(s.to_string(), font.clone(), Color32::WHITE).size().x
}

/// Draw text with its left edge at `x` and its baseline at `base`.
fn text_base(p: &Painter, font: &FontId, color: Color32, s: &str, x: f32, base: f32) {
    let g = p.layout_no_wrap(s.to_string(), font.clone(), color);
    let asc = baseline_of(&g);
    p.galley(pos2(x, base - asc), g, color);
}

/// Draw text with its left edge at `x` and its cap-height centered on `cy`.
fn text_at(p: &Painter, font: &FontId, color: Color32, s: &str, x: f32, cy: f32) {
    text_base(p, font, color, s, x, cy + font.size * CAP / 2.0);
}

fn chevron(p: &Painter, cx: f32, cy: f32, color: Color32, up: bool) {
    let d = if up { -1.0 } else { 1.0 };
    p.add(Shape::line(
        vec![
            pos2(cx - 4.0, cy - 2.0 * d),
            pos2(cx, cy + 2.0 * d),
            pos2(cx + 4.0, cy - 2.0 * d),
        ],
        Stroke::new(1.6, color),
    ));
}

/// Center [text + chevron] as one group inside the segment.
fn draw_segment(p: &Painter, seg: Rect, text: &str, font: &FontId, color: Color32, open: bool) {
    let tw = text_w(p, font, text);
    let (gap, cw) = (7.0, 9.0);
    let total = tw + gap + cw;
    let x = seg.center().x - total / 2.0;
    let cy = seg.center().y;
    text_at(p, font, color, text, x, cy);
    chevron(p, x + tw + gap + cw / 2.0, cy, with_alpha(color, 150), open);
}

/// Center several text parts plus a chevron as one group in a segment.
/// All parts share the first part's baseline.
fn draw_parts(p: &Painter, seg: Rect, parts: &[(String, FontId, Color32)], open: bool) {
    let (gap, cw) = (6.0, 9.0);
    let widths: Vec<f32> = parts.iter().map(|(t, f, _)| text_w(p, f, t)).collect();
    let total: f32 = widths.iter().sum::<f32>() + gap * parts.len() as f32 + cw;
    let mut x = seg.center().x - total / 2.0;
    let cy = seg.center().y;
    let base = cy + parts[0].1.size * CAP / 2.0;
    for ((t, f, c), w) in parts.iter().zip(widths.iter()) {
        text_base(p, f, *c, t, x, base);
        x += w + gap;
    }
    chevron(p, x + cw / 2.0, cy, white(150), open);
}

// ---------------------------------------------------------------- fonts
struct Fonts {
    timer: FontId,
    res: FontId,
    label: FontId,
    value: FontId,
    item: FontId,
    fps: FontId,
    small: FontId,
}

/// Use Segoe UI (regular + semibold) on Windows; fall back to egui's default font elsewhere.
fn setup_fonts(ctx: &egui::Context) -> Fonts {
    let mut defs = FontDefinitions::default();
    let fallback = defs.families.get(&FontFamily::Proportional).cloned().unwrap_or_default();

    let mut load = |key: &str, path: &str| -> FontFamily {
        match std::fs::read(path) {
            Ok(bytes) => {
                defs.font_data.insert(key.to_owned(), Arc::new(FontData::from_owned(bytes)));
                let mut list = vec![key.to_owned()];
                list.extend(fallback.iter().cloned());
                let fam = FontFamily::Name(key.into());
                defs.families.insert(fam.clone(), list);
                fam
            }
            Err(_) => FontFamily::Proportional,
        }
    };
    let regular = load("segoe", r"C:\Windows\Fonts\segoeui.ttf");
    let semi = load("segoe-semibold", r"C:\Windows\Fonts\seguisb.ttf");
    ctx.set_fonts(defs);

    Fonts {
        timer: FontId::new(pt(11.0), regular.clone()),
        res: FontId::new(pt(11.0), semi.clone()),
        label: FontId::new(pt(12.0), regular.clone()),
        value: FontId::new(pt(12.0), semi.clone()),
        small: FontId::new(pt(10.0), regular.clone()),
        item: FontId::new(pt(11.0), regular),
        fps: FontId::new(pt(15.0), semi),
    }
}

// ---------------------------------------------------------------- island
#[derive(Clone, Copy, PartialEq)]
enum RecState {
    Idle,
    Recording,
    Paused,
}

struct Island {
    rx: Receiver<Cmd>,
    t0: Instant,
    last_t: f64,
    fonts: Fonts,
    positioned: bool,
    passthrough: bool,
    passthrough_initialized: bool,
    frame_now: f64,
    rng: u64,

    // visibility state
    holding: bool,
    docked: bool,
    settings_open: bool,
    flash: bool,
    flash_until: f64,
    shown_state: bool,

    // recording state
    state: RecState,
    elapsed: f64, // seconds accumulated before the current run
    run_start: f64,

    levels: [f32; BARS],
    level_targets: [f32; BARS],
    next_level_change: f64,

    // dropdown: dd is None, or Some(0) resolution / Some(1) quality / Some(2) fps
    dd: Option<usize>,
    dd_open: bool, // false while fading out
    hover: i32,
    wheel_acc: f32,

    // eased values
    slide_t: Tween, // whole island sliding in / out
    bar_t: Tween,   // settings bar
    dd_t: Tween,    // dropdown
    hov_i: Tween,   // hover highlight row
    hov_a: Tween,   // hover highlight opacity
    col_t: Tween,   // blip color blend
    col_from: Color32,
    col_to: Color32,
    breath_t: Tween, // 1 while recording: blip breathes
    wave_t: Tween,   // 1 while recording: waveform alive
    act_t: Tween,    // 1 when not idle: timer fully bright

    // current choices (indices)
    res: usize,
    qual: usize,
    fps: usize,
}

impl Island {
    fn new(cc: &eframe::CreationContext<'_>, rx: Receiver<Cmd>) -> Self {
        let fonts = setup_fonts(&cc.egui_ctx);
        let seed = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1);
        Self {
            rx,
            t0: Instant::now(),
            last_t: 0.0,
            fonts,
            positioned: false,
            passthrough: false,
            passthrough_initialized: false,
            frame_now: 0.0,
            rng: seed | 1,
            holding: false,
            docked: false,
            settings_open: false,
            flash: false,
            flash_until: 0.0,
            shown_state: false,
            state: RecState::Idle,
            elapsed: 0.0,
            run_start: 0.0,
            levels: [0.0; BARS],
            level_targets: [0.0; BARS],
            next_level_change: 0.0,
            dd: None,
            dd_open: false,
            hover: -1,
            wheel_acc: 0.0,
            slide_t: Tween::new(0.0),
            bar_t: Tween::new(0.0),
            dd_t: Tween::new(0.0),
            hov_i: Tween::new(0.0),
            hov_a: Tween::new(0.0),
            col_t: Tween::new(1.0),
            col_from: BLIP_IDLE,
            col_to: BLIP_IDLE,
            breath_t: Tween::new(0.0),
            wave_t: Tween::new(0.0),
            act_t: Tween::new(0.0),
            res: 1,  // 1080P
            qual: 1, // Medium
            fps: 2,  // 60
        }
    }

    fn rand(&mut self, lo: f32, hi: f32) -> f32 {
        // xorshift64
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 7;
        self.rng ^= self.rng << 17;
        lo + (self.rng >> 11) as f32 / (1u64 << 53) as f32 * (hi - lo)
    }

    // ---- visibility logic
    fn sync(&mut self, now: f64) {
        let want = self.holding || self.docked || self.settings_open || self.flash;
        if want == self.shown_state {
            return;
        }
        self.shown_state = want;
        if want {
            self.slide_t.go(1.0, 0.46, now, true);
        } else {
            self.slide_t.go(0.0, 0.38, now, true);
        }
    }

    fn flash_pill(&mut self, now: f64) {
        if !FLASH_ON_CHANGE {
            return;
        }
        self.flash = true;
        self.flash_until = now + FLASH_SECONDS;
        self.sync(now);
    }

    // ---- recording state
    fn elapsed_seconds(&self, now: f64) -> f64 {
        let mut t = self.elapsed;
        if self.state == RecState::Recording {
            t += now - self.run_start;
        }
        t
    }

    fn blip_color(&self) -> Color32 {
        lerp_color(self.col_from, self.col_to, self.col_t.x as f32)
    }

    fn set_state(&mut self, new: RecState, now: f64) {
        if new == self.state {
            return;
        }
        let cur = self.blip_color();
        match new {
            RecState::Recording => {
                if self.state == RecState::Idle {
                    self.elapsed = 0.0;
                }
                self.run_start = now;
            }
            RecState::Paused => self.elapsed += now - self.run_start,
            RecState::Idle => self.elapsed = 0.0,
        }
        self.state = new;
        self.col_from = cur;
        self.col_to = match new {
            RecState::Idle => BLIP_IDLE,
            RecState::Recording => BLIP_REC,
            RecState::Paused => BLIP_PAUSED,
        };
        self.col_t.snap(0.0);
        self.col_t.go(1.0, 0.35, now, false);

        let live = if new == RecState::Recording { 1.0 } else { 0.0 };
        self.breath_t.go(live, 0.6, now, false);
        self.wave_t.go(live, 0.5, now, false);
        self.act_t.go(if new == RecState::Idle { 0.0 } else { 1.0 }, 0.4, now, false);

        self.flash_pill(now);
    }

    fn on_cmd(&mut self, cmd: Cmd, now: f64) {
        match cmd {
            Cmd::HoldDown => {
                self.holding = true;
                self.sync(now);
            }
            Cmd::HoldUp => {
                self.holding = false;
                self.sync(now);
            }
            Cmd::ToggleDock => {
                self.docked = !self.docked;
                self.sync(now);
            }
            Cmd::ToggleSettings => {
                self.settings_open = !self.settings_open;
                self.close_dropdown(now, true);
                self.bar_t.go(if self.settings_open { 1.0 } else { 0.0 }, 0.40, now, true);
                self.sync(now);
            }
            Cmd::RecToggle => match self.state {
                RecState::Idle => self.set_state(RecState::Recording, now),
                RecState::Recording => self.set_state(RecState::Paused, now),
                RecState::Paused => self.set_state(RecState::Recording, now),
            },
            Cmd::RecStop => self.set_state(RecState::Idle, now),
        }
    }

    // ---- geometry helpers (all include the slide offset, so hit-tests match drawing)
    fn oy(&self) -> f32 {
        TOP_MARGIN + (self.slide_t.x as f32 - 1.0) * (H - 20.0)
    }

    fn pill_rect(&self) -> Rect {
        Rect::from_min_size(pos2((W - PILL_W) / 2.0, 6.0 + self.oy()), vec2(PILL_W, PILL_H))
    }

    fn bar_rect(&self) -> Rect {
        let sp = self.bar_t.x as f32;
        let y = 6.0 + PILL_H + 10.0 - (1.0 - sp) * 16.0 + self.oy();
        Rect::from_min_size(pos2((W - BAR_W) / 2.0, y), vec2(BAR_W, BAR_H))
    }

    fn seg_rect(&self, i: usize) -> Rect {
        let bar = self.bar_rect();
        let w = bar.width() / 3.0;
        Rect::from_min_size(pos2(bar.min.x + i as f32 * w, bar.min.y), vec2(w, bar.height()))
    }

    fn items(dd: usize) -> Vec<String> {
        match dd {
            0 => RESOLUTIONS.iter().map(|s| s.to_string()).collect(),
            1 => QUALITIES.iter().map(|s| s.to_string()).collect(),
            _ => FPS.iter().map(|f| f.to_string()).collect(),
        }
    }

    fn dd_rect(&self, dd: usize) -> Rect {
        let n = Self::items(dd).len() as f32;
        let (w, h) = (112.0, n * ROW_H + 10.0);
        let seg = self.seg_rect(dd);
        Rect::from_min_size(pos2(seg.center().x - w / 2.0, self.bar_rect().max.y + 8.0), vec2(w, h))
    }

    fn dd_item_rect(&self, dd: usize, i: usize) -> Rect {
        let r = self.dd_rect(dd);
        Rect::from_min_size(
            pos2(r.min.x + 5.0, r.min.y + 5.0 + i as f32 * ROW_H),
            vec2(r.width() - 10.0, ROW_H),
        )
    }

    fn dd_index_at(&self, pos: Pos2) -> i32 {
        match self.dd {
            Some(dd) if self.dd_open => {
                for i in 0..Self::items(dd).len() {
                    if self.dd_item_rect(dd, i).contains(pos) {
                        return i as i32;
                    }
                }
                -1
            }
            _ => -1,
        }
    }

    // ---- dropdown open / close
    fn open_dropdown(&mut self, seg: usize, now: f64) {
        self.dd = Some(seg);
        self.dd_open = true;
        self.hover = -1;
        self.hov_a.snap(0.0);
        self.dd_t.snap(0.0);
        self.dd_t.go(1.0, 0.24, now, true);
    }

    fn close_dropdown(&mut self, now: f64, instant: bool) {
        if self.dd.is_none() {
            return;
        }
        self.dd_open = false;
        self.hover = -1;
        self.hov_a.go(0.0, 0.12, now, false);
        if instant {
            self.dd_t.snap(0.0);
            self.dd = None;
        } else {
            self.dd_t.go(0.0, 0.18, now, true);
        }
    }

    // ---- input (only active while the settings bar is open)
    fn interactive(&self) -> bool {
        self.settings_open && self.bar_t.x >= 0.6
    }

    fn on_press(&mut self, pos: Pos2, now: f64) {
        if !self.interactive() {
            return;
        }
        if let (Some(dd), true) = (self.dd, self.dd_open) {
            let idx = self.dd_index_at(pos);
            if idx >= 0 {
                let idx = idx as usize;
                match dd {
                    0 => self.res = idx,
                    1 => self.qual = idx,
                    _ => self.fps = idx,
                }
            }
            self.close_dropdown(now, false);
            return;
        }
        let bar = self.bar_rect();
        if bar.contains(pos) {
            let seg = (((pos.x - bar.min.x) / (bar.width() / 3.0)) as usize).min(2);
            self.open_dropdown(seg, now);
        }
    }

    fn on_hover(&mut self, pos: Option<Pos2>, now: f64) {
        if self.dd.is_none() || !self.dd_open {
            return;
        }
        let idx = pos.map(|p| self.dd_index_at(p)).unwrap_or(-1);
        if idx == self.hover {
            return;
        }
        if idx >= 0 {
            if self.hover < 0 && self.hov_a.x < 0.05 {
                self.hov_i.snap(idx as f64); // first hover: appear in place
            } else {
                self.hov_i.go(idx as f64, 0.16, now, false);
            }
            self.hov_a.go(1.0, 0.14, now, false);
        } else {
            self.hov_a.go(0.0, 0.16, now, false);
        }
        self.hover = idx;
    }

    fn on_wheel(&mut self, pos: Pos2, notches: f32) {
        if !self.interactive() || self.dd.is_some() {
            return;
        }
        let bar = self.bar_rect();
        if !bar.contains(pos) {
            return;
        }
        let seg = (((pos.x - bar.min.x) / (bar.width() / 3.0)) as usize).min(2);
        self.wheel_acc += notches;
        while self.wheel_acc.abs() >= 1.0 {
            let step: i32 = if self.wheel_acc > 0.0 { 1 } else { -1 };
            self.wheel_acc -= step as f32;
            self.step_setting(seg, step);
        }
    }

    fn step_setting(&mut self, seg: usize, step: i32) {
        let (cur, len) = match seg {
            0 => (&mut self.res, RESOLUTIONS.len()),
            1 => (&mut self.qual, QUALITIES.len()),
            _ => (&mut self.fps, FPS.len()),
        };
        *cur = (*cur as i32 + step).clamp(0, len as i32 - 1) as usize;
    }

    // ---- painting
    fn paint(&self, p: &mut Painter, now: f64) {
        let f = &self.fonts;

        // ---------------- settings bar (sits under the pill)
        let sp = self.bar_t.x as f32;
        if sp > 0.01 {
            p.set_opacity(sp.clamp(0.0, 1.0));
            let bar = self.bar_rect();
            let r = BAR_H / 2.0;
            shadow(p, bar, r, 1.0);
            grad_rounded(p, bar, r, Color32::from_rgb(40, 40, 44), Color32::from_rgb(24, 24, 27));
            p.rect_stroke(bar, cr(r), Stroke::new(1.0, white(28)), StrokeKind::Inside);

            // subtle dividers between the three segments
            for i in 1..=2 {
                let x = bar.min.x + bar.width() / 3.0 * i as f32;
                p.line_segment(
                    [pos2(x, bar.min.y + 12.0), pos2(x, bar.max.y - 12.0)],
                    Stroke::new(1.0, white(22)),
                );
            }

            let open = |i: usize| self.dd == Some(i) && self.dd_open;
            draw_segment(p, self.seg_rect(0), RESOLUTIONS[self.res], &f.res, white(215), open(0));
            draw_parts(
                p,
                self.seg_rect(1),
                &[
                    ("Quality".to_string(), f.label.clone(), white(235)),
                    (QUALITIES[self.qual].to_string(), f.value.clone(), ACCENT),
                ],
                open(1),
            );
            draw_parts(
                p,
                self.seg_rect(2),
                &[
                    (FPS[self.fps].to_string(), f.fps.clone(), ACCENT),
                    ("fps".to_string(), f.small.clone(), white(130)),
                ],
                open(2),
            );
            p.set_opacity(1.0);
        }

        // ---------------- dropdown list
        if let (Some(dd), true) = (self.dd, self.settings_open) {
            let dp = self.dd_t.x as f32;
            p.set_opacity(dp.clamp(0.0, 1.0));
            let dy = vec2(0.0, (1.0 - dp) * -8.0);
            let bx = self.dd_rect(dd).translate(dy);
            shadow(p, bx, 14.0, 1.1);
            grad_rounded(p, bx, 14.0, Color32::from_rgb(40, 40, 44), Color32::from_rgb(26, 26, 29));
            p.rect_stroke(bx, cr(14.0), Stroke::new(1.0, white(28)), StrokeKind::Inside);

            // hover highlight glides between rows
            if self.hov_a.x > 0.01 {
                let first = self.dd_item_rect(dd, 0).translate(dy);
                let hy = first.min.y + self.hov_i.x as f32 * ROW_H;
                let hr = Rect::from_min_size(pos2(first.min.x, hy), first.size());
                p.rect_filled(hr, cr(9.0), white((24.0 * self.hov_a.x as f32) as u8));
            }

            let current = match dd {
                0 => RESOLUTIONS[self.res].to_string(),
                1 => QUALITIES[self.qual].to_string(),
                _ => FPS[self.fps].to_string(),
            };
            for (i, item) in Self::items(dd).iter().enumerate() {
                let row = self.dd_item_rect(dd, i).translate(dy);
                let col = if *item == current { ACCENT } else { white(220) };
                let tw = text_w(p, &f.item, item);
                text_at(p, &f.item, col, item, row.center().x - tw / 2.0, row.center().y);
            }
            p.set_opacity(1.0);
        }

        // ---------------- recording pill
        let pill = self.pill_rect();
        let pr = PILL_H / 2.0;
        shadow(p, pill, pr, 0.9);
        p.rect_filled(pill, cr(pr), Color32::BLACK);
        p.rect_stroke(pill, cr(pr), Stroke::new(1.0, white(22)), StrokeKind::Inside);

        // dot + timer + waveform laid out as one group, centered in the pill
        let tw = text_w(p, &f.timer, "00:00:00");
        let (bar_w, bar_gap) = (3.0_f32, 3.0_f32);
        let n = BARS as f32;
        let wave_w = n * bar_w + (n - 1.0) * bar_gap;
        let (dot_d, gap1, gap2) = (14.0_f32, 9.0_f32, 14.0_f32);
        let total = dot_d + gap1 + tw + gap2 + wave_w;
        let x0 = pill.center().x - total / 2.0;
        let cy = pill.center().y;

        // blip: muted when idle, slowly breathing red when recording, steady yellow when paused
        let b = self.breath_t.x as f32;
        let phase = 0.5 - 0.5 * (2.0 * PI * (now / BREATH_PERIOD) as f32).cos();
        let blip = self.blip_color();
        let cx = x0 + dot_d / 2.0;

        let gr = 9.0 + 3.0 * b * phase;
        p.circle_filled(pos2(cx, cy), gr, with_alpha(blip, (75.0 * b * phase) as u8));

        let r_dot = dot_d / 2.0 * (1.0 - 0.10 * b * (1.0 - phase));
        p.circle_filled(pos2(cx, cy), r_dot, with_alpha(blip, (255.0 - 105.0 * b * (1.0 - phase)) as u8));

        let tx = x0 + dot_d + gap1;
        let secs = self.elapsed_seconds(now) as u64;
        let timer = format!("{:02}:{:02}:{:02}", secs / 3600, secs % 3600 / 60, secs % 60);
        let tcol = white((150.0 + 105.0 * self.act_t.x as f32) as u8);
        text_at(p, &f.timer, tcol, &timer, tx, cy);

        let wcol = with_alpha(ACCENT, (90.0 + 165.0 * self.wave_t.x as f32) as u8);
        let mx = tx + tw + gap2;
        for (i, lv) in self.levels.iter().enumerate() {
            let h = 4.0 + 16.0 * lv;
            let r = Rect::from_center_size(
                pos2(mx + i as f32 * (bar_w + bar_gap) + bar_w / 2.0, cy),
                vec2(bar_w, h),
            );
            p.rect_filled(r, cr(bar_w / 2.0), wcol);
        }
    }
}

impl eframe::App for Island {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0] // fully transparent window background
    }

    /// Update application state before each UI pass. This is also called while
    /// the overlay is hidden, so global hotkeys can wake it without repainting
    /// an invisible window continuously.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = self.t0.elapsed().as_secs_f64();
        let dt = (now - self.last_t).clamp(0.0, 0.05);
        self.last_t = now;
        self.frame_now = now;

        // Center the window at the top of the screen once the monitor size is known.
        if !self.positioned {
            if let Some(ms) = ctx.input(|i| i.viewport().monitor_size) {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos2((ms.x - W) / 2.0, 0.0)));
                self.positioned = true;
            } else {
                ctx.request_repaint();
            }
        }

        // Hotkey commands.
        while let Ok(cmd) = self.rx.try_recv() {
            self.on_cmd(cmd, now);
        }
        if self.flash && now >= self.flash_until {
            self.flash = false;
            self.sync(now);
        }

        // Advance all tweens.
        for t in [
            &mut self.slide_t, &mut self.bar_t, &mut self.dd_t, &mut self.hov_i, &mut self.hov_a,
            &mut self.col_t, &mut self.breath_t, &mut self.wave_t, &mut self.act_t,
        ] {
            t.step(now);
        }

        // Dropdown finished fading out -> forget it.
        if self.dd.is_some() && !self.dd_open && !self.dd_t.active {
            self.dd = None;
            self.hover = -1;
        }

        // Waveform: only moves while recording, otherwise eases down to flat.
        if now >= self.next_level_change {
            for i in 0..BARS {
                self.level_targets[i] =
                    if self.state == RecState::Recording { self.rand(0.15, 1.0) } else { 0.0 };
            }
            self.next_level_change = now + 0.11;
        }
        let k = 1.0 - (-(dt as f32) * 14.0).exp();
        for i in 0..BARS {
            self.levels[i] += (self.level_targets[i] - self.levels[i]) * k;
        }

        // Input (only does anything while the settings bar is open).
        let (pos, pressed, notches) = ctx.input(|i| {
            let mut notches = 0.0_f32;
            for e in &i.events {
                if let egui::Event::MouseWheel { unit, delta, .. } = e {
                    notches += match unit {
                        egui::MouseWheelUnit::Line => delta.y,
                        _ => delta.y / 40.0,
                    };
                }
            }
            (i.pointer.hover_pos(), i.pointer.primary_pressed(), notches)
        });
        if self.settings_open {
            if pressed {
                if let Some(p) = pos {
                    self.on_press(p, now);
                }
            }
            self.on_hover(pos, now);
            if notches != 0.0 {
                if let Some(p) = pos {
                    self.on_wheel(p, notches);
                }
            }
        }

        // Keep the initial window interactive until the first egui UI pass.
        // Applying passthrough as a ViewportBuilder startup option has caused
        // transparent overlay windows to become invisible on some Windows setups.
        if self.passthrough_initialized {
            let want_passthrough = !self.settings_open;
            if want_passthrough != self.passthrough {
                self.passthrough = want_passthrough;
                ctx.send_viewport_cmd(egui::ViewportCommand::MousePassthrough(want_passthrough));
            }
        }

        // Keep frames flowing only while something is visible; a global hotkey
        // wakes the app again through the cloned egui context.
        let hidden = !self.shown_state && !self.slide_t.active && self.slide_t.x <= 0.0;
        if !hidden {
            ctx.request_repaint();
        }
    }

    /// Paint the overlay. egui 0.34+ separates app logic from UI painting.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().frame(egui::Frame::NONE).show(ui, |ui| {
            let mut painter = ui.painter().clone();
            self.paint(&mut painter, self.frame_now);
        });

        // The first egui UI pass has now been constructed. Only now request the
        // initial click-through state; settings can still request interaction.
        if !self.passthrough_initialized {
            let passthrough = !self.settings_open;
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::MousePassthrough(passthrough));
            self.passthrough = passthrough;
            self.passthrough_initialized = true;
        }
    }
}

// ---------------------------------------------------------------- main
fn run() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([W, H])
            .with_decorations(false)
            .with_transparent(true)
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false),
        renderer: eframe::Renderer::Glow,
        ..Default::default()
    };

    eframe::run_native(
        "Island",
        options,
        Box::new(|cc| {
            let (tx, rx) = channel();
            spawn_hotkeys(tx, cc.egui_ctx.clone());
            Ok(Box::new(Island::new(cc, rx)))
        }),
    )
}

fn main() {
    install_panic_hook();
    if let Err(error) = run() {
        log_diagnostic(&format!("Island failed to start or stopped with an error: {error}"));
    }
}
