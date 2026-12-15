//! Global Windows low-level input monitor (`WH_KEYBOARD_LL` + `WH_MOUSE_LL`).
//!
//! Listen-only: both hooks immediately call `CallNextHookEx` and never block or
//! alter events. Events tagged with `EVENT_TAG` (`0x05C7_D1FE`) are preserved
//! with their tag so `InputArbiter` ignores agent input and reacts instantly to
//! real user Escape-twice or mouse/keyboard takeover.

use std::sync::{Arc, Mutex, OnceLock, PoisonError, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use freefall_client_core::safety::{UserEvent, UserEventKind};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::VK_ESCAPE;
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, GetMessageW, KBDLLHOOKSTRUCT, MSG, MSLLHOOKSTRUCT, PM_NOREMOVE, PeekMessageW,
    PostThreadMessageW, SetWindowsHookExW, UnhookWindowsHookEx, WH_KEYBOARD_LL, WH_MOUSE_LL,
    WM_KEYDOWN, WM_LBUTTONDOWN, WM_MBUTTONDOWN, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_QUIT, WM_RBUTTONDOWN, WM_SYSKEYDOWN, WM_XBUTTONDOWN,
};

const MAX_BUFFERED_EVENTS: usize = 512;

#[derive(Clone, Copy)]
struct RawEvent {
    kind: UserEventKind,
    tag: i64,
    at: Instant,
}

type EventQueue = Arc<Mutex<Vec<RawEvent>>>;

static HOOK_QUEUE: OnceLock<Mutex<Option<EventQueue>>> = OnceLock::new();

fn queue_slot() -> &'static Mutex<Option<EventQueue>> {
    HOOK_QUEUE.get_or_init(|| Mutex::new(None))
}

fn push_event(kind: UserEventKind, tag: usize) {
    let Ok(guard) = queue_slot().try_lock() else { return };
    let Some(q) = guard.as_ref() else { return };
    if let Ok(mut buf) = q.try_lock() {
        if buf.len() >= MAX_BUFFERED_EVENTS {
            buf.remove(0);
        }
        buf.push(RawEvent { kind, tag: tag as i64, at: Instant::now() });
    }
}

unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && matches!(wparam.0 as u32, WM_KEYDOWN | WM_SYSKEYDOWN) {
        let info = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let escape = info.vkCode == u32::from(VK_ESCAPE.0);
        push_event(UserEventKind::KeyDown { escape }, info.dwExtraInfo);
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
    events: Arc<Mutex<Vec<RawEvent>>>,
    thread_id: u32,
    thread: Option<JoinHandle<()>>,
}

impl WinInputMonitor {
    pub fn start() -> Result<Self, String> {
        let events = Arc::new(Mutex::new(Vec::new()));
        {
            let mut slot = queue_slot().lock().unwrap_or_else(PoisonError::into_inner);
            *slot = Some(events.clone());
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

        Ok(WinInputMonitor { events, thread_id, thread: Some(handle) })
    }

    pub fn drain(&self, session_start: Instant) -> Vec<UserEvent> {
        let raw: Vec<RawEvent> = {
            let mut guard = self.events.lock().unwrap_or_else(PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        raw.into_iter()
            .map(|r| UserEvent {
                kind: r.kind,
                tag: r.tag,
                t: r.at.saturating_duration_since(session_start).as_secs_f64(),
            })
            .collect()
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
        drop(mon);
        assert!(queue_slot().lock().unwrap_or_else(PoisonError::into_inner).is_none());
    }
}
