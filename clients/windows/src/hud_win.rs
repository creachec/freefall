//! Native Win32 Skydive-style floating HUD, confirmation pill, quick-text bar,
//! and click-through Ink annotation overlay (excluded from screen capture via
//! `WDA_EXCLUDEFROMCAPTURE`).

use std::cell::RefCell;
use std::f32::consts::{PI, TAU};
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, ANTIALIASED_QUALITY, BI_RGB, BITMAPINFO, BITMAPINFOHEADER,
    BLENDFUNCTION, BeginPaint, CLIP_DEFAULT_PRECIS, CreateCompatibleDC, CreateDIBSection,
    CreateFontW, CreateSolidBrush, DEFAULT_CHARSET, DEFAULT_PITCH, DIB_RGB_COLORS, DT_CALCRECT,
    DT_CENTER, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER, DT_WORDBREAK,
    DeleteDC, DeleteObject, DrawTextW, EndPaint, FF_SWISS, FW_BOLD, FW_MEDIUM, FW_NORMAL,
    FW_SEMIBOLD, FillRect, FrameRect, GetDC, HBITMAP, HBRUSH, HDC, HFONT, HGDIOBJ, InvalidateRect,
    OPAQUE, OUT_TT_PRECIS, PAINTSTRUCT, ReleaseDC, SelectObject, SetBkColor, SetBkMode,
    SetTextColor, TRANSPARENT,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    SetFocus, TME_LEAVE, TRACKMOUSEEVENT, TrackMouseEvent, VK_ESCAPE, VK_RETURN,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CallWindowProcW, CreateWindowExW, DefWindowProcW, DestroyWindow,
    DispatchMessageW, GWLP_USERDATA, GWLP_WNDPROC, GetClassInfoExW, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, GetWindowTextLengthW, GetWindowTextW, HTCLIENT, HTTRANSPARENT,
    HWND_TOPMOST, IDC_ARROW, IDC_HAND, KillTimer, LoadCursorW, MA_NOACTIVATE, MSG, PostMessageW,
    PostQuitMessage, RegisterClassExW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOSIZE, SendMessageW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowDisplayAffinity, SetWindowLongPtrW, SetWindowPos, SetWindowTextW,
    ShowWindow, TranslateMessage, ULW_ALPHA, UpdateLayeredWindow, WINDOW_DISPLAY_AFFINITY,
    WINDOW_EX_STYLE, WINDOW_STYLE, WM_ACTIVATE, WM_APP, WM_CHAR, WM_CLOSE, WM_CTLCOLOREDIT,
    WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_MOUSEACTIVATE,
    WM_MOUSEMOVE, WM_NCHITTEST, WM_PAINT, WM_SETCURSOR, WM_SETFONT, WM_TIMER, WNDCLASSEXW,
    WNDPROC, WS_CHILD, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP, WS_TABSTOP, WS_VISIBLE,
};
use windows::core::PCWSTR;

use crate::hud_api::{ConfirmView, HudAction, HudHandle, HudPhase, HudUpdate, InkDrawItem};
use crate::tray_win::{self, TrayEvent, TrayIcon, WM_TRAYICON};

const HUD_W: i32 = 580;
const HUD_H: i32 = 440;
const HUD_TOP_MARGIN: i32 = 14;

const POPUP_W: i32 = 440;
const POPUP_H: i32 = 44;

const ORB_CX: f32 = HUD_W as f32 * 0.5;
const ORB_CY: f32 = 32.0;
const ORB_RADIUS: f32 = 18.0;

const PILL_Y: f32 = 58.0;
const PILL_H: f32 = 38.0;
const PILL_RADIUS: f32 = 19.0;
const PILL_MIN_W: f32 = 286.0;
const PILL_MAX_W: f32 = 430.0;

const BUBBLE_Y: f32 = 104.0;
const BUBBLE_MAX_W: f32 = 480.0;
const BUBBLE_TTL_S: f64 = 6.5;
const BUBBLE_FADE_S: f64 = 0.8;

const ANSWER_W: f32 = 532.0;
const ANSWER_MIN_H: f32 = 96.0;
const ANSWER_MAX_H: f32 = 316.0;
const ANSWER_MAX_CHARS: usize = 1_200;
const ANSWER_RAW_MAX_CHARS: usize = 2_000;
const ANSWER_TTL_S: f64 = 45.0;
const ANSWER_FADE_S: f64 = 1.2;
const COPIED_FLASH_S: f64 = 2.0;

const CONFIRM_W: f32 = 464.0;
const CONFIRM_H: f32 = 88.0;

const INK_FADE_IN_S: f64 = 0.14;
const INK_FADE_OUT_S: f64 = 0.8;

const WM_HUD_WAKE: u32 = WM_APP + 41;
const TIMER_ANIM_ID: usize = 1;
const ANIM_ACTIVE_MS: u32 = 33;
const ANIM_IDLE_MS: u32 = 66;

const WDA_EXCLUDEFROMCAPTURE: WINDOW_DISPLAY_AFFINITY = WINDOW_DISPLAY_AFFINITY(0x0000_0011);
const WM_MOUSELEAVE: u32 = 0x02A3;
const ES_AUTOHSCROLL_RAW: u32 = 0x0080;
const WA_INACTIVE_LOWORD: usize = 0;

const HUD_CLASS: &str = "FreefallSkydiveHudWnd";
const POPUP_CLASS: &str = "FreefallSkydiveQuickTextWnd";
const INK_CLASS: &str = "FreefallSkydiveInkWnd";

// ============================================================================
// Public Handle & Entry Point
// ============================================================================

/// Thread-safe handle driving the Windows Skydive HUD + Tray + Ink overlay.
pub struct WinHudHandle {
    tx: mpsc::Sender<HudUpdate>,
    actions: Arc<Mutex<Vec<HudAction>>>,
    hwnd_raw: Arc<AtomicIsize>,
    closed: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl WinHudHandle {
    fn wake_window(&self, msg: u32) {
        let raw = self.hwnd_raw.load(Ordering::Acquire);
        if raw != 0 {
            unsafe {
                let _ = PostMessageW(Some(HWND(raw as *mut c_void)), msg, WPARAM(0), LPARAM(0));
            }
        }
    }
}

impl HudHandle for WinHudHandle {
    fn update(&self, msg: HudUpdate) {
        let is_shutdown = matches!(msg, HudUpdate::Shutdown);
        let _ = self.tx.send(msg);
        if is_shutdown {
            self.wake_window(WM_CLOSE);
        } else {
            self.wake_window(WM_HUD_WAKE);
        }
    }

    fn drain_actions(&self) -> Vec<HudAction> {
        let mut guard = self.actions.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *guard)
    }
}

impl Drop for WinHudHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(HudUpdate::Shutdown);
        self.wake_window(WM_CLOSE);

        // Bounded wait so shutdown can never hang even if the desktop session is closing.
        let deadline = Instant::now() + Duration::from_millis(1500);
        while !self.closed.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if self.closed.load(Ordering::Acquire)
            && let Some(h) = self.thread.take()
        {
            let _ = h.join();
        }
    }
}

/// Spawn the floating Skydive HUD + Quick-Text bar + Ink overlay + System Tray
/// on a dedicated Win32 GUI thread.
pub fn start(initial_mode: Mode, live_active: bool) -> Result<Box<dyn HudHandle>, String> {
    crate::wnd::dpi_aware();

    let (tx, rx) = mpsc::channel::<HudUpdate>();
    let actions = Arc::new(Mutex::new(Vec::new()));
    let hwnd_raw = Arc::new(AtomicIsize::new(0));
    let closed = Arc::new(AtomicBool::new(false));
    let (ready_tx, ready_rx) = mpsc::channel::<Result<isize, String>>();

    let actions_t = actions.clone();
    let hwnd_raw_t = hwnd_raw.clone();
    let closed_t = closed.clone();

    let handle = thread::Builder::new()
        .name("freefall-win-hud".into())
        .spawn(move || {
            run_gui_thread(
                initial_mode,
                live_active,
                rx,
                actions_t,
                hwnd_raw_t,
                ready_tx,
            );
            closed_t.store(true, Ordering::Release);
        })
        .map_err(|e| format!("failed to spawn Windows HUD thread: {e}"))?;

    match ready_rx.recv_timeout(Duration::from_secs(3)) {
        Ok(Ok(raw)) => {
            hwnd_raw.store(raw, Ordering::Release);
            Ok(Box::new(WinHudHandle {
                tx,
                actions,
                hwnd_raw,
                closed,
                thread: Some(handle),
            }))
        }
        Ok(Err(err)) => {
            let _ = handle.join();
            Err(err)
        }
        Err(_) => Err("timed out initializing Windows Skydive HUD".into()),
    }
}

// ============================================================================
// Pure Geometry, Layout, State & Formatting Helpers (OS-independent & tested)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct RectF {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl RectF {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center(self) -> (f32, f32) {
        (self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    pub fn contains(self, px: f32, py: f32) -> bool {
        px >= self.x && px <= self.right() && py >= self.y && py <= self.bottom()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HitTarget {
    None,
    PillBody,
    MicButton,
    QuickTextButton,
    StopButton,
    AnswerBody,
    AnswerInsert,
    AnswerCopy,
    AnswerDismiss,
    ConfirmApprove,
    ConfirmDeny,
}

impl HitTarget {
    pub fn is_clickable(self) -> bool {
        matches!(
            self,
            HitTarget::MicButton
                | HitTarget::QuickTextButton
                | HitTarget::StopButton
                | HitTarget::AnswerInsert
                | HitTarget::AnswerCopy
                | HitTarget::AnswerDismiss
                | HitTarget::ConfirmApprove
                | HitTarget::ConfirmDeny
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct HudLayout {
    pub pill: RectF,
    pub status_dot_center: (f32, f32),
    pub label_rect: RectF,
    pub mode_chip: RectF,
    pub mic_btn: RectF,
    pub text_btn: RectF,
    pub stop_btn: RectF,
    pub bubble: Option<RectF>,
    pub answer_card: Option<RectF>,
    pub answer_insert: Option<RectF>,
    pub answer_copy: Option<RectF>,
    pub answer_dismiss: Option<RectF>,
    pub confirm_card: Option<RectF>,
    pub confirm_approve: Option<RectF>,
    pub confirm_deny: Option<RectF>,
}

impl HudLayout {
    pub fn compute(
        status_text: &str,
        mode_text: &str,
        bubble_dims: Option<(f32, f32)>,
        answer_body_h: Option<f32>,
        has_confirm: bool,
    ) -> Self {
        let est_label_w = (status_text.chars().count() as f32 * 7.6).clamp(58.0, 154.0);
        let chip_w = (mode_text.chars().count() as f32 * 6.8 + 16.0).clamp(46.0, 74.0);

        // Layout inside pill:
        // [14px pad] [dot 8px] [8px] [label] [10px] [mode chip] [10px] [mic 26] [6] [T 26] [6] [stop 26] [8px pad]
        let buttons_block_w = 26.0 * 3.0 + 6.0 * 2.0; // 90px
        let content_w = 14.0 + 8.0 + 8.0 + est_label_w + 10.0 + chip_w + 10.0 + buttons_block_w + 8.0;
        let pill_w = content_w.clamp(PILL_MIN_W, PILL_MAX_W);
        let pill_x = ((HUD_W as f32 - pill_w) * 0.5).round();
        let pill = RectF::new(pill_x, PILL_Y, pill_w, PILL_H);

        let btn_d = 26.0;
        let btn_y = pill.y + (pill.h - btn_d) * 0.5;
        let stop_x = pill.right() - 8.0 - btn_d;
        let text_x = stop_x - 6.0 - btn_d;
        let mic_x = text_x - 6.0 - btn_d;

        let stop_btn = RectF::new(stop_x, btn_y, btn_d, btn_d);
        let text_btn = RectF::new(text_x, btn_y, btn_d, btn_d);
        let mic_btn = RectF::new(mic_x, btn_y, btn_d, btn_d);

        let chip_h = 22.0;
        let chip_x = mic_x - 10.0 - chip_w;
        let mode_chip = RectF::new(chip_x, pill.y + (pill.h - chip_h) * 0.5, chip_w, chip_h);

        let status_dot_center = (pill.x + 18.0, pill.y + pill.h * 0.5);
        let label_x = pill.x + 30.0;
        let label_w = (chip_x - 8.0 - label_x).max(40.0);
        let label_rect = RectF::new(label_x, pill.y + 4.0, label_w, pill.h - 8.0);

        let bubble = bubble_dims.map(|(bw, bh)| {
            let clamped_w = bw.clamp(190.0, BUBBLE_MAX_W);
            let clamped_h = bh.clamp(34.0, 66.0);
            let bx = ((HUD_W as f32 - clamped_w) * 0.5).round();
            RectF::new(bx, BUBBLE_Y, clamped_w, clamped_h)
        });

        let (answer_card, answer_insert, answer_copy, answer_dismiss) = if let Some(body_h) = answer_body_h {
            let top_y = match bubble {
                Some(b) => b.bottom() + 8.0,
                None => BUBBLE_Y,
            };
            let max_h = if has_confirm {
                (HUD_H as f32 - CONFIRM_H - 18.0 - top_y).clamp(ANSWER_MIN_H, ANSWER_MAX_H)
            } else {
                (HUD_H as f32 - 12.0 - top_y).clamp(ANSWER_MIN_H, ANSWER_MAX_H)
            };
            let card_h = (body_h + 74.0).clamp(ANSWER_MIN_H, max_h);
            let ax = ((HUD_W as f32 - ANSWER_W) * 0.5).round();
            let card = RectF::new(ax, top_y, ANSWER_W, card_h);
            let abtn_h = 26.0;
            let abtn_y = card.bottom() - abtn_h - 10.0;
            let dismiss_w = 72.0;
            let copy_w = 82.0;
            let insert_w = 82.0;
            let dismiss = RectF::new(card.right() - 12.0 - dismiss_w, abtn_y, dismiss_w, abtn_h);
            let copy = RectF::new(dismiss.x - 8.0 - copy_w, abtn_y, copy_w, abtn_h);
            let insert = RectF::new(copy.x - 8.0 - insert_w, abtn_y, insert_w, abtn_h);
            (Some(card), Some(insert), Some(copy), Some(dismiss))
        } else {
            (None, None, None, None)
        };

        let (confirm_card, confirm_approve, confirm_deny) = if has_confirm {
            let cy = if let Some(ac) = answer_card {
                (ac.bottom() + 8.0).min(HUD_H as f32 - CONFIRM_H - 8.0)
            } else if let Some(b) = bubble {
                (b.bottom() + 8.0).min(HUD_H as f32 - CONFIRM_H - 8.0)
            } else {
                BUBBLE_Y
            };
            let cx = ((HUD_W as f32 - CONFIRM_W) * 0.5).round();
            let card = RectF::new(cx, cy, CONFIRM_W, CONFIRM_H);
            let btn_h = 26.0;
            let btn_y = card.bottom() - btn_h - 10.0;
            let deny_w = 88.0;
            let approve_w = 96.0;
            let deny = RectF::new(card.right() - 12.0 - deny_w, btn_y, deny_w, btn_h);
            let approve = RectF::new(deny.x - 8.0 - approve_w, btn_y, approve_w, btn_h);
            (Some(card), Some(approve), Some(deny))
        } else {
            (None, None, None)
        };

        Self {
            pill,
            status_dot_center,
            label_rect,
            mode_chip,
            mic_btn,
            text_btn,
            stop_btn,
            bubble,
            answer_card,
            answer_insert,
            answer_copy,
            answer_dismiss,
            confirm_card,
            confirm_approve,
            confirm_deny,
        }
    }

    pub fn hit_test(&self, x: f32, y: f32) -> HitTarget {
        if let Some(r) = self.confirm_approve
            && r.contains(x, y)
        {
            return HitTarget::ConfirmApprove;
        }
        if let Some(r) = self.confirm_deny
            && r.contains(x, y)
        {
            return HitTarget::ConfirmDeny;
        }
        if let Some(r) = self.answer_insert
            && r.contains(x, y)
        {
            return HitTarget::AnswerInsert;
        }
        if let Some(r) = self.answer_copy
            && r.contains(x, y)
        {
            return HitTarget::AnswerCopy;
        }
        if let Some(r) = self.answer_dismiss
            && r.contains(x, y)
        {
            return HitTarget::AnswerDismiss;
        }
        if let Some(r) = self.answer_card
            && r.contains(x, y)
        {
            return HitTarget::AnswerBody;
        }
        if self.mic_btn.contains(x, y) {
            return HitTarget::MicButton;
        }
        if self.text_btn.contains(x, y) {
            return HitTarget::QuickTextButton;
        }
        if self.stop_btn.contains(x, y) {
            return HitTarget::StopButton;
        }
        if self.pill.contains(x, y) {
            return HitTarget::PillBody;
        }
        HitTarget::None
    }

    /// True if screen clicks should land on the HUD rather than pass through.
    pub fn is_interactive_point(&self, x: f32, y: f32) -> bool {
        if self.pill.contains(x, y) {
            return true;
        }
        if let Some(card) = self.answer_card
            && card.contains(x, y)
        {
            return true;
        }
        if let Some(card) = self.confirm_card
            && card.contains(x, y)
        {
            return true;
        }
        false
    }
}

/// Translate standard English brain labels to crisp short Portuguese labels,
/// preserving meaningful custom labels.
pub(crate) fn translate_status_label(phase: HudPhase, custom_label: Option<&str>) -> String {
    if let Some(raw) = custom_label {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let low = trimmed.to_ascii_lowercase();
            let mapped = match low.as_str() {
                "listening" | "listening..." => Some("Ouvindo"),
                "thinking" | "thinking..." | "planning" | "planning..." => Some("Pensando..."),
                "acting" | "acting..." | "working" | "working..." | "executing"
                | "executing..." => Some("Executando..."),
                "paused" | "paused..." => Some("Pausado"),
                "done" | "ready" | "idle" | "finished" => Some("Pronto"),
                "error" | "failed" => Some("Erro"),
                _ => None,
            };
            if let Some(pt) = mapped {
                return pt.to_string();
            }
            return truncate_chars(trimmed, 24);
        }
    }
    phase_default_label(phase).to_string()
}

pub(crate) fn phase_default_label(phase: HudPhase) -> &'static str {
    match phase {
        HudPhase::Idle => "Pronto",
        HudPhase::Listening => "Ouvindo",
        HudPhase::Thinking => "Pensando...",
        HudPhase::Acting => "Executando...",
        HudPhase::Paused => "Pausado",
        HudPhase::Error => "Erro",
        HudPhase::Done => "Pronto",
    }
}

pub(crate) fn mode_chip_label(mode: Mode) -> &'static str {
    match mode {
        Mode::Drive => "Drive",
        Mode::Background => "Privado",
        Mode::Guide => "Guia",
        Mode::DryRun => "Teste",
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(keep).collect();
    out.push('…');
    out
}

/// Unescape literal `\n` / `\t` sequences and neatly clean basic markdown
/// markers (`**bold**`, `__italic__`, `` `code` ``, `# headings`, `- bullets`)
/// for readable display in the on-screen Answer Card, returning
/// `(clean_full, display_text)`.
pub(crate) fn format_answer_text(raw: &str) -> (String, String) {
    let normalized = raw
        .replace("\r\n", "\n")
        .replace("\\n", "\n")
        .replace("\\t", "    ");
    let mut lines_out = Vec::new();
    for line in normalized.lines() {
        let trimmed_start = line.trim_start();
        let mut s = trimmed_start;
        // Strip leading markdown headings (`# `, `## `, ...).
        let hashes = s.bytes().take_while(|&b| b == b'#').count();
        if (1..=6).contains(&hashes) && s.as_bytes().get(hashes) == Some(&b' ') {
            s = s[hashes + 1..].trim_start();
        }
        let bullet = if let Some(rest) = s.strip_prefix("- ").or_else(|| s.strip_prefix("* ")) {
            s = rest;
            true
        } else {
            false
        };
        let cleaned = s.replace("**", "").replace("__", "").replace('`', "");
        let cleaned = cleaned.trim_end();
        if bullet {
            lines_out.push(format!("• {cleaned}"));
        } else {
            lines_out.push(cleaned.to_string());
        }
    }
    let full = lines_out.join("\n").trim().to_string();
    let full_clipped: String = full.chars().take(ANSWER_RAW_MAX_CHARS).collect();
    let display = truncate_chars(&full_clipped, ANSWER_MAX_CHARS);
    (full_clipped, display)
}

/// Fast-attack, gentle-release audio envelope smoother for the glowing orb rings.
pub(crate) fn smooth_mic_level(current: f32, target: f32, dt_s: f32) -> f32 {
    let tgt = if target.is_finite() { target.clamp(0.0, 1.0) } else { 0.0 };
    let cur = if current.is_finite() { current.clamp(0.0, 1.0) } else { 0.0 };
    let dt = dt_s.clamp(0.0, 0.25);
    let rate = if tgt > cur { 22.0 } else { 5.5 };
    let alpha = 1.0 - (-rate * dt).exp();
    (cur + (tgt - cur) * alpha).clamp(0.0, 1.0)
}

/// Parse named colors or `#RRGGBB` / `#RGB` hex strings for Ink annotations.
pub(crate) fn parse_ink_color(color: Option<&str>) -> (u8, u8, u8) {
    const DEFAULT_CYAN: (u8, u8, u8) = (56, 189, 248);
    let Some(raw) = color else {
        return DEFAULT_CYAN;
    };
    let s = raw.trim();
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..2], 16),
                u8::from_str_radix(&hex[2..4], 16),
                u8::from_str_radix(&hex[4..6], 16),
            )
        {
            return (r, g, b);
        }
        if hex.len() == 3
            && let (Ok(r), Ok(g), Ok(b)) = (
                u8::from_str_radix(&hex[0..1], 16),
                u8::from_str_radix(&hex[1..2], 16),
                u8::from_str_radix(&hex[2..3], 16),
            )
        {
            return (r * 17, g * 17, b * 17);
        }
        return DEFAULT_CYAN;
    }
    match s.to_ascii_lowercase().as_str() {
        "cyan" | "sky" => (56, 189, 248),
        "blue" | "indigo" => (59, 130, 246),
        "red" | "crimson" => (239, 68, 68),
        "green" | "emerald" => (16, 185, 129),
        "amber" | "orange" => (245, 158, 11),
        "yellow" | "gold" => (250, 204, 21),
        "white" => (248, 250, 252),
        _ => DEFAULT_CYAN,
    }
}

/// Smooth Ink annotation opacity with quick fade-in and 0.8s fade-out tail.
pub(crate) fn ink_alpha(elapsed_s: f64, ttl_s: f64) -> f32 {
    if !ttl_s.is_finite() || ttl_s <= 0.0 || !elapsed_s.is_finite() || elapsed_s < 0.0 {
        return 0.0;
    }
    let remaining = ttl_s - elapsed_s;
    if remaining <= 0.0 {
        return 0.0;
    }
    let fade_in = (elapsed_s / INK_FADE_IN_S).clamp(0.0, 1.0);
    let fade_out = (remaining / INK_FADE_OUT_S).clamp(0.0, 1.0);
    (fade_in.min(fade_out)) as f32
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ResolvedInk {
    pub kind: String,
    pub x: f32,
    pub y: f32,
    pub x2: f32,
    pub y2: f32,
    pub w: f32,
    pub h: f32,
    pub radius: f32,
    pub text: Option<String>,
    pub color: (u8, u8, u8),
}

fn finite_or(v: f64, fallback: f64) -> f64 {
    if v.is_finite() { v } else { fallback }
}

/// Normalize Ink coordinates: if all provided coordinates lie within `0.0..=1.0`,
/// scale them into screen dimensions; otherwise treat them as screen pixels
/// clamped inside `[0, screen_w] × [0, screen_h]`.
pub(crate) fn normalize_ink_item(item: &InkDrawItem, screen_w: f64, screen_h: f64) -> ResolvedInk {
    let sw = screen_w.max(1.0);
    let sh = screen_h.max(1.0);
    let x_raw = finite_or(item.x, 0.0);
    let y_raw = finite_or(item.y, 0.0);
    let x2_raw = item.x2.map(|v| finite_or(v, x_raw));
    let y2_raw = item.y2.map(|v| finite_or(v, y_raw));
    let w_raw = item.w.map(|v| finite_or(v, 0.0));
    let h_raw = item.h.map(|v| finite_or(v, 0.0));
    let r_raw = item.radius.map(|v| finite_or(v, 36.0));

    let is_unit = |v: f64| (0.0..=1.0).contains(&v);
    let normalized = is_unit(x_raw)
        && is_unit(y_raw)
        && x2_raw.is_none_or(is_unit)
        && y2_raw.is_none_or(is_unit)
        && w_raw.is_none_or(is_unit)
        && h_raw.is_none_or(is_unit)
        && r_raw.is_none_or(is_unit);

    let (x, y, x2, y2, w, h, radius) = if normalized {
        let x = (x_raw * sw).clamp(0.0, sw);
        let y = (y_raw * sh).clamp(0.0, sh);
        let x2 = x2_raw.map(|v| (v * sw).clamp(0.0, sw)).unwrap_or((x + 96.0).min(sw));
        let y2 = y2_raw.map(|v| (v * sh).clamp(0.0, sh)).unwrap_or((y + 42.0).min(sh));
        let w = w_raw.map(|v| (v * sw).clamp(4.0, sw)).unwrap_or(140.0);
        let h = h_raw.map(|v| (v * sh).clamp(4.0, sh)).unwrap_or(44.0);
        let radius = r_raw.map(|v| (v * sw.min(sh)).clamp(6.0, sw.min(sh) * 0.45)).unwrap_or(36.0);
        (x, y, x2, y2, w, h, radius)
    } else {
        let x = x_raw.clamp(0.0, sw);
        let y = y_raw.clamp(0.0, sh);
        let x2 = x2_raw.map(|v| v.clamp(0.0, sw)).unwrap_or((x + 96.0).min(sw));
        let y2 = y2_raw.map(|v| v.clamp(0.0, sh)).unwrap_or((y + 42.0).min(sh));
        let w = w_raw.map(|v| v.clamp(4.0, (sw - x).max(4.0))).unwrap_or(140.0);
        let h = h_raw.map(|v| v.clamp(4.0, (sh - y).max(4.0))).unwrap_or(44.0);
        let radius = r_raw.map(|v| v.clamp(6.0, sw.min(sh) * 0.45)).unwrap_or(36.0);
        (x, y, x2, y2, w, h, radius)
    };

    ResolvedInk {
        kind: item.kind.trim().to_ascii_lowercase(),
        x: x as f32,
        y: y as f32,
        x2: x2 as f32,
        y2: y2 as f32,
        w: w as f32,
        h: h as f32,
        radius: radius as f32,
        text: item.text.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string),
        color: parse_ink_color(item.color.as_deref()),
    }
}

// ============================================================================
// Premultiplied BGRA Anti-Aliased SDF Canvas
// ============================================================================

pub(crate) struct PixelCanvas<'a> {
    pub width: usize,
    pub height: usize,
    pub pixels: &'a mut [u32],
}

impl<'a> PixelCanvas<'a> {
    pub fn new(width: usize, height: usize, pixels: &'a mut [u32]) -> Self {
        Self { width, height, pixels }
    }

    pub fn clear(&mut self) {
        self.pixels.fill(0);
    }

    /// Strict premultiplied Porter-Duff SOURCE_OVER blending preserving `r,g,b <= a`.
    #[inline]
    pub fn blend_pixel(&mut self, x: i32, y: i32, sr: u8, sg: u8, sb: u8, sa: u8) {
        if sa == 0 || x < 0 || y < 0 {
            return;
        }
        let ux = x as usize;
        let uy = y as usize;
        if ux >= self.width || uy >= self.height {
            return;
        }
        let idx = uy * self.width + ux;
        let sa32 = sa as u32;
        let psr = (sr as u32 * sa32 + 127) / 255;
        let psg = (sg as u32 * sa32 + 127) / 255;
        let psb = (sb as u32 * sa32 + 127) / 255;

        if sa == 255 {
            self.pixels[idx] = (255u32 << 24) | (psr << 16) | (psg << 8) | psb;
            return;
        }

        let dst = self.pixels[idx];
        let da = (dst >> 24) & 0xFF;
        let dr = (dst >> 16) & 0xFF;
        let dg = (dst >> 8) & 0xFF;
        let db = dst & 0xFF;

        let inv = 255 - sa32;
        let out_a = (sa32 + (da * inv + 127) / 255).min(255);
        let out_r = (psr + (dr * inv + 127) / 255).min(out_a);
        let out_g = (psg + (dg * inv + 127) / 255).min(out_a);
        let out_b = (psb + (db * inv + 127) / 255).min(out_a);

        self.pixels[idx] = (out_a << 24) | (out_r << 16) | (out_g << 8) | out_b;
    }

    pub fn draw_drop_shadow(&mut self, rect: RectF, radius: f32, dy: f32, blur: f32, max_alpha: f32) {
        let pad = blur.ceil() as i32 + 2;
        let x0 = ((rect.x - pad as f32).floor() as i32).max(0);
        let y0 = ((rect.y + dy - pad as f32).floor() as i32).max(0);
        let x1 = ((rect.right() + pad as f32).ceil() as i32).min(self.width as i32 - 1);
        let y1 = ((rect.bottom() + dy + pad as f32).ceil() as i32).min(self.height as i32 - 1);

        let (cx, cy) = rect.center();
        let hx = rect.w * 0.5;
        let hy = rect.h * 0.5;
        let inv_blur = 1.0 / blur.max(1.0);

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let d_main = sd_rounded_rect(fx, fy, cx, cy, hx, hy, radius);
                // Keep the translucent glass interior clean; cast shadow right from the edge out.
                if d_main <= -0.5 {
                    continue;
                }
                let outside_mask = (d_main + 0.5).clamp(0.0, 1.0);
                let d_sh = sd_rounded_rect(fx, fy, cx, cy + dy, hx, hy, radius);
                let t = (1.0 - d_sh.max(0.0) * inv_blur).clamp(0.0, 1.0);
                let a = (t * t * max_alpha * outside_mask).round() as u8;
                if a > 0 {
                    self.blend_pixel(px, py, 2, 5, 12, a);
                }
            }
        }
    }

    pub fn fill_rounded_rect(&mut self, rect: RectF, radius: f32, r: u8, g: u8, b: u8, a: u8) {
        self.fill_rounded_rect_gradient(rect, radius, (r, g, b, a), (r, g, b, a));
    }

    pub fn fill_rounded_rect_gradient(
        &mut self,
        rect: RectF,
        radius: f32,
        top: (u8, u8, u8, u8),
        bottom: (u8, u8, u8, u8),
    ) {
        let x0 = (rect.x.floor() as i32 - 1).max(0);
        let y0 = (rect.y.floor() as i32 - 1).max(0);
        let x1 = (rect.right().ceil() as i32 + 1).min(self.width as i32 - 1);
        let y1 = (rect.bottom().ceil() as i32 + 1).min(self.height as i32 - 1);

        let (cx, cy) = rect.center();
        let hx = rect.w * 0.5;
        let hy = rect.h * 0.5;
        let inv_h = 1.0 / rect.h.max(1.0);

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            let ty = ((fy - rect.y) * inv_h).clamp(0.0, 1.0);
            let cr = lerp_u8(top.0, bottom.0, ty);
            let cg = lerp_u8(top.1, bottom.1, ty);
            let cb = lerp_u8(top.2, bottom.2, ty);
            let ca = lerp_f32(top.3 as f32, bottom.3 as f32, ty);
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let d = sd_rounded_rect(fx, fy, cx, cy, hx, hy, radius);
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let eff_a = (cov * ca).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, cr, cg, cb, eff_a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn stroke_rounded_rect(
        &mut self,
        rect: RectF,
        radius: f32,
        thickness: f32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) {
        let pad = thickness.ceil() as i32 + 2;
        let x0 = (rect.x.floor() as i32 - pad).max(0);
        let y0 = (rect.y.floor() as i32 - pad).max(0);
        let x1 = (rect.right().ceil() as i32 + pad).min(self.width as i32 - 1);
        let y1 = (rect.bottom().ceil() as i32 + pad).min(self.height as i32 - 1);

        let (cx, cy) = rect.center();
        let hx = rect.w * 0.5;
        let hy = rect.h * 0.5;
        let half_t = thickness * 0.5;

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let d = sd_rounded_rect(fx, fy, cx, cy, hx, hy, radius);
                // Inset stroke cleanly along the boundary.
                let edge_dist = (d + half_t).abs() - half_t;
                let cov = (0.5 - edge_dist).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let eff_a = (cov * a as f32).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, r, g, b, eff_a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn fill_circle(&mut self, cx: f32, cy: f32, radius: f32, r: u8, g: u8, b: u8, a: u8) {
        let pad = radius.ceil() as i32 + 2;
        let x0 = (cx.floor() as i32 - pad).max(0);
        let y0 = (cy.floor() as i32 - pad).max(0);
        let x1 = (cx.ceil() as i32 + pad).min(self.width as i32 - 1);
        let y1 = (cy.ceil() as i32 + pad).min(self.height as i32 - 1);

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let d = (fx - cx).hypot(fy - cy) - radius;
                let cov = (0.5 - d).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let eff_a = (cov * a as f32).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, r, g, b, eff_a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_glow_ring(
        &mut self,
        cx: f32,
        cy: f32,
        radius: f32,
        thickness: f32,
        glow_spread: f32,
        r: u8,
        g: u8,
        b: u8,
        alpha: f32,
    ) {
        if alpha <= 0.002 {
            return;
        }
        let max_r = (radius + thickness * 0.5 + glow_spread).ceil() as i32 + 2;
        let x0 = (cx.floor() as i32 - max_r).max(0);
        let y0 = (cy.floor() as i32 - max_r).max(0);
        let x1 = (cx.ceil() as i32 + max_r).min(self.width as i32 - 1);
        let y1 = (cy.ceil() as i32 + max_r).min(self.height as i32 - 1);
        let half_t = thickness * 0.5;
        let inv_glow = 1.0 / glow_spread.max(1.0);

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let ring_d = ((fx - cx).hypot(fy - cy) - radius).abs() - half_t;
                let core = (0.5 - ring_d).clamp(0.0, 1.0);
                let halo = (1.0 - ring_d.max(0.0) * inv_glow).clamp(0.0, 1.0);
                let combined = core.max(halo * halo * 0.45);
                if combined > 0.003 {
                    let eff_a = (combined * alpha * 255.0).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, r, g, b, eff_a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_line_aa(
        &mut self,
        x0: f32,
        y0: f32,
        x1: f32,
        y1: f32,
        thickness: f32,
        glow_spread: f32,
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) {
        let pad = (thickness * 0.5 + glow_spread).ceil() as i32 + 2;
        let min_x = (x0.min(x1).floor() as i32 - pad).max(0);
        let min_y = (y0.min(y1).floor() as i32 - pad).max(0);
        let max_x = (x0.max(x1).ceil() as i32 + pad).min(self.width as i32 - 1);
        let max_y = (y0.max(y1).ceil() as i32 + pad).min(self.height as i32 - 1);
        let half_t = thickness * 0.5;
        let has_glow = glow_spread > 0.5;
        let inv_glow = 1.0 / glow_spread.max(1.0);

        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let d = sd_segment(fx, fy, x0, y0, x1, y1) - half_t;
                let core = (0.5 - d).clamp(0.0, 1.0);
                let combined = if has_glow {
                    let halo = (1.0 - d.max(0.0) * inv_glow).clamp(0.0, 1.0);
                    core.max(halo * halo * 0.42)
                } else {
                    core
                };
                if combined > 0.003 {
                    let eff_a = (combined * a as f32).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, r, g, b, eff_a);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw_filled_triangle_aa(
        &mut self,
        p0: (f32, f32),
        p1: (f32, f32),
        p2: (f32, f32),
        r: u8,
        g: u8,
        b: u8,
        a: u8,
    ) {
        let min_x = (p0.0.min(p1.0).min(p2.0).floor() as i32 - 2).max(0);
        let min_y = (p0.1.min(p1.1).min(p2.1).floor() as i32 - 2).max(0);
        let max_x = (p0.0.max(p1.0).max(p2.0).ceil() as i32 + 2).min(self.width as i32 - 1);
        let max_y = (p0.1.max(p1.1).max(p2.1).ceil() as i32 + 2).min(self.height as i32 - 1);

        let area = (p1.0 - p0.0) * (p2.1 - p0.1) - (p1.1 - p0.1) * (p2.0 - p0.0);
        if area.abs() < 1e-4 {
            return;
        }
        let sign = area.signum();

        for py in min_y..=max_y {
            let fy = py as f32 + 0.5;
            for px in min_x..=max_x {
                let fx = px as f32 + 0.5;
                let e0 = ((p1.0 - p0.0) * (fy - p0.1) - (p1.1 - p0.1) * (fx - p0.0)) * sign;
                let e1 = ((p2.0 - p1.0) * (fy - p1.1) - (p2.1 - p1.1) * (fx - p1.0)) * sign;
                let e2 = ((p0.0 - p2.0) * (fy - p2.1) - (p0.1 - p2.1) * (fx - p2.0)) * sign;
                let inside = e0 >= 0.0 && e1 >= 0.0 && e2 >= 0.0;
                let edge_dist = sd_segment(fx, fy, p0.0, p0.1, p1.0, p1.1)
                    .min(sd_segment(fx, fy, p1.0, p1.1, p2.0, p2.1))
                    .min(sd_segment(fx, fy, p2.0, p2.1, p0.0, p0.1));
                let sdf = if inside { -edge_dist } else { edge_dist };
                let cov = (0.5 - sdf).clamp(0.0, 1.0);
                if cov > 0.0 {
                    let eff_a = (cov * a as f32).round().clamp(0.0, 255.0) as u8;
                    self.blend_pixel(px, py, r, g, b, eff_a);
                }
            }
        }
    }

    /// Signature Skydive luminous orb with swirling gradient, phase-reactive
    /// pulse/sweep, concentric audio rings, and centered geometric chevron.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_skydive_orb(
        &mut self,
        cx: f32,
        cy: f32,
        base_radius: f32,
        phase: HudPhase,
        mic_smooth: f32,
        time_s: f32,
        error_age_s: f32,
    ) {
        // Horizontal micro-shake on Error.
        let shake_x = if phase == HudPhase::Error {
            (time_s * 30.0).sin() * 2.4 * (-error_age_s.max(0.0) * 2.8).exp()
        } else {
            0.0
        };
        let ox = cx + shake_x;
        let oy = cy;

        let breathe = match phase {
            HudPhase::Listening => 1.0 + 0.03 * (time_s * 3.0).sin() + mic_smooth * 0.08,
            HudPhase::Thinking | HudPhase::Acting => 1.0 + 0.035 * (time_s * 4.5).sin(),
            HudPhase::Idle | HudPhase::Paused | HudPhase::Done => 1.0 + 0.02 * (time_s * 1.6).sin(),
            HudPhase::Error => 1.0 + 0.04 * (time_s * 7.0).sin().abs(),
        };
        let radius = base_radius * breathe;

        let (hi_col, mid_col, deep_col, glow_col) = phase_orb_palette(phase);

        // Two concentric expanding/pulsing audio rings when Listening.
        if phase == HudPhase::Listening {
            let r1 = radius + 2.4 + mic_smooth * 6.2;
            let a1 = (0.34 + mic_smooth * 0.56).clamp(0.0, 0.92);
            self.draw_glow_ring(ox, oy, r1, 1.8, 4.2, glow_col.0, glow_col.1, glow_col.2, a1);

            let ripple = (time_s * 0.78).fract();
            let r2 = radius + 2.0 + ripple * (8.5 + mic_smooth * 5.0);
            let a2 = (1.0 - ripple) * (0.28 + mic_smooth * 0.48);
            self.draw_glow_ring(ox, oy, r2, 1.4, 3.6, hi_col.0, hi_col.1, hi_col.2, a2);
        } else if phase == HudPhase::Done {
            self.draw_glow_ring(ox, oy, radius + 3.0, 1.8, 4.5, 52, 211, 153, 0.65);
        } else if phase == HudPhase::Error {
            let pulse = 0.45 + 0.35 * (time_s * 6.0).sin().abs();
            self.draw_glow_ring(ox, oy, radius + 3.2, 2.0, 5.0, 248, 113, 113, pulse);
        }

        // Main orb body + soft ambient halo + animated swirling gradient & sweep.
        let halo_spread = 11.5f32;
        let max_r = (radius + halo_spread).ceil() as i32 + 2;
        let x0 = (ox.floor() as i32 - max_r).max(0);
        let y0 = (oy.floor() as i32 - max_r).max(0);
        let x1 = (ox.ceil() as i32 + max_r).min(self.width as i32 - 1);
        let y1 = (oy.ceil() as i32 + max_r).min(self.height as i32 - 1);

        let swirl_speed = match phase {
            HudPhase::Acting => 3.2,
            HudPhase::Thinking => 2.3,
            HudPhase::Listening => 1.8 + mic_smooth * 1.6,
            _ => 0.9,
        };
        let hx = ox - radius * 0.25 + (time_s * swirl_speed).cos() * (radius * 0.16);
        let hy = oy - radius * 0.28 + (time_s * swirl_speed * 0.83).sin() * (radius * 0.14);

        let sweep_active = matches!(phase, HudPhase::Thinking | HudPhase::Acting);
        let sweep_angle = (time_s * if phase == HudPhase::Acting { 4.8 } else { 3.1 }) % TAU;

        for py in y0..=y1 {
            let fy = py as f32 + 0.5;
            for px in x0..=x1 {
                let fx = px as f32 + 0.5;
                let dx = fx - ox;
                let dy = fy - oy;
                let dist = dx.hypot(dy);

                // Soft ambient glow behind the sphere.
                if dist >= radius - 1.0 {
                    let g = (1.0 - (dist - radius).max(0.0) / halo_spread).clamp(0.0, 1.0);
                    let halo_strength = match phase {
                        HudPhase::Listening => 0.36 + mic_smooth * 0.26,
                        HudPhase::Thinking | HudPhase::Acting => 0.42,
                        HudPhase::Error => 0.40,
                        HudPhase::Done => 0.30,
                        _ => 0.20,
                    };
                    let ga = (g * g * halo_strength * 255.0).round() as u8;
                    if ga > 0 {
                        self.blend_pixel(px, py, glow_col.0, glow_col.1, glow_col.2, ga);
                    }
                }

                let cov = (radius + 0.5 - dist).clamp(0.0, 1.0);
                if cov <= 0.0 {
                    continue;
                }

                // Swirling 3-stop radial gradient.
                let hd = ((fx - hx).hypot(fy - hy) / (radius * 1.55)).clamp(0.0, 1.0);
                let (mut r, mut g, mut b) = if hd < 0.48 {
                    let t = hd / 0.48;
                    (
                        lerp_f32(hi_col.0 as f32, mid_col.0 as f32, t),
                        lerp_f32(hi_col.1 as f32, mid_col.1 as f32, t),
                        lerp_f32(hi_col.2 as f32, mid_col.2 as f32, t),
                    )
                } else {
                    let t = (hd - 0.48) / 0.52;
                    (
                        lerp_f32(mid_col.0 as f32, deep_col.0 as f32, t),
                        lerp_f32(mid_col.1 as f32, deep_col.1 as f32, t),
                        lerp_f32(mid_col.2 as f32, deep_col.2 as f32, t),
                    )
                };

                // Specular glass highlight crescent near top-left.
                let spec_d = ((fx - (ox - radius * 0.30)).hypot(fy - (oy - radius * 0.34))
                    / (radius * 0.58))
                    .clamp(0.0, 1.0);
                let spec = (1.0 - spec_d).powi(3) * 0.42;
                r = (r + spec * 255.0).min(255.0);
                g = (g + spec * 255.0).min(255.0);
                b = (b + spec * 255.0).min(255.0);

                // Crisp luminous inner rim + rotating sweep arc for Thinking/Acting.
                let rim = (1.0 - (dist - (radius - 1.1)).abs() / 1.3).clamp(0.0, 1.0);
                let mut rim_boost = rim * 0.28;
                if sweep_active && dist > radius * 0.45 {
                    let ang = dy.atan2(dx).rem_euclid(TAU);
                    let mut diff = (ang - sweep_angle).abs();
                    if diff > PI {
                        diff = TAU - diff;
                    }
                    let arc = (1.0 - (diff / 1.15)).clamp(0.0, 1.0).powi(2);
                    let radial_band = (1.0 - (dist - (radius - 2.0)).abs() / 3.8).clamp(0.0, 1.0);
                    rim_boost += arc * radial_band * 0.72;
                }
                r = (r + rim_boost * 180.0).min(255.0);
                g = (g + rim_boost * 220.0).min(255.0);
                b = (b + rim_boost * 255.0).min(255.0);

                let ea = (cov * 250.0).round().clamp(0.0, 255.0) as u8;
                self.blend_pixel(px, py, r.round() as u8, g.round() as u8, b.round() as u8, ea);
            }
        }

        // Subtle centered geometric Skydive chevron/pointer inside the orb.
        let glyph_a = match phase {
            HudPhase::Idle | HudPhase::Paused => 205u8,
            _ => 242u8,
        };
        let s = radius * 0.34;
        self.draw_line_aa(ox - s, oy + s * 0.42, ox, oy - s * 0.62, 2.0, 1.4, 255, 255, 255, glyph_a);
        self.draw_line_aa(ox, oy - s * 0.62, ox + s, oy + s * 0.42, 2.0, 1.4, 255, 255, 255, glyph_a);
    }

    /// Minimalist crisp anti-aliased microphone glyph centered at `(cx, cy)`.
    pub fn draw_mic_glyph(&mut self, cx: f32, cy: f32, active: bool) {
        let (r, g, b, a) = if active {
            (255, 255, 255, 245)
        } else {
            (203, 213, 225, 215)
        };
        // Capsule head.
        let cap = RectF::new(cx - 2.5, cy - 6.2, 5.0, 7.6);
        self.fill_rounded_rect(cap, 2.5, r, g, b, a);
        // U-cradle arc around bottom half of capsule.
        let arc_r = 4.6f32;
        let arc_cy = cy - 1.2;
        for deg in (0..=180).step_by(12) {
            let rad0 = (deg as f32).to_radians();
            let rad1 = ((deg + 12).min(180) as f32).to_radians();
            let x0 = cx + rad0.cos() * arc_r;
            let y0 = arc_cy + rad0.sin() * arc_r;
            let x1 = cx + rad1.cos() * arc_r;
            let y1 = arc_cy + rad1.sin() * arc_r;
            self.draw_line_aa(x0, y0, x1, y1, 1.35, 0.0, r, g, b, a);
        }
        // Stem and base.
        self.draw_line_aa(cx, cy + 3.4, cx, cy + 6.0, 1.4, 0.0, r, g, b, a);
        self.draw_line_aa(cx - 2.6, cy + 6.0, cx + 2.6, cy + 6.0, 1.4, 0.0, r, g, b, a);
        // Subtle muted diagonal slash when Live mic is off.
        if !active {
            self.draw_line_aa(cx - 5.2, cy - 5.2, cx + 5.2, cy + 5.2, 1.5, 0.0, 248, 113, 113, 210);
        }
    }

    /// Crisp Skydive rounded square stop glyph centered at `(cx, cy)`.
    pub fn draw_stop_glyph(&mut self, cx: f32, cy: f32, hovered: bool) {
        let sq = RectF::new(cx - 4.0, cy - 4.0, 8.0, 8.0);
        if hovered {
            self.fill_rounded_rect(sq, 2.0, 255, 255, 255, 250);
        } else {
            self.fill_rounded_rect(sq, 2.0, 252, 165, 165, 242);
        }
    }
}

type OrbPalette = ((u8, u8, u8), (u8, u8, u8), (u8, u8, u8), (u8, u8, u8));

fn phase_orb_palette(phase: HudPhase) -> OrbPalette {
    match phase {
        HudPhase::Listening => (
            (186, 246, 255), // bright ice-cyan highlight
            (14, 165, 233),  // sky-500 mid
            (3, 105, 161),   // deep ocean edge
            (56, 189, 248),  // glowing cyan halo
        ),
        HudPhase::Thinking => (
            (165, 212, 255),
            (79, 70, 229),   // electric indigo
            (30, 58, 138),   // deep royal blue
            (99, 102, 241),
        ),
        HudPhase::Acting => (
            (165, 243, 252),
            (37, 99, 235),   // luminous electric blue
            (29, 78, 216),
            (56, 189, 248),
        ),
        HudPhase::Idle => (
            (148, 184, 214),
            (71, 85, 105),   // calm slate-blue
            (30, 41, 59),
            (100, 148, 196),
        ),
        HudPhase::Paused => (
            (254, 240, 138),
            (245, 158, 11),  // warm amber
            (146, 64, 14),
            (245, 158, 11),
        ),
        HudPhase::Done => (
            (167, 243, 208),
            (16, 185, 129),  // crisp emerald
            (6, 95, 70),
            (52, 211, 153),
        ),
        HudPhase::Error => (
            (254, 202, 202),
            (239, 68, 68),   // warm crimson
            (127, 29, 29),
            (248, 113, 113),
        ),
    }
}

fn phase_dot_color(phase: HudPhase) -> (u8, u8, u8) {
    match phase {
        HudPhase::Listening => (56, 189, 248),
        HudPhase::Thinking => (129, 140, 248),
        HudPhase::Acting => (34, 211, 238),
        HudPhase::Idle => (148, 163, 184),
        HudPhase::Paused => (245, 158, 11),
        HudPhase::Done => (52, 211, 153),
        HudPhase::Error => (248, 113, 113),
    }
}

fn sd_rounded_rect(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, rad: f32) -> f32 {
    let r = rad.min(hx).min(hy).max(0.0);
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    let out = qx.max(0.0).hypot(qy.max(0.0));
    let inside = qx.max(qy).min(0.0);
    out + inside - r
}

fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = bax * bax + bay * bay;
    let h = if denom > 1e-6 {
        ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0)
    } else {
        0.0
    };
    (pax - bax * h).hypot(pay - bay * h)
}

#[inline]
fn lerp_f32(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
}

#[inline]
fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    lerp_f32(a as f32, b as f32, t).round().clamp(0.0, 255.0) as u8
}

// ============================================================================
// GDI Layered DIB Surface & Alpha-Safe Segoe UI Text Scratchpad
// ============================================================================

struct DibSurface {
    hdc: HDC,
    hbmp: HBITMAP,
    old_bmp: HGDIOBJ,
    bits: *mut u32,
    width: i32,
    height: i32,
}

impl DibSurface {
    fn new(width: i32, height: i32) -> Result<Self, String> {
        let w = width.max(1);
        let h = height.max(1);
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let screen_dc = GetDC(None);
            let hdc = CreateCompatibleDC(Some(screen_dc));
            let _ = ReleaseDC(None, screen_dc);
            if hdc.is_invalid() {
                return Err("CreateCompatibleDC failed".into());
            }
            let mut raw_bits: *mut c_void = std::ptr::null_mut();
            let hbmp = match CreateDIBSection(
                Some(hdc),
                &bmi,
                DIB_RGB_COLORS,
                &mut raw_bits,
                None,
                0,
            ) {
                Ok(b) => b,
                Err(e) => {
                    let _ = DeleteDC(hdc);
                    return Err(format!("CreateDIBSection failed: {}", e.message()));
                }
            };
            if raw_bits.is_null() {
                let _ = DeleteObject(HGDIOBJ(hbmp.0));
                let _ = DeleteDC(hdc);
                return Err("CreateDIBSection returned null pixel pointer".into());
            }
            let old_bmp = SelectObject(hdc, HGDIOBJ(hbmp.0));
            Ok(Self {
                hdc,
                hbmp,
                old_bmp,
                bits: raw_bits as *mut u32,
                width: w,
                height: h,
            })
        }
    }

    fn pixels_mut(&mut self) -> &mut [u32] {
        let len = (self.width as usize) * (self.height as usize);
        unsafe { std::slice::from_raw_parts_mut(self.bits, len) }
    }

    fn canvas(&mut self) -> PixelCanvas<'_> {
        let w = self.width as usize;
        let h = self.height as usize;
        PixelCanvas::new(w, h, self.pixels_mut())
    }

    fn present_layered(&self, hwnd: HWND, x: i32, y: i32) {
        let dst = POINT { x, y };
        let src = POINT { x: 0, y: 0 };
        let size = SIZE { cx: self.width, cy: self.height };
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        unsafe {
            let _ = UpdateLayeredWindow(
                hwnd,
                None,
                Some(&dst),
                Some(&size),
                Some(self.hdc),
                Some(&src),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            );
        }
    }
}

impl Drop for DibSurface {
    fn drop(&mut self) {
        unsafe {
            if !self.hdc.is_invalid() {
                if !self.old_bmp.is_invalid() {
                    let _ = SelectObject(self.hdc, self.old_bmp);
                }
                let _ = DeleteDC(self.hdc);
            }
            if !self.hbmp.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.hbmp.0));
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum FontRole {
    Status,
    Chip,
    IconT,
    Bubble,
    ConfirmTitle,
    ConfirmBody,
    Button,
    InkLabel,
}

/// Reusable off-screen black-background 32-bit DIBSection scratchpad used by
/// `draw_text_aa` so GDI never zeroes alpha bytes on the layered canvas.
struct TextScratchpad {
    surface: DibSurface,
    font_status: HFONT,
    font_chip: HFONT,
    font_icon_t: HFONT,
    font_bubble: HFONT,
    font_confirm_title: HFONT,
    font_confirm_body: HFONT,
    font_button: HFONT,
    font_ink: HFONT,
}

impl TextScratchpad {
    const W: i32 = 560;
    const H: i32 = 300;

    fn new() -> Result<Self, String> {
        let surface = DibSurface::new(Self::W, Self::H)?;
        Ok(Self {
            surface,
            font_status: create_segoe_font(15, FW_SEMIBOLD.0 as i32),
            font_chip: create_segoe_font(12, FW_SEMIBOLD.0 as i32),
            font_icon_t: create_segoe_font(14, FW_BOLD.0 as i32),
            font_bubble: create_segoe_font(14, FW_NORMAL.0 as i32),
            font_confirm_title: create_segoe_font(13, FW_SEMIBOLD.0 as i32),
            font_confirm_body: create_segoe_font(14, FW_MEDIUM.0 as i32),
            font_button: create_segoe_font(13, FW_SEMIBOLD.0 as i32),
            font_ink: create_segoe_font(14, FW_SEMIBOLD.0 as i32),
        })
    }

    fn font(&self, role: FontRole) -> HFONT {
        match role {
            FontRole::Status => self.font_status,
            FontRole::Chip => self.font_chip,
            FontRole::IconT => self.font_icon_t,
            FontRole::Bubble => self.font_bubble,
            FontRole::ConfirmTitle => self.font_confirm_title,
            FontRole::ConfirmBody => self.font_confirm_body,
            FontRole::Button => self.font_button,
            FontRole::InkLabel => self.font_ink,
        }
    }

    /// Measure wrapped text width and height inside `max_w`.
    fn measure_wrapped(&self, role: FontRole, text: &str, max_w: i32) -> (i32, i32) {
        if text.is_empty() {
            return (0, 0);
        }
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT { left: 0, top: 0, right: max_w.clamp(16, Self::W), bottom: Self::H };
        unsafe {
            let old = SelectObject(self.surface.hdc, HGDIOBJ(self.font(role).0));
            let _ = DrawTextW(
                self.surface.hdc,
                &mut wide,
                &mut rc,
                DT_LEFT | DT_WORDBREAK | DT_NOPREFIX | DT_CALCRECT,
            );
            let _ = SelectObject(self.surface.hdc, old);
        }
        ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
    }

    fn measure_single_line(&self, role: FontRole, text: &str) -> (i32, i32) {
        if text.is_empty() {
            return (0, 0);
        }
        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut rc = RECT { left: 0, top: 0, right: Self::W, bottom: Self::H };
        unsafe {
            let old = SelectObject(self.surface.hdc, HGDIOBJ(self.font(role).0));
            let _ = DrawTextW(
                self.surface.hdc,
                &mut wide,
                &mut rc,
                DT_LEFT | DT_SINGLELINE | DT_NOPREFIX | DT_CALCRECT,
            );
            let _ = SelectObject(self.surface.hdc, old);
        }
        ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
    }

    /// Render crisp anti-aliased Segoe UI text onto `dst` by drawing pure white
    /// text onto our black scratchpad and blending per-pixel luminance coverage.
    #[allow(clippy::too_many_arguments)]
    fn draw_text_aa(
        &mut self,
        dst: &mut PixelCanvas<'_>,
        role: FontRole,
        text: &str,
        rect: RectF,
        flags: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT,
        color_r: u8,
        color_g: u8,
        color_b: u8,
        color_a: u8,
    ) {
        if text.is_empty() || color_a == 0 {
            return;
        }
        let rw = (rect.w.ceil() as i32).clamp(1, Self::W);
        let rh = (rect.h.ceil() as i32).clamp(1, Self::H);
        let dst_x = rect.x.round() as i32;
        let dst_y = rect.y.round() as i32;

        // Zero only the scratchpad rows we touch.
        let stride = Self::W as usize;
        {
            let buf = self.surface.pixels_mut();
            for row in 0..rh as usize {
                let start = row * stride;
                buf[start..start + rw as usize].fill(0);
            }
        }

        let mut wide: Vec<u16> = text.encode_utf16().collect();
        let mut local_rc = RECT { left: 0, top: 0, right: rw, bottom: rh };
        let font = self.font(role);
        unsafe {
            let old = SelectObject(self.surface.hdc, HGDIOBJ(font.0));
            let _ = SetBkMode(self.surface.hdc, TRANSPARENT);
            let _ = SetTextColor(self.surface.hdc, COLORREF(0x00FF_FFFF));
            let _ = DrawTextW(self.surface.hdc, &mut wide, &mut local_rc, flags | DT_NOPREFIX);
            let _ = SelectObject(self.surface.hdc, old);
        }

        let src = self.surface.pixels_mut();
        for sy in 0..rh as usize {
            let row_off = sy * stride;
            let ty = dst_y + sy as i32;
            for sx in 0..rw as usize {
                let px = src[row_off + sx];
                let b = px & 0xFF;
                let g = (px >> 8) & 0xFF;
                let r = (px >> 16) & 0xFF;
                let cov = r.max(g).max(b);
                if cov == 0 {
                    continue;
                }
                let eff_a = ((cov * color_a as u32 + 127) / 255) as u8;
                dst.blend_pixel(dst_x + sx as i32, ty, color_r, color_g, color_b, eff_a);
            }
        }
    }
}

impl Drop for TextScratchpad {
    fn drop(&mut self) {
        let fonts = [
            self.font_status,
            self.font_chip,
            self.font_icon_t,
            self.font_bubble,
            self.font_confirm_title,
            self.font_confirm_body,
            self.font_button,
            self.font_ink,
        ];
        unsafe {
            for f in fonts {
                if !f.is_invalid() {
                    let _ = DeleteObject(HGDIOBJ(f.0));
                }
            }
        }
    }
}

fn create_segoe_font(height_px: i32, weight: i32) -> HFONT {
    let face = to_wide_null("Segoe UI");
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_TT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            ANTIALIASED_QUALITY,
            (DEFAULT_PITCH.0 as u32) | (FF_SWISS.0 as u32),
            PCWSTR::from_raw(face.as_ptr()),
        )
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ============================================================================
// HUD Application State & Rendering
// ============================================================================

struct ActiveBubble {
    is_user: bool,
    text: String,
    updated_at: Instant,
}

struct ActiveAnswer {
    raw_text: String,
    display_text: String,
    updated_at: Instant,
    copied_until: Option<Instant>,
}

struct ActiveConfirm {
    view: ConfirmView,
    shown_at: Instant,
}

struct ActiveInk {
    item: InkDrawItem,
    added_at: Instant,
}

struct HudApp {
    rx: mpsc::Receiver<HudUpdate>,
    actions: Arc<Mutex<Vec<HudAction>>>,
    hwnd_raw: Arc<AtomicIsize>,

    hud_hwnd: HWND,
    popup_hwnd: HWND,
    edit_hwnd: HWND,
    ink_hwnd: HWND,

    orig_edit_proc: WNDPROC,
    popup_bg_brush: HBRUSH,
    popup_border_brush: HBRUSH,
    popup_font: HFONT,

    tray: Option<TrayIcon>,

    hud_x: i32,
    hud_y: i32,
    screen_w: i32,
    screen_h: i32,

    hud_surface: DibSurface,
    ink_surface: Option<DibSurface>,
    text: TextScratchpad,

    started_at: Instant,
    last_tick: Instant,
    error_since: Instant,
    timer_interval_ms: u32,

    phase: HudPhase,
    mode: Mode,
    live_active: bool,
    custom_label: Option<String>,

    mic_target: f32,
    mic_smooth: f32,

    bubble: Option<ActiveBubble>,
    answer: Option<ActiveAnswer>,
    confirm: Option<ActiveConfirm>,
    ink_items: Vec<ActiveInk>,
    ink_visible: bool,

    quick_text_open: bool,
    hovered: HitTarget,
    tracking_mouse: bool,
    layout: HudLayout,
    shutting_down: bool,
}

impl HudApp {
    fn push_action(&self, action: HudAction) {
        let mut guard = self.actions.lock().unwrap_or_else(PoisonError::into_inner);
        guard.push(action);
    }

    fn apply_updates(&mut self) -> (bool, bool, bool) {
        // Returns (want_toggle_popup, want_shutdown, ink_changed)
        let mut want_toggle_popup = false;
        let mut want_shutdown = false;
        let mut ink_changed = false;
        let now = Instant::now();

        while let Ok(msg) = self.rx.try_recv() {
            match msg {
                HudUpdate::Phase(p) => {
                    if p != self.phase {
                        self.custom_label = None;
                    }
                    if p == HudPhase::Error && self.phase != HudPhase::Error {
                        self.error_since = now;
                    }
                    self.phase = p;
                    if !matches!(p, HudPhase::Listening) {
                        self.mic_target = 0.0;
                    }
                }
                HudUpdate::Label { label, detail: _ } => {
                    let trimmed = label.trim();
                    self.custom_label = if trimmed.is_empty() { None } else { Some(trimmed.to_string()) };
                }
                HudUpdate::MicLevel(lvl) => {
                    self.mic_target = if lvl.is_finite() { lvl.clamp(0.0, 1.0) } else { 0.0 };
                }
                HudUpdate::LiveActive(active) => {
                    self.live_active = active;
                    if active && matches!(self.phase, HudPhase::Idle | HudPhase::Paused | HudPhase::Done) {
                        self.phase = HudPhase::Listening;
                        self.custom_label = None;
                    } else if !active && self.phase == HudPhase::Listening {
                        self.phase = HudPhase::Idle;
                        self.custom_label = None;
                        self.mic_target = 0.0;
                    }
                }
                HudUpdate::ModeChanged(m) => {
                    self.mode = m;
                }
                HudUpdate::Transcript { role, text } => {
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let role_low = role.trim().to_ascii_lowercase();
                        let is_user = matches!(role_low.as_str(), "user" | "você" | "voce" | "human");
                        let formatted = if is_user {
                            truncate_chars(&format!("Você: {trimmed}"), 175)
                        } else {
                            truncate_chars(trimmed, 175)
                        };
                        self.bubble = Some(ActiveBubble {
                            is_user,
                            text: formatted,
                            updated_at: now,
                        });
                    }
                }
                HudUpdate::Say(text) | HudUpdate::AnswerShow(text) => {
                    let (raw_text, display_text) = format_answer_text(&text);
                    if !display_text.is_empty() {
                        self.answer = Some(ActiveAnswer {
                            raw_text,
                            display_text,
                            updated_at: now,
                            copied_until: None,
                        });
                        // Replace any transient user/agent transcript bubble so the
                        // Answer Card sits cleanly right below the pill.
                        self.bubble = None;
                    }
                }
                HudUpdate::AnswerClear => {
                    self.answer = None;
                }
                HudUpdate::ConfirmShow(view) => {
                    self.confirm = Some(ActiveConfirm { view, shown_at: now });
                }
                HudUpdate::ConfirmClear => {
                    self.confirm = None;
                }
                HudUpdate::InkAdd(item) => {
                    self.ink_items.push(ActiveInk { item, added_at: now });
                    ink_changed = true;
                }
                HudUpdate::InkClear => {
                    if !self.ink_items.is_empty() {
                        self.ink_items.clear();
                    }
                    ink_changed = true;
                }
                HudUpdate::ToggleTextInput => {
                    want_toggle_popup = true;
                }
                HudUpdate::Shutdown => {
                    want_shutdown = true;
                }
            }
        }

        if let Some(tray) = &mut self.tray {
            tray.sync_state(self.phase, self.mode, self.live_active);
        }

        (want_toggle_popup, want_shutdown, ink_changed)
    }

    fn tick(&mut self) -> Option<bool> {
        // Returns Some(true) if Ink window should be shown, Some(false) if Ink window should be hidden.
        let now = Instant::now();
        let dt_s = now.saturating_duration_since(self.last_tick).as_secs_f32();
        self.last_tick = now;

        // Smooth mic envelope.
        let target = if self.phase == HudPhase::Listening || self.live_active {
            self.mic_target
        } else {
            0.0
        };
        self.mic_smooth = smooth_mic_level(self.mic_smooth, target, dt_s);

        // Expire confirmation fail-safe.
        if let Some(active) = &self.confirm {
            let elapsed = now.saturating_duration_since(active.shown_at).as_secs_f64();
            if active.view.countdown_s <= 0.0 || elapsed >= active.view.countdown_s {
                let confirm_id = active.view.confirm_id.clone();
                self.confirm = None;
                self.push_action(HudAction::ConfirmReply {
                    confirm_id,
                    approved: false,
                });
            }
        }

        // Expire transcript bubble after 6.5s unless confirmation is active.
        if self.confirm.is_none()
            && let Some(b) = &self.bubble
            && now.saturating_duration_since(b.updated_at).as_secs_f64() >= BUBBLE_TTL_S
        {
            self.bubble = None;
        }

        // Expire written Answer Card after 45s unless hovered or a confirmation is active.
        let answer_hovered = matches!(
            self.hovered,
            HitTarget::AnswerBody | HitTarget::AnswerInsert | HitTarget::AnswerCopy | HitTarget::AnswerDismiss
        );
        if self.confirm.is_none()
            && !answer_hovered
            && let Some(a) = &self.answer
            && now.saturating_duration_since(a.updated_at).as_secs_f64() >= ANSWER_TTL_S
        {
            self.answer = None;
        }
        if let Some(a) = &mut self.answer
            && a.copied_until.is_some_and(|until| now >= until)
        {
            a.copied_until = None;
        }

        // Prune expired Ink items.
        self.ink_items.retain(|entry| {
            let elapsed = now.saturating_duration_since(entry.added_at).as_secs_f64();
            ink_alpha(elapsed, entry.item.ttl_s) > 0.0
        });

        self.render_hud(now);

        let ink_visibility_change = if self.ink_items.is_empty() {
            if self.ink_visible || self.ink_surface.is_some() {
                self.ink_surface = None; // Free full-screen DIB when unused.
                self.ink_visible = false;
                Some(false)
            } else {
                None
            }
        } else {
            self.render_ink(now);
            if !self.ink_visible {
                self.ink_visible = true;
                Some(true)
            } else {
                None
            }
        };

        // Adjust timer cadence dynamically (30 FPS active, ~15 FPS calm idle).
        let is_active = matches!(
            self.phase,
            HudPhase::Listening | HudPhase::Thinking | HudPhase::Acting | HudPhase::Error
        ) || self.confirm.is_some()
            || self.bubble.is_some()
            || !self.ink_items.is_empty();
        let desired_ms = if is_active { ANIM_ACTIVE_MS } else { ANIM_IDLE_MS };
        if desired_ms != self.timer_interval_ms {
            self.timer_interval_ms = desired_ms;
            unsafe {
                let _ = SetTimer(Some(self.hud_hwnd), TIMER_ANIM_ID, desired_ms, None);
            }
        }

        ink_visibility_change
    }

    fn bubble_alpha(&self, now: Instant) -> f32 {
        let Some(b) = &self.bubble else {
            return 0.0;
        };
        if self.confirm.is_some() {
            return 1.0;
        }
        let age = now.saturating_duration_since(b.updated_at).as_secs_f64();
        let remaining = BUBBLE_TTL_S - age;
        if remaining <= 0.0 {
            0.0
        } else if remaining < BUBBLE_FADE_S {
            (remaining / BUBBLE_FADE_S) as f32
        } else {
            1.0
        }
    }

    fn answer_alpha(&self, now: Instant) -> f32 {
        let Some(a) = &self.answer else {
            return 0.0;
        };
        if self.confirm.is_some()
            || matches!(
                self.hovered,
                HitTarget::AnswerBody | HitTarget::AnswerInsert | HitTarget::AnswerCopy | HitTarget::AnswerDismiss
            )
        {
            return 1.0;
        }
        let age = now.saturating_duration_since(a.updated_at).as_secs_f64();
        let remaining = ANSWER_TTL_S - age;
        if remaining <= 0.0 {
            0.0
        } else if remaining < ANSWER_FADE_S {
            (remaining / ANSWER_FADE_S) as f32
        } else {
            1.0
        }
    }

    fn render_hud(&mut self, now: Instant) {
        let time_s = now.saturating_duration_since(self.started_at).as_secs_f32();
        let error_age_s = now.saturating_duration_since(self.error_since).as_secs_f32();

        let status_label = translate_status_label(self.phase, self.custom_label.as_deref());
        let mode_label = mode_chip_label(self.mode);

        let bubble_alpha = self.bubble_alpha(now);
        let bubble_dims = if bubble_alpha > 0.01 {
            self.bubble.as_ref().map(|b| {
                let text_pad_x = if b.is_user { 28 } else { 36 };
                let max_text_w = (BUBBLE_MAX_W as i32 - text_pad_x).max(120);
                let (tw, th) = self.text.measure_wrapped(FontRole::Bubble, &b.text, max_text_w);
                let bw = (tw + text_pad_x + 4) as f32;
                let bh = (th + 18).min(66) as f32;
                (bw, bh)
            })
        } else {
            None
        };

        let answer_alpha = self.answer_alpha(now);
        let answer_body_h = if answer_alpha > 0.01 {
            self.answer.as_ref().map(|a| {
                let max_text_w = (ANSWER_W as i32 - 28).max(180);
                let (_tw, th) = self.text.measure_wrapped(FontRole::Bubble, &a.display_text, max_text_w);
                (th as f32).clamp(22.0, ANSWER_MAX_H - 74.0)
            })
        } else {
            None
        };

        let layout = HudLayout::compute(
            &status_label,
            mode_label,
            bubble_dims,
            answer_body_h,
            self.confirm.is_some(),
        );
        self.layout = layout.clone();

        let mut canvas = self.hud_surface.canvas();
        canvas.clear();

        // 1. Top-center Skydive glowing orb.
        canvas.draw_skydive_orb(
            ORB_CX,
            ORB_CY,
            ORB_RADIUS,
            self.phase,
            self.mic_smooth,
            time_s,
            error_age_s,
        );

        // 2. Floating dark-glass status pill directly below the orb.
        canvas.draw_drop_shadow(layout.pill, PILL_RADIUS, 4.0, 11.0, 92.0);
        canvas.fill_rounded_rect_gradient(
            layout.pill,
            PILL_RADIUS,
            (22, 29, 42, 232),
            (13, 18, 27, 228),
        );
        // Crisp 1px glass rim highlight.
        canvas.stroke_rounded_rect(layout.pill, PILL_RADIUS, 1.0, 255, 255, 255, 44);

        // Pulsing state dot on the left.
        let dot_col = phase_dot_color(self.phase);
        let dot_pulse = match self.phase {
            HudPhase::Listening | HudPhase::Thinking | HudPhase::Acting => {
                0.55 + 0.45 * (time_s * 4.2).sin().abs()
            }
            HudPhase::Error => 0.5 + 0.5 * (time_s * 7.0).sin().abs(),
            _ => 0.82,
        };
        let (dx, dy) = layout.status_dot_center;
        canvas.fill_circle(dx, dy, 6.8, dot_col.0, dot_col.1, dot_col.2, (dot_pulse * 52.0) as u8);
        canvas.fill_circle(dx, dy, 3.8, dot_col.0, dot_col.1, dot_col.2, 245);

        // Status text (drawn via alpha-safe scratchpad).
        self.text.draw_text_aa(
            &mut canvas,
            FontRole::Status,
            &status_label,
            layout.label_rect,
            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
            241,
            245,
            249,
            246,
        );

        // Compact mode chip.
        let (chip_fill, chip_border, chip_fg) = match self.mode {
            Mode::Drive => ((56, 189, 248, 38), (56, 189, 248, 92), (186, 230, 253)),
            Mode::Background => ((139, 92, 246, 40), (167, 139, 250, 96), (221, 214, 254)),
            Mode::Guide => ((16, 185, 129, 36), (52, 211, 153, 88), (167, 243, 208)),
            Mode::DryRun => ((148, 163, 184, 34), (148, 163, 184, 80), (203, 213, 225)),
        };
        canvas.fill_rounded_rect(
            layout.mode_chip,
            11.0,
            chip_fill.0,
            chip_fill.1,
            chip_fill.2,
            chip_fill.3,
        );
        canvas.stroke_rounded_rect(
            layout.mode_chip,
            11.0,
            1.0,
            chip_border.0,
            chip_border.1,
            chip_border.2,
            chip_border.3,
        );
        self.text.draw_text_aa(
            &mut canvas,
            FontRole::Chip,
            mode_label,
            layout.mode_chip,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            chip_fg.0,
            chip_fg.1,
            chip_fg.2,
            238,
        );

        // Right-side icon buttons:
        // (1) Mic / Live toggle button.
        let mic_hover = self.hovered == HitTarget::MicButton;
        let (mcx, mcy) = layout.mic_btn.center();
        if self.live_active {
            let glow_a = if mic_hover { 95 } else { 62 };
            canvas.fill_circle(mcx, mcy, 15.0, 56, 189, 248, glow_a);
            canvas.fill_circle(
                mcx,
                mcy,
                13.0,
                if mic_hover { 56 } else { 14 },
                if mic_hover { 189 } else { 165 },
                242,
                238,
            );
        } else {
            canvas.fill_circle(
                mcx,
                mcy,
                13.0,
                255,
                255,
                255,
                if mic_hover { 44 } else { 20 },
            );
        }
        canvas.draw_mic_glyph(mcx, mcy, self.live_active);

        // (2) Quick-Text (`T`) button.
        let text_hover = self.hovered == HitTarget::QuickTextButton;
        let (tcx, tcy) = layout.text_btn.center();
        if self.quick_text_open {
            canvas.fill_circle(tcx, tcy, 13.0, 56, 189, 248, if text_hover { 130 } else { 90 });
        } else {
            canvas.fill_circle(tcx, tcy, 13.0, 255, 255, 255, if text_hover { 44 } else { 20 });
        }
        self.text.draw_text_aa(
            &mut canvas,
            FontRole::IconT,
            "T",
            layout.text_btn,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE,
            241,
            245,
            249,
            242,
        );

        // (3) Stop (`■`) button.
        let stop_hover = self.hovered == HitTarget::StopButton;
        let (scx, scy) = layout.stop_btn.center();
        let stop_bg_a = if stop_hover {
            205
        } else if matches!(self.phase, HudPhase::Thinking | HudPhase::Acting) {
            88
        } else {
            46
        };
        canvas.fill_circle(scx, scy, 13.0, 239, 68, 68, stop_bg_a);
        canvas.draw_stop_glyph(scx, scy, stop_hover);

        // 3. Translucent Speech / Transcript Card.
        if let (Some(bubble_rect), Some(active_bubble)) = (layout.bubble, &self.bubble) {
            let ba = bubble_alpha.clamp(0.0, 1.0);
            let shadow_a = 72.0 * ba;
            canvas.draw_drop_shadow(bubble_rect, 14.0, 3.0, 9.0, shadow_a);
            canvas.fill_rounded_rect_gradient(
                bubble_rect,
                14.0,
                (22, 30, 44, (226.0 * ba) as u8),
                (16, 22, 32, (222.0 * ba) as u8),
            );
            canvas.stroke_rounded_rect(
                bubble_rect,
                14.0,
                1.0,
                255,
                255,
                255,
                (36.0 * ba) as u8,
            );

            let text_left = if active_bubble.is_user {
                bubble_rect.x + 14.0
            } else {
                // Subtle blinking assistant indicator dot.
                let blink = 0.45 + 0.55 * (time_s * 3.8).sin().abs();
                canvas.fill_circle(
                    bubble_rect.x + 15.0,
                    bubble_rect.y + 18.0,
                    3.2,
                    56,
                    189,
                    248,
                    (235.0 * blink * ba) as u8,
                );
                bubble_rect.x + 25.0
            };
            let text_rect = RectF::new(
                text_left,
                bubble_rect.y + 8.0,
                (bubble_rect.right() - 12.0 - text_left).max(40.0),
                (bubble_rect.h - 14.0).max(18.0),
            );
            let (tr, tg, tb) = if active_bubble.is_user {
                (186, 230, 253)
            } else {
                (241, 245, 249)
            };
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Bubble,
                &active_bubble.text,
                text_rect,
                DT_LEFT | DT_WORDBREAK,
                tr,
                tg,
                tb,
                (242.0 * ba) as u8,
            );
        }

        // 3b. Silent On-Screen Written Answer Card (`Digitar` / `Copiar` / `Fechar`).
        if let (Some(card), Some(insert_r), Some(copy_r), Some(dismiss_r), Some(active)) = (
            layout.answer_card,
            layout.answer_insert,
            layout.answer_copy,
            layout.answer_dismiss,
            &self.answer,
        ) {
            let aa = answer_alpha.clamp(0.0, 1.0);
            let copied = active.copied_until.is_some_and(|until| now < until);

            canvas.draw_drop_shadow(card, 16.0, 4.0, 12.0, 96.0 * aa);
            canvas.fill_rounded_rect_gradient(
                card,
                16.0,
                (19, 27, 40, (238.0 * aa) as u8),
                (12, 17, 26, (234.0 * aa) as u8),
            );
            canvas.stroke_rounded_rect(card, 16.0, 1.1, 56, 189, 248, (96.0 * aa) as u8);

            // Header bar: glowing dot + "Resposta" on left, status/Esc hint on right.
            canvas.fill_circle(card.x + 16.0, card.y + 17.0, 3.6, 56, 189, 248, (240.0 * aa) as u8);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::ConfirmTitle,
                "Resposta",
                RectF::new(card.x + 26.0, card.y + 8.0, 140.0, 18.0),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                186,
                230,
                253,
                (238.0 * aa) as u8,
            );
            let (hint_text, hint_col) = if copied {
                ("Copiado!", (52u8, 211u8, 153u8))
            } else {
                ("Esc para fechar", (148u8, 163u8, 184u8))
            };
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Chip,
                hint_text,
                RectF::new(card.right() - 124.0, card.y + 8.0, 110.0, 18.0),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                hint_col.0,
                hint_col.1,
                hint_col.2,
                (210.0 * aa) as u8,
            );

            // Hairline divider under header.
            canvas.draw_line_aa(
                card.x + 14.0,
                card.y + 29.0,
                card.right() - 14.0,
                card.y + 29.0,
                1.0,
                0.0,
                255,
                255,
                255,
                (26.0 * aa) as u8,
            );

            // Multi-line wrapped answer body.
            let body_h = (insert_r.y - (card.y + 36.0) - 8.0).max(20.0);
            let body_rect = RectF::new(card.x + 14.0, card.y + 36.0, card.w - 28.0, body_h);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Bubble,
                &active.display_text,
                body_rect,
                DT_LEFT | DT_WORDBREAK,
                241,
                245,
                249,
                (246.0 * aa) as u8,
            );

            // Digitar button (sky blue accent -> types into focused field via `answer.insert`).
            let ins_hover = self.hovered == HitTarget::AnswerInsert;
            canvas.fill_rounded_rect(
                insert_r,
                13.0,
                14,
                165,
                233,
                ((if ins_hover { 244.0 } else { 196.0 }) * aa) as u8,
            );
            canvas.stroke_rounded_rect(insert_r, 13.0, 1.0, 125, 211, 252, (150.0 * aa) as u8);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Button,
                "Digitar",
                insert_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                255,
                255,
                255,
                (252.0 * aa) as u8,
            );

            // Copiar button (turns emerald "Copiado" briefly when clicked).
            let copy_hover = self.hovered == HitTarget::AnswerCopy;
            let (copy_bg, copy_border, copy_label) = if copied {
                ((16u8, 185u8, 129u8, 224.0), (110u8, 231u8, 183u8), "Copiado")
            } else {
                (
                    (255u8, 255u8, 255u8, if copy_hover { 56.0 } else { 26.0 }),
                    (148u8, 163u8, 184u8),
                    "Copiar",
                )
            };
            canvas.fill_rounded_rect(
                copy_r,
                13.0,
                copy_bg.0,
                copy_bg.1,
                copy_bg.2,
                (copy_bg.3 * aa) as u8,
            );
            canvas.stroke_rounded_rect(
                copy_r,
                13.0,
                1.0,
                copy_border.0,
                copy_border.1,
                copy_border.2,
                (120.0 * aa) as u8,
            );
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Button,
                copy_label,
                copy_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                248,
                250,
                252,
                (248.0 * aa) as u8,
            );

            // Fechar button (muted glass pill).
            let dis_hover = self.hovered == HitTarget::AnswerDismiss;
            canvas.fill_rounded_rect(
                dismiss_r,
                13.0,
                255,
                255,
                255,
                ((if dis_hover { 52.0 } else { 18.0 }) * aa) as u8,
            );
            canvas.stroke_rounded_rect(dismiss_r, 13.0, 1.0, 255, 255, 255, (54.0 * aa) as u8);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Button,
                "Fechar",
                dismiss_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                203,
                213,
                225,
                (240.0 * aa) as u8,
            );
        }

        // 4. Interactive Amber Confirmation Card.
        if let (Some(card), Some(approve_r), Some(deny_r), Some(active)) =
            (layout.confirm_card, layout.confirm_approve, layout.confirm_deny, &self.confirm)
        {
            let elapsed = now.saturating_duration_since(active.shown_at).as_secs_f64();
            let total = active.view.countdown_s.max(0.1);
            let frac = (1.0 - elapsed / total).clamp(0.0, 1.0) as f32;
            let secs_left = (total - elapsed).ceil().max(0.0) as u32;

            canvas.draw_drop_shadow(card, 15.0, 4.0, 10.0, 96.0);
            canvas.fill_rounded_rect_gradient(
                card,
                15.0,
                (36, 27, 16, 240),
                (24, 18, 11, 238),
            );
            canvas.stroke_rounded_rect(card, 15.0, 1.2, 245, 158, 11, 148);

            // Header dot + title + countdown seconds.
            canvas.fill_circle(card.x + 16.0, card.y + 17.0, 3.8, 245, 158, 11, 245);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::ConfirmTitle,
                "Confirmar ação",
                RectF::new(card.x + 26.0, card.y + 8.0, 180.0, 18.0),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE,
                253,
                224,
                71,
                240,
            );
            let timer_str = format!("{secs_left}s");
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::ConfirmTitle,
                &timer_str,
                RectF::new(card.right() - 56.0, card.y + 8.0, 44.0, 18.0),
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                251,
                191,
                36,
                225,
            );

            // Action summary text.
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::ConfirmBody,
                &active.view.summary,
                RectF::new(card.x + 14.0, card.y + 28.0, card.w - 28.0, 20.0),
                DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
                248,
                250,
                252,
                248,
            );

            // Shrinking countdown progress bar on bottom-left.
            let bar_w = (approve_r.x - card.x - 24.0).max(60.0);
            let bar_rect = RectF::new(card.x + 14.0, card.bottom() - 25.0, bar_w, 4.0);
            canvas.fill_rounded_rect(bar_rect, 2.0, 255, 255, 255, 28);
            if frac > 0.01 {
                let fill_rect = RectF::new(bar_rect.x, bar_rect.y, (bar_rect.w * frac).max(4.0), bar_rect.h);
                canvas.fill_rounded_rect(fill_rect, 2.0, 245, 158, 11, 232);
            }

            // Confirmar button (emerald).
            let app_hover = self.hovered == HitTarget::ConfirmApprove;
            canvas.fill_rounded_rect(
                approve_r,
                13.0,
                16,
                185,
                129,
                if app_hover { 246 } else { 208 },
            );
            canvas.stroke_rounded_rect(approve_r, 13.0, 1.0, 110, 231, 183, 130);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Button,
                "Confirmar",
                approve_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                255,
                255,
                255,
                252,
            );

            // Cancelar button (muted red).
            let deny_hover = self.hovered == HitTarget::ConfirmDeny;
            canvas.fill_rounded_rect(
                deny_r,
                13.0,
                239,
                68,
                68,
                if deny_hover { 172 } else { 72 },
            );
            canvas.stroke_rounded_rect(deny_r, 13.0, 1.0, 248, 113, 113, 155);
            self.text.draw_text_aa(
                &mut canvas,
                FontRole::Button,
                "Cancelar",
                deny_r,
                DT_CENTER | DT_VCENTER | DT_SINGLELINE,
                254,
                226,
                226,
                245,
            );
        }

        self.hud_surface.present_layered(self.hud_hwnd, self.hud_x, self.hud_y);
    }

    fn render_ink(&mut self, now: Instant) {
        if self.ink_items.is_empty() {
            return;
        }
        if self.ink_surface.is_none() {
            match DibSurface::new(self.screen_w, self.screen_h) {
                Ok(surf) => self.ink_surface = Some(surf),
                Err(_) => return,
            }
        }
        let sw = self.screen_w as f64;
        let sh = self.screen_h as f64;
        let Some(surface) = &mut self.ink_surface else {
            return;
        };

        let mut canvas = surface.canvas();
        canvas.clear();

        for entry in &self.ink_items {
            let elapsed = now.saturating_duration_since(entry.added_at).as_secs_f64();
            let alpha = ink_alpha(elapsed, entry.item.ttl_s);
            if alpha <= 0.005 {
                continue;
            }
            let r = normalize_ink_item(&entry.item, sw, sh);
            let (cr, cg, cb) = r.color;

            match r.kind.as_str() {
                "circle" | "ring" => {
                    canvas.draw_glow_ring(r.x, r.y, r.radius, 3.6, 10.0, cr, cg, cb, alpha);
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            r.x,
                            (r.y - r.radius - 32.0).max(8.0),
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                "highlight" => {
                    let rect = RectF::new(r.x, r.y, r.w, r.h);
                    canvas.fill_rounded_rect(rect, 8.0, cr, cg, cb, (72.0 * alpha) as u8);
                    canvas.stroke_rounded_rect(rect, 8.0, 2.6, cr, cg, cb, (235.0 * alpha) as u8);
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            r.x,
                            (r.y - 30.0).max(8.0),
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                "rect" | "box" => {
                    let rect = RectF::new(r.x, r.y, r.w, r.h);
                    // Subtle outer halo + ultra-light tint + crisp outline.
                    let halo = RectF::new(r.x - 2.0, r.y - 2.0, r.w + 4.0, r.h + 4.0);
                    canvas.stroke_rounded_rect(halo, 10.0, 5.0, cr, cg, cb, (68.0 * alpha) as u8);
                    canvas.fill_rounded_rect(rect, 8.0, cr, cg, cb, (20.0 * alpha) as u8);
                    canvas.stroke_rounded_rect(rect, 8.0, 3.0, cr, cg, cb, (242.0 * alpha) as u8);
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            r.x,
                            (r.y - 30.0).max(8.0),
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                "arrow" => {
                    let dx = r.x2 - r.x;
                    let dy = r.y2 - r.y;
                    let len = dx.hypot(dy);
                    if len > 2.0 {
                        let ux = dx / len;
                        let uy = dy / len;
                        let head_len = 18.0f32.min(len * 0.45);
                        let head_w = 9.0f32;
                        let shaft_end_x = r.x2 - ux * (head_len * 0.72);
                        let shaft_end_y = r.y2 - uy * (head_len * 0.72);
                        canvas.draw_line_aa(
                            r.x,
                            r.y,
                            shaft_end_x,
                            shaft_end_y,
                            3.6,
                            6.5,
                            cr,
                            cg,
                            cb,
                            (245.0 * alpha) as u8,
                        );
                        let base_x = r.x2 - ux * head_len;
                        let base_y = r.y2 - uy * head_len;
                        let px = -uy * head_w;
                        let py = ux * head_w;
                        canvas.draw_filled_triangle_aa(
                            (r.x2, r.y2),
                            (base_x + px, base_y + py),
                            (base_x - px, base_y - py),
                            cr,
                            cg,
                            cb,
                            (250.0 * alpha) as u8,
                        );
                    }
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            (r.x + r.x2) * 0.5,
                            r.y.min(r.y2) - 30.0,
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                "line" => {
                    canvas.draw_line_aa(
                        r.x,
                        r.y,
                        r.x2,
                        r.y2,
                        3.4,
                        6.0,
                        cr,
                        cg,
                        cb,
                        (242.0 * alpha) as u8,
                    );
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            (r.x + r.x2) * 0.5,
                            r.y.min(r.y2) - 30.0,
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                "label" | "text" => {
                    if let Some(txt) = &r.text {
                        draw_ink_badge(
                            &mut canvas,
                            &mut self.text,
                            r.x,
                            r.y,
                            txt,
                            (cr, cg, cb),
                            alpha,
                        );
                    }
                }
                _ => {
                    // Fallback: draw glowing ring so unknown Ink kinds are still helpful.
                    canvas.draw_glow_ring(r.x, r.y, r.radius, 3.2, 8.0, cr, cg, cb, alpha);
                }
            }
        }

        surface.present_layered(self.ink_hwnd, 0, 0);
    }

    fn handle_click(&mut self, target: HitTarget) -> bool {
        // Returns true if quick-text popup should be toggled.
        match target {
            HitTarget::MicButton => {
                self.push_action(HudAction::ToggleLive);
                false
            }
            HitTarget::QuickTextButton => true,
            HitTarget::StopButton => {
                self.push_action(HudAction::StopNow);
                false
            }
            HitTarget::ConfirmApprove => {
                if let Some(active) = self.confirm.take() {
                    self.push_action(HudAction::ConfirmReply {
                        confirm_id: active.view.confirm_id,
                        approved: true,
                    });
                }
                false
            }
            HitTarget::ConfirmDeny => {
                if let Some(active) = self.confirm.take() {
                    self.push_action(HudAction::ConfirmReply {
                        confirm_id: active.view.confirm_id,
                        approved: false,
                    });
                }
                false
            }
            HitTarget::AnswerInsert => {
                if let Some(ans) = &self.answer {
                    self.push_action(HudAction::InsertAnswer(ans.raw_text.clone()));
                }
                false
            }
            HitTarget::AnswerCopy => {
                if let Some(ans) = &mut self.answer {
                    ans.copied_until = Some(Instant::now() + Duration::from_secs_f64(COPIED_FLASH_S));
                    let text = ans.raw_text.clone();
                    self.push_action(HudAction::CopyAnswer(text));
                }
                false
            }
            HitTarget::AnswerDismiss => {
                self.answer = None;
                self.push_action(HudAction::DismissAnswer);
                false
            }
            HitTarget::None | HitTarget::PillBody | HitTarget::AnswerBody => false,
        }
    }
}

fn draw_ink_badge(
    canvas: &mut PixelCanvas<'_>,
    text_scratch: &mut TextScratchpad,
    x: f32,
    y: f32,
    label: &str,
    accent: (u8, u8, u8),
    alpha: f32,
) {
    let (tw, th) = text_scratch.measure_single_line(FontRole::InkLabel, label);
    let bw = (tw as f32 + 22.0).clamp(48.0, 360.0);
    let bh = (th as f32 + 12.0).clamp(26.0, 40.0);
    let max_x = (canvas.width as f32 - bw - 8.0).max(4.0);
    let max_y = (canvas.height as f32 - bh - 8.0).max(4.0);
    let rect = RectF::new(x.clamp(4.0, max_x), y.clamp(4.0, max_y), bw, bh);

    canvas.draw_drop_shadow(rect, 12.0, 3.0, 8.0, 86.0 * alpha);
    canvas.fill_rounded_rect(rect, 12.0, 14, 19, 28, (234.0 * alpha) as u8);
    canvas.stroke_rounded_rect(rect, 12.0, 1.5, accent.0, accent.1, accent.2, (220.0 * alpha) as u8);
    text_scratch.draw_text_aa(
        canvas,
        FontRole::InkLabel,
        label,
        RectF::new(rect.x + 8.0, rect.y + 1.0, rect.w - 16.0, rect.h - 2.0),
        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS,
        248,
        250,
        252,
        (248.0 * alpha) as u8,
    );
}

// ============================================================================
// Win32 GUI Thread, Window Creation & Re-Entrancy-Safe Window Procedures
// ============================================================================

fn register_class_idempotent(
    hinst: HINSTANCE,
    name: &str,
    wnd_proc: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
) -> Result<(), String> {
    let wide = to_wide_null(name);
    let mut existing = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        ..Default::default()
    };
    unsafe {
        if GetClassInfoExW(Some(hinst), PCWSTR::from_raw(wide.as_ptr()), &mut existing).is_ok() {
            return Ok(());
        }
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR::from_raw(wide.as_ptr()),
            ..Default::default()
        };
        if RegisterClassExW(&wc) == 0 {
            return Err(format!("RegisterClassExW({name}) failed"));
        }
    }
    Ok(())
}

fn exclude_from_capture(hwnd: HWND) {
    unsafe {
        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
    }
}

fn run_gui_thread(
    initial_mode: Mode,
    live_active: bool,
    rx: mpsc::Receiver<HudUpdate>,
    actions: Arc<Mutex<Vec<HudAction>>>,
    hwnd_raw: Arc<AtomicIsize>,
    ready_tx: mpsc::Sender<Result<isize, String>>,
) {
    let init = (|| -> Result<Box<RefCell<HudApp>>, String> {
        let hmod = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW failed: {}", e.message()))?;
        let hinst: HINSTANCE = hmod.into();

        register_class_idempotent(hinst, HUD_CLASS, hud_wnd_proc)?;
        register_class_idempotent(hinst, POPUP_CLASS, popup_wnd_proc)?;
        register_class_idempotent(hinst, INK_CLASS, ink_wnd_proc)?;

        let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(800);
        let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(600);
        let hud_x = ((screen_w - HUD_W) / 2).max(0);
        let hud_y = HUD_TOP_MARGIN;

        let hud_cls = to_wide_null(HUD_CLASS);
        let hud_title = to_wide_null("Freefall HUD");
        let hud_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_NOACTIVATE,
                PCWSTR::from_raw(hud_cls.as_ptr()),
                PCWSTR::from_raw(hud_title.as_ptr()),
                WS_POPUP,
                hud_x,
                hud_y,
                HUD_W,
                HUD_H,
                None,
                None,
                Some(hinst),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW(HUD) failed: {}", e.message()))?;
        exclude_from_capture(hud_hwnd);

        // Create Quick-Text borderless dark topmost popup (starts hidden).
        let popup_x = hud_x + (HUD_W - POPUP_W) / 2;
        let popup_y = hud_y + 102;
        let popup_cls = to_wide_null(POPUP_CLASS);
        let popup_title = to_wide_null("Freefall Comando");
        let popup_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
                PCWSTR::from_raw(popup_cls.as_ptr()),
                PCWSTR::from_raw(popup_title.as_ptr()),
                WS_POPUP,
                popup_x,
                popup_y,
                POPUP_W,
                POPUP_H,
                None,
                None,
                Some(hinst),
                None,
            )
        }
        .map_err(|e| {
            unsafe {
                let _ = DestroyWindow(hud_hwnd);
            }
            format!("CreateWindowExW(QuickText) failed: {}", e.message())
        })?;
        exclude_from_capture(popup_hwnd);

        // Apply Windows 11 rounded corners & subtle dark border when available.
        unsafe {
            let corner_pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                popup_hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                &corner_pref as *const _ as *const c_void,
                size_of::<u32>() as u32,
            );
            let border_color: u32 = 0x0088_6028; // Subtle cyan-slate COLORREF (BGR)
            let _ = DwmSetWindowAttribute(
                popup_hwnd,
                DWMWA_BORDER_COLOR,
                &border_color as *const u32 as *const c_void,
                size_of::<u32>() as u32,
            );
        }

        // Native child EDIT control inside Quick-Text popup.
        let edit_cls = to_wide_null("EDIT");
        let empty_w = to_wide_null("");
        let edit_style = WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_TABSTOP.0 | ES_AUTOHSCROLL_RAW);
        let edit_hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR::from_raw(edit_cls.as_ptr()),
                PCWSTR::from_raw(empty_w.as_ptr()),
                edit_style,
                14,
                10,
                POPUP_W - 28,
                POPUP_H - 20,
                Some(popup_hwnd),
                None,
                Some(hinst),
                None,
            )
        }
        .map_err(|e| {
            unsafe {
                let _ = DestroyWindow(popup_hwnd);
                let _ = DestroyWindow(hud_hwnd);
            }
            format!("CreateWindowExW(EDIT) failed: {}", e.message())
        })?;

        let popup_font = create_segoe_font(19, FW_NORMAL.0 as i32);
        unsafe {
            let _ = SendMessageW(
                edit_hwnd,
                WM_SETFONT,
                Some(WPARAM(popup_font.0 as usize)),
                Some(LPARAM(1)),
            );
        }

        // Create full-screen click-through Ink overlay window (starts hidden).
        let ink_cls = to_wide_null(INK_CLASS);
        let ink_title = to_wide_null("Freefall Ink");
        let ink_hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE,
                PCWSTR::from_raw(ink_cls.as_ptr()),
                PCWSTR::from_raw(ink_title.as_ptr()),
                WS_POPUP,
                0,
                0,
                screen_w,
                screen_h,
                None,
                None,
                Some(hinst),
                None,
            )
        }
        .map_err(|e| {
            unsafe {
                let _ = DestroyWindow(popup_hwnd);
                let _ = DestroyWindow(hud_hwnd);
                let _ = DeleteObject(HGDIOBJ(popup_font.0));
            }
            format!("CreateWindowExW(Ink) failed: {}", e.message())
        })?;
        exclude_from_capture(ink_hwnd);

        let hud_surface = DibSurface::new(HUD_W, HUD_H)?;
        let text = TextScratchpad::new()?;
        let tray = TrayIcon::new(hud_hwnd, initial_mode, live_active).ok();
        let popup_bg_brush = unsafe { CreateSolidBrush(COLORREF(0x0022_1610)) }; // #101622
        let popup_border_brush = unsafe { CreateSolidBrush(COLORREF(0x0096_6C30)) };

        // Subclass EDIT control for Enter/Escape and clean placeholder rendering.
        let prev_proc_raw = unsafe {
            SetWindowLongPtrW(edit_hwnd, GWLP_WNDPROC, edit_subclass_proc as *const () as isize)
        };
        let orig_edit_proc: WNDPROC = if prev_proc_raw != 0 {
            Some(unsafe {
                std::mem::transmute::<
                    isize,
                    unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT,
                >(prev_proc_raw)
            })
        } else {
            None
        };

        let now = Instant::now();
        let initial_phase = if live_active { HudPhase::Listening } else { HudPhase::Idle };
        let init_layout = HudLayout::compute(
            phase_default_label(initial_phase),
            mode_chip_label(initial_mode),
            None,
            None,
            false,
        );

        let app = Box::new(RefCell::new(HudApp {
            rx,
            actions,
            hwnd_raw: hwnd_raw.clone(),
            hud_hwnd,
            popup_hwnd,
            edit_hwnd,
            ink_hwnd,
            orig_edit_proc,
            popup_bg_brush,
            popup_border_brush,
            popup_font,
            tray,
            hud_x,
            hud_y,
            screen_w,
            screen_h,
            hud_surface,
            ink_surface: None,
            text,
            started_at: now,
            last_tick: now,
            error_since: now,
            timer_interval_ms: ANIM_ACTIVE_MS,
            phase: initial_phase,
            mode: initial_mode,
            live_active,
            custom_label: None,
            mic_target: 0.0,
            mic_smooth: 0.0,
            bubble: None,
            answer: None,
            confirm: None,
            ink_items: Vec::new(),
            ink_visible: false,
            quick_text_open: false,
            hovered: HitTarget::None,
            tracking_mouse: false,
            layout: init_layout,
            shutting_down: false,
        }));

        Ok(app)
    })();

    let app = match init {
        Ok(a) => a,
        Err(e) => {
            let _ = ready_tx.send(Err(e));
            return;
        }
    };

    // Stable heap address for the entire duration of the message loop.
    let app_ptr = (&*app as *const RefCell<HudApp>) as isize;
    let (hud_hwnd, popup_hwnd, edit_hwnd, ink_hwnd) = {
        let mut st = app.borrow_mut();
        st.render_hud(Instant::now());
        (st.hud_hwnd, st.popup_hwnd, st.edit_hwnd, st.ink_hwnd)
    };

    unsafe {
        SetWindowLongPtrW(hud_hwnd, GWLP_USERDATA, app_ptr);
        SetWindowLongPtrW(popup_hwnd, GWLP_USERDATA, app_ptr);
        SetWindowLongPtrW(edit_hwnd, GWLP_USERDATA, app_ptr);
        let _ = ShowWindow(hud_hwnd, SW_SHOWNOACTIVATE);
        let _ = SetTimer(Some(hud_hwnd), TIMER_ANIM_ID, ANIM_ACTIVE_MS, None);
    }

    hwnd_raw.store(hud_hwnd.0 as isize, Ordering::Release);
    let _ = ready_tx.send(Ok(hud_hwnd.0 as isize));

    // Standard Win32 GUI message pump.
    unsafe {
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Detach userdata pointers and release GDI/Win32 objects before `app` drops.
    hwnd_raw.store(0, Ordering::Release);
    unsafe {
        let _ = KillTimer(Some(hud_hwnd), TIMER_ANIM_ID);
        SetWindowLongPtrW(edit_hwnd, GWLP_USERDATA, 0);
        SetWindowLongPtrW(popup_hwnd, GWLP_USERDATA, 0);
        SetWindowLongPtrW(hud_hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(ink_hwnd);
        let _ = DestroyWindow(popup_hwnd);
        let _ = DestroyWindow(hud_hwnd);
    }
    let st = app.borrow_mut();
    unsafe {
        if !st.popup_bg_brush.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(st.popup_bg_brush.0));
        }
        if !st.popup_border_brush.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(st.popup_border_brush.0));
        }
        if !st.popup_font.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(st.popup_font.0));
        }
    }
    drop(st);
}

unsafe fn app_cell(hwnd: HWND) -> Option<&'static RefCell<HudApp>> {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) };
    if ptr == 0 {
        None
    } else {
        Some(unsafe { &*(ptr as *const RefCell<HudApp>) })
    }
}

fn toggle_quick_text_popup(cell: &RefCell<HudApp>) {
    let params = {
        let Ok(mut app) = cell.try_borrow_mut() else { return };
        app.quick_text_open = !app.quick_text_open;
        let open = app.quick_text_open;
        let popup_x = app.hud_x + (HUD_W - POPUP_W) / 2;
        let popup_y = app.hud_y + 102;
        app.render_hud(Instant::now());
        (open, app.popup_hwnd, app.edit_hwnd, popup_x, popup_y)
    };
    let (open, popup_hwnd, edit_hwnd, popup_x, popup_y) = params;
    unsafe {
        if open {
            let _ = SetWindowPos(
                popup_hwnd,
                Some(HWND_TOPMOST),
                popup_x,
                popup_y,
                0,
                0,
                SWP_NOSIZE,
            );
            let _ = ShowWindow(popup_hwnd, SW_SHOW);
            let _ = SetForegroundWindow(popup_hwnd);
            let _ = SetFocus(Some(edit_hwnd));
            let _ = InvalidateRect(Some(popup_hwnd), None, true);
        } else {
            let _ = ShowWindow(popup_hwnd, SW_HIDE);
        }
    }
}

fn hide_quick_text_popup(cell: &RefCell<HudApp>) {
    let popup_hwnd = {
        let Ok(mut app) = cell.try_borrow_mut() else { return };
        if !app.quick_text_open {
            return;
        }
        app.quick_text_open = false;
        app.render_hud(Instant::now());
        app.popup_hwnd
    };
    unsafe {
        let _ = ShowWindow(popup_hwnd, SW_HIDE);
    }
}

fn apply_ink_visibility(cell: &RefCell<HudApp>, show: bool) {
    let ink_hwnd = {
        let Ok(app) = cell.try_borrow() else { return };
        app.ink_hwnd
    };
    unsafe {
        if show {
            let _ = SetWindowPos(
                ink_hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOACTIVATE | SWP_NOSIZE,
            );
            let _ = ShowWindow(ink_hwnd, SW_SHOWNOACTIVATE);
        } else {
            let _ = ShowWindow(ink_hwnd, SW_HIDE);
        }
    }
}

fn begin_shutdown(cell: &RefCell<HudApp>) {
    let handles = {
        let Ok(mut app) = cell.try_borrow_mut() else { return };
        if app.shutting_down {
            return;
        }
        app.shutting_down = true;
        app.tray = None; // Remove tray icon cleanly before windows close.
        app.hwnd_raw.store(0, Ordering::Release);
        (app.hud_hwnd, app.popup_hwnd, app.ink_hwnd)
    };
    unsafe {
        let _ = KillTimer(Some(handles.0), TIMER_ANIM_ID);
        let _ = ShowWindow(handles.1, SW_HIDE);
        let _ = ShowWindow(handles.2, SW_HIDE);
        let _ = DestroyWindow(handles.0);
    }
}

unsafe extern "system" fn hud_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),

        WM_NCHITTEST => {
            if let Some(cell) = unsafe { app_cell(hwnd) }
                && let Ok(app) = cell.try_borrow()
            {
                let sx = (lparam.0 & 0xFFFF) as i16 as i32;
                let sy = ((lparam.0 >> 16) & 0xFFFF) as i16 as i32;
                let lx = (sx - app.hud_x) as f32;
                let ly = (sy - app.hud_y) as f32;
                if app.layout.is_interactive_point(lx, ly) {
                    return LRESULT(HTCLIENT as isize);
                }
                return LRESULT(HTTRANSPARENT as isize);
            }
            LRESULT(HTTRANSPARENT as isize)
        }

        WM_SETCURSOR => {
            if let Some(cell) = unsafe { app_cell(hwnd) }
                && let Ok(app) = cell.try_borrow()
            {
                let cursor_id = if app.hovered.is_clickable() { IDC_HAND } else { IDC_ARROW };
                if let Ok(cur) = unsafe { LoadCursorW(None, cursor_id) } {
                    unsafe {
                        SetCursor(Some(cur));
                    }
                    return LRESULT(1);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_MOUSEMOVE => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                let need_track = if let Ok(mut app) = cell.try_borrow_mut() {
                    let lx = (lparam.0 & 0xFFFF) as i16 as f32;
                    let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                    let hit = app.layout.hit_test(lx, ly);
                    if hit != app.hovered {
                        app.hovered = hit;
                        app.render_hud(Instant::now());
                    }
                    let should_arm = !app.tracking_mouse;
                    app.tracking_mouse = true;
                    should_arm
                } else {
                    false
                };
                if need_track {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    unsafe {
                        let _ = TrackMouseEvent(&mut tme);
                    }
                }
            }
            LRESULT(0)
        }

        WM_MOUSELEAVE => {
            if let Some(cell) = unsafe { app_cell(hwnd) }
                && let Ok(mut app) = cell.try_borrow_mut()
            {
                app.tracking_mouse = false;
                if app.hovered != HitTarget::None {
                    app.hovered = HitTarget::None;
                    app.render_hud(Instant::now());
                }
            }
            LRESULT(0)
        }

        WM_LBUTTONDOWN => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                let toggle_popup = if let Ok(mut app) = cell.try_borrow_mut() {
                    let lx = (lparam.0 & 0xFFFF) as i16 as f32;
                    let ly = ((lparam.0 >> 16) & 0xFFFF) as i16 as f32;
                    let hit = app.layout.hit_test(lx, ly);
                    let want_popup = app.handle_click(hit);
                    app.render_hud(Instant::now());
                    want_popup
                } else {
                    false
                };
                if toggle_popup {
                    toggle_quick_text_popup(cell);
                }
            }
            LRESULT(0)
        }

        WM_HUD_WAKE => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                let (want_toggle, want_shutdown, ink_vis) = if let Ok(mut app) = cell.try_borrow_mut() {
                    let (toggle, shutdown, _ink_changed) = app.apply_updates();
                    let vis = if !shutdown { app.tick() } else { None };
                    (toggle, shutdown, vis)
                } else {
                    (false, false, None)
                };
                if want_shutdown {
                    begin_shutdown(cell);
                    return LRESULT(0);
                }
                if let Some(show_ink) = ink_vis {
                    apply_ink_visibility(cell, show_ink);
                }
                if want_toggle {
                    toggle_quick_text_popup(cell);
                }
            }
            LRESULT(0)
        }

        WM_TIMER if wparam.0 == TIMER_ANIM_ID => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                let ink_vis = if let Ok(mut app) = cell.try_borrow_mut() {
                    app.tick()
                } else {
                    None
                };
                if let Some(show_ink) = ink_vis {
                    apply_ink_visibility(cell, show_ink);
                }
            }
            LRESULT(0)
        }

        WM_TRAYICON => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                // Snapshot tray menu state and RELEASE the RefCell borrow BEFORE
                // calling `TrackPopupMenu`, which runs a nested modal loop!
                let menu_state = cell
                    .try_borrow()
                    .ok()
                    .and_then(|app| app.tray.as_ref().map(TrayIcon::menu_state));
                if let Some(ms) = menu_state
                    && let Some(ev) = tray_win::handle_tray_message(ms, lparam)
                {
                    match ev {
                        TrayEvent::Action(action) => {
                            if let Ok(app) = cell.try_borrow() {
                                app.push_action(action);
                            }
                        }
                        TrayEvent::OpenTextInput => {
                            toggle_quick_text_popup(cell);
                        }
                    }
                }
            }
            LRESULT(0)
        }

        WM_CLOSE => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                begin_shutdown(cell);
            } else {
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            LRESULT(0)
        }

        WM_DESTROY => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ACTIVATE => {
            if (wparam.0 & 0xFFFF) == WA_INACTIVE_LOWORD
                && let Some(cell) = unsafe { app_cell(hwnd) }
            {
                hide_quick_text_popup(cell);
            }
            LRESULT(0)
        }

        WM_ERASEBKGND => LRESULT(1),

        WM_PAINT => {
            if let Some(cell) = unsafe { app_cell(hwnd) } {
                let brushes = cell
                    .try_borrow()
                    .ok()
                    .map(|app| (app.popup_bg_brush, app.popup_border_brush));
                if let Some((bg, border)) = brushes {
                    unsafe {
                        let mut ps = PAINTSTRUCT::default();
                        let hdc = BeginPaint(hwnd, &mut ps);
                        let rc = RECT { left: 0, top: 0, right: POPUP_W, bottom: POPUP_H };
                        let _ = FillRect(hdc, &rc, bg);
                        let _ = FrameRect(hdc, &rc, border);
                        let _ = EndPaint(hwnd, &ps);
                    }
                    return LRESULT(0);
                }
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        WM_CTLCOLOREDIT => {
            if let Some(cell) = unsafe { app_cell(hwnd) }
                && let Ok(app) = cell.try_borrow()
            {
                let hdc = HDC(wparam.0 as *mut c_void);
                unsafe {
                    let _ = SetTextColor(hdc, COLORREF(0x00F9_F5F1)); // #F1F5F9
                    let _ = SetBkColor(hdc, COLORREF(0x0022_1610));   // #101622
                    let _ = SetBkMode(hdc, OPAQUE);
                }
                return LRESULT(app.popup_bg_brush.0 as isize);
            }
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }

        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn edit_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let orig_proc = unsafe { app_cell(hwnd) }
        .and_then(|c| c.try_borrow().ok().map(|app| app.orig_edit_proc))
        .unwrap_or(None);

    match msg {
        WM_KEYDOWN => {
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 {
                if let Some(cell) = unsafe { app_cell(hwnd) } {
                    let text = read_edit_text(hwnd);
                    let trimmed = text.trim().to_string();
                    if !trimmed.is_empty()
                        && let Ok(app) = cell.try_borrow()
                    {
                        app.push_action(HudAction::SubmitText(trimmed));
                    }
                    let empty = to_wide_null("");
                    unsafe {
                        let _ = SetWindowTextW(hwnd, PCWSTR::from_raw(empty.as_ptr()));
                    }
                    hide_quick_text_popup(cell);
                }
                return LRESULT(0);
            }
            if vk == VK_ESCAPE.0 {
                if let Some(cell) = unsafe { app_cell(hwnd) } {
                    hide_quick_text_popup(cell);
                }
                return LRESULT(0);
            }
            let was_empty = unsafe { GetWindowTextLengthW(hwnd) } == 0;
            let res = unsafe { CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam) };
            let is_empty = unsafe { GetWindowTextLengthW(hwnd) } == 0;
            if was_empty != is_empty {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
            }
            return res;
        }

        // Silence default single-line EDIT beep on Enter / Escape and refresh placeholder cleanly.
        WM_CHAR => {
            let ch = wparam.0 as u32;
            if ch == '\r' as u32 || ch == '\n' as u32 || ch == 27 {
                return LRESULT(0);
            }
            let was_empty = unsafe { GetWindowTextLengthW(hwnd) } == 0;
            let res = unsafe { CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam) };
            let is_empty = unsafe { GetWindowTextLengthW(hwnd) } == 0;
            if was_empty != is_empty {
                unsafe {
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
            }
            return res;
        }

        WM_PAINT => {
            let res = unsafe { CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam) };
            // Paint crisp muted placeholder whenever the box is empty (works even without ComCtl32 v6).
            if unsafe { GetWindowTextLengthW(hwnd) } == 0
                && let Some(cell) = unsafe { app_cell(hwnd) }
                && let Ok(app) = cell.try_borrow()
            {
                let font = app.popup_font;
                drop(app);
                unsafe {
                    let hdc = GetDC(Some(hwnd));
                    if !hdc.is_invalid() {
                        let old = SelectObject(hdc, HGDIOBJ(font.0));
                        let _ = SetBkMode(hdc, TRANSPARENT);
                        let _ = SetTextColor(hdc, COLORREF(0x00A2_8A78)); // muted slate #788AA2
                        let mut hint: Vec<u16> =
                            "Digite um comando e aperte Enter...".encode_utf16().collect();
                        let mut rc = RECT { left: 3, top: 0, right: POPUP_W - 32, bottom: POPUP_H - 20 };
                        let _ = DrawTextW(
                            hdc,
                            &mut hint,
                            &mut rc,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                        );
                        let _ = SelectObject(hdc, old);
                        let _ = ReleaseDC(Some(hwnd), hdc);
                    }
                }
            }
            return res;
        }

        _ => {}
    }

    unsafe { CallWindowProcW(orig_proc, hwnd, msg, wparam, lparam) }
}

fn read_edit_text(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len as usize) + 2];
        let copied = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..copied.max(0) as usize])
    }
}

unsafe extern "system" fn ink_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn translates_standard_english_status_labels_and_keeps_custom() {
        assert_eq!(translate_status_label(HudPhase::Idle, Some("Listening")), "Ouvindo");
        assert_eq!(translate_status_label(HudPhase::Idle, Some("  thinking  ")), "Pensando...");
        assert_eq!(translate_status_label(HudPhase::Idle, Some("Acting")), "Executando...");
        assert_eq!(translate_status_label(HudPhase::Idle, Some("Paused")), "Pausado");
        assert_eq!(translate_status_label(HudPhase::Idle, Some("Done")), "Pronto");
        assert_eq!(translate_status_label(HudPhase::Idle, Some("Error")), "Erro");
        assert_eq!(translate_status_label(HudPhase::Acting, None), "Executando...");
        assert_eq!(
            translate_status_label(HudPhase::Acting, Some("Abrindo Notepad")),
            "Abrindo Notepad"
        );
        let long = "Texto extremamente longo que precisa de reticências";
        let truncated = translate_status_label(HudPhase::Acting, Some(long));
        assert_eq!(truncated.chars().count(), 24);
        assert!(truncated.ends_with('…'));
    }

    #[test]
    fn mode_chip_labels_cover_drive_guide_private_and_dry_run() {
        assert_eq!(mode_chip_label(Mode::Drive), "Drive");
        assert_eq!(mode_chip_label(Mode::Background), "Privado");
        assert_eq!(mode_chip_label(Mode::Guide), "Guia");
        assert_eq!(mode_chip_label(Mode::DryRun), "Teste");
    }

    #[test]
    fn layout_hit_testing_and_click_through_boundaries() {
        let layout = HudLayout::compute("Ouvindo", "Drive", Some((320.0, 44.0)), Some(60.0), true);

        // Inside each button hits the exact button target.
        let (mx, my) = layout.mic_btn.center();
        assert_eq!(layout.hit_test(mx, my), HitTarget::MicButton);
        assert!(layout.is_interactive_point(mx, my));

        let (tx, ty) = layout.text_btn.center();
        assert_eq!(layout.hit_test(tx, ty), HitTarget::QuickTextButton);

        let (sx, sy) = layout.stop_btn.center();
        assert_eq!(layout.hit_test(sx, sy), HitTarget::StopButton);

        // Answer Card body and its three interactive buttons (`Digitar`, `Copiar`, `Fechar`).
        let card = layout.answer_card.expect("answer card rect");
        assert!(layout.is_interactive_point(card.x + 10.0, card.y + 10.0));
        assert_eq!(layout.hit_test(card.x + 10.0, card.y + 10.0), HitTarget::AnswerBody);

        let ins = layout.answer_insert.expect("answer insert rect");
        assert_eq!(layout.hit_test(ins.center().0, ins.center().1), HitTarget::AnswerInsert);
        assert!(HitTarget::AnswerInsert.is_clickable());

        let cp = layout.answer_copy.expect("answer copy rect");
        assert_eq!(layout.hit_test(cp.center().0, cp.center().1), HitTarget::AnswerCopy);
        assert!(HitTarget::AnswerCopy.is_clickable());

        let dis = layout.answer_dismiss.expect("answer dismiss rect");
        assert_eq!(layout.hit_test(dis.center().0, dis.center().1), HitTarget::AnswerDismiss);
        assert!(HitTarget::AnswerDismiss.is_clickable());

        let approve = layout.confirm_approve.expect("confirm approve rect");
        assert_eq!(layout.hit_test(approve.center().0, approve.center().1), HitTarget::ConfirmApprove);
        assert!(layout.is_interactive_point(approve.center().0, approve.center().1));

        let deny = layout.confirm_deny.expect("confirm deny rect");
        assert_eq!(layout.hit_test(deny.center().0, deny.center().1), HitTarget::ConfirmDeny);

        // Above the pill (orb area) and empty margins pass clicks through!
        assert_eq!(layout.hit_test(ORB_CX, ORB_CY), HitTarget::None);
        assert!(!layout.is_interactive_point(ORB_CX, ORB_CY));
        assert!(!layout.is_interactive_point(4.0, 4.0));
    }

    #[test]
    fn format_answer_text_unescapes_and_cleans_basic_markdown() {
        let (full, disp) = format_answer_text("## Resumo\\n- **Primeiro** `item`\\n* __Segundo__");
        assert_eq!(full, "Resumo\n• Primeiro item\n• Segundo");
        assert_eq!(disp, full);

        let long = "a".repeat(ANSWER_MAX_CHARS + 50);
        let (full_l, disp_l) = format_answer_text(&long);
        assert_eq!(full_l.chars().count(), ANSWER_MAX_CHARS + 50);
        assert_eq!(disp_l.chars().count(), ANSWER_MAX_CHARS);
        assert!(disp_l.ends_with('…'));
    }

    #[test]
    fn sdf_pill_and_orb_preserve_premultiplied_alpha_invariant() {
        let mut pixels = vec![0u32; (HUD_W as usize) * (HUD_H as usize)];
        let mut canvas = PixelCanvas::new(HUD_W as usize, HUD_H as usize, &mut pixels);
        let layout = HudLayout::compute("Ouvindo", "Drive", None, None, false);

        canvas.draw_skydive_orb(ORB_CX, ORB_CY, ORB_RADIUS, HudPhase::Listening, 0.72, 1.25, 0.0);
        canvas.draw_drop_shadow(layout.pill, PILL_RADIUS, 4.0, 11.0, 92.0);
        canvas.fill_rounded_rect_gradient(
            layout.pill,
            PILL_RADIUS,
            (22, 29, 42, 232),
            (13, 18, 27, 228),
        );
        canvas.stroke_rounded_rect(layout.pill, PILL_RADIUS, 1.0, 255, 255, 255, 44);
        let (mcx, mcy) = layout.mic_btn.center();
        canvas.fill_circle(mcx, mcy, 13.0, 14, 165, 242, 238);
        canvas.draw_mic_glyph(mcx, mcy, true);

        // Every single pixel MUST obey Windows UpdateLayeredWindow premultiplied invariant: r,g,b <= a.
        let mut non_zero = 0usize;
        for &px in &pixels {
            let a = (px >> 24) & 0xFF;
            let r = (px >> 16) & 0xFF;
            let g = (px >> 8) & 0xFF;
            let b = px & 0xFF;
            assert!(r <= a && g <= a && b <= a, "invalid premultiplied pixel: a={a} r={r} g={g} b={b}");
            if a > 0 {
                non_zero += 1;
            }
        }
        assert!(non_zero > 5000, "expected substantial rendered orb+pill area, got {non_zero}");
        // Far corners stay completely transparent.
        assert_eq!(pixels[0], 0);
        assert_eq!(pixels[pixels.len() - 1], 0);
    }

    #[test]
    fn mic_smoother_has_fast_attack_and_gentle_release() {
        let attacked = smooth_mic_level(0.0, 1.0, 0.05);
        let released = smooth_mic_level(1.0, 0.0, 0.05);
        // After 50ms, attack should climb much faster than release decays.
        assert!(attacked > 0.60, "expected fast attack, got {attacked}");
        assert!(released > 0.70, "expected gentle release, got {released}");
        assert!(smooth_mic_level(0.5, f32::NAN, 0.05).is_finite());
    }

    #[test]
    fn text_scratchpad_never_punches_alpha_holes_on_glass_pill() {
        let mut pixels = vec![0u32; (HUD_W as usize) * (HUD_H as usize)];
        let mut canvas = PixelCanvas::new(HUD_W as usize, HUD_H as usize, &mut pixels);
        let pill = RectF::new(100.0, 60.0, 300.0, 38.0);
        canvas.fill_rounded_rect(pill, 19.0, 14, 19, 28, 228);

        let mut text = TextScratchpad::new().expect("create text scratchpad");
        text.draw_text_aa(
            &mut canvas,
            FontRole::Status,
            "Ouvindo",
            RectF::new(130.0, 64.0, 140.0, 30.0),
            DT_LEFT | DT_VCENTER | DT_SINGLELINE,
            241,
            245,
            249,
            246,
        );

        let mut bright_text_pixels = 0usize;
        for y in 66..92 {
            for x in 130..240 {
                let px = canvas.pixels[y * HUD_W as usize + x];
                let a = (px >> 24) & 0xFF;
                let r = (px >> 16) & 0xFF;
                let g = (px >> 8) & 0xFF;
                let b = px & 0xFF;
                assert!(a >= 228, "GDI text must never lower glass pill alpha: got a={a}");
                assert!(r <= a && g <= a && b <= a, "broken premultiplied invariant");
                if r > 120 && g > 120 && b > 120 {
                    bright_text_pixels += 1;
                }
            }
        }
        assert!(bright_text_pixels > 20, "expected crisp rendered glyphs, got {bright_text_pixels}");
    }

    #[test]
    fn ink_primitives_render_arrow_circle_highlight_and_badge_cleanly() {
        let w = 400usize;
        let h = 300usize;
        let mut pixels = vec![0u32; w * h];
        let mut canvas = PixelCanvas::new(w, h, &mut pixels);
        let mut text = TextScratchpad::new().expect("create text scratchpad");

        canvas.draw_glow_ring(80.0, 80.0, 30.0, 3.6, 8.0, 56, 189, 248, 0.9);
        canvas.fill_rounded_rect(RectF::new(150.0, 40.0, 120.0, 44.0), 8.0, 250, 204, 21, 70);
        canvas.stroke_rounded_rect(RectF::new(150.0, 40.0, 120.0, 44.0), 8.0, 2.5, 250, 204, 21, 235);
        canvas.draw_line_aa(60.0, 220.0, 200.0, 180.0, 3.6, 6.0, 16, 185, 129, 240);
        canvas.draw_filled_triangle_aa((216.0, 175.0), (195.0, 171.0), (200.0, 189.0), 16, 185, 129, 248);
        draw_ink_badge(&mut canvas, &mut text, 140.0, 210.0, "Clique aqui", (56, 189, 248), 1.0);

        let mut drawn = 0usize;
        for &px in &pixels {
            let a = (px >> 24) & 0xFF;
            let r = (px >> 16) & 0xFF;
            let g = (px >> 8) & 0xFF;
            let b = px & 0xFF;
            assert!(r <= a && g <= a && b <= a);
            if a > 0 {
                drawn += 1;
            }
        }
        assert!(drawn > 2000, "expected visible ink primitives, got {drawn}");
    }

    #[test]
    fn win_hud_starts_handles_updates_confirm_timeout_and_shuts_down() {
        let hud = start(Mode::DryRun, false).expect("start Windows Skydive HUD");
        hud.update(HudUpdate::LiveActive(true));
        hud.update(HudUpdate::MicLevel(0.65));
        hud.update(HudUpdate::ModeChanged(Mode::Drive));
        hud.update(HudUpdate::Transcript {
            role: "user".into(),
            text: "Abre o bloco de notas".into(),
        });
        hud.update(HudUpdate::AnswerShow("Resposta escrita na tela:\n- **Item 1**".into()));
        hud.update(HudUpdate::InkAdd(InkDrawItem {
            kind: "circle".into(),
            x: 0.5,
            y: 0.5,
            x2: None,
            y2: None,
            w: None,
            h: None,
            radius: Some(0.05),
            text: Some("Aqui".into()),
            color: Some("cyan".into()),
            ttl_s: 2.0,
        }));
        hud.update(HudUpdate::ConfirmShow(ConfirmView {
            confirm_id: "cfm_timeout_test".into(),
            summary: "Confirmar envio".into(),
            countdown_s: 0.06,
        }));

        // Wait up to 600ms for fail-safe countdown expiry.
        let mut replies = Vec::new();
        let deadline = Instant::now() + Duration::from_millis(600);
        while Instant::now() < deadline {
            replies.extend(hud.drain_actions());
            if !replies.is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(
            replies,
            vec![HudAction::ConfirmReply {
                confirm_id: "cfm_timeout_test".into(),
                approved: false,
            }]
        );

        hud.update(HudUpdate::AnswerClear);
        hud.update(HudUpdate::InkClear);
        hud.update(HudUpdate::Shutdown);
        drop(hud);
    }

    #[test]
    fn ink_color_parser_handles_names_hex_and_fallback() {
        assert_eq!(parse_ink_color(None), (56, 189, 248));
        assert_eq!(parse_ink_color(Some("cyan")), (56, 189, 248));
        assert_eq!(parse_ink_color(Some("RED")), (239, 68, 68));
        assert_eq!(parse_ink_color(Some("green")), (16, 185, 129));
        assert_eq!(parse_ink_color(Some("amber")), (245, 158, 11));
        assert_eq!(parse_ink_color(Some("yellow")), (250, 204, 21));
        assert_eq!(parse_ink_color(Some("white")), (248, 250, 252));
        assert_eq!(parse_ink_color(Some("#10B981")), (16, 185, 129));
        assert_eq!(parse_ink_color(Some("#0F8")), (0, 255, 136));
        assert_eq!(parse_ink_color(Some("bogus")), (56, 189, 248));
    }

    #[test]
    fn ink_coordinates_normalize_unit_coords_and_clamp_pixel_coords() {
        let unit_item = InkDrawItem {
            kind: "Rect".into(),
            x: 0.5,
            y: 0.25,
            x2: None,
            y2: None,
            w: Some(0.25),
            h: Some(0.5),
            radius: None,
            text: Some("Botão".into()),
            color: Some("green".into()),
            ttl_s: 4.0,
        };
        let r = normalize_ink_item(&unit_item, 1920.0, 1080.0);
        assert_eq!(r.kind, "rect");
        assert!((r.x - 960.0).abs() < 0.01);
        assert!((r.y - 270.0).abs() < 0.01);
        assert!((r.w - 480.0).abs() < 0.01);
        assert!((r.h - 540.0).abs() < 0.01);
        assert_eq!(r.color, (16, 185, 129));

        let px_item = InkDrawItem {
            kind: "circle".into(),
            x: 2500.0,
            y: -40.0,
            x2: None,
            y2: None,
            w: None,
            h: None,
            radius: Some(42.0),
            text: None,
            color: None,
            ttl_s: 3.0,
        };
        let p = normalize_ink_item(&px_item, 1920.0, 1080.0);
        assert!((p.x - 1920.0).abs() < 0.01);
        assert!((p.y - 0.0).abs() < 0.01);
        assert!((p.radius - 42.0).abs() < 0.01);
    }

    #[test]
    fn ink_ttl_alpha_fades_in_holds_and_fades_out_smoothly() {
        assert!((ink_alpha(0.0, 4.0) - 0.0).abs() < 1e-4);
        assert!(ink_alpha(0.07, 4.0) > 0.4 && ink_alpha(0.07, 4.0) < 0.6);
        assert!((ink_alpha(1.5, 4.0) - 1.0).abs() < 1e-4);
        assert!((ink_alpha(3.6, 4.0) - 0.5).abs() < 1e-4);
        assert_eq!(ink_alpha(4.0, 4.0), 0.0);
        assert_eq!(ink_alpha(4.5, 4.0), 0.0);
        assert_eq!(ink_alpha(0.5, 0.0), 0.0);
    }
}
