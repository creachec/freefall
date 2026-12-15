//! The command line both client binaries share.
//!
//! ```text
//! freefall-windows --fake [--brain ws://127.0.0.1:8765/v1/session] [--text "..."]
//!                  [--mode dry-run|background|guide|drive] [--private NAME] [--seconds N]
//!                  [--tts off|system]
//! ```
//!
//! Dry-run is the default. Replies stay silent by default (`--tts off`);
//! pass `--tts system` to opt into local voice playback.
//! A headless client denies every confirmation unless `--confirm allow` is passed.

use std::time::{Duration, Instant};

use crate::backend::{Backends, Capture};
use crate::fakes;
use crate::privacy::{CaptureScope, TargetBinding};
use crate::protocol::{BrainEvent, DEFAULT_BRAIN_URL, Mode};
use crate::safety::{ConfirmPolicy, UserEvent, UserEventKind};
use crate::session::{Client, ClientConfig, UserMonitor};
use crate::transport::{Transport, WsTransport};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tts {
    System,
    Off,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Args {
    pub brain: String,
    pub text: Option<String>,
    pub mode: Mode,
    pub private: Option<String>,
    pub fake: bool,
    pub seconds: u64,
    pub tts: Option<Tts>,
    pub allow_drive: bool,
    pub confirm: ConfirmPolicy,
    pub frame_interval_ms: u64,
    pub daemon: bool,
    pub live_voice: bool,
    pub live_provider: Option<String>,
    pub hud: Option<bool>,
}

pub fn parse_args(args: &[String]) -> Result<Args, String> {
    let mut a = Args {
        brain: DEFAULT_BRAIN_URL.into(),
        text: None,
        mode: Mode::DryRun,
        private: None,
        fake: false,
        seconds: 30,
        tts: None,
        allow_drive: false,
        confirm: ConfirmPolicy::Deny,
        frame_interval_ms: 100,
        daemon: false,
        live_voice: false,
        live_provider: None,
        hud: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        let mut value = || it.next().cloned().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--brain" => a.brain = value()?,
            "--text" => a.text = Some(value()?),
            "--mode" => a.mode = Mode::parse(&value()?).ok_or("mode is dry-run, background, guide or drive")?,
            "--private" => a.private = Some(value()?),
            "--seconds" => a.seconds = value()?.parse().map_err(|_| "seconds must be a number")?,
            "--fake" => a.fake = true,
            "--allow-drive" => a.allow_drive = true,
            "--daemon" => a.daemon = true,
            "--live-voice" => {
                a.live_voice = true;
                a.daemon = true;
            }
            "--live-provider" => {
                let spec = value()?;
                if spec.trim().is_empty() {
                    return Err("--live-provider needs a non-empty provider spec".into());
                }
                a.live_provider = Some(spec);
            }
            "--hud" => a.hud = Some(true),
            "--no-hud" => a.hud = Some(false),
            "--confirm" => {
                a.confirm = match value()?.as_str() {
                    "allow" => ConfirmPolicy::Approve,
                    "deny" => ConfirmPolicy::Deny,
                    _ => return Err("confirm is allow or deny".into()),
                };
            }
            "--frame-interval-ms" => {
                let ms: u64 = value()?.parse().map_err(|_| "frame-interval-ms must be a number")?;
                if !(16..=5000).contains(&ms) {
                    return Err("frame-interval-ms must be between 16 and 5000".into());
                }
                a.frame_interval_ms = ms;
            }
            "--tts" => {
                a.tts = Some(match value()?.as_str() {
                    "system" => Tts::System,
                    "off" => Tts::Off,
                    _ => return Err("tts is system or off".into()),
                });
            }
            "--help" | "-h" => return Err(USAGE.into()),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if a.mode == Mode::Drive && !a.allow_drive {
        return Err("drive mode needs explicit consent (--allow-drive) and active input hooks".into());
    }
    if a.text.as_ref().is_some_and(|text| text.trim().is_empty()) {
        return Err("--text needs a non-empty request".into());
    }
    Ok(a)
}

pub const USAGE: &str = "usage: [--fake] [--brain URL] [--text TEXT] [--mode dry-run|background|drive|guide] [--allow-drive] [--confirm allow|deny] [--private NAME] [--seconds N] [--frame-interval-ms N] [--tts off|system] [--daemon] [--live-voice] [--live-provider SPEC] [--hud|--no-hud]";

/// The fake app instance `--private` binds to in fake runs.
pub const FAKE_TARGET: TargetBinding = TargetBinding {
    pid: 4242,
    start_time: 1,
};
const TASK_TIMEOUT: &str = "timed out before the task ended";

/// The binaries' exit code for a run: 0 when the task finished (or there was
/// no task, only a connection check), 1 with the reason on stderr otherwise.
/// Lines already went to stdout, so a failed task still shows its results.
pub fn exit_code(result: Result<(), String>) -> i32 {
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("error: {e}");
            1
        }
    }
}

impl Args {
    /// Spoken replies are opt-in: silent (`Tts::Off`) by default unless `--tts system` is passed.
    pub fn system_speech(&self) -> bool {
        self.tts == Some(Tts::System)
    }

    pub fn hud_enabled(&self) -> bool {
        self.hud.unwrap_or((self.daemon || self.live_voice) && !self.fake)
    }
}

/// What an OS binary adds to [`run`]: the real Private-mode target and the
/// user-input monitor (low-level hooks on Windows).
pub struct RunHooks {
    /// The app instance `--private NAME` binds to.
    pub target: TargetBinding,
    /// User input from the OS monitor. The session owns it and polls it
    /// between brain messages and before every command (Esc twice stops
    /// everything, other input takes over).
    pub user_events: UserMonitor,
}

impl RunHooks {
    /// The hooks of a `--fake` run: the fake target and no user input.
    pub fn fake() -> Self {
        RunHooks {
            target: FAKE_TARGET,
            user_events: Box::new(Vec::new),
        }
    }
}

/// Feed distinct down edges into the existing one-second kill switch.
fn escapes(c: &mut Client<impl Transport>, presses: usize) -> Result<(), String> {
    for _ in 0..presses {
        c.on_user_event(UserEvent {
            kind: UserEventKind::KeyDown { escape: true },
            tag: 0,
            t: c.now(),
        })?;
        if c.stopped() {
            break;
        }
    }
    Ok(())
}

pub fn main(
    client_name: &str,
    real: fn() -> Result<Backends, String>,
    system_speech: fn() -> Option<Box<dyn crate::backend::Speech>>,
    poll_escape: impl FnMut(bool) -> usize,
) -> i32 {
    main_with_monitor(client_name, real, system_speech, poll_escape, |_drive| {
        Ok(Box::new(|_| Vec::new()))
    })
}

/// Entry point allowing platform clients to attach a real OS low-level input
/// monitor (e.g. WH_KEYBOARD_LL + WH_MOUSE_LL on Windows) required for Drive mode.
pub type EventPoller = Box<dyn FnMut(Instant) -> Vec<UserEvent>>;

pub fn main_with_monitor(
    client_name: &str,
    real: fn() -> Result<Backends, String>,
    system_speech: fn() -> Option<Box<dyn crate::backend::Speech>>,
    poll_escape: impl FnMut(bool) -> usize,
    make_monitor: impl FnOnce(bool) -> Result<EventPoller, String>,
) -> i32 {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let a = match parse_args(&args) {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };
    let require_hooks = !a.fake && a.mode == Mode::Drive;
    let poll_events = if a.fake {
        Box::new(|_: Instant| Vec::new()) as EventPoller
    } else {
        match make_monitor(require_hooks) {
            Ok(m) => m,
            Err(e) => {
                eprintln!("{e}");
                return 2;
            }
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
    exit_code(run_with_events(
        client_name,
        &a,
        backends,
        system_speech,
        poll_escape,
        poll_events,
        |line| println!("{line}"),
    ))
}

/// `--private NAME`: bind to the one app instance it names. When no such app
/// has a window on screen this is an error; the whole screen is never captured
/// in its place.
pub fn private_scope(name: &str, capture: &dyn Capture) -> Result<CaptureScope, String> {
    let app = capture
        .find_app(name)
        .ok_or_else(|| format!("no app named {name:?} has a window on screen; nothing is captured instead"))?;
    Ok(CaptureScope::Private {
        display: app.display,
        binding: app.binding,
        name: app.name,
    })
}

/// Connect, send one request, answer the brain until the task ends or time is up.
/// A timeout or a task the brain stopped is an error; its lines are dropped
/// (the binaries use [`run_with_output`], which prints them first).
pub fn run(client_name: &str, a: &Args, backends: Backends) -> Result<Vec<String>, String> {
    run_with(client_name, a, backends, RunHooks::fake())
}

/// [`run`] with a real target and a user-input monitor.
pub fn run_with(client_name: &str, a: &Args, backends: Backends, hooks: RunHooks) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    run_with_output(client_name, a, backends, hooks, |line| lines.push(line))?;
    Ok(lines)
}

/// [`run_with`] that hands each line to `output` as it comes, so command
/// results and replies stay visible even when the task fails.
pub fn run_with_output(
    client_name: &str,
    a: &Args,
    backends: Backends,
    hooks: RunHooks,
    mut output: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client would abandon at once.
    if a.text.is_some() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.drive_consent = a.mode == Mode::Drive && a.allow_drive;
    cfg.confirm = a.confirm;
    if let Some(name) = &a.private {
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: hooks.target,
            name: name.clone(),
        };
    }
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends);
    c.set_user_monitor(hooks.user_events);
    let created = c.start(Duration::from_secs(5))?;
    output(format!("session {} with {}", created.session, created.brain));
    c.capture_once()?;
    let outcome = match &a.text {
        None => Ok(()), // a connection check
        Some(text) => {
            c.send_text(text)?;
            let start = Instant::now();
            let mut no_esc = |_| 0;
            let mut no_ev = |_| Vec::new();
            wait_for_task(
                &mut c,
                Some(text.as_str()),
                Duration::from_secs(a.seconds),
                Duration::from_secs(1),
                false,
                &mut no_esc,
                &mut no_ev,
                || start.elapsed(),
            )
        }
    };
    // Exit: let go of anything the agent still holds (the Drop does it too,
    // for error paths; this one reports what was released).
    let released = c.release_input();
    for r in &c.results {
        output(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        output(format!("say: {s}"));
    }
    if c.stopped() {
        output("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        output(format!("released: {}", released.join(", ")));
    }
    outcome
}

/// Allow a platform to supply a local voice and the number of Escape presses
/// since the previous poll. When playback is idle, discard old presses.
pub fn run_with_speech(
    client_name: &str,
    a: &Args,
    backends: Backends,
    system_speech: impl FnOnce() -> Option<Box<dyn crate::backend::Speech>>,
    poll_escape: impl FnMut(bool) -> usize,
    print: impl FnMut(String),
) -> Result<(), String> {
    run_with_events(client_name, a, backends, system_speech, poll_escape, |_| Vec::new(), print)
}

/// Full runner with both speech/console Escape polling and OS input monitor events.
pub fn run_with_events(
    client_name: &str,
    a: &Args,
    backends: Backends,
    system_speech: impl FnOnce() -> Option<Box<dyn crate::backend::Speech>>,
    mut poll_escape: impl FnMut(bool) -> usize,
    mut poll_events: impl FnMut(Instant) -> Vec<UserEvent>,
    mut print: impl FnMut(String),
) -> Result<(), String> {
    // Don't submit a task the client will immediately abandon.
    if a.text.is_some() && a.seconds == 0 {
        return Err(TASK_TIMEOUT.into());
    }
    let mut cfg = ClientConfig::new(client_name);
    cfg.mode = a.mode;
    cfg.drive_consent = a.mode == Mode::Drive && a.allow_drive;
    cfg.confirm = a.confirm;
    if let Some(name) = &a.private {
        cfg.scope = private_scope(name, backends.capture.as_ref())?; // before anything is sent
    }
    let speech = a.system_speech().then(system_speech).flatten();
    let enabled = speech.is_some();
    let t = WsTransport::connect(&a.brain, Duration::from_secs(5))?;
    let mut c = Client::new(cfg, t, backends).with_speech(speech);
    let created = c.start(Duration::from_secs(5))?;
    print(format!("session {} with {}", created.session, created.brain));
    c.capture_once()?;
    let outcome = match &a.text {
        None => Ok(()),
        Some(text) => {
            c.send_text(text)?;
            let start = Instant::now();
            let refresh = Duration::from_millis(a.frame_interval_ms);
            wait_for_task(
                &mut c,
                Some(text.as_str()),
                Duration::from_secs(a.seconds),
                refresh,
                enabled,
                &mut poll_escape,
                &mut poll_events,
                || start.elapsed(),
            )
        }
    };
    let released = c.release_input();
    for r in &c.results {
        print(format!(
            "{} ok={} {}",
            r.cmd_id,
            r.ok,
            r.error.as_deref().unwrap_or_default()
        ));
    }
    for s in &c.said {
        print(format!("say: {s}"));
    }
    if c.stopped() {
        print("stopped: Esc pressed twice".into());
    }
    if !released.is_empty() {
        print(format!("released: {}", released.join(", ")));
    }
    if outcome.is_ok() && !c.stopped() {
        // A stalled audio device must not keep the CLI alive forever.
        let limit = Instant::now() + Duration::from_secs(120);
        while Instant::now() < limit && c.speaking() {
            for ev in poll_events(c.started_at()) {
                let _ = c.on_user_event(ev);
            }
            if escapes(&mut c, poll_escape(true)).is_err()
                || c.stopped()
                || c.poll_speech(Duration::from_millis(10)).is_err()
            {
                break;
            }
        }
    }
    outcome
}

/// Answer the brain until the task ends. `Ok` when it is done or the user
/// pressed Esc twice (their own stop, reported as a line); an error when the
/// brain stopped it or `budget` ran out. Polls take the remaining budget, so a
/// huge `--seconds` never overflows an `Instant`.
#[allow(clippy::too_many_arguments)]
fn wait_for_task<T: Transport>(
    c: &mut Client<T>,
    request_text: Option<&str>,
    budget: Duration,
    refresh_interval: Duration,
    speech_enabled: bool,
    poll_escape: &mut impl FnMut(bool) -> usize,
    poll_events: &mut impl FnMut(Instant) -> Vec<UserEvent>,
    mut elapsed: impl FnMut() -> Duration,
) -> Result<(), String> {
    let mut last_frame = Duration::ZERO;
    loop {
        let remaining = budget.saturating_sub(elapsed());
        if remaining.is_zero() {
            break;
        }
        c.poll_user()?;
        if c.stopped() {
            return Ok(());
        }
        for ev in poll_events(c.started_at()) {
            c.on_user_event(ev)?;
            if c.stopped() {
                return Ok(());
            }
        }
        let playing = c.speaking();
        if speech_enabled {
            escapes(c, poll_escape(playing))?;
        }
        if c.stopped() {
            return Ok(());
        }
        let step = if playing {
            Duration::from_millis(10)
        } else {
            refresh_interval.min(Duration::from_millis(50))
        };
        let ev = c.pump(remaining.min(step))?;
        if c.stopped() {
            return Ok(()); // Esc twice while a batch ran
        }
        if let Some(BrainEvent::TaskUpdated(t)) = &ev
            && c.current_task(t, request_text)
        {
            match t.state.as_str() {
                "done" => return Ok(()),
                "stopped" => return Err("task stopped".into()),
                _ => {}
            }
        }
        // A read can cross both the refresh interval and the task timeout.
        let now = elapsed();
        if now >= budget {
            break;
        }
        // Immediately ship a fresh frame after executing commands if the screen changed,
        // otherwise check on the configured low-latency refresh cadence.
        let acted = matches!(ev, Some(BrainEvent::Commands(_)));
        if acted || now.saturating_sub(last_frame) >= refresh_interval {
            if c.capture_if_changed()? {
                last_frame = elapsed();
            } else if !acted {
                last_frame = now;
            }
        }
    }
    Err(TASK_TIMEOUT.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn refresh_only_while_the_task_is_pending() {
        use crate::protocol::{encode, ev};
        use crate::transport::mem_pair;
        use serde_json::json;

        let check = |states: &[&str], seconds, expected, frames| {
            let (transport, mut brain) = mem_pair();
            let (backends, h) = fakes::backends(Some(FAKE_TARGET));
            let mut cfg = ClientConfig::new("test");
            cfg.scope = CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "Fixture".into(),
            };
            let mut c = Client::new(cfg, transport, backends);
            let created = json!({"session": "s_1", "brain": "test"});
            brain
                .send_text(encode(ev::SESSION_CREATED, Some("s_1"), 0.0, 1, &created))
                .unwrap();
            c.start(Duration::from_secs(1)).unwrap();
            c.capture_once().unwrap();
            for (i, state) in states.iter().enumerate() {
                let task = json!({"task_id": 1, "state": state, "title": "test"});
                brain
                    .send_text(encode(ev::TASK_UPDATED, Some("s_1"), 1.0, i as u64 + 2, &task))
                    .unwrap();
            }
            // The first read reaches the one-second refresh boundary.
            let budget = Duration::from_secs(seconds);
            let mut clock = [0, 1, 1, 1].into_iter().map(Duration::from_secs);
            let mut no_esc = |_| 0;
            let mut no_ev = |_| Vec::new();
            let outcome = wait_for_task(
                &mut c,
                Some("test"),
                budget,
                Duration::from_secs(1),
                false,
                &mut no_esc,
                &mut no_ev,
                || clock.next().unwrap_or(budget),
            );
            assert_eq!(outcome, expected);
            assert_eq!(*h.grabs.borrow(), frames);
            assert_eq!(h.ax_reads.borrow().len(), frames as usize);
        };
        check(&["done"], u64::MAX, Ok(()), 1);
        check(&["stopped"], 2, Err("task stopped".into()), 1);
        check(&["active"], 1, Err(TASK_TIMEOUT.into()), 1);
        check(&["active", "done"], 2, Ok(()), 2);
    }

    #[test]
    fn two_buffered_presses_stop_the_client_in_one_poll() {
        let (client, _brain) = crate::transport::mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), client, fakes::backends(None).0);
        escapes(&mut c, 2).unwrap();
        assert!(c.stopped());
    }

    #[test]
    fn old_task_updates_cannot_finish_a_new_request() {
        let (client, mut brain) = crate::transport::mem_pair();
        let mut c = Client::new(ClientConfig::new("test"), client, fakes::backends(None).0);
        c.send_text("next").unwrap();
        for (id, state, current) in [
            (1, "done", false),
            (2, "active", true),
            (1, "stopped", false),
            (2, "done", true),
        ] {
            brain
                .send_text(format!(
                    r#"{{"type":"task.updated","ts":0,"data":{{"task_id":{id},"title":"t","state":"{state}"}}}}"#
                ))
                .unwrap();
            let Some(BrainEvent::TaskUpdated(t)) = c.pump(Duration::ZERO).unwrap() else {
                panic!("missing task update");
            };
            assert_eq!(c.current_task(&t, Some("next")), current);
        }
    }

    #[test]
    fn final_playback_accepts_a_stop_but_no_more_commands() {
        use crate::fakes::SpeechCall::{Speak, Stop};
        let (client, mut brain) = crate::transport::mem_pair();
        let voice = fakes::FakeSpeech::default();
        let calls = voice.calls.clone();
        let mut c = Client::new(ClientConfig::new("test"), client, fakes::backends(None).0)
            .with_speech(Some(Box::new(voice)));
        for message in [
            r#"{"type":"say","ts":0,"data":{"text":"last"}}"#,
            r#"{"type":"task.updated","ts":1,"data":{"task_id":1,"title":"t","state":"done"}}"#,
            r#"{"type":"computer.commands","ts":2,"data":{"cmds":[{"cmd_id":"c","line":"say 1"}]}}"#,
            r#"{"type":"task.updated","ts":3,"data":{"task_id":1,"title":"t","state":"stopped"}}"#,
        ] {
            brain.send_text(message.into()).unwrap();
        }
        c.pump(Duration::ZERO).unwrap();
        c.pump(Duration::ZERO).unwrap();
        assert_eq!(*calls.borrow(), [Speak("last".into())]);
        c.poll_speech(Duration::ZERO).unwrap();
        assert!(c.results.is_empty());
        c.poll_speech(Duration::ZERO).unwrap();
        assert_eq!(*calls.borrow(), [Speak("last".into()), Stop]);
    }

    #[test]
    fn speech_is_off_by_default_and_system_is_opt_in() {
        assert!(!parse_args(&[]).unwrap().system_speech());
        assert!(!parse_args(&s(&["--fake"])).unwrap().system_speech());
        assert!(!parse_args(&s(&["--tts", "off"])).unwrap().system_speech());
        assert!(parse_args(&s(&["--tts", "system"])).unwrap().system_speech());
        assert!(
            parse_args(&s(&["--fake", "--tts", "system"]))
                .unwrap()
                .system_speech()
        );
        assert!(parse_args(&s(&["--tts"])).is_err());
        assert!(parse_args(&s(&["--tts", "cloud"])).is_err());
    }

    #[test]
    fn dry_run_is_the_default_and_drive_is_refused() {
        let a = parse_args(&s(&["--fake", "--text", "hi"])).unwrap();
        assert_eq!(
            (a.mode, a.fake, a.brain.as_str()),
            (Mode::DryRun, true, DEFAULT_BRAIN_URL)
        );
        assert!(parse_args(&s(&["--text", "  "])).is_err());
        assert!(parse_args(&s(&["--mode", "drive"])).is_err());
        let drive = parse_args(&s(&["--mode", "drive", "--allow-drive", "--frame-interval-ms", "50"])).unwrap();
        assert_eq!(
            (drive.mode, drive.allow_drive, drive.frame_interval_ms),
            (Mode::Drive, true, 50)
        );
        assert!(parse_args(&s(&["--frame-interval-ms", "5"])).is_err());
        assert!(parse_args(&s(&["--mode"])).is_err());
        assert!(parse_args(&s(&["--bogus"])).is_err());
        assert_eq!(
            parse_args(&s(&["--mode", "background", "--private", "FixtureApp"]))
                .unwrap()
                .private
                .as_deref(),
            Some("FixtureApp")
        );
        assert_eq!(parse_args(&s(&["--mode", "guide"])).unwrap().mode, Mode::Guide);
    }

    #[test]
    fn daemon_live_voice_and_hud_flags() {
        let d = parse_args(&s(&["--daemon"])).unwrap();
        assert!(d.daemon && !d.live_voice && d.hud_enabled());
        let lv = parse_args(&s(&["--live-voice", "--live-provider", "local"])).unwrap();
        assert!(lv.daemon && lv.live_voice && lv.hud_enabled());
        assert_eq!(lv.live_provider.as_deref(), Some("local"));
        assert!(!parse_args(&s(&["--daemon", "--no-hud"])).unwrap().hud_enabled());
        assert!(!parse_args(&s(&["--daemon", "--fake"])).unwrap().hud_enabled());
        assert!(parse_args(&s(&["--daemon", "--fake", "--hud"])).unwrap().hud_enabled());
        assert!(!parse_args(&s(&[])).unwrap().hud_enabled());
        assert!(parse_args(&s(&["--live-provider", "  "])).is_err());
    }

    #[test]
    fn private_binds_to_the_named_app_or_captures_nothing() {
        let (found, _) = fakes::backends(Some(FAKE_TARGET));
        assert_eq!(
            private_scope("FixtureApp", found.capture.as_ref()),
            Ok(CaptureScope::Private {
                display: 1,
                binding: FAKE_TARGET,
                name: "FixtureApp".into()
            })
        );
        // Not on screen: an error, never a fall back to the whole screen.
        let (missing, _) = fakes::backends(None);
        assert!(
            private_scope("FixtureApp", missing.capture.as_ref())
                .unwrap_err()
                .contains("nothing is captured")
        );
    }
}
