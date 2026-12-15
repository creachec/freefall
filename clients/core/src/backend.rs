//! The OS seams. Each client implements these for its platform; `fakes`
//! implements them for tests on any OS.

use crate::plan::PlannedEvent;
use crate::privacy::{AxNode, CapturePlan, ProcessProbe, TargetBinding, WindowInfo};
use crate::protocol::{AxElement, DisplayInfo, Mode};

/// One encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub jpeg: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// The process the pixels came from: Some(binding) for a Private-mode
    /// frame built only from that process's windows, None for full screen.
    pub owner: Option<TargetBinding>,
}

/// An app found for Private mode.
#[derive(Debug, Clone, PartialEq)]
pub struct FoundApp {
    /// The one instance: pid plus start time.
    pub binding: TargetBinding,
    /// The display its frontmost window is on.
    pub display: u32,
    /// Its name as the brain is told it (`target_app`): the app's own, not
    /// whatever was typed to find it.
    pub name: String,
}

pub trait Capture {
    fn displays(&self) -> Vec<DisplayInfo>;
    /// `[x, y, w, h]` of a display in global points.
    fn display_bounds(&self, display: u32) -> Option<[f64; 4]>;
    /// Top-level windows with their owning process (for Private mode).
    fn windows(&self) -> Vec<WindowInfo>;
    /// Private mode: the app instance a user names (an executable name or a
    /// pid). None when no such app has a window on screen; nothing else is
    /// captured instead.
    fn find_app(&self, _name: &str) -> Option<FoundApp> {
        None
    }
    /// Capture what `plan` allows: its region, masked to `plan.keep` when set.
    /// In Private mode the frame holds pixels of `plan.target`'s windows only,
    /// and `Frame.owner` names the process they were read from.
    /// Windows: Windows.Graphics.Capture (per window in Private mode).
    /// Linux: X11 per-window capture, or the ScreenCast portal on Wayland.
    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String>;
    /// Whether the underlying OS capture has delivered a new frame since the
    /// last grab. Defaults to true so polling backends always refresh.
    fn has_pending_frame(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AxAction {
    Press,
    Focus,
    Insert(String),
}

pub trait Accessibility {
    /// The bound target's accessibility tree, rects in pixels of the frame
    /// that shows `region` at `frame` size. Reads only that process.
    /// Windows: UI Automation. Linux: AT-SPI.
    fn tree(&mut self, target: TargetBinding, region: [f64; 4], frame: [u32; 2]) -> Result<Vec<AxNode>, String>;
    /// Act on an element without the pointer (invoke, focus, set value).
    /// Returns the `observed.via` value: ax-press, ax-focus, ax-insert, ax-value.
    fn act(&mut self, target: TargetBinding, element: &AxElement, action: &AxAction) -> Result<&'static str, String>;
}

pub trait Input {
    /// `input_backend` in session.create.
    fn name(&self) -> &'static str;
    /// Post events. Background mode delivers to `target` only (no pointer
    /// takeover); drive mode posts system input. Returns `observed.via`.
    fn post(
        &mut self,
        events: &[PlannedEvent],
        mode: Mode,
        target: Option<TargetBinding>,
    ) -> Result<&'static str, String>;
    /// Keys and buttons the agent holds down now (`plan::Held::names`). A
    /// backend that posts system input tracks them, leaves them out of its
    /// "user holds a modifier" check, and lets go of them in `release_all`.
    fn held(&self) -> Vec<String> {
        Vec::new()
    }
    /// Let go of everything the agent holds; returns what was released. The
    /// session calls it on Esc twice, user takeover, a failed post, `release
    /// all` and exit. A backend whose post fails part way through also
    /// releases before returning the error.
    fn release_all(&mut self) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
    /// Open an app, known folder, or safe http(s) URL. Returns `observed.via`.
    fn open(&mut self, _target: &str, _mode: Mode) -> Result<&'static str, String> {
        Err("bad_command: this client cannot open apps or folders yet".into())
    }
}

/// Local plain-text replies. Only the one-shot CLI waits for playback, after
/// the task has finished. A cancelled session never waits for the queue.
pub trait Speech {
    /// Queue one line in order and return without waiting for audio.
    fn speak(&mut self, text: &str) -> Result<(), String>;
    /// Interrupt playback and discard all queued lines.
    fn stop(&mut self);
    /// True while a line is queued or playing, including during device startup.
    fn speaking(&self) -> bool;
}

/// Real-time streaming voice playback for binary `VoiceOut` frames
/// (24 kHz mono little-endian signed 16-bit PCM).
pub trait VoiceOut {
    /// Queue a PCM16 audio chunk for immediate playback.
    fn play_pcm(&mut self, pcm: &[u8]);
    /// Immediately silence and discard all queued audio (barge-in / Escape).
    fn flush(&mut self);
}

/// Required OS backends. Speech can be attached separately to the client.
pub struct Backends {
    pub capture: Box<dyn Capture>,
    pub ax: Box<dyn Accessibility>,
    pub input: Box<dyn Input>,
    pub probe: Box<dyn ProcessProbe>,
}
