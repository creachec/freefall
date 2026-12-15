//! Shared UI / HUD / Tray contract between the Windows session runner and the
//! native Win32 Skydive-style floating overlay (`hud_win`) + system tray (`tray_win`).
//!
//! Kept OS-neutral so core session orchestration and unit tests can drive or
//! inspect HUD state on any platform without depending on Win32 handles.

use freefall_client_core::protocol::Mode;

/// Visual state shown on the top-center Skydive orb + pill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HudPhase {
    #[default]
    Idle,
    Listening,
    Thinking,
    Acting,
    Paused,
    Error,
    Done,
}

/// Active confirmation request shown as a floating countdown pill.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmView {
    pub confirm_id: String,
    pub summary: String,
    pub countdown_s: f64,
}

/// On-screen ink annotation drawn on the click-through overlay (0..=1000 or
/// display pixels depending on payload; normalized into screen coords by HUD).
#[derive(Debug, Clone, PartialEq)]
pub struct InkDrawItem {
    pub kind: String,
    pub x: f64,
    pub y: f64,
    pub x2: Option<f64>,
    pub y2: Option<f64>,
    pub w: Option<f64>,
    pub h: Option<f64>,
    pub radius: Option<f64>,
    pub text: Option<String>,
    pub color: Option<String>,
    pub ttl_s: f64,
}

/// Commands pushed from the session loop into the HUD + Tray thread.
#[derive(Debug, Clone, PartialEq)]
pub enum HudUpdate {
    Phase(HudPhase),
    Label { label: String, detail: Option<String> },
    MicLevel(f32),
    LiveActive(bool),
    ModeChanged(Mode),
    Transcript { role: String, text: String },
    Say(String),
    AnswerShow(String),
    AnswerClear,
    ConfirmShow(ConfirmView),
    ConfirmClear,
    InkAdd(InkDrawItem),
    InkClear,
    ToggleTextInput,
    Shutdown,
}

/// Actions sent back from the HUD buttons, Answer Card, quick-text box, or System Tray menu.
#[derive(Debug, Clone, PartialEq)]
pub enum HudAction {
    ToggleLive,
    StopNow,
    SubmitText(String),
    ConfirmReply { confirm_id: String, approved: bool },
    CopyAnswer(String),
    InsertAnswer(String),
    DismissAnswer,
    SwitchMode(Mode),
    Quit,
}

/// Non-blocking handle owned by the Windows daemon/voice runner.
pub trait HudHandle: Send {
    fn update(&self, msg: HudUpdate);
    fn drain_actions(&self) -> Vec<HudAction>;
}

/// No-op HUD for headless / `--no-hud` / `--fake` runs.
#[derive(Default)]
pub struct NullHud;

impl HudHandle for NullHud {
    fn update(&self, _msg: HudUpdate) {}
    fn drain_actions(&self) -> Vec<HudAction> {
        Vec::new()
    }
}
