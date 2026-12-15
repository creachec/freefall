//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|drive] [--private NAME] [--seconds N]
//! ```
//!
//! Dry-run is the default. `--fake` uses the fake backends (fixture frame,
//! scripted accessibility tree, input recorder): nothing on this machine is
//! captured or touched. Without `--fake` the OS backends are used once they
//! exist. A headless client denies every confirmation.

use std::time::{Duration, Instant};

use crate::backend::{Backends, Capture};
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::session::{Client, ClientConfig};
use crate::transport::WsTransport;

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args { brain: DEFAULT_BRAIN_URL.into(), text: None, mode: Mode::DryRun, private: None, fake: false, seconds: 30 };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.mode == Mode::Drive {
        return Err("drive mode needs the app's consent flow, which this headless client does not have".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: --fake [--brain URL] [--text TEXT] [--mode dry-run|background] [--private NAME] [--seconds N]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding { pid: 4242, start_time: 1 };

pub fn main(client_name: &str, real: fn() -> Result<Backends, String>) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let backends = if a.fake {
        fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
    } else {
        match real() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
        }
    };
    match run(client_name, &a, backends) {
        Ok(lines) => {
            for l in lines {
                println!("{l}");
            }
            0
        }
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

/// `--private NAME`: bind to the one app instance it names. When no such app
/// has a window on screen this is an error; the whole screen is never captured
/// in its place.
pub fn private_scope(name: &str, capture: &dyn Capture) -> Result<CaptureScope, String> {
    let app = capture
        .find_app(name)
        .ok_or_else(|| format!("no app named {name:?} has a window on screen; nothing is captured instead"))?;
    Ok(CaptureScope::Private { display: app.display, binding: app.binding, name: app.name })
}

/// Connect, send one request, answer the brain until the task ends or time is up.
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    if let Some(name) = &a.private {
        cfg.scope = private_scope(name, backends.capture.as_ref())?; // before anything is sent
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    let created = c.start(Duration::from_secs(5))?;
    let mut out = vec![format!("session {} with {}", created.session, created.brain)];
    c.capture_once()?;
    if let Some(text) = &a.text {
        c.send_text(text)?;
    }
    let deadline = Instant::now() + Duration::from_secs(a.seconds);
    let mut last_frame = Instant::now();
    let mut ended = a.text.is_none();
    while Instant::now() < deadline && !ended {
        if let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::from_millis(200))?
            && matches!(t.state.as_str(), "done" | "stopped")
        {
            ended = true;
        }
        if last_frame.elapsed() >= Duration::from_secs(1) {
            c.capture_once()?;
            last_frame = Instant::now();
        }
    }
    for r in &c.results {
        out.push(format!("{} ok={} {}", r.cmd_id, r.ok, r.error.clone().unwrap_or_default()));
    }
    out.extend(c.said.iter().map(|s| format!("say: {s}")));
    if !ended {
        out.push("timed out before the task ended".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!((a.mode, a.fake, a.brain.as_str()), (Mode::DryRun, true, DEFAULT_BRAIN_URL));
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(parse_args(&s(&["--mode", "background", "--private", "FixtureApp"])).unwrap().private.as_deref(), Some("FixtureApp"));
    }

    #[test]
    fn private_binds_to_the_named_app_or_captures_nothing() {
        let (found, _) = fakes::backends(Some(FAKE_TARGET));
        assert_eq!(
            private_scope("FixtureApp", found.capture.as_ref()),
            Ok(CaptureScope::Private { display: 1, binding: FAKE_TARGET, name: "FixtureApp".into() })
        );
        // Not on screen: an error, never a fall back to the whole screen.
        let (missing, _) = fakes::backends(None);
        assert!(private_scope("FixtureApp", missing.capture.as_ref()).unwrap_err().contains("nothing is captured"));
    }
}
