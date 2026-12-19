//! DeepSeek Heaven — minimal native UI window, system tray and background supervisor.
//! Branding: "DeepSeek Heaven", based on openhop, fixed and better. Author: @godlyleon1337

use serde_json::{Map, Value};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::mem::size_of;
use std::os::windows::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use crate::guard;
use crate::keeper;
use crate::oc;
use crate::probe;

use crate::tor;
use crate::util::{
    append_log, current_warp_scope, egress_mode, fmt_local_hhmm, get_egress, next_free_reset, now,
    now_i, read_json, save_egress, setting_bool, write_json, Cfg,
};
use crate::warp::{find_warp_cli, warp_path_leaking};
use crate::win;

pub const APP_NAME: &str = "DeepSeek Heaven";
const TAGLINE_A: &str = "based on openhop";
const TAGLINE_B: &str = "@godlyleon1337";
const WINDOW_CLASS: &str = "DeepSeekHeavenWindow";
const TRAY_CLASS: &str = "DeepSeekHeavenTray";
const AUTOSTART_VALUE: &str = "DeepSeekHeaven";

// ------------------------------------------------------------------ helpers

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

const fn rgb(r: u8, g: u8, b: u8) -> u32 {
    (r as u32) | ((g as u32) << 8) | ((b as u32) << 16)
}

// Night-sky palette: midnight ink surfaces, warm gold accent, mint status light.
const BG_TOP: u32 = rgb(10, 14, 24);
const BG_BOT: u32 = rgb(13, 19, 32);
const SURFACE: u32 = rgb(19, 27, 43);
const SURFACE_HI: u32 = rgb(29, 40, 62);
const SURFACE_EDGE: u32 = rgb(37, 50, 75);
const HAIRLINE: u32 = rgb(29, 40, 60);
const HERO_TOP: u32 = rgb(24, 34, 53);
const HERO_BOT: u32 = rgb(16, 23, 38);
const TEXT: u32 = rgb(238, 243, 252);
const TEXT_SOFT: u32 = rgb(206, 217, 234);
const MUTED: u32 = rgb(140, 155, 180);
const DIM: u32 = rgb(103, 119, 146);
const GOLD: u32 = rgb(232, 182, 98);
const GOLD_HI: u32 = rgb(248, 210, 144);
const GOLD_DEEP: u32 = rgb(208, 156, 74);
const INK: u32 = rgb(26, 20, 10);
const KNOB_ON: u32 = rgb(24, 19, 10);
const GREEN: u32 = rgb(62, 214, 160);
const AMBER: u32 = rgb(242, 178, 78);
const RED: u32 = rgb(242, 96, 100);
const TRACK_OFF: u32 = rgb(43, 56, 80);
const KNOB_OFF: u32 = rgb(152, 166, 190);
const HANDLE: u32 = rgb(203, 174, 124);

// Brand mark (Concept B): authentic DeepSeek whale over an infinity emblem, gold on midnight.
const ASSET_MARK_W: i32 = 128;
const ASSET_MARK: &[u8] = include_bytes!("../assets/mark-128.bgra");
const ASSET_GLYPH_W: i32 = 96;
const ASSET_GLYPH: &[u8] = include_bytes!("../assets/glyph-96.bgra");
const ASSET_APPICON_W: i32 = 64;
const ASSET_APPICON: &[u8] = include_bytes!("../assets/appicon-64.bgra");
const ASSET_TRAY_W: i32 = 48;
const ASSET_TRAY_GREEN: &[u8] = include_bytes!("../assets/tray-green-48.bgra");
const ASSET_TRAY_AMBER: &[u8] = include_bytes!("../assets/tray-amber-48.bgra");

// Hi-res toggle switches (2x sprites rendered at 3x: 46x28 logical canvas with 3px shadow padding).
const ASSET_TOGGLE_W: i32 = 92;
const ASSET_TOGGLE_H: i32 = 56;
const ASSET_TOGGLE_OFF: &[u8] = include_bytes!("../assets/toggle_off.bgra");
const ASSET_TOGGLE_OFF_HOVER: &[u8] = include_bytes!("../assets/toggle_off_hover.bgra");
const ASSET_TOGGLE_ON: &[u8] = include_bytes!("../assets/toggle_on.bgra");
const ASSET_TOGGLE_ON_HOVER: &[u8] = include_bytes!("../assets/toggle_on_hover.bgra");

// Logical layout (at 96 DPI): 520 x 660
const LW: f32 = 520.0;
const LH: f32 = 660.0;

fn dpi_scale() -> f32 {
    unsafe {
        let dc = GetDC(0);
        if dc == 0 {
            return 1.0;
        }
        let dpi = GetDeviceCaps(dc, LOGPIXELSX as i32);
        ReleaseDC(0, dc);
        if dpi < 96 {
            1.0
        } else {
            dpi as f32 / 96.0
        }
    }
}

fn toggles_and_keys() -> [(&'static str, &'static str); 5] {
    [
        ("auto_resume", "Auto-rotate on usage limit"),
        ("new_chat_on_limit", "Open a new chat at the limit"),
        ("auto_tor", "Tor fallback when WARP runs out"),
        ("test_ip_first", "Test each new IP first"),
        ("start_with_windows", "Start with Windows"),
    ]
}

fn auto_resume_on(cfg: &Cfg) -> bool {
    let flag = cfg.lane_dir.join("auto_resume.flag");
    if flag.is_file() {
        return fs::read_to_string(&flag).map(|s| s.trim() != "0").unwrap_or(true);
    }
    true
}

fn setting_on(cfg: &Cfg, key: &str) -> bool {
    match key {
        "auto_resume" => auto_resume_on(cfg),
        "start_with_windows" => setting_bool(&cfg.settings_file, "start_with_windows", true),
        _ => setting_bool(&cfg.settings_file, key, true),
    }
}

fn settings_map(cfg: &Cfg) -> Map<String, Value> {
    read_json(&cfg.settings_file)
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

fn set_setting(cfg: &Cfg, key: &str, on: bool) {
    let mut m = settings_map(cfg);
    m.insert(key.to_string(), Value::Bool(on));
    write_json(&cfg.settings_file, &Value::Object(m));
}

fn toggle_setting(cfg: &Cfg, key: &str) -> bool {
    let new_val = !setting_on(cfg, key);
    match key {
        "auto_resume" => {
            let _ = fs::create_dir_all(&cfg.lane_dir);
            let _ = fs::write(cfg.lane_dir.join("auto_resume.flag"), if new_val { "1\n" } else { "0\n" });
        }
        "start_with_windows" => {
            set_setting(cfg, key, new_val);
            if new_val {
                let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
                let cmd = format!("\"{exe}\" --tray --autostart");
                win::set_autostart(AUTOSTART_VALUE, Some(&cmd));
            } else {
                win::set_autostart(AUTOSTART_VALUE, None);
            }
        }
        _ => set_setting(cfg, key, new_val),
    }
    new_val
}

static NOTICE: OnceLock<Mutex<(String, f64)>> = OnceLock::new();

fn set_notice(msg: &str) {
    if let Ok(mut n) = NOTICE.get_or_init(|| Mutex::new((String::new(), 0.0))).lock() {
        n.0 = msg.to_string();
        n.1 = now();
    }
}

fn current_notice() -> Option<String> {
    let g = NOTICE.get_or_init(|| Mutex::new((String::new(), 0.0))).lock().ok()?;
    if !g.0.is_empty() && now() - g.1 < 8.0 {
        Some(g.0.clone())
    } else {
        None
    }
}

// ------------------------------------------------------------------ actions

fn request_new_ip(cfg: &Cfg) {
    set_notice("Asking for a fresh address\u{2026}");
    let _ = fs::create_dir_all(&cfg.guard_dir);
    let _ = fs::write(&cfg.newip_file, now_i().to_string());
    let _ = fs::write(&cfg.kick_file, now_i().to_string());
    if !win::opencode_running() {
        set_notice("New address queued \u{2014} it rotates when OpenCode opens");
    }
}

fn switch_tor(cfg: &Cfg) {
    let mut e = get_egress(cfg);
    if e.mode.eq_ignore_ascii_case("tor") {
        e.mode = "warp".into();
        e.auto_tor_until = None;
        e.auto_tor_since = None;
        save_egress(cfg, &e);
        crate::warp::bump_egress_epoch(cfg);
        set_notice("Switched back to Cloudflare WARP");
        if warp_path_leaking(cfg, 60.0) {
            let c = cfg.clone();
            thread::spawn(move || {
                let _ = keeper::repair_now(&c);
            });
        }
        return;
    }
    e.mode = "tor".into();
    e.auto_tor_until = None;
    e.auto_tor_since = None;
    save_egress(cfg, &e);
    crate::warp::bump_egress_epoch(cfg);
    set_notice("Switching to Tor \u{2014} getting a new circuit\u{2026}");
    let c = cfg.clone();
    thread::spawn(move || {
        if tor::find_tor_exe(&c).is_none() {
            append_log(&c.guard_log_file, "Tor isn't installed yet \u{2014} downloading it (~15 MB)");
            tor::download_and_extract_tor(&c);
        }
        let (ok, msg) = tor::start_portable_tor(&c);
        if ok {
            append_log(&c.guard_log_file, &format!("Tor is ready ({msg}) \u{2014} new circuit requested"));
            let _ = fs::write(&c.newip_file, now_i().to_string());
            set_notice("Tor is ready \u{2014} new circuit requested");
        } else {
            append_log(&c.guard_log_file, &format!("couldn't start Tor: {msg}"));
            set_notice(&format!("Tor didn't start: {msg}"));
        }
    });
}

fn repair_warp(cfg: &Cfg) {
    set_notice("Repairing WARP\u{2026}");
    let c = cfg.clone();
    thread::spawn(move || {
        let (_, msg) = keeper::repair_now(&c);
        append_log(&c.keeper_log_file, &msg);
        set_notice(&msg);
    });
}

fn turn_off(cfg: &Cfg) {
    let _ = fs::create_dir_all(&cfg.lane_dir);
    let v = serde_json::json!({"since": now(), "was_on": {}});
    let _ = fs::write(&cfg.openhop_off_file, v.to_string());
}

fn run_action(cfg: &Cfg, act: Act) {
    match act {
        Act::Close => {}
        Act::NewIp => request_new_ip(cfg),
        Act::Tor => switch_tor(cfg),
        Act::Repair => repair_warp(cfg),
        Act::Toggle(i) => {
            let keys = toggles_and_keys();
            if let Some((key, _)) = keys.get(i) {
                let on = toggle_setting(cfg, key);
                set_notice(&format!(
                    "{} {}",
                    keys[i].1,
                    if on { "on" } else { "off" }
                ));
            }
        }
        Act::Quit => turn_off(cfg),
    }
}

// ------------------------------------------------------------------ UI window

#[derive(Clone, Copy, PartialEq)]
enum Act {
    Close,
    NewIp,
    Tor,
    Repair,
    Toggle(usize),
    Quit,
}

#[derive(Clone, Copy)]
struct R4 {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

impl R4 {
    fn has(&self, px: i32, py: i32) -> bool {
        px >= self.x && py >= self.y && px < self.x + self.w && py < self.y + self.h
    }
    fn cx(&self) -> i32 {
        self.x + self.w / 2
    }
    fn cy(&self) -> i32 {
        self.y + self.h / 2
    }
}

fn rr(x: f32, y: f32, w: f32, h: f32, s: f32) -> R4 {
    R4 {
        x: (x * s).round() as i32,
        y: (y * s).round() as i32,
        w: (w * s).round() as i32,
        h: (h * s).round() as i32,
    }
}

struct Layout {
    close: R4,
    hero: R4,
    newip: R4,
    tor: R4,
    repair: R4,
    rows: [R4; 5],
    quit: R4,
}

fn layout(s: f32) -> Layout {
    let mut rows = [R4 { x: 0, y: 0, w: 0, h: 0 }; 5];
    for (i, r) in rows.iter_mut().enumerate() {
        *r = rr(28.0, 416.0 + 36.0 * i as f32, 464.0, 34.0, s);
    }
    Layout {
        close: rr(LW - 22.0 - 32.0, 18.0, 32.0, 32.0, s),
        hero: rr(22.0, 72.0, LW - 44.0, 168.0, s),
        newip: rr(22.0, 312.0, 196.0, 48.0, s),
        tor: rr(228.0, 312.0, 130.0, 48.0, s),
        repair: rr(368.0, 312.0, 130.0, 48.0, s),
        rows,
        quit: rr(LW - 22.0 - 66.0, 616.0, 66.0, 28.0, s),
    }
}

fn hit_actions(s: f32) -> Vec<(Act, R4)> {
    let l = layout(s);
    let mut v: Vec<(Act, R4)> = Vec::new();
    v.push((Act::Close, l.close));
    v.push((Act::NewIp, l.newip));
    v.push((Act::Tor, l.tor));
    v.push((Act::Repair, l.repair));
    for (i, r) in l.rows.iter().enumerate() {
        v.push((Act::Toggle(i), *r));
    }
    v.push((Act::Quit, l.quit));
    v
}

struct WindowCtx {
    cfg: Cfg,
    scale: f32,
}

static WCTX: OnceLock<WindowCtx> = OnceLock::new();
static HOVER: AtomicUsize = AtomicUsize::new(usize::MAX);

fn fill_round(hdc: HDC, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    unsafe {
        let br = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, color);
        let ob = SelectObject(hdc, br);
        let op = SelectObject(hdc, pen);
        RoundRect(hdc, x, y, x + w + 1, y + h + 1, r * 2, r * 2);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(br);
        DeleteObject(pen);
    }
}

fn gradient_v(hdc: HDC, x: i32, y: i32, w: i32, h: i32, top: u32, bot: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    let vertex = |vx: i32, vy: i32, c: u32| TRIVERTEX {
        x: vx,
        y: vy,
        Red: ((c & 0xff) as u16) << 8,
        Green: (((c >> 8) & 0xff) as u16) << 8,
        Blue: (((c >> 16) & 0xff) as u16) << 8,
        Alpha: 0,
    };
    // One extra pixel on the right/bottom edges (clipped by the clip region / surface).
    let verts = [vertex(x, y, top), vertex(x + w + 1, y + h + 1, bot)];
    let rect = GRADIENT_RECT { UpperLeft: 0, LowerRight: 1 };
    unsafe {
        GradientFill(
            hdc,
            verts.as_ptr(),
            2,
            &rect as *const GRADIENT_RECT as *const core::ffi::c_void,
            1,
            GRADIENT_FILL_RECT_V,
        );
    }
}

fn fill_round_v(hdc: HDC, x: i32, y: i32, w: i32, h: i32, r: i32, top: u32, bot: u32) {
    if w <= 0 || h <= 0 {
        return;
    }
    unsafe {
        let rgn = CreateRoundRectRgn(x, y, x + w + 1, y + h + 1, r * 2, r * 2);
        let saved = SaveDC(hdc);
        SelectClipRgn(hdc, rgn);
        gradient_v(hdc, x, y, w, h, top, bot);
        RestoreDC(hdc, saved);
        DeleteObject(rgn);
    }
}

fn stroke_round(hdc: HDC, x: i32, y: i32, w: i32, h: i32, r: i32, color: u32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, 1, color);
        let op = SelectObject(hdc, pen);
        let ob = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        RoundRect(hdc, x, y, x + w + 1, y + h + 1, r * 2, r * 2);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(pen);
    }
}

fn stroke_circle(hdc: HDC, cx: i32, cy: i32, radius: i32, color: u32, thickness: i32) {
    unsafe {
        let pen = CreatePen(PS_SOLID, thickness.max(1), color);
        let op = SelectObject(hdc, pen);
        let ob = SelectObject(hdc, GetStockObject(NULL_BRUSH));
        Ellipse(hdc, cx - radius, cy - radius, cx + radius + 1, cy + radius + 1);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(pen);
    }
}

fn lerp_color(a: u32, b: u32, t: f32) -> u32 {
    let t = t.clamp(0.0, 1.0);
    let ar = (a & 0xff) as f32;
    let ag = ((a >> 8) & 0xff) as f32;
    let ab = ((a >> 16) & 0xff) as f32;
    let br = (b & 0xff) as f32;
    let bg = ((b >> 8) & 0xff) as f32;
    let bb = ((b >> 16) & 0xff) as f32;
    rgb(
        (ar + (br - ar) * t).round() as u8,
        (ag + (bg - ag) * t).round() as u8,
        (ab + (bb - ab) * t).round() as u8,
    )
}

fn fill_rect(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
    unsafe {
        let r = RECT { left: x, top: y, right: x + w, bottom: y + h };
        let br = CreateSolidBrush(color);
        FillRect(hdc, &r, br);
        DeleteObject(br);
    }
}

fn draw_circle(hdc: HDC, cx: i32, cy: i32, radius: i32, color: u32) {
    unsafe {
        let br = CreateSolidBrush(color);
        let pen = CreatePen(PS_SOLID, 1, color);
        let ob = SelectObject(hdc, br);
        let op = SelectObject(hdc, pen);
        Ellipse(hdc, cx - radius, cy - radius, cx + radius + 1, cy + radius + 1);
        SelectObject(hdc, ob);
        SelectObject(hdc, op);
        DeleteObject(br);
        DeleteObject(pen);
    }
}

/// Draw a straight-alpha BGRA image scaled into `w` x `h`, area-sampled and composited over
/// `bg_row(dy)` (the known background colour of each destination row).
#[allow(clippy::too_many_arguments)]
fn draw_rgba(
    hdc: HDC,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    src: &[u8],
    sw: i32,
    sh: i32,
    bg_row: &dyn Fn(i32) -> u32,
) {
    if w <= 0 || h <= 0 || sw <= 0 || sh <= 0 || src.len() < (sw * sh * 4) as usize {
        return;
    }
    let mut buf = vec![0u32; (w * h) as usize];
    let fx = sw as f32 / w as f32;
    let fy = sh as f32 / h as f32;
    for dy in 0..h {
        let bg = bg_row(dy);
        let br = (bg & 0xff) as f32;
        let bgc = ((bg >> 8) & 0xff) as f32;
        let bb = ((bg >> 16) & 0xff) as f32;
        let sy0 = dy as f32 * fy;
        let sy1 = (dy + 1) as f32 * fy;
        let iy0 = sy0.floor() as i32;
        let iy1 = (sy1.ceil() as i32).min(sh);
        for dx in 0..w {
            let sx0 = dx as f32 * fx;
            let sx1 = (dx + 1) as f32 * fx;
            let ix0 = sx0.floor() as i32;
            let ix1 = (sx1.ceil() as i32).min(sw);
            let (mut sa, mut sr, mut sg, mut sb, mut swt) = (0f32, 0f32, 0f32, 0f32, 0f32);
            for iy in iy0..iy1 {
                let wy = (iy as f32 + 1.0).min(sy1) - (iy as f32).max(sy0);
                if wy <= 0.0 {
                    continue;
                }
                for ix in ix0..ix1 {
                    let wx = (ix as f32 + 1.0).min(sx1) - (ix as f32).max(sx0);
                    if wx <= 0.0 {
                        continue;
                    }
                    let wt = wx * wy;
                    let idx = ((iy * sw + ix) * 4) as usize;
                    let a = src[idx + 3] as f32 / 255.0;
                    sa += a * wt;
                    sb += src[idx] as f32 * a * wt;
                    sg += src[idx + 1] as f32 * a * wt;
                    sr += src[idx + 2] as f32 * a * wt;
                    swt += wt;
                }
            }
            let color = if swt <= 0.0 || sa <= 0.0 {
                bg
            } else {
                let a = (sa / swt).clamp(0.0, 1.0);
                let r = (sr / sa).clamp(0.0, 255.0);
                let g = (sg / sa).clamp(0.0, 255.0);
                let b = (sb / sa).clamp(0.0, 255.0);
                rgb(
                    (r * a + br * (1.0 - a)).round() as u8,
                    (g * a + bgc * (1.0 - a)).round() as u8,
                    (b * a + bb * (1.0 - a)).round() as u8,
                )
            };
            // COLORREF (0x00BBGGRR) -> 32bpp DIB pixel layout in memory is [B, G, R, 0].
            buf[(dy * w + dx) as usize] = ((color & 0xff) << 16) | (color & 0xff00) | ((color >> 16) & 0xff);
        }
    }
    unsafe {
        let mut bmi: BITMAPINFO = std::mem::zeroed();
        bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bmi.bmiHeader.biWidth = w;
        bmi.bmiHeader.biHeight = -h; // top-down
        bmi.bmiHeader.biPlanes = 1;
        bmi.bmiHeader.biBitCount = 32;
        bmi.bmiHeader.biCompression = BI_RGB;
        SetDIBitsToDevice(
            hdc,
            x,
            y,
            w as u32,
            h as u32,
            0,
            0,
            0,
            h as u32,
            buf.as_ptr() as *const core::ffi::c_void,
            &bmi,
            DIB_RGB_COLORS,
        );
    }
}

unsafe fn make_font(face: &str, size_px: i32, weight: i32) -> HFONT {
    let wf = wide(face);
    CreateFontW(
        -size_px.max(8),
        0,
        0,
        0,
        weight,
        0,
        0,
        0,
        DEFAULT_CHARSET as u32,
        OUT_DEFAULT_PRECIS as u32,
        CLIP_DEFAULT_PRECIS as u32,
        CLEARTYPE_QUALITY as u32,
        0,
        wf.as_ptr(),
    )
}

#[allow(clippy::too_many_arguments)]
fn draw_text_face(
    hdc: HDC,
    face: &str,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    size_px: i32,
    weight: i32,
    color: u32,
    flags: u32,
) {
    if text.is_empty() || w <= 0 {
        return;
    }
    unsafe {
        let font = make_font(face, size_px, weight);
        let old = SelectObject(hdc, font);
        SetBkMode(hdc, TRANSPARENT as i32);
        SetTextColor(hdc, color);
        let mut r = RECT { left: x, top: y, right: x + w, bottom: y + h };
        let wt = wide(text);
        DrawTextW(hdc, wt.as_ptr(), -1, &mut r, flags | DT_NOPREFIX | DT_SINGLELINE);
        SelectObject(hdc, old);
        DeleteObject(font);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_text(
    hdc: HDC,
    text: &str,
    x: i32,
    y: i32,
    w: i32,
    h: i32,
    size_px: i32,
    weight: i32,
    color: u32,
    flags: u32,
) {
    draw_text_face(hdc, "Segoe UI", text, x, y, w, h, size_px, weight, color, flags);
}

fn measure_text(hdc: HDC, face: &str, text: &str, size_px: i32, weight: i32) -> i32 {
    if text.is_empty() {
        return 0;
    }
    unsafe {
        let font = make_font(face, size_px, weight);
        let old = SelectObject(hdc, font);
        let wt = wide(text);
        let n = text.encode_utf16().count() as i32;
        let mut sz: SIZE = std::mem::zeroed();
        GetTextExtentPoint32W(hdc, wt.as_ptr(), n, &mut sz);
        SelectObject(hdc, old);
        DeleteObject(font);
        sz.cx
    }
}

fn draw_toggle(hdc: HDC, x: i32, y: i32, on: bool, hover: bool, bg: u32, s: f32) {
    let src = match (on, hover) {
        (true, false) => ASSET_TOGGLE_ON,
        (true, true) => ASSET_TOGGLE_ON_HOVER,
        (false, false) => ASSET_TOGGLE_OFF,
        (false, true) => ASSET_TOGGLE_OFF_HOVER,
    };
    let pad = (3.0 * s).round() as i32;
    draw_rgba(
        hdc,
        x - pad,
        y - pad,
        (46.0 * s).round() as i32,
        (28.0 * s).round() as i32,
        src,
        ASSET_TOGGLE_W,
        ASSET_TOGGLE_H,
        &|_| bg,
    );
}

#[derive(Clone, Copy)]
struct LimitUsage {
    calls: i64,
    cap: i64,
    pct: i32,
    known: bool,
}

static USAGE_CACHE: OnceLock<Mutex<(Instant, i64, i64)>> = OnceLock::new();

fn limit_pct(calls: i64, cap: i64) -> i32 {
    if cap <= 0 {
        return 0;
    }
    ((calls.max(0) as f64) * 100.0 / cap as f64).round().clamp(0.0, 100.0) as i32
}

/// Local estimate of free-limit use on the current IP (OpenCode itself exposes no quota figure).
fn limit_usage(cfg: &Cfg, st: &HashMap<String, Value>) -> LimitUsage {
    let cap = st
        .get("limit_est_cap")
        .and_then(|v| v.as_i64())
        .filter(|c| (50..=5000).contains(c))
        .unwrap_or(crate::oc::DEFAULT_FREE_LIMIT_CALLS);
    let last_hop = st
        .get("last_ok_hop")
        .and_then(|v| v.as_f64())
        .filter(|v| *v > 0.0)
        .or_else(|| st.get("last_hop").and_then(|v| v.as_f64()))
        .unwrap_or(0.0) as i64;
    if last_hop <= 0 {
        return LimitUsage { calls: 0, cap, pct: 0, known: false };
    }
    let reset_boundary = (next_free_reset(now()) - 86400.0) as i64;
    let anchor = last_hop.max(reset_boundary);
    let cache = USAGE_CACHE.get_or_init(|| Mutex::new((Instant::now() - Duration::from_secs(60), -1, 0)));
    if let Ok(g) = cache.lock() {
        let (at, a, c) = *g;
        if a == anchor && at.elapsed() < Duration::from_secs(3) {
            return LimitUsage { calls: c, cap, pct: limit_pct(c, cap), known: true };
        }
    }
    let calls = oc::free_model_calls_since(cfg, anchor * 1000);
    if let Ok(mut g) = cache.lock() {
        *g = (Instant::now(), anchor, calls);
    }
    LimitUsage { calls, cap, pct: limit_pct(calls, cap), known: true }
}

#[derive(Clone)]
struct View {
    protected: bool,
    title: String,
    mode_line: String,
    notice: Option<String>,
    guard_kind: u8,
    guard_label: String,
    rotation_line: String,
    address: String,
    today: String,
    tor_active: bool,
    toggles: [bool; 5],
    hovered: usize,
    usage: LimitUsage,
    rotating: bool,
}

fn compute_view(cfg: &Cfg) -> View {
    let st = guard::state_summary(cfg);
    let egress = get_egress(cfg);
    let mode = egress.mode.to_lowercase();
    let opencode = win::opencode_running();
    let hb: i64 = fs::read_to_string(&cfg.heartbeat_guard)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    let hb_age = now_i() - hb;
    let guard_kind = if !opencode {
        0
    } else if hb > 0 && hb_age <= 30 {
        1
    } else {
        2
    };
    let guard_label = match guard_kind {
        0 => "OpenCode closed",
        1 => "Active",
        _ => "Starting\u{2026}",
    }
    .to_string();

    let (protected, title, mut mode_line) = match mode.as_str() {
        "warp" | "clean" => {
            if warp_path_leaking(cfg, 120.0) {
                (false, "Not protected".to_string(), "WARP is leaking \u{2014} OpenCode is blocked".to_string())
            } else {
                let scope = if current_warp_scope(cfg) == "isolated" { "WARP" } else { "WARP TUN" };
                (true, "Protected".to_string(), format!("Cloudflare {scope}"))
            }
        }
        "tor" => {
            if tor::get_active_tor_target().is_some() {
                (true, "Protected".to_string(), "Tor network".to_string())
            } else {
                (false, "Connecting".to_string(), "Starting Tor\u{2026}".to_string())
            }
        }
        "custom" => (true, "Protected".to_string(), "Your own proxy".to_string()),
        "vpn" => (true, "VPN mode".to_string(), "Your VPN".to_string()),
        _ => (false, "Not protected".to_string(), "Unknown mode".to_string()),
    };

    let raw_ip = st.get("current").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let address = if raw_ip.is_empty() {
        "\u{2014}".to_string()
    } else if raw_ip.contains(':') {
        crate::util::normalize_block(&raw_ip)
    } else {
        raw_ip.clone()
    };

    let day_key = st.get("day_key").and_then(|v| v.as_i64()).unwrap_or(0);
    let today_hops = if day_key == next_free_reset(now()) as i64 {
        st.get("day_hops").and_then(|v| v.as_i64()).unwrap_or(0)
    } else {
        0
    };
    let today = if today_hops == 0 {
        "No new IPs yet today".to_string()
    } else {
        format!("{today_hops} new IP{} today", if today_hops == 1 { "" } else { "s" })
    };

    let rotating = crate::util::rotation_gate_active(cfg);
    if rotating && protected {
        mode_line = "Changing IP \u{2014} OpenCode paused".to_string();
    }
    let usage = limit_usage(cfg, &st);

    let now_i_v = now_i();
    let backoff = st.get("backoff_until").and_then(|v| v.as_i64()).unwrap_or(0);
    let last_ok = st.get("last_ok_hop").and_then(|v| v.as_i64()).unwrap_or(0);
    let probe_spent = st.get("probe_spent").and_then(|v| v.as_i64()).unwrap_or(0);
    let back_at = probe::last_back_at(cfg);
    let rotation_line = if rotating {
        "Rotating\u{2026}".to_string()
    } else if backoff > now_i_v {
        format!("Paused \u{b7} {} min", ((backoff - now_i_v + 59) / 60).max(1))
    } else if probe_spent != 0 && probe_spent == last_ok && back_at > now() {
        format!("Resets {}", fmt_local_hhmm(back_at))
    } else {
        "Ready".to_string()
    };

    let keys = toggles_and_keys();
    let toggles = [
        setting_on(cfg, keys[0].0),
        setting_on(cfg, keys[1].0),
        setting_on(cfg, keys[2].0),
        setting_on(cfg, keys[3].0),
        setting_on(cfg, keys[4].0),
    ];

    View {
        protected,
        title,
        mode_line,
        notice: if rotating { Some("ROTATING".to_string()) } else { current_notice() },
        guard_kind,
        guard_label,
        rotation_line,
        address,
        today,
        tor_active: mode == "tor",
        toggles,
        hovered: HOVER.load(Ordering::Relaxed),
        usage,
        rotating,
    }
}

static VIEW_CACHE: OnceLock<Mutex<Option<(Instant, View)>>> = OnceLock::new();

/// Live view for full repaints (`max_age == 0`); animation frames reuse a recent snapshot so
/// pulsing the orb never hammers the guard state files.
fn build_view(cfg: &Cfg, max_age: Duration) -> View {
    let cache = VIEW_CACHE.get_or_init(|| Mutex::new(None));
    if !max_age.is_zero() {
        if let Ok(g) = cache.lock() {
            if let Some((at, v)) = g.as_ref() {
                if at.elapsed() < max_age && v.hovered == HOVER.load(Ordering::Relaxed) {
                    return v.clone();
                }
            }
        }
    }
    let v = compute_view(cfg);
    if let Ok(mut g) = cache.lock() {
        *g = Some((Instant::now(), v.clone()));
    }
    v
}

static ORB_PROTECTED: AtomicBool = AtomicBool::new(false);
const ORB_TIMER_ID: usize = 2;
const ORB_FRAME_MS: u32 = 40;
/// Width of the left slice of the hero card (logical px) that the orb animation repaints.
const ORB_ZONE_W: f32 = 130.0;

fn orb_tone(starting: bool, protected: bool) -> u32 {
    if protected {
        GREEN
    } else if starting {
        AMBER
    } else {
        RED
    }
}

/// Self-contained orb repaint: restores the left slice of the hero card (background + border,
/// clipped to the card's rounded shape) and draws the status orb. Used by the full paint and by
/// the 25 fps animation ticks, which only touch this slice of the cached frame.
fn draw_orb_zone(hdc: HDC, hero: &R4, tone: u32, protected: bool, s: f32) {
    let px = |x: f32| -> i32 { (x * s).round() as i32 };
    let zone_r = hero.x + px(ORB_ZONE_W).min(hero.w);
    let zone_b = hero.y + hero.h;
    let radius = px(18.0);
    unsafe {
        let saved = SaveDC(hdc);
        let zone_rgn = CreateRectRgn(hero.x, hero.y, zone_r, zone_b);
        let hero_rgn = CreateRoundRectRgn(hero.x, hero.y, hero.x + hero.w + 1, zone_b + 1, radius * 2, radius * 2);
        let clip = CreateRectRgn(0, 0, 0, 0);
        CombineRgn(clip, zone_rgn, hero_rgn, RGN_AND);
        SelectClipRgn(hdc, clip);
        gradient_v(hdc, hero.x, hero.y, hero.w, hero.h, HERO_TOP, HERO_BOT);
        stroke_round(hdc, hero.x, hero.y, hero.w, hero.h, radius, SURFACE_EDGE);
        DeleteObject(hero_rgn);
        DeleteObject(zone_rgn);

        let hero_mid = lerp_color(HERO_TOP, HERO_BOT, 0.5);
        let orb_cx = hero.x + px(64.0);
        let orb_cy = hero.cy();
        // Protected orb: a slow breathing halo plus two expanding sonar ripples (2.4 s loop).
        let (tsec, breath) = if protected {
            let t = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs_f64())
                .unwrap_or(0.0);
            let b = 0.5 + 0.5 * (t * std::f64::consts::TAU / 2.4).sin() as f32;
            (t, b)
        } else {
            (0.0, 0.0)
        };
        let halo_gain = if protected { 0.70 + 0.60 * breath } else { 1.0 };
        let halo = [
            (65.0f32, 0.030f32),
            (60.0, 0.045),
            (55.0, 0.060),
            (50.0, 0.075),
            (46.0, 0.090),
            (43.0, 0.105),
        ];
        for (r, mix) in halo {
            let m = (mix * halo_gain).min(0.24);
            draw_circle(hdc, orb_cx, orb_cy, px(r), lerp_color(hero_mid, tone, m));
        }
        if protected {
            for k in 0..2 {
                let p = ((tsec / 2.4 + k as f64 * 0.5) % 1.0) as f32;
                let ease = 1.0 - (1.0 - p) * (1.0 - p);
                let rr = 41.5 + 20.5 * ease;
                let fade = (1.0 - p).powf(1.7);
                stroke_circle(
                    hdc,
                    orb_cx,
                    orb_cy,
                    px(rr),
                    lerp_color(hero_mid, tone, 0.15 * fade),
                    (4.0 * s).round().max(1.0) as i32,
                );
                stroke_circle(
                    hdc,
                    orb_cx,
                    orb_cy,
                    px(rr),
                    lerp_color(hero_mid, tone, 0.60 * fade),
                    (1.6 * s).round().max(1.0) as i32,
                );
            }
        }
        draw_circle(hdc, orb_cx, orb_cy, px(40.0), lerp_color(HERO_BOT, tone, 0.20));
        draw_circle(hdc, orb_cx, orb_cy, px(36.0), lerp_color(HERO_BOT, tone, 0.10));
        stroke_circle(
            hdc,
            orb_cx,
            orb_cy,
            px(40.0),
            lerp_color(HERO_BOT, tone, if protected { 0.56 + 0.12 * breath } else { 0.62 }),
            (2.0 * s).round().max(1.0) as i32,
        );
        if protected {
            draw_text_face(
                hdc,
                "Segoe UI Symbol",
                "\u{2713}",
                orb_cx - px(20.0),
                orb_cy - px(20.0),
                px(40.0),
                px(40.0),
                px(23.0),
                700,
                tone,
                DT_CENTER | DT_VCENTER,
            );
        } else {
            draw_text(hdc, "!", orb_cx - px(20.0), orb_cy - px(20.0), px(40.0), px(40.0), px(25.0), 700, tone, DT_CENTER | DT_VCENTER);
        }
        DeleteObject(clip);
        RestoreDC(hdc, saved);
    }
}

fn paint_window(hdc: HDC, w: i32, h: i32, cfg: &Cfg, s: f32) {
    let v = build_view(cfg, Duration::ZERO);
    ORB_PROTECTED.store(v.protected, Ordering::Relaxed);
    let px = |x: f32| -> i32 { (x * s).round() as i32 };
    let hair = px(1.0).max(1);
    let denom = (h - 1).max(1) as f32;
    gradient_v(hdc, 0, 0, w, h, BG_TOP, BG_BOT);
    let l = layout(s);
    let hovered = v.hovered;

    // ---- header ----
    let logo_cx = px(42.0);
    let logo_cy = px(34.0);
    let mark_box = px(38.0);
    draw_rgba(
        hdc,
        logo_cx - mark_box / 2,
        logo_cy - mark_box / 2,
        mark_box,
        mark_box,
        ASSET_MARK,
        ASSET_MARK_W,
        ASSET_MARK_W,
        &|dy| {
            let row = (logo_cy - mark_box / 2 + dy).clamp(0, h - 1);
            lerp_color(BG_TOP, BG_BOT, row as f32 / denom)
        },
    );

    let word_x = px(66.0);
    let word_y = px(18.0);
    let word_h = px(32.0);
    draw_text(hdc, "DeepSeek", word_x, word_y, px(120.0), word_h, px(17.5), 600, TEXT, DT_LEFT | DT_VCENTER);
    let dw = measure_text(hdc, "Segoe UI", "DeepSeek", px(17.5), 600);
    draw_text(hdc, "Heaven", word_x + dw + px(5.0), word_y, px(120.0), word_h, px(17.5), 600, GOLD, DT_LEFT | DT_VCENTER);

    let close_hover = hovered == 0;
    if close_hover {
        fill_round(hdc, l.close.x, l.close.y, l.close.w, l.close.h, px(9.0), SURFACE_HI);
    }
    draw_text(
        hdc,
        "\u{2715}",
        l.close.x,
        l.close.y,
        l.close.w,
        l.close.h,
        px(12.0),
        400,
        if close_hover { TEXT } else { MUTED },
        DT_CENTER | DT_VCENTER,
    );

    // ---- hero status ----
    let hero = l.hero;
    fill_round_v(hdc, hero.x, hero.y, hero.w, hero.h, px(18.0), HERO_TOP, HERO_BOT);
    stroke_round(hdc, hero.x, hero.y, hero.w, hero.h, px(18.0), SURFACE_EDGE);

    let starting = v.title == "Connecting" || v.title == "Starting\u{2026}";
    let tone = orb_tone(starting, v.protected);
    draw_orb_zone(hdc, &hero, tone, v.protected, s);

    let col_x = hero.x + px(130.0);
    draw_text(hdc, "PROTECTION", col_x, hero.y + px(32.0), px(220.0), px(14.0), px(9.5), 700, DIM, DT_LEFT | DT_VCENTER);
    let title_color = if v.protected { TEXT } else if starting { AMBER } else { RED };
    draw_text(hdc, &v.title, col_x, hero.y + px(45.0), px(260.0), px(36.0), px(25.0), 600, title_color, DT_LEFT | DT_VCENTER);
    draw_text(
        hdc,
        &v.mode_line,
        col_x,
        hero.y + px(81.0),
        px(260.0),
        px(18.0),
        px(13.0),
        400,
        MUTED,
        DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
    );

    let has_addr = v.address != "\u{2014}";
    let addr_face = if has_addr { "Consolas" } else { "Segoe UI" };
    let addr_text = if has_addr { v.address.as_str() } else { "No exit address yet" };
    let addr_w = measure_text(hdc, addr_face, addr_text, px(12.0), 400);
    let chip_y = hero.y + px(105.0);
    let chip_h = px(28.0);
    let chip_w = (addr_w + px(36.0)).min(px(320.0));
    let chip_x = col_x;
    fill_round(hdc, chip_x, chip_y, chip_w, chip_h, px(8.0), rgb(10, 16, 27));
    stroke_round(hdc, chip_x, chip_y, chip_w, chip_h, px(8.0), SURFACE_EDGE);
    draw_circle(hdc, chip_x + px(13.0), chip_y + chip_h / 2, px(3.0), if has_addr { tone } else { DIM });
    draw_text_face(
        hdc,
        addr_face,
        addr_text,
        chip_x + px(23.0),
        chip_y,
        chip_w - px(30.0),
        chip_h,
        px(12.0),
        400,
        if has_addr { TEXT_SOFT } else { MUTED },
        DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
    );

    if let Some(n) = &v.notice {
        let nw = measure_text(hdc, "Segoe UI", n, px(11.0), 600);
        let pw = (nw + px(26.0)).min(px(206.0));
        let ph = px(24.0);
        let pill_x = hero.x + hero.w - px(14.0) - pw;
        let pill_y = hero.y + px(14.0);
        fill_round(hdc, pill_x, pill_y, pw, ph, ph / 2, lerp_color(HERO_TOP, GOLD, 0.16));
        stroke_round(hdc, pill_x, pill_y, pw, ph, ph / 2, lerp_color(HERO_TOP, GOLD, 0.36));
        draw_text(
            hdc,
            n,
            pill_x + px(13.0),
            pill_y,
            pw - px(26.0),
            ph,
            px(11.0),
            600,
            GOLD,
            DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }

    // ---- estimated free-limit meter (local estimate, call count on this IP) ----
    let us = v.usage;
    let meter_x = col_x;
    let meter_w = (hero.x + hero.w - px(14.0) - meter_x).max(0);
    let meter_label_y = hero.y + px(135.0);
    let meter_label_h = px(16.0);
    draw_text(
        hdc,
        "FREE LIMIT \u{b7} EST.",
        meter_x,
        meter_label_y,
        px(110.0),
        meter_label_h,
        px(9.5),
        700,
        DIM,
        DT_LEFT | DT_VCENTER,
    );
    let meter_col = if us.pct >= 90 { RED } else if us.pct >= 75 { AMBER } else { GOLD };
    let meter_text = if !us.known {
        "Waiting for data".to_string()
    } else if v.rotating {
        format!("~{}% \u{b7} rotating\u{2026}", us.pct)
    } else {
        format!("~{}% used \u{b7} {} / ~{} calls", us.pct, us.calls, us.cap)
    };
    draw_text(
        hdc,
        &meter_text,
        meter_x + px(112.0),
        meter_label_y,
        (meter_w - px(112.0)).max(0),
        meter_label_h,
        px(10.5),
        600,
        if us.known { meter_col } else { MUTED },
        DT_RIGHT | DT_VCENTER | DT_END_ELLIPSIS,
    );
    let bar_y = hero.y + px(152.0);
    let bar_h = px(7.0).max(4);
    let bar_r = bar_h / 2;
    fill_round(hdc, meter_x, bar_y, meter_w, bar_h, bar_r, rgb(10, 16, 27));
    stroke_round(hdc, meter_x, bar_y, meter_w, bar_h, bar_r, SURFACE_EDGE);
    let inner_x = meter_x + px(1.0);
    let inner_y = bar_y + px(1.0);
    let inner_w = (meter_w - px(2.0)).max(0);
    let inner_h = (bar_h - px(2.0)).max(2);
    let frac = if us.known { (us.calls as f32 / us.cap.max(1) as f32).clamp(0.0, 1.0) } else { 0.0 };
    let fill_w = (inner_w as f32 * frac).round() as i32;
    if fill_w > 0 {
        if fill_w > inner_h {
            fill_round(hdc, inner_x, inner_y, fill_w, inner_h, inner_h / 2, meter_col);
        } else {
            fill_rect(hdc, inner_x, inner_y, fill_w, inner_h, meter_col);
        }
    }

    // ---- status strip ----
    for sx in [172.0f32, 346.0] {
        fill_rect(hdc, px(sx), px(256.0), hair, px(38.0), HAIRLINE);
    }
    let stat_label_y = px(252.0);
    let stat_val_y = px(269.0);
    let stat_val_h = px(26.0);
    draw_text(hdc, "GUARD", px(34.0), stat_label_y, px(130.0), px(15.0), px(9.5), 700, DIM, DT_LEFT | DT_VCENTER);
    let gdot = match v.guard_kind {
        1 => GREEN,
        2 => AMBER,
        _ => MUTED,
    };
    draw_circle(hdc, px(38.0), stat_val_y + stat_val_h / 2, px(3.5), gdot);
    draw_text(
        hdc,
        &v.guard_label,
        px(49.0),
        stat_val_y,
        px(118.0),
        stat_val_h,
        px(13.0),
        600,
        if v.guard_kind == 0 { MUTED } else { TEXT },
        DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
    );
    draw_text(hdc, "ROTATION", px(188.0), stat_label_y, px(150.0), px(15.0), px(9.5), 700, DIM, DT_LEFT | DT_VCENTER);
    draw_text(
        hdc,
        &v.rotation_line,
        px(188.0),
        stat_val_y,
        px(150.0),
        stat_val_h,
        px(13.0),
        600,
        TEXT,
        DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
    );
    draw_text(hdc, "TODAY", px(362.0), stat_label_y, px(136.0), px(15.0), px(9.5), 700, DIM, DT_LEFT | DT_VCENTER);
    draw_text(
        hdc,
        &v.today,
        px(362.0),
        stat_val_y,
        px(136.0),
        stat_val_h,
        px(13.0),
        600,
        TEXT,
        DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
    );

    // ---- action buttons ----
    let primary_hover = hovered == 1;
    let (ptop, pbot) = if primary_hover {
        (rgb(255, 226, 172), rgb(243, 197, 118))
    } else {
        (GOLD_HI, GOLD_DEEP)
    };
    fill_round_v(hdc, l.newip.x, l.newip.y, l.newip.w, l.newip.h, px(12.0), ptop, pbot);
    stroke_round(
        hdc,
        l.newip.x,
        l.newip.y,
        l.newip.w,
        l.newip.h,
        px(12.0),
        lerp_color(GOLD, rgb(255, 255, 255), if primary_hover { 0.42 } else { 0.20 }),
    );
    let label = "New IP now";
    let tw = measure_text(hdc, "Segoe UI", label, px(13.5), 600);
    let glyph_sz = px(19.0);
    let group_w = glyph_sz + px(7.0) + tw;
    let gx = l.newip.x + (l.newip.w - group_w) / 2;
    let gy = l.newip.cy() - glyph_sz / 2;
    let btn_denom = (l.newip.h - 1).max(1) as f32;
    draw_rgba(
        hdc,
        gx,
        gy,
        glyph_sz,
        glyph_sz,
        ASSET_GLYPH,
        ASSET_GLYPH_W,
        ASSET_GLYPH_W,
        &|dy| {
            let row = (gy - l.newip.y + dy).clamp(0, l.newip.h - 1);
            lerp_color(ptop, pbot, row as f32 / btn_denom)
        },
    );
    draw_text(
        hdc,
        label,
        gx + glyph_sz + px(7.0),
        l.newip.y,
        tw + px(6.0),
        l.newip.h,
        px(13.5),
        600,
        INK,
        DT_LEFT | DT_VCENTER,
    );

    for (rect, idx, label) in [
        (l.tor, 2usize, if v.tor_active { "Back to WARP" } else { "Try Tor" }),
        (l.repair, 3usize, "Repair WARP"),
    ] {
        let hov = hovered == idx;
        let (fill, edge) = if hov {
            (rgb(32, 45, 69), rgb(64, 85, 122))
        } else {
            (rgb(24, 34, 53), rgb(40, 55, 82))
        };
        fill_round(hdc, rect.x, rect.y, rect.w, rect.h, px(12.0), fill);
        stroke_round(hdc, rect.x, rect.y, rect.w, rect.h, px(12.0), edge);
        draw_text(
            hdc,
            label,
            rect.x + px(4.0),
            rect.y,
            rect.w - px(8.0),
            rect.h,
            px(13.0),
            500,
            if hov { TEXT } else { TEXT_SOFT },
            DT_CENTER | DT_VCENTER | DT_END_ELLIPSIS,
        );
    }

    // ---- automation panel ----
    draw_text(hdc, "AUTOMATION", px(34.0), px(384.0), px(120.0), px(16.0), px(9.5), 700, DIM, DT_LEFT | DT_VCENTER);
    let aw = measure_text(hdc, "Segoe UI", "AUTOMATION", px(9.5), 700);
    let line_x = px(34.0) + aw + px(14.0);
    fill_rect(hdc, line_x, px(391.0), (px(LW - 34.0) - line_x).max(0), hair, HAIRLINE);

    let panel = rr(22.0, 408.0, LW - 44.0, 196.0, s);
    fill_round(hdc, panel.x, panel.y, panel.w, panel.h, px(16.0), SURFACE);
    stroke_round(hdc, panel.x, panel.y, panel.w, panel.h, px(16.0), SURFACE_EDGE);

    for i in 1..5 {
        let r = l.rows[i];
        fill_rect(hdc, r.x + px(12.0), r.y - px(1.0), r.w - px(24.0), hair, HAIRLINE);
    }
    let keys = toggles_and_keys();
    for (i, row) in l.rows.iter().enumerate() {
        let hov = hovered == 4 + i;
        if hov {
            fill_round(hdc, row.x, row.y, row.w, row.h, px(9.0), SURFACE_HI);
        }
        draw_text(
            hdc,
            keys[i].1,
            row.x + px(14.0),
            row.y,
            row.w - px(74.0),
            row.h,
            px(12.8),
            400,
            if hov { TEXT } else { TEXT_SOFT },
            DT_LEFT | DT_VCENTER | DT_END_ELLIPSIS,
        );
        let tw = px(40.0);
        let th = px(22.0);
        let tx = row.x + row.w - px(12.0) - tw;
        let ty = row.y + (row.h - th) / 2;
        draw_toggle(hdc, tx, ty, v.toggles[i], hov, if hov { SURFACE_HI } else { SURFACE }, s);
    }

    // ---- footer ----
    let foot_y = px(616.0);
    let foot_h = px(28.0);
    let fa_x = px(34.0);
    let fa_w = measure_text(hdc, "Segoe UI", TAGLINE_A, px(11.0), 400);
    draw_text(hdc, TAGLINE_A, fa_x, foot_y, fa_w + px(4.0), foot_h, px(11.0), 400, DIM, DT_LEFT | DT_VCENTER);
    let dot_x = fa_x + fa_w + px(9.0);
    draw_circle(hdc, dot_x, foot_y + foot_h / 2, px(1.5), DIM);
    draw_text(hdc, TAGLINE_B, dot_x + px(9.0), foot_y, px(180.0), foot_h, px(11.0), 600, HANDLE, DT_LEFT | DT_VCENTER);

    let quit_hover = hovered == 9;
    if quit_hover {
        fill_round(hdc, l.quit.x, l.quit.y, l.quit.w, l.quit.h, px(8.0), rgb(54, 29, 36));
    }
    draw_text(
        hdc,
        "Quit",
        l.quit.x,
        l.quit.y,
        l.quit.w,
        l.quit.h,
        px(12.5),
        500,
        if quit_hover { RED } else { MUTED },
        DT_CENTER | DT_VCENTER,
    );
}

fn hit_index(s: f32, x: i32, y: i32) -> Option<(usize, Act)> {
    for (i, (act, r)) in hit_actions(s).iter().enumerate() {
        if r.has(x, y) {
            return Some((i, *act));
        }
    }
    None
}

struct FrameBuf {
    w: i32,
    h: i32,
    clean_dc: HDC,
    clean_bmp: HBITMAP,
    clean_old: HGDIOBJ,
    work_dc: HDC,
    work_bmp: HBITMAP,
    work_old: HGDIOBJ,
    ready: bool,
}

thread_local! {
    static FRAME: RefCell<Option<FrameBuf>> = const { RefCell::new(None) };
}

unsafe fn release_buf(dc: HDC, bmp: HBITMAP, old: HGDIOBJ) {
    if dc != 0 {
        if old != 0 {
            SelectObject(dc, old);
        }
        if bmp != 0 {
            DeleteObject(bmp);
        }
        DeleteDC(dc);
    }
}

fn drop_frame() {
    FRAME.with(|cell| {
        if let Some(fb) = cell.borrow_mut().take() {
            unsafe {
                release_buf(fb.clean_dc, fb.clean_bmp, fb.clean_old);
                release_buf(fb.work_dc, fb.work_bmp, fb.work_old);
            }
        }
    });
}

fn make_buf(screen: HDC, w: i32, h: i32) -> Option<(HDC, HBITMAP, HGDIOBJ)> {
    unsafe {
        let dc = CreateCompatibleDC(screen);
        if dc == 0 {
            return None;
        }
        let bmp = CreateCompatibleBitmap(screen, w, h);
        if bmp == 0 {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        Some((dc, bmp, old))
    }
}

/// Run `f` with the persistent back buffers for this window size (allocated on first use).
/// `clean` holds the last complete render; animation ticks copy it into `work`, refresh only the
/// orb slice and blit the result, so a 25 fps pulse costs a few GDI calls instead of a full paint.
fn with_frame<R>(screen: HDC, w: i32, h: i32, f: impl FnOnce(&mut FrameBuf) -> R) -> Option<R> {
    FRAME.with(|cell| {
        let mut slot = cell.borrow_mut();
        let rebuild = !matches!(slot.as_ref(), Some(fb) if fb.w == w && fb.h == h);
        if rebuild {
            if let Some(old) = slot.take() {
                unsafe {
                    release_buf(old.clean_dc, old.clean_bmp, old.clean_old);
                    release_buf(old.work_dc, old.work_bmp, old.work_old);
                }
            }
            let (cdc, cbmp, cold) = make_buf(screen, w, h)?;
            let Some((wdc, wbmp, wold)) = make_buf(screen, w, h) else {
                unsafe { release_buf(cdc, cbmp, cold) };
                return None;
            };
            *slot = Some(FrameBuf {
                w,
                h,
                clean_dc: cdc,
                clean_bmp: cbmp,
                clean_old: cold,
                work_dc: wdc,
                work_bmp: wbmp,
                work_old: wold,
                ready: false,
            });
        }
        Some(f(slot.as_mut().unwrap()))
    })
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(ctx) = WCTX.get() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    let s = ctx.scale;
    match msg {
        WM_NCHITTEST => {
            let sx = (lparam & 0xffff) as i16 as i32;
            let sy = ((lparam >> 16) & 0xffff) as i16 as i32;
            let mut pt = POINT { x: sx, y: sy };
            ScreenToClient(hwnd, &mut pt);
            let l = layout(s);
            if l.close.has(pt.x, pt.y) {
                return HTCLIENT as LRESULT;
            }
            if pt.y < (64.0 * s).round() as i32 {
                return HTCAPTION as LRESULT;
            }
            HTCLIENT as LRESULT
        }
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            let w = rc.right - rc.left;
            let h = rc.bottom - rc.top;
            if w > 0 && h > 0 {
                let hl = layout(s);
                let pr = ps.rcPaint;
                let zone_r = hl.hero.x + ((ORB_ZONE_W * s).round() as i32).min(hl.hero.w);
                let mut anim_only = pr.left >= hl.hero.x
                    && pr.right <= zone_r
                    && pr.top >= hl.hero.y
                    && pr.bottom <= hl.hero.y + hl.hero.h
                    && pr.right > pr.left;
                let mut anim_view: Option<View> = None;
                if anim_only {
                    let v = build_view(&ctx.cfg, Duration::from_millis(350));
                    if v.protected {
                        anim_view = Some(v);
                    } else {
                        anim_only = false;
                    }
                }
                if anim_only {
                    let v = anim_view.take().unwrap();
                    ORB_PROTECTED.store(true, Ordering::Relaxed);
                    let starting = v.title == "Connecting" || v.title == "Starting\u{2026}";
                    let tone = orb_tone(starting, true);
                    let drawn = with_frame(hdc, w, h, |fb| {
                        if !fb.ready {
                            return false;
                        }
                        unsafe {
                            BitBlt(fb.work_dc, 0, 0, w, h, fb.clean_dc, 0, 0, SRCCOPY);
                            draw_orb_zone(fb.work_dc, &hl.hero, tone, true, s);
                            BitBlt(hdc, 0, 0, w, h, fb.work_dc, 0, 0, SRCCOPY);
                        }
                        true
                    })
                    .unwrap_or(false);
                    if !drawn {
                        let _ = with_frame(hdc, w, h, |fb| {
                            paint_window(fb.clean_dc, w, h, &ctx.cfg, s);
                            fb.ready = true;
                            unsafe { BitBlt(hdc, 0, 0, w, h, fb.clean_dc, 0, 0, SRCCOPY) };
                        });
                    }
                } else {
                    let _ = with_frame(hdc, w, h, |fb| {
                        paint_window(fb.clean_dc, w, h, &ctx.cfg, s);
                        fb.ready = true;
                        unsafe { BitBlt(hdc, 0, 0, w, h, fb.clean_dc, 0, 0, SRCCOPY) };
                    });
                }
            }
            EndPaint(hwnd, &ps);
            0
        }
        WM_TIMER => {
            if wparam == ORB_TIMER_ID {
                if ORB_PROTECTED.load(Ordering::Relaxed) {
                    let hl = layout(s);
                    let rc = RECT {
                        left: hl.hero.x,
                        top: hl.hero.y,
                        right: hl.hero.x + ((ORB_ZONE_W * s).round() as i32).min(hl.hero.w),
                        bottom: hl.hero.y + hl.hero.h,
                    };
                    InvalidateRect(hwnd, &rc, 0);
                } else {
                    KillTimer(hwnd, ORB_TIMER_ID);
                }
            } else {
                if ORB_PROTECTED.load(Ordering::Relaxed) {
                    SetTimer(hwnd, ORB_TIMER_ID, ORB_FRAME_MS, None);
                }
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_MOUSEMOVE => {
            let x = (lparam & 0xffff) as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            let idx = hit_index(s, x, y).map(|(i, _)| i).unwrap_or(usize::MAX);
            if HOVER.swap(idx, Ordering::Relaxed) != idx {
                InvalidateRect(hwnd, std::ptr::null(), 0);
            }
            0
        }
        WM_LBUTTONUP => {
            let x = (lparam & 0xffff) as i16 as i32;
            let y = ((lparam >> 16) & 0xffff) as i16 as i32;
            if let Some((_, act)) = hit_index(s, x, y) {
                run_action(&ctx.cfg, act);
                if act == Act::Close || act == Act::Quit {
                    DestroyWindow(hwnd);
                } else {
                    InvalidateRect(hwnd, std::ptr::null(), 0);
                }
            }
            0
        }
        WM_KEYDOWN => {
            if wparam == 0x1B {
                DestroyWindow(hwnd);
            }
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            KillTimer(hwnd, ORB_TIMER_ID);
            drop_frame();
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// Window process entry (`--window`): clean minimal DeepSeek Heaven window.
pub fn run_window(cfg: Cfg) {
    unsafe {
        SetProcessDPIAware();
    }
    if !win::acquire_single_instance("deepseek-heaven-Window") {
        // Already open: bring it to front.
        unsafe {
            let hwnd = FindWindowW(wide(WINDOW_CLASS).as_ptr(), std::ptr::null());
            if hwnd != 0 {
                ShowWindow(hwnd, SW_SHOWNORMAL);
                SetForegroundWindow(hwnd);
            }
        }
        return;
    }
    let s = dpi_scale();
    let _ = WCTX.set(WindowCtx { cfg: cfg.clone(), scale: s });
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = wide(WINDOW_CLASS);
        let app_icon = create_icon_from_raw(ASSET_APPICON, ASSET_APPICON_W);
        let wc = WNDCLASSW {
            style: CS_HREDRAW | CS_VREDRAW | CS_DROPSHADOW,
            lpfnWndProc: Some(window_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: if app_icon != 0 { app_icon } else { LoadIconW(0, IDI_APPLICATION) },
            hCursor: LoadCursorW(0, IDC_ARROW),
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let w = (LW * s).round() as i32;
        let h = (LH * s).round() as i32;
        let sw = GetSystemMetrics(SM_CXSCREEN);
        let sh = GetSystemMetrics(SM_CYSCREEN);
        let x = ((sw - w) / 2).max(0);
        let y = ((sh - h) / 2).max(0);
        let title = wide(APP_NAME);
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            w,
            h,
            0,
            0,
            hinst,
            std::ptr::null(),
        );
        if hwnd == 0 {
            return;
        }
        if app_icon != 0 {
            SendMessageW(hwnd, WM_SETICON, ICON_SMALL as usize, app_icon as isize);
            SendMessageW(hwnd, WM_SETICON, ICON_BIG as usize, app_icon as isize);
        }
        let rgn = CreateRoundRectRgn(0, 0, w + 1, h + 1, (32.0 * s) as i32, (32.0 * s) as i32);
        SetWindowRgn(hwnd, rgn, 1);
        ShowWindow(hwnd, SW_SHOWNORMAL);
        SetForegroundWindow(hwnd);
        UpdateWindow(hwnd);
        SetTimer(hwnd, 1, 1000, None);
        SetTimer(hwnd, ORB_TIMER_ID, ORB_FRAME_MS, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn open_window() {
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .arg("--window")
            .creation_flags(win::DETACHED_PROCESS | win::CREATE_NO_WINDOW)
            .spawn();
    }
}

fn close_window() {
    unsafe {
        let hwnd = FindWindowW(wide(WINDOW_CLASS).as_ptr(), std::ptr::null());
        if hwnd != 0 {
            PostMessageW(hwnd, WM_CLOSE, 0, 0);
        }
    }
}

// ------------------------------------------------------------------ tray

static TRAY_CFG: OnceLock<Cfg> = OnceLock::new();
static TRAY_HWND: AtomicUsize = AtomicUsize::new(0);
static TRAY_ICONS: OnceLock<Mutex<TrayIcons>> = OnceLock::new();
static TRAY_CURRENT: AtomicUsize = AtomicUsize::new(usize::MAX);

struct TrayIcons {
    green: HICON,
    amber: HICON,
}

unsafe fn create_icon_from_raw(raw: &[u8], size: i32) -> HICON {
    let mut bmi: BITMAPINFO = std::mem::zeroed();
    bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = size;
    bmi.bmiHeader.biHeight = -size; // top-down
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB;
    let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
    let color_bmp = CreateDIBSection(0, &bmi, DIB_RGB_COLORS, &mut bits, 0, 0);
    if color_bmp == 0 || bits.is_null() {
        return 0;
    }
    let need = (size as usize) * (size as usize) * 4;
    if raw.len() >= need {
        std::ptr::copy_nonoverlapping(raw.as_ptr(), bits as *mut u8, need);
    }
    let mask = CreateBitmap(size, size, 1, 1, std::ptr::null());
    let ii = ICONINFO {
        fIcon: 1,
        xHotspot: 0,
        yHotspot: 0,
        hbmMask: mask,
        hbmColor: color_bmp,
    };
    let icon = CreateIconIndirect(&ii);
    DeleteObject(color_bmp);
    DeleteObject(mask);
    icon
}

fn tray_active(cfg: &Cfg) -> bool {
    if !win::opencode_running() {
        return false;
    }
    let hb: i64 = fs::read_to_string(&cfg.heartbeat_guard)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0);
    hb > 0 && now_i() - hb <= 35
}

fn copy_wide(text: &str, dst: &mut [u16]) {
    if dst.is_empty() {
        return;
    }
    let w = wide(text);
    let n = w.len().min(dst.len());
    dst[..n].copy_from_slice(&w[..n]);
    if n == dst.len() {
        dst[n - 1] = 0;
    }
}

/// Show a native tray toast/balloon (Windows turns balloons into Action Center toasts).
pub fn notify(title: &str, body: &str) -> bool {
    let raw = TRAY_HWND.load(Ordering::Relaxed);
    if raw == 0 {
        return false;
    }
    unsafe {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = raw as HWND;
        nid.uID = 1;
        nid.uFlags = NIF_INFO;
        copy_wide(title, &mut nid.szInfoTitle);
        copy_wide(body, &mut nid.szInfo);
        nid.Anonymous.uTimeout = 10_000;
        nid.dwInfoFlags = NIIF_INFO;
        Shell_NotifyIconW(NIM_MODIFY, &nid) != 0
    }
}

unsafe fn tray_fill(cfg: &Cfg, hwnd: HWND, icon: HICON, tip: &str) -> NOTIFYICONDATAW {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_APP + 1;
    nid.hIcon = icon;
    let wt = wide(tip);
    let n = wt.len().min(127);
    nid.szTip[..n].copy_from_slice(&wt[..n]);
    let _ = cfg;
    nid
}

unsafe fn tray_update(cfg: &Cfg, hwnd: HWND) {
    let active = tray_active(cfg);
    let rotating = crate::util::rotation_gate_active(cfg);
    let idx = if active && !rotating { 0 } else { 1 };
    let icons = TRAY_ICONS.get_or_init(|| {
        Mutex::new(TrayIcons {
            green: create_icon_from_raw(ASSET_TRAY_GREEN, ASSET_TRAY_W),
            amber: create_icon_from_raw(ASSET_TRAY_AMBER, ASSET_TRAY_W),
        })
    });
    let icon = match icons.lock() {
        Ok(g) => {
            let ic = if idx == 0 { g.green } else { g.amber };
            if ic != 0 {
                ic
            } else {
                LoadIconW(0, IDI_APPLICATION)
            }
        }
        Err(_) => LoadIconW(0, IDI_APPLICATION),
    };
    let tip = if rotating {
        format!("{APP_NAME} \u{2014} Rotating IP (OpenCode paused)")
    } else if active {
        format!("{APP_NAME} \u{2014} Protected")
    } else if win::opencode_running() {
        format!("{APP_NAME} \u{2014} Starting\u{2026}")
    } else {
        format!("{APP_NAME} \u{2014} Idle (OpenCode is closed)")
    };
    if TRAY_CURRENT.load(Ordering::Relaxed) != idx {
        TRAY_CURRENT.store(idx, Ordering::Relaxed);
        let nid = tray_fill(cfg, hwnd, icon, &tip);
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    } else {
        let nid = tray_fill(cfg, hwnd, icon, &tip);
        Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn tray_menu(cfg: &Cfg, hwnd: HWND) {
    let menu = CreatePopupMenu();
    if menu == 0 {
        return;
    }
    let open = wide("Open DeepSeek Heaven");
    let newip = wide("New IP now");
    let repair = wide("Repair WARP");
    let tor_on = egress_mode(cfg) == "tor";
    let tor = wide(if tor_on { "Back to WARP" } else { "Try Tor" });
    let quit = wide("Quit DeepSeek Heaven");
    AppendMenuW(menu, MF_STRING, 1, open.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, 2, newip.as_ptr());
    AppendMenuW(menu, MF_STRING, 3, tor.as_ptr());
    AppendMenuW(menu, MF_STRING, 4, repair.as_ptr());
    AppendMenuW(menu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(menu, MF_STRING, 5, quit.as_ptr());
    let mut pt = POINT { x: 0, y: 0 };
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY | TPM_BOTTOMALIGN | TPM_LEFTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    ) as usize;
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(menu);
    match cmd {
        1 => open_window(),
        2 => {
            request_new_ip(cfg);
            open_window();
        }
        3 => {
            switch_tor(cfg);
            open_window();
        }
        4 => {
            repair_warp(cfg);
            open_window();
        }
        5 => {
            turn_off(cfg);
            close_window();
            let msg = "DeepSeek Heaven turned off".to_string();
            let nid = tray_fill(cfg, hwnd, 0, &msg);
            Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
        }
        _ => {}
    }
}

unsafe extern "system" fn tray_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let Some(cfg) = TRAY_CFG.get() else {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    };
    match msg {
        m if m == WM_APP + 1 => {
            let ev = (lparam as usize & 0xffff) as u32;
            match ev {
                WM_LBUTTONUP | WM_LBUTTONDBLCLK => open_window(),
                WM_RBUTTONUP | WM_CONTEXTMENU => tray_menu(cfg, hwnd),
                _ => {}
            }
            0
        }
        WM_TIMER => {
            if cfg.openhop_off_file.is_file() {
                let nid = tray_fill(cfg, hwnd, 0, "");
                Shell_NotifyIconW(NIM_DELETE, &nid);
                close_window();
                PostQuitMessage(0);
                return 0;
            }
            tray_update(cfg, hwnd);
            0
        }
        WM_CLOSE => {
            DestroyWindow(hwnd);
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, 1);
            let nid = tray_fill(cfg, hwnd, 0, "");
            Shell_NotifyIconW(NIM_DELETE, &nid);
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn run_tray(cfg: Cfg) -> ! {
    unsafe {
        SetProcessDPIAware();
    }
    let _ = TRAY_CFG.set(cfg.clone());
    unsafe {
        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = wide(TRAY_CLASS);
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(tray_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: 0,
            hCursor: 0,
            hbrBackground: 0,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);
        let title = wide("DeepSeek Heaven Tray");
        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            0,
            0,
            0,
            0,
            0,
            0,
            0,
            hinst,
            std::ptr::null(),
        );
        if hwnd == 0 {
            std::process::exit(1);
        }
        TRAY_HWND.store(hwnd as usize, Ordering::Relaxed);
        tray_update(&cfg, hwnd);
        SetTimer(hwnd, 1, 1500, None);
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, 0, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    std::process::exit(0);
}

// ------------------------------------------------------------------ supervisor

fn guard_supervisor(cfg: Cfg) {
    if std::env::var("OPENHOP_RS_NO_GUARD").map(|v| v == "1").unwrap_or(false) {
        // Test switch: keep the tray/proxy/keeper running without touching OpenCode's log or database.
        return;
    }
    loop {
        if cfg.openhop_off_file.is_file() {
            return;
        }
        if win::opencode_running() {
            guard::run_guard(cfg.clone());
        } else {
            thread::sleep(Duration::from_secs(4));
        }
        if cfg.openhop_off_file.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(800));
    }
}

fn keeper_supervisor(cfg: Cfg) {
    loop {
        if cfg.openhop_off_file.is_file() {
            return;
        }
        keeper::keeper_loop(cfg.clone());
        if cfg.openhop_off_file.is_file() {
            return;
        }
        thread::sleep(Duration::from_millis(800));
    }
}

/// Background supervisor: guard + keeper/proxy threads. With `tray = true` also shows the tray icon
/// and never returns. With `tray = false` returns once the user turns the app off.
pub fn run_supervisor(cfg: Cfg, tray: bool, autostart: bool, show_window: bool) {
    unsafe {
        SetProcessDPIAware();
    }
    if autostart && cfg.openhop_off_file.is_file() {
        return;
    }
    if !autostart {
        let _ = fs::remove_file(&cfg.openhop_off_file);
    }
    let mut acquired = win::acquire_single_instance("deepseek-heaven-Service");
    if !acquired && !autostart {
        // A just-quit instance may still be releasing the mutex for a moment.
        for _ in 0..15 {
            thread::sleep(Duration::from_millis(200));
            if win::acquire_single_instance("deepseek-heaven-Service") {
                acquired = true;
                break;
            }
        }
    }
    if !acquired {
        open_window();
        return;
    }
    ensure_autostart_default(&cfg);
    append_log(&cfg.startup_log, &format!("DeepSeek Heaven starting (port {}, mode={})", cfg.service_port, egress_mode(&cfg)));

    {
        let c = cfg.clone();
        thread::spawn(move || guard_supervisor(c));
    }
    {
        let c = cfg.clone();
        thread::spawn(move || keeper_supervisor(c));
    }
    if show_window {
        open_window();
    }

    if tray {
        run_tray(cfg);
    }
    loop {
        if cfg.openhop_off_file.is_file() {
            close_window();
            std::process::exit(0);
        }
        thread::sleep(Duration::from_millis(1000));
    }
}
fn ensure_autostart_default(cfg: &Cfg) {
    // Only the real install keeps the Windows Run entry in sync; scratch test folders never touch it.
    if cfg.data_dir != crate::util::local_appdata().join("openhop-rs") {
        return;
    }
    if setting_bool(&cfg.settings_file, "start_with_windows", true) {
        let exe = std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        if !exe.is_empty() {
            let cmd = format!("\"{exe}\" --tray --autostart");
            let current = win::get_autostart(AUTOSTART_VALUE).unwrap_or_default();
            if current != cmd {
                win::set_autostart(AUTOSTART_VALUE, Some(&cmd));
            }
        }
    } else {
        win::set_autostart(AUTOSTART_VALUE, None);
    }
}

/// Turn the app off on behalf of `--stop` / tests.
pub fn stop_everything(cfg: &Cfg) {
    turn_off(cfg);
    close_window();
    let _ = &oc::CONTINUE_MSG;
    let _ = find_warp_cli();
}
