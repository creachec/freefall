//! Global Windows low-level input monitor (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`).
//!
//! Listen-only: both hooks immediately call `CallNextHookEx` and never block or
//! alter events. Events tagged with `EVENT_TAG` (`0x05C7_D1FE`) are preserved
//! with their tag so `InputArbiter` ignores agent input and reacts instantly to
//! real user Escape-twice or mouse/keyboard takeover.

use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use freefall_client_core::safety::{EVENT_TAG, UserEvent, UserEventKind};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, VK_CONTROL, VK_ESCAPE, VK_LCONTROL, VK_MENU, VK_RCONTROL, VK_SHIFT, VK_SPACE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_KEYUP, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
    WM_MOUSEWHEEL, WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_SYSKEYUP, WM_XBUTTONDOWN,
};

const MAX_BUFFERED_EVENTS: usize = 512;

/// Global voice and quick-control hotkeys observed by the low-level keyboard hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    PttDown,
    PttUp,
    ToggleLive,
    ToggleTextInput,
    SingleEscape,
}

#[derive(Clone, Copy)]
struct RawEvent {
    kind: UserEventKind,
    tag: i64,
    at: Instant,
}

#[derive(Default)]
struct HotkeyTracker {
    ptt_held: bool,
    space_down: bool,
    esc_down: bool,
}

impl HotkeyTracker {
    fn on_key(&mut self, is_down: bool, vk: u32, ctrl: bool, shift: bool, alt: bool) -> Option<HotkeyEvent> {
        let vk_space = u32::from(VK_SPACE.0);
        let vk_escape = u32::from(VK_ESCAPE.0);
        let vk_ctrl = u32::from(VK_CONTROL.0);
        let vk_lctrl = u32::from(VK_LCONTROL.0);
        let vk_rctrl = u32::from(VK_RCONTROL.0);

        if is_down {
            if vk == vk_space {
                let was_down = self.space_down;
                self.space_down = true;
                if was_down {
                    return None;
                }
                if ctrl && shift && !alt {
                    return Some(HotkeyEvent::ToggleLive);
                }
                if ctrl && alt && !shift {
                    return Some(HotkeyEvent::ToggleTextInput);
                }
                if ctrl && !shift && !alt && !self.ptt_held {
                    self.ptt_held = true;
                    return Some(HotkeyEvent::PttDown);
                }
                return None;
            }
            if vk == vk_escape {
                let was_down = self.esc_down;
                self.esc_down = true;
                if !was_down {
                    return Some(HotkeyEvent::SingleEscape);
                }
            }
            return None;
        }

        if vk == vk_space {
            self.space_down = false;
        } else if vk == vk_escape {
            self.esc_down = false;
        }
        if self.ptt_held && (vk == vk_space || vk == vk_ctrl || vk == vk_lctrl || vk == vk_rctrl) {
            self.ptt_held = false;
            return Some(HotkeyEvent::PttUp);
        }
        None
    }
}

#[derive(Default)]
struct HookBuffers {
    events: Vec<RawEvent>,
    hotkeys: Vec<HotkeyEvent>,
    tracker: HotkeyTracker,
}

type EventQueue = Arc<Mutex<HookBuffers>>;

static HOOK_QUEUE: OnceLock<Mutex<Option<EventQueue>>> = OnceLock::new();

fn queue_slot() -> &'static Mutex<Option<EventQueue>> {
    HOOK_QUEUE.get_or_init(|| Mutex::new(None))
}

fn push_event(kind: UserEventKind, tag: usize) {
    let Ok(guard) = queue_slot().try_lock() else { return };
    let Some(q) = guard.as_ref() else { return };
    if let Ok(mut buf) = q.try_lock() {
        if buf.events.len() >= MAX_BUFFERED_EVENTS {
            buf.events.remove(0);
        }
        buf.events.push(RawEvent { kind, tag: tag as i64, at: Instant::now() });
    }
}

fn push_hotkey_key(is_down: bool, vk: u32, ctrl: bool, shift: bool, alt: bool) {
    let Ok(guard) = queue_slot().try_lock() else { return };
    let Some(q) = guard.as_ref() else { return };
    if let Ok(mut buf) = q.try_lock()
        && let Some(ev) = buf.tracker.on_key(is_down, vk, ctrl, shift, alt)
    {
        if buf.hotkeys.len() >= MAX_BUFFERED_EVENTS {
            buf.hotkeys.remove(0);
        }
        buf.hotkeys.push(ev);
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg = wparam.0 as u32;
        if matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN) {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            let escape = info.vkCode == u32::from(VK_ESCAPE.0);
            push_event(UserEventKind::KeyDown { escape }, info.dwExtraInfo);
            if info.dwExtraInfo as i64 != EVENT_TAG {
                if info.vkCode == u32::from(VK_SPACE.0) {
                    let ctrl = unsafe { GetAsyncKeyState(i32::from(VK_CONTROL.0)) < 0 };
                    let shift = unsafe { GetAsyncKeyState(i32::from(VK_SHIFT.0)) < 0 };
                    let alt = unsafe { GetAsyncKeyState(i32::from(VK_MENU.0)) < 0 };
                    push_hotkey_key(true, info.vkCode, ctrl, shift, alt);
                } else if escape {
                    push_hotkey_key(true, info.vkCode, false, false, false);
                }
            }
        } else if matches!(msg, WM_KEYUP | WM_SYSKEYUP) {
            let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
            if info.dwExtraInfo as i64 != EVENT_TAG {
                push_hotkey_key(false, info.vkCode, false, false, false);
            }
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

unsafe extern "system" fn mouse_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let kind = match wparam.0 as u32 {
            WM_MOUSEMOVE => Some(UserEventKind::MouseMove),
            WM_LBUTTONDOWN | WM_RBUTTONDOWN | WM_MBUTTONDOWN | WM_XBUTTONDOWN => {
                Some(UserEventKind::MouseDown)
            }
            WM_MOUSEWHEEL | WM_MOUSEHWHEEL => Some(UserEventKind::Scroll),
            _ => None,
        };
        if let Some(kind) = kind {
            let info = unsafe { &*(lparam.0 as *const MSLLHOOKSTRUCT) };
            push_event(kind, info.dwExtraInfo);
        }
    }
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

pub struct WinInputMonitor {
    buffers: EventQueue,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl WinInputMonitor {
    pub fn start() -> Result<Self, String> {
        let buffers = Arc::new(Mutex::new(HookBuffers::default()));
        {
            let mut slot = queue_slot().lock().unwrap_or_else(PoisonError::into_inner);
            *slot = Some(buffers.clone());
        }
        let (tx, rx) = mpsc::channel::<Result<u32, String>>();
        let handle = thread::Builder::new()
            .name("freefall-win-hooks".into())
            .spawn(move || {
                unsafe {
                    let mut msg = MSG::default();
                    // Force creation of this thread's message queue before signaling ready.
                    let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
                    let hmod = GetModuleHandleW(None).unwrap_or_default();
                    let kb = match SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), Some(hmod.into()), 0) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = tx.send(Err(format!("could not install Windows keyboard hook: {}", e.message())));
                            return;
                        }
                    };
                    let mouse = match SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_proc), Some(hmod.into()), 0) {
                        Ok(h) => h,
                        Err(e) => {
                            let _ = UnhookWindowsHookEx(kb);
                            let _ = tx.send(Err(format!("could not install Windows mouse hook: {}", e.message())));
                            return;
                        }
                    };
                    let tid = GetCurrentThreadId();
                    let _ = tx.send(Ok(tid));
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {}
                    let _ = UnhookWindowsHookEx(mouse);
                    let _ = UnhookWindowsHookEx(kb);
                }
            })
            .map_err(|e| format!("could not spawn Windows hook thread: {e}"))?;

        let thread_id = match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(Ok(tid)) => tid,
            Ok(Err(e)) => {
                let _ = handle.join();
                *queue_slot().lock().unwrap_or_else(PoisonError::into_inner) = None;
                return Err(e);
            }
            Err(_) => {
                *queue_slot().lock().unwrap_or_else(PoisonError::into_inner) = None;
                return Err("timed out starting Windows input hooks".into());
            }
        };

        Ok(WinInputMonitor { buffers, thread_id, thread: Some(handle) })
    }

    pub fn drain(&self, session_start: Instant) -> Vec<UserEvent> {
        let raw: Vec<RawEvent> = {
            let mut guard = self.buffers.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut guard.events)
        };
        raw.into_iter()
            .map(|r| UserEvent {
                kind: r.kind,
                tag: r.tag,
                t: r.at.saturating_duration_since(session_start).as_secs_f64(),
            })
            .collect()
    }

    pub fn drain_hotkeys(&self) -> Vec<HotkeyEvent> {
        let mut guard = self.buffers.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut guard.hotkeys)
    }
}

impl Drop for WinInputMonitor {
    fn drop(&mut self) {
        *queue_slot().lock().unwrap_or_else(PoisonError::into_inner) = None;
        unsafe {
            let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
        }
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_starts_drains_and_stops_cleanly() {
        let mon = WinInputMonitor::start().expect("install Windows low-level hooks");
        let start = Instant::now();
        let _ = mon.drain(start);
        let _ = mon.drain_hotkeys();
        drop(mon);
        assert!(queue_slot().lock().unwrap_or_else(PoisonError::into_inner).is_none());
    }

    #[test]
    fn hotkey_tracker_debounces_and_handles_ptt_release() {
        let sp = u32::from(VK_SPACE.0);
        let esc = u32::from(VK_ESCAPE.0);
        let lctrl = u32::from(VK_LCONTROL.0);

        let mut t = HotkeyTracker::default();
        // Ctrl+Space PTT: down, repeat ignored, up on Space release
        assert_eq!(t.on_key(true, sp, true, false, false), Some(HotkeyEvent::PttDown));
        assert_eq!(t.on_key(true, sp, true, false, false), None);
        assert_eq!(t.on_key(false, sp, true, false, false), Some(HotkeyEvent::PttUp));
        assert_eq!(t.on_key(false, sp, false, false, false), None);

        // Ctrl+Space PTT released via Ctrl up
        assert_eq!(t.on_key(true, sp, true, false, false), Some(HotkeyEvent::PttDown));
        assert_eq!(t.on_key(false, lctrl, false, false, false), Some(HotkeyEvent::PttUp));
        assert_eq!(t.on_key(false, sp, false, false, false), None);

        // Ctrl+Shift+Space debounced ToggleLive
        assert_eq!(t.on_key(true, sp, true, true, false), Some(HotkeyEvent::ToggleLive));
        assert_eq!(t.on_key(true, sp, true, true, false), None);
        assert_eq!(t.on_key(false, sp, true, true, false), None);

        // Ctrl+Alt+Space debounced ToggleTextInput
        assert_eq!(t.on_key(true, sp, true, false, true), Some(HotkeyEvent::ToggleTextInput));
        assert_eq!(t.on_key(true, sp, true, false, true), None);
        assert_eq!(t.on_key(false, sp, true, false, true), None);

        // Esc single-press debounce
        assert_eq!(t.on_key(true, esc, false, false, false), Some(HotkeyEvent::SingleEscape));
        assert_eq!(t.on_key(true, esc, false, false, false), None);
        assert_eq!(t.on_key(false, esc, false, false, false), None);
        assert_eq!(t.on_key(true, esc, false, false, false), Some(HotkeyEvent::SingleEscape));
    }
}
