//! Native Windows input backend: `SendInput` for Drive mode (pointer, wheel,
//! keys, UTF-16 Unicode) and `ShellExecuteW` for safe `open "Target"`.
//!
//! Safety guarantees:
//! - Background mode NEVER posts system input through `SendInput`; UI Automation
//!   (`uia_win`) handles Background mode without moving the user's cursor.
//! - Every injected event carries `EVENT_TAG` (`0x05C7_D1FE`) in `dwExtraInfo`
//!   so `hook_win` ignores our own input and catches real user takeover at once.
//! - Refuses to start a Drive burst while the user is physically holding any
//!   modifier key (Shift, Ctrl, Alt, Win) not held by the agent itself.
//! - Tracks every held key and mouse button and releases all of them on
//!   `release_all()` (Esc twice / user takeover) and on `Drop`.

use std::path::PathBuf;
use std::thread;
use std::time::Duration;

use freefall_client_core::backend::Input;
use freefall_client_core::lines::Button;
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;
use freefall_client_core::safety::EVENT_TAG;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
    KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, MAPVK_VK_TO_VSC,
    MOUSE_EVENT_FLAGS, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEUP, MOUSEEVENTF_RIGHTUP, MOUSEINPUT,
    MapVirtualKeyW, SendInput, VIRTUAL_KEY, VkKeyScanExW,
};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowThreadProcessId, SM_CXVIRTUALSCREEN,
    SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWNORMAL, SW_SHOWNOACTIVATE,
};
use windows::core::PCWSTR;

use crate::keys::{self, Record, VirtualScreen, Vk};
use crate::open::{self, OpenKind};

#[derive(Default)]
pub struct WinInput {
    held_keys: Vec<(String, u16, u32)>,
    held_buttons: Vec<Button>,
}

impl WinInput {
    pub fn new() -> Self {
        Self::default()
    }

    fn virtual_screen() -> VirtualScreen {
        unsafe {
            [
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            ]
        }
    }

    /// Check that the user is not physically holding a modifier key that the
    /// agent itself did not press.
    fn check_user_modifiers(&self) -> Result<(), String> {
        for vk in keys::MODIFIER_VKS {
            let down = unsafe { GetAsyncKeyState(i32::from(vk)) < 0 };
            if down && !self.agent_holds_modifier(vk) {
                return Err("user is holding a modifier key; Drive input paused".into());
            }
        }
        Ok(())
    }

    fn agent_holds_modifier(&self, generic_vk: u16) -> bool {
        self.held_keys.iter().any(|(_, vk, _)| match generic_vk {
            0x10 => matches!(*vk, 0x10 | 0xA0 | 0xA1),
            0x11 => matches!(*vk, 0x11 | 0xA2 | 0xA3),
            0x12 => matches!(*vk, 0x12 | 0xA4 | 0xA5),
            other => *vk == other,
        })
    }

    /// Resolve a punctuation key using the foreground window's keyboard layout.
    fn resolve_layout_vk(ch: char) -> Result<u16, String> {
        let mut buf = [0u16; 2];
        let units = ch.encode_utf16(&mut buf);
        if units.len() != 1 {
            return Err(format!("unsupported Windows layout key: {ch:?}"));
        }
        let hwnd = unsafe { GetForegroundWindow() };
        let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
        let hkl = unsafe { GetKeyboardLayout(tid) };
        let res = unsafe { VkKeyScanExW(units[0], hkl) };
        if res == -1 {
            return Err(format!("key {ch:?} is not on the active Windows keyboard layout"));
        }
        let shift_state = (res >> 8) & 0xFF;
        if shift_state != 0 {
            return Err(format!("key {ch:?} requires extra modifiers on the active layout"));
        }
        Ok((res & 0xFF) as u16)
    }

    /// Translate planned events into Win32 records, resolving layout keys on Windows.
    fn build_records(events: &[PlannedEvent], screen: VirtualScreen) -> Result<Vec<Record>, String> {
        // Fast path: if all keys are directly mapped, reuse keys::records directly.
        let needs_layout = events.iter().any(|e| match e {
            PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                matches!(keys::virtual_key(key), Ok(Vk::NeedsLayout(_)))
            }
            _ => false,
        });
        if !needs_layout {
            return keys::records(events, screen);
        }
        let mut out = Vec::new();
        for e in events {
            match e {
                PlannedEvent::KeyDown { key } | PlannedEvent::KeyUp { key } => {
                    let vk = match keys::virtual_key(key)? {
                        Vk::Code(code) => code,
                        Vk::NeedsLayout(ch) => Self::resolve_layout_vk(ch)?,
                    };
                    let mut flags = if keys::is_extended(key) { keys::KEYEVENTF_EXTENDEDKEY } else { 0 };
                    if matches!(e, PlannedEvent::KeyUp { .. }) {
                        flags |= keys::KEYEVENTF_KEYUP;
                    }
                    out.push(Record::Key { vk, scan: 0, flags });
                }
                other => out.extend(keys::records(std::slice::from_ref(other), screen)?),
            }
        }
        Ok(out)
    }

    fn to_win_input(rec: &Record) -> Option<INPUT> {
        match *rec {
            Record::Mouse { dx, dy, data, flags } => Some(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx,
                        dy,
                        mouseData: data as u32,
                        dwFlags: MOUSE_EVENT_FLAGS(flags),
                        time: 0,
                        dwExtraInfo: EVENT_TAG as usize,
                    },
                },
            }),
            Record::Key { vk, scan, flags } => {
                let hw_scan = if vk != 0 && scan == 0 {
                    (unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } & 0xFF) as u16
                } else {
                    scan
                };
                Some(INPUT {
                    r#type: INPUT_KEYBOARD,
                    Anonymous: INPUT_0 {
                        ki: KEYBDINPUT {
                            wVk: VIRTUAL_KEY(vk),
                            wScan: hw_scan,
                            dwFlags: KEYBD_EVENT_FLAGS(flags),
                            time: 0,
                            dwExtraInfo: EVENT_TAG as usize,
                        },
                    },
                })
            }
            Record::Sleep { .. } => None,
        }
    }

    fn dispatch(batch: &[INPUT]) -> Result<(), String> {
        if batch.is_empty() {
            return Ok(());
        }
        let sent = unsafe { SendInput(batch, size_of::<INPUT>() as i32) };
        if sent as usize != batch.len() {
            return Err(format!(
                "SendInput failed ({sent}/{} events); target window may be elevated (UIPI)",
                batch.len()
            ));
        }
        Ok(())
    }

    fn track_held(&mut self, events: &[PlannedEvent]) {
        for e in events {
            match e {
                PlannedEvent::KeyDown { key } => {
                    let vk = match keys::virtual_key(key) {
                        Ok(Vk::Code(c)) => c,
                        Ok(Vk::NeedsLayout(ch)) => match Self::resolve_layout_vk(ch) {
                            Ok(c) => c,
                            Err(_) => continue,
                        },
                        Err(_) => continue,
                    };
                    let ext = if keys::is_extended(key) { KEYEVENTF_EXTENDEDKEY.0 } else { 0 };
                    if !self.held_keys.iter().any(|(_, k, _)| *k == vk) {
                        self.held_keys.push((key.clone(), vk, ext));
                    }
                }
                PlannedEvent::KeyUp { key } => {
                    let k_low = key.to_ascii_lowercase();
                    self.held_keys.retain(|(name, _, _)| name.to_ascii_lowercase() != k_low);
                }
                PlannedEvent::MouseDown { button } => {
                    if !self.held_buttons.contains(button) {
                        self.held_buttons.push(*button);
                    }
                }
                PlannedEvent::MouseUp { button } => {
                    self.held_buttons.retain(|b| b != button);
                }
                _ => {}
            }
        }
    }
}

impl Input for WinInput {
    fn name(&self) -> &'static str {
        "sendinput"
    }

    fn post(&mut self, events: &[PlannedEvent], mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        if mode != Mode::Drive {
            return Err(
                "no_ax_action: background mode acts through UI Automation without moving the pointer; \
                 use --mode drive --allow-drive for pointer and keyboard input"
                    .into(),
            );
        }
        self.check_user_modifiers()?;
        let screen = Self::virtual_screen();
        let records = Self::build_records(events, screen)?;
        let mut batch: Vec<INPUT> = Vec::with_capacity(records.len());
        let mut had_unicode = false;
        for rec in &records {
            match *rec {
                Record::Sleep { ms } => {
                    Self::dispatch(&batch)?;
                    batch.clear();
                    thread::sleep(Duration::from_millis(ms));
                }
                ref other => {
                    if matches!(other, Record::Key { vk: 0, .. }) {
                        had_unicode = true;
                    }
                    if let Some(inp) = Self::to_win_input(other) {
                        batch.push(inp);
                    }
                }
            }
        }
        Self::dispatch(&batch)?;
        self.track_held(events);
        if had_unicode {
            // Brief settle for target window message pump after UTF-16 bursts.
            thread::sleep(Duration::from_millis(4));
        }
        Ok("sendinput")
    }

    fn held(&self) -> Vec<String> {
        self.held_keys
            .iter()
            .map(|(name, _, _)| name.clone())
            .chain(self.held_buttons.iter().map(|b| match b {
                Button::Left => "mouse_left".into(),
                Button::Right => "mouse_right".into(),
                Button::Middle => "mouse_middle".into(),
            }))
            .collect()
    }

    fn release_all(&mut self) -> Result<Vec<String>, String> {
        let mut released = Vec::new();
        let mut batch = Vec::new();
        for btn in self.held_buttons.drain(..).rev() {
            let (name, flag) = match btn {
                Button::Left => ("mouse_left", MOUSEEVENTF_LEFTUP),
                Button::Right => ("mouse_right", MOUSEEVENTF_RIGHTUP),
                Button::Middle => ("mouse_middle", MOUSEEVENTF_MIDDLEUP),
            };
            released.push(name.into());
            batch.push(INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: 0,
                        dy: 0,
                        mouseData: 0,
                        dwFlags: flag,
                        time: 0,
                        dwExtraInfo: EVENT_TAG as usize,
                    },
                },
            });
        }
        for (name, vk, ext) in self.held_keys.drain(..).rev() {
            let hw_scan = (unsafe { MapVirtualKeyW(u32::from(vk), MAPVK_VK_TO_VSC) } & 0xFF) as u16;
            released.push(name);
            batch.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        wScan: hw_scan,
                        dwFlags: KEYBD_EVENT_FLAGS(ext | KEYEVENTF_KEYUP.0),
                        time: 0,
                        dwExtraInfo: EVENT_TAG as usize,
                    },
                },
            });
        }
        if !batch.is_empty() {
            let _ = Self::dispatch(&batch);
        }
        Ok(released)
    }

    fn open(&mut self, target: &str, mode: Mode) -> Result<&'static str, String> {
        let home = std::env::var_os("USERPROFILE").map(PathBuf::from);
        let kind = open::resolve(target, home.as_deref())?;
        let target_str = match &kind {
            OpenKind::Url(u) => u.clone(),
            OpenKind::Folder(p) => {
                if !p.exists() {
                    return Err(format!("open: folder does not exist: {}", p.display()));
                }
                p.to_string_lossy().into_owned()
            }
            OpenKind::App(exe) => exe.clone(),
        };
        let verb: Vec<u16> = "open\0".encode_utf16().collect();
        let file: Vec<u16> = target_str.encode_utf16().chain(std::iter::once(0)).collect();
        let show = if mode == Mode::Background { SW_SHOWNOACTIVATE } else { SW_SHOWNORMAL };
        let res = unsafe {
            ShellExecuteW(
                None,
                PCWSTR(verb.as_ptr()),
                PCWSTR(file.as_ptr()),
                PCWSTR::null(),
                PCWSTR::null(),
                show,
            )
        };
        // Per Win32 docs, ShellExecuteW returns > 32 on success.
        if (res.0 as isize) <= 32 {
            return Err(format!("open: Windows could not launch {target:?} (code {})", res.0 as isize));
        }
        Ok(match kind {
            OpenKind::Url(_) => "shell-url",
            OpenKind::Folder(_) => "shell-folder",
            OpenKind::App(_) => "shell-open",
        })
    }
}

impl Drop for WinInput {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win_input_name_and_background_refusal() {
        let mut input = WinInput::new();
        assert_eq!(input.name(), "sendinput");
        let err = input
            .post(&[PlannedEvent::MouseMove { x: 10.0, y: 10.0 }], Mode::Background, None)
            .unwrap_err();
        assert!(err.contains("UI Automation") && err.contains("--allow-drive"), "{err}");
        assert!(input.release_all().unwrap().is_empty());
    }

    #[test]
    fn win_input_open_refuses_unsafe_targets_before_shell_execute() {
        let mut input = WinInput::new();
        assert!(input.open("javascript:alert(1)", Mode::Drive).is_err());
        assert!(input.open("file:///C:/Windows/win.ini", Mode::Drive).is_err());
        assert!(input.open("notepad & calc", Mode::Drive).is_err());
    }
}
