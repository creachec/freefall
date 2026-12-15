//! Windows System Tray icon (`Shell_NotifyIconW`) with dynamic in-memory
//! Skydive orb icons and Portuguese context menu for the Freefall HUD.

use std::ffi::c_void;
use std::mem::size_of;

use freefall_client_core::protocol::Mode;
use windows::Win32::Foundation::{HWND, LPARAM, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateBitmap, CreateDIBSection, DIB_RGB_COLORS,
    DeleteObject, HGDIOBJ,
};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, DestroyIcon, DestroyMenu, GetCursorPos,
    HICON, ICONINFO, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, PostMessageW,
    SetForegroundWindow, TPM_BOTTOMALIGN, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WM_APP, WM_LBUTTONUP, WM_NULL, WM_RBUTTONUP,
};
use windows::core::PCWSTR;

use crate::hud_api::{HudAction, HudPhase};

/// Custom window message delivered to the HUD HWND for tray mouse events.
pub const WM_TRAYICON: u32 = WM_APP + 42;

const TRAY_ICON_UID: u32 = 0x4652_4545; // "FREE"

const CMD_TOGGLE_LIVE: u32 = 1001;
const CMD_QUICK_TEXT: u32 = 1002;
const CMD_STOP_NOW: u32 = 1003;
const CMD_MODE_DRIVE: u32 = 1004;
const CMD_MODE_GUIDE: u32 = 1005;
const CMD_MODE_DRYRUN: u32 = 1006;
const CMD_QUIT: u32 = 1007;

/// High-level event produced by interacting with the system tray icon or menu.
#[derive(Debug, Clone, PartialEq)]
pub enum TrayEvent {
    Action(HudAction),
    OpenTextInput,
}

/// Snapshot of tray state needed to display the context menu without holding
/// any mutable borrow of the HUD state across the modal `TrackPopupMenu` loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayMenuState {
    pub hwnd_raw: isize,
    pub mode: Mode,
    pub live_active: bool,
}

/// Native Win32 system tray controller attached to the HUD message window.
pub struct TrayIcon {
    hwnd: HWND,
    icon_live: HICON,
    icon_idle: HICON,
    mode: Mode,
    live_active: bool,
    phase: HudPhase,
    installed: bool,
}

impl TrayIcon {
    /// Register the Freefall Skydive orb in the Windows notification area.
    pub fn new(hwnd: HWND, initial_mode: Mode, live_active: bool) -> Result<Self, String> {
        let icon_live = create_orb_icon(true)?;
        let icon_idle = match create_orb_icon(false) {
            Ok(ic) => ic,
            Err(e) => {
                unsafe {
                    let _ = DestroyIcon(icon_live);
                }
                return Err(e);
            }
        };

        let mut tray = Self {
            hwnd,
            icon_live,
            icon_idle,
            mode: initial_mode,
            live_active,
            phase: if live_active { HudPhase::Listening } else { HudPhase::Idle },
            installed: false,
        };

        let tip = if live_active {
            format_tooltip(tray.phase, tray.mode, tray.live_active)
        } else {
            "Freefall Voz — Pronto".to_string()
        };
        let nid = tray.build_nid(&tip);
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) }.as_bool();
        if !ok {
            // Destroy icons before returning error.
            unsafe {
                let _ = DestroyIcon(tray.icon_live);
                let _ = DestroyIcon(tray.icon_idle);
            }
            tray.icon_live = HICON::default();
            tray.icon_idle = HICON::default();
            return Err("Shell_NotifyIconW(NIM_ADD) failed".into());
        }
        tray.installed = true;
        Ok(tray)
    }

    /// Snapshot state so the HUD window procedure can drop its mutable borrow
    /// before invoking the modal context menu.
    pub fn menu_state(&self) -> TrayMenuState {
        TrayMenuState {
            hwnd_raw: self.hwnd.0 as isize,
            mode: self.mode,
            live_active: self.live_active,
        }
    }

    /// Update icon appearance and tooltip when phase, mode, or mic state changes.
    pub fn sync_state(&mut self, phase: HudPhase, mode: Mode, live_active: bool) {
        if self.phase == phase && self.mode == mode && self.live_active == live_active {
            return;
        }
        self.phase = phase;
        self.mode = mode;
        self.live_active = live_active;
        if !self.installed {
            return;
        }
        let tip = format_tooltip(self.phase, self.mode, self.live_active);
        let nid = self.build_nid(&tip);
        unsafe {
            let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    fn build_nid(&self, tooltip: &str) -> NOTIFYICONDATAW {
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: self.hwnd,
            uID: TRAY_ICON_UID,
            uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
            uCallbackMessage: WM_TRAYICON,
            hIcon: if self.live_active { self.icon_live } else { self.icon_idle },
            ..Default::default()
        };
        write_wide_fixed(&mut nid.szTip, tooltip);
        nid
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        if self.installed {
            let nid = NOTIFYICONDATAW {
                cbSize: size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: TRAY_ICON_UID,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
            self.installed = false;
        }
        if !self.icon_live.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.icon_live);
            }
            self.icon_live = HICON::default();
        }
        if !self.icon_idle.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.icon_idle);
            }
            self.icon_idle = HICON::default();
        }
    }
}

/// Interpret a `WM_TRAYICON` callback message. Left click toggles live voice
/// immediately; right click opens the modal Portuguese context menu.
///
/// Must be called WITHOUT holding a mutable borrow of the HUD state because
/// `TrackPopupMenu` pumps nested Win32 messages while open.
pub fn handle_tray_message(state: TrayMenuState, lparam: LPARAM) -> Option<TrayEvent> {
    let mouse_msg = (lparam.0 as u32) & 0xFFFF;
    match mouse_msg {
        WM_LBUTTONUP => Some(TrayEvent::Action(HudAction::ToggleLive)),
        WM_RBUTTONUP => show_context_menu(state),
        _ => None,
    }
}

/// Show the Portuguese right-click tray popup menu at the cursor position.
pub fn show_context_menu(state: TrayMenuState) -> Option<TrayEvent> {
    let hwnd = HWND(state.hwnd_raw as *mut c_void);
    unsafe {
        let menu = CreatePopupMenu().ok()?;

        let mic_label = if state.live_active {
            "Pausar microfone (Ctrl+Shift+Space)"
        } else {
            "Ligar microfone (Ctrl+Shift+Space)"
        };
        append_item(menu, CMD_TOGGLE_LIVE, mic_label, false);
        append_item(menu, CMD_QUICK_TEXT, "Digitar comando (Ctrl+Alt+Space)", false);
        append_item(menu, CMD_STOP_NOW, "Parar agora (Esc×2)", false);

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        append_item(menu, CMD_MODE_DRIVE, "Modo Drive (controle real)", state.mode == Mode::Drive);
        append_item(
            menu,
            CMD_MODE_GUIDE,
            "Modo Guia (só setas/Ink)",
            state.mode == Mode::Guide,
        );
        append_item(
            menu,
            CMD_MODE_DRYRUN,
            "Modo Dry-Run (teste seguro)",
            state.mode == Mode::DryRun,
        );

        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());

        append_item(menu, CMD_QUIT, "Sair do Freefall", false);

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        let _ = SetForegroundWindow(hwnd);

        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            pt.x,
            pt.y,
            Some(0),
            hwnd,
            None,
        );
        // Required per MSDN so subsequent right-clicks open the menu reliably.
        let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);

        command_to_event(chosen.0 as u32)
    }
}

unsafe fn append_item(
    menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
    cmd_id: u32,
    label: &str,
    checked: bool,
) {
    let wide = to_wide_null(label);
    let flags = MF_STRING | if checked { MF_CHECKED } else { MF_UNCHECKED };
    unsafe {
        let _ = AppendMenuW(menu, flags, cmd_id as usize, PCWSTR::from_raw(wide.as_ptr()));
    }
}

/// Pure command-ID mapping for the tray popup menu.
pub fn command_to_event(cmd_id: u32) -> Option<TrayEvent> {
    match cmd_id {
        CMD_TOGGLE_LIVE => Some(TrayEvent::Action(HudAction::ToggleLive)),
        CMD_QUICK_TEXT => Some(TrayEvent::OpenTextInput),
        CMD_STOP_NOW => Some(TrayEvent::Action(HudAction::StopNow)),
        CMD_MODE_DRIVE => Some(TrayEvent::Action(HudAction::SwitchMode(Mode::Drive))),
        CMD_MODE_GUIDE => Some(TrayEvent::Action(HudAction::SwitchMode(Mode::Guide))),
        CMD_MODE_DRYRUN => Some(TrayEvent::Action(HudAction::SwitchMode(Mode::DryRun))),
        CMD_QUIT => Some(TrayEvent::Action(HudAction::Quit)),
        _ => None,
    }
}

/// Build the Portuguese tray tooltip text (fits cleanly within Win32's 128-wchar limit).
pub fn format_tooltip(phase: HudPhase, mode: Mode, live_active: bool) -> String {
    let mode_tag = match mode {
        Mode::Drive => "Drive",
        Mode::Background => "Privado",
        Mode::Guide => "Guia",
        Mode::DryRun => "Dry-Run",
    };
    let status = match phase {
        HudPhase::Listening => "Ouvindo",
        HudPhase::Thinking => "Pensando...",
        HudPhase::Acting => "Executando...",
        HudPhase::Paused => "Pausado",
        HudPhase::Error => "Erro",
        HudPhase::Done => "Pronto",
        HudPhase::Idle => {
            if live_active {
                "Ouvindo"
            } else {
                "Pronto"
            }
        }
    };
    if phase == HudPhase::Idle && !live_active && mode == Mode::DryRun {
        "Freefall Voz — Pronto".to_string()
    } else {
        format!("Freefall Voz — {status} ({mode_tag})")
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn write_wide_fixed(dst: &mut [u16], text: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let max_units = dst.len() - 1;
    for (slot, unit) in dst.iter_mut().take(max_units).zip(text.encode_utf16()) {
        *slot = unit;
    }
}

/// Render a crisp 32×32 ARGB orb pixel buffer (straight alpha BGRA packed as `0xAARRGGBB`).
pub(crate) fn render_orb_icon_pixels(live_active: bool) -> Vec<u32> {
    const SIZE: usize = 32;
    let mut pixels = vec![0u32; SIZE * SIZE];
    let cx = 16.0f32;
    let cy = 16.0f32;
    let radius = 11.5f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let dx = px - cx;
            let dy = py - cy;
            let dist = dx.hypot(dy);

            // Soft outer glow + anti-aliased sphere edge.
            let body_cov = (radius + 0.6 - dist).clamp(0.0, 1.0);
            let glow = if live_active {
                let g = (1.0 - ((dist - radius).max(0.0) / 4.5)).clamp(0.0, 1.0);
                g * g * 0.55
            } else {
                let g = (1.0 - ((dist - radius).max(0.0) / 3.0)).clamp(0.0, 1.0);
                g * g * 0.22
            };

            let alpha_f = body_cov.max(glow);
            if alpha_f <= 0.002 {
                continue;
            }

            // Highlight center offset top-left for glossy 3D orb depth.
            let hx = (px - (cx - 3.6)) / radius;
            let hy = (py - (cy - 4.0)) / radius;
            let hdist = hx.hypot(hy).clamp(0.0, 1.4) / 1.4;

            let (mut r, mut g, mut b) = if live_active {
                // Luminous cyan-sky-blue orb
                let r = lerp(165.0, 10.0, hdist);
                let g = lerp(243.0, 118.0, hdist);
                let b = lerp(255.0, 218.0, hdist);
                (r, g, b)
            } else {
                // Calm slate-blue orb
                let r = lerp(148.0, 34.0, hdist);
                let g = lerp(175.0, 48.0, hdist);
                let b = lerp(208.0, 74.0, hdist);
                (r, g, b)
            };

            // Crisp rim highlight inside the orb edge.
            let rim = (1.0 - (dist - (radius - 0.8)).abs() / 1.1).clamp(0.0, 1.0) * body_cov;
            if live_active {
                r = (r + rim * 70.0).min(255.0);
                g = (g + rim * 60.0).min(255.0);
                b = (b + rim * 45.0).min(255.0);
            } else {
                r = (r + rim * 48.0).min(255.0);
                g = (g + rim * 68.0).min(255.0);
                b = (b + rim * 92.0).min(255.0);
            }

            // Minimal centered upward chevron glyph inside the orb.
            let seg1 = sd_segment(px, py, cx - 3.8, cy + 1.6, cx, cy - 2.6);
            let seg2 = sd_segment(px, py, cx, cy - 2.6, cx + 3.8, cy + 1.6);
            let glyph_cov = (1.15 - seg1.min(seg2)).clamp(0.0, 1.0) * body_cov;
            if glyph_cov > 0.0 {
                let mix = glyph_cov * if live_active { 0.95 } else { 0.78 };
                r = lerp(r, 255.0, mix);
                g = lerp(g, 255.0, mix);
                b = lerp(b, 255.0, mix);
            }

            // Pure outer glow uses accent tint.
            if body_cov < 1.0 && glow > body_cov {
                let (gr, gg, gb) = if live_active {
                    (56.0, 189.0, 248.0)
                } else {
                    (100.0, 136.0, 178.0)
                };
                let t = (body_cov / alpha_f).clamp(0.0, 1.0);
                r = lerp(gr, r, t);
                g = lerp(gg, g, t);
                b = lerp(gb, b, t);
            }

            let a = (alpha_f * 255.0).round().clamp(0.0, 255.0) as u32;
            let ru = r.round().clamp(0.0, 255.0) as u32;
            let gu = g.round().clamp(0.0, 255.0) as u32;
            let bu = b.round().clamp(0.0, 255.0) as u32;
            pixels[y * SIZE + x] = (a << 24) | (ru << 16) | (gu << 8) | bu;
        }
    }
    pixels
}

fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t.clamp(0.0, 1.0)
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

/// Construct a 32×32 ARGB Win32 `HICON` purely in memory via `CreateDIBSection`
/// and `CreateIconIndirect` (zero external `.ico` files required).
fn create_orb_icon(live_active: bool) -> Result<HICON, String> {
    const SIZE: i32 = 32;
    let pixels = render_orb_icon_pixels(live_active);

    let bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: SIZE,
            biHeight: -SIZE, // top-down
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };

    unsafe {
        let mut bits: *mut c_void = std::ptr::null_mut();
        let color_bmp = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
            .map_err(|e| format!("CreateDIBSection for tray icon failed: {}", e.message()))?;
        if bits.is_null() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return Err("CreateDIBSection returned null pixel buffer".into());
        }
        std::ptr::copy_nonoverlapping(pixels.as_ptr(), bits as *mut u32, pixels.len());

        // 1-bpp zeroed mask bitmap so the 32-bit alpha channel governs transparency.
        let mask_bytes = [0u8; 32 * 4];
        let mask_bmp = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr() as *const c_void));
        if mask_bmp.is_invalid() {
            let _ = DeleteObject(HGDIOBJ(color_bmp.0));
            return Err("CreateBitmap for tray icon mask failed".into());
        }

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: mask_bmp,
            hbmColor: color_bmp,
        };
        let icon = CreateIconIndirect(&info)
            .map_err(|e| format!("CreateIconIndirect failed: {}", e.message()));

        // CreateIconIndirect clones the bitmaps, so release our temporary GDI handles now.
        let _ = DeleteObject(HGDIOBJ(mask_bmp.0));
        let _ = DeleteObject(HGDIOBJ(color_bmp.0));
        icon
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tooltip_reflects_portuguese_state_and_mode() {
        assert_eq!(
            format_tooltip(HudPhase::Idle, Mode::DryRun, false),
            "Freefall Voz — Pronto"
        );
        assert_eq!(
            format_tooltip(HudPhase::Idle, Mode::Drive, false),
            "Freefall Voz — Pronto (Drive)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Listening, Mode::Drive, true),
            "Freefall Voz — Ouvindo (Drive)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Thinking, Mode::Guide, true),
            "Freefall Voz — Pensando... (Guia)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Idle, Mode::Background, false),
            "Freefall Voz — Pronto (Privado)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Acting, Mode::Drive, true),
            "Freefall Voz — Executando... (Drive)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Paused, Mode::DryRun, false),
            "Freefall Voz — Pausado (Dry-Run)"
        );
        assert_eq!(
            format_tooltip(HudPhase::Error, Mode::Drive, false),
            "Freefall Voz — Erro (Drive)"
        );
    }

    #[test]
    fn tooltip_fits_win32_fixed_buffer_with_null_terminator() {
        let mut buf = [0u16; 16];
        write_wide_fixed(&mut buf, "Freefall Voz — Executando... (Dry-Run)");
        assert_eq!(buf[15], 0);
        let decoded = String::from_utf16_lossy(&buf[..15]);
        assert_eq!(decoded, "Freefall Voz — ");
    }

    #[test]
    fn menu_commands_map_to_expected_events() {
        assert_eq!(command_to_event(CMD_TOGGLE_LIVE), Some(TrayEvent::Action(HudAction::ToggleLive)));
        assert_eq!(command_to_event(CMD_QUICK_TEXT), Some(TrayEvent::OpenTextInput));
        assert_eq!(command_to_event(CMD_STOP_NOW), Some(TrayEvent::Action(HudAction::StopNow)));
        assert_eq!(
            command_to_event(CMD_MODE_DRIVE),
            Some(TrayEvent::Action(HudAction::SwitchMode(Mode::Drive)))
        );
        assert_eq!(
            command_to_event(CMD_MODE_GUIDE),
            Some(TrayEvent::Action(HudAction::SwitchMode(Mode::Guide)))
        );
        assert_eq!(
            command_to_event(CMD_MODE_DRYRUN),
            Some(TrayEvent::Action(HudAction::SwitchMode(Mode::DryRun)))
        );
        assert_eq!(command_to_event(CMD_QUIT), Some(TrayEvent::Action(HudAction::Quit)));
        assert_eq!(command_to_event(0), None);
        assert_eq!(command_to_event(9999), None);
    }

    #[test]
    fn orb_icon_renders_distinct_live_and_idle_argb_buffers_and_creates_hicon() {
        let live = render_orb_icon_pixels(true);
        let idle = render_orb_icon_pixels(false);
        assert_eq!(live.len(), 32 * 32);
        assert_eq!(idle.len(), 32 * 32);
        // Corners are transparent, center is opaque.
        assert_eq!(live[0] >> 24, 0);
        assert_eq!(idle[0] >> 24, 0);
        assert_eq!(live[16 * 32 + 16] >> 24, 255);
        assert_eq!(idle[16 * 32 + 16] >> 24, 255);
        // Live orb is distinctly brighter/bluer than idle slate orb.
        assert_ne!(live[12 * 32 + 12], idle[12 * 32 + 12]);

        // Verify real Win32 HICON construction & cleanup.
        let h_live = create_orb_icon(true).expect("create live HICON");
        let h_idle = create_orb_icon(false).expect("create idle HICON");
        assert!(!h_live.is_invalid());
        assert!(!h_idle.is_invalid());
        unsafe {
            let _ = DestroyIcon(h_live);
            let _ = DestroyIcon(h_idle);
        }
    }
}
