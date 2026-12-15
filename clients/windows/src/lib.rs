//! Freefall client for Windows.
//!
//! The session, protocol, safety and privacy rules come from
//! `freefall-client-core`. This crate adds the Windows backends:
//!
//! - process identity ([`proc`]): pid plus creation time (GetProcessTimes),
//!   so a reused pid never passes as the bound target. Built.
//! - windows ([`wnd`]): visible, uncloaked top-level windows with their
//!   owning app instance; Store apps are attributed to their own process, not
//!   ApplicationFrameHost. Physical pixels, per-monitor DPI aware. Built.
//! - accessibility ([`uia`], `uia_win`): UI Automation, scoped to the
//!   target's windows; password fields are never read. Background-mode
//!   actions through UIA patterns (Invoke, Toggle, SelectionItem,
//!   ExpandCollapse, Value, Focus), without the pointer. Built.
//! - capture ([`capture`], `capture_win`): Windows.Graphics.Capture, read
//!   back through Direct3D 11, JPEG by the Windows Imaging Component. Full
//!   screen: one monitor item. Private mode: one item per top-level window of
//!   the bound process, drawn on black at their screen positions, so a window
//!   of another app lying on top is never in a frame; no window, no frame.
//!   Built.
//! - input: SendInput ([`keys`]) only in drive mode. Not built yet: pointer
//!   and keyboard events are refused, so the client runs in dry-run, or in
//!   background mode with what UI Automation can do.
//!
//! `freefall-windows windows`, `elements <app>` and `snap` show what the
//! built parts read on this machine; they send nothing.

pub mod capture;
#[cfg(windows)]
pub mod capture_win;
pub mod diag;
pub mod keys;
pub mod proc;
pub mod speech;
pub mod uia;
#[cfg(windows)]
pub mod uia_win;
pub mod wnd;

use freefall_client_core::backend::{Backends, Input};
use freefall_client_core::plan::PlannedEvent;
use freefall_client_core::privacy::TargetBinding;
use freefall_client_core::protocol::Mode;

pub const CLIENT_NAME: &str = "freefall-windows/0.1";

/// Stands in until the input backend exists: it posts nothing and says so,
/// so a pointer or keyboard command fails instead of seeming to work.
pub struct NoInput;

impl Input for NoInput {
    fn name(&self) -> &'static str {
        "none"
    }
    fn post(&mut self, _events: &[PlannedEvent], _mode: Mode, _target: Option<TargetBinding>) -> Result<&'static str, String> {
        Err("the Windows input backend is not built yet: no pointer or keyboard event was posted".into())
    }
}

/// The Windows backends: capture, UI Automation and process identity. Input
/// is not built yet ([`NoInput`]).
#[cfg(windows)]
pub fn real_backends() -> Result<Backends, String> {
    Ok(Backends {
        capture: Box::new(capture_win::WinCapture::new()?),
        ax: Box::new(uia_win::UiaAccessibility::new()?),
        input: Box::new(NoInput),
        probe: Box::new(proc::WinProbe),
    })
}

#[cfg(not(windows))]
pub fn real_backends() -> Result<Backends, String> {
    Err("the Windows backends only run on Windows; run with --fake".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_is_posted_until_the_input_backend_exists() {
        let mut input = NoInput;
        assert_eq!(input.name(), "none");
        for mode in [Mode::Background, Mode::Drive] {
            assert!(input.post(&[], mode, None).unwrap_err().contains("not built yet"));
        }
    }
}
