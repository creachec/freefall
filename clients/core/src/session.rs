//! One client session with the brain: send frames and element tables, run the
//! brain's commands through the mode gate, answer confirmations and queries.
//!
//! Defaults are the safe ones: dry-run mode (plan, post nothing), full-screen
//! capture unless the user picks Private mode, confirmations denied by a
//! client without UI, Esc twice stops everything.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::Serialize;
use serde_json::{Value, json};

use crate::backend::{AxAction, Backends, Speech, VoiceOut};
use crate::lines::{self, DrawCommand, Line};
use crate::media::{self, MediaKind};
use crate::plan::{self, Mapping};
use crate::privacy::{self, CaptureScope, FrameGuard, TargetBinding};
use crate::protocol::*;
use crate::safety::{self, ConfirmPolicy, Decision, InputArbiter, UserEvent};
use crate::transport::{Incoming, Transport};

#[derive(Debug, Clone)]
pub struct ClientConfig {
    /// `client` in session.create, e.g. "freefall-windows/0.1".
    pub client_name: String,
    pub mode: Mode,
    pub scope: CaptureScope,
    pub drive_consent: bool,
    pub confirm: ConfirmPolicy,
    /// Advertise `"live"` capability in `session.create`.
    pub live_capable: bool,
    /// Advertise `"draw"` capability in `session.create` (overlay + written answer cards).
    pub draw_capable: bool,
    /// `platform` in session.create (macos, windows, linux): the brain plans
    /// ctrl shortcuts on Windows and Linux. From the client name by default.
    pub platform: Option<String>,
}

impl ClientConfig {
    pub fn new(client_name: &str) -> Self {
        ClientConfig {
            client_name: client_name.to_string(),
            mode: Mode::DryRun,
            scope: CaptureScope::FullScreen { display: 1 },
            drive_consent: false,
            confirm: ConfirmPolicy::Deny,
            live_capable: false,
            draw_capable: false,
            platform: platform_of(client_name).map(str::to_string),
        }
    }
}

/// Drains the user's input since the last call (the OS monitor).
pub type UserMonitor = Box<dyn FnMut() -> Vec<UserEvent>>;

const KEEP_FRAMES: usize = 16;
const KEEP_TABLES: usize = 8;

pub struct Client<T: Transport> {
    pub cfg: ClientConfig,
    t: T,
    b: Backends,
    started: Instant,
    ids: u64,
    pub session: Option<String>,
    seq: u32,
    audio_seq: u32,
    frames: VecDeque<(u32, Mapping)>,
    guard: FrameGuard,
    tables: VecDeque<(String, Vec<AxElement>)>,
    last_table: Option<(Vec<AxElement>, [u32; 2])>,
    table_serial: u32,
    arbiter: InputArbiter,
    in_flight: Vec<String>,
    stopped: bool,
    speech: Option<Box<dyn Speech>>,
    voice_out: Option<Box<dyn VoiceOut>>,
    speech_pending: bool,
    active_task: Option<Value>,
    task_stopped: bool,
    /// The OS user-input monitor (low-level hooks on Windows), polled between
    /// brain messages and before every command, so takeover and Esc twice
    /// fire while a batch runs.
    monitor: Option<UserMonitor>,
    pending_draws: Vec<DrawCommand>,
    executed_open: bool,
    /// Local-only notes (never sent to the brain or a model).
    pub log: Vec<String>,
    pub said: Vec<String>,
    pub labels: Vec<String>,
    pub results: Vec<CommandResult>,
}

impl<T: Transport> Client<T> {
    pub fn new(cfg: ClientConfig, t: T, b: Backends) -> Self {
        let guard = FrameGuard::new(&cfg.scope);
        Client {
            cfg,
            t,
            b,
            started: Instant::now(),
            ids: 0,
            session: None,
            seq: 0,
            audio_seq: 0,
            frames: VecDeque::new(),
            guard,
            tables: VecDeque::new(),
            last_table: None,
            table_serial: 0,
            arbiter: InputArbiter::new(),
            in_flight: Vec::new(),
            stopped: false,
            speech: None,
            voice_out: None,
            speech_pending: false,
            active_task: None,
            task_stopped: false,
            monitor: None,
            pending_draws: Vec::new(),
            executed_open: false,
            log: Vec::new(),
            said: Vec::new(),
            labels: Vec::new(),
            results: Vec::new(),
        }
    }

    /// Attach optional local output without requiring capture or input backends
    /// to provide a voice.
    pub fn with_speech(mut self, speech: Option<Box<dyn Speech>>) -> Self {
        self.speech = speech;
        self
    }

    /// Attach optional real-time PCM16 24 kHz playback for Live `VoiceOut` frames.
    pub fn with_voice_out(mut self, voice_out: Option<Box<dyn VoiceOut>>) -> Self {
        self.voice_out = voice_out;
        self
    }

    pub fn now(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    pub fn started_at(&self) -> Instant {
        self.started
    }

    pub fn stopped(&self) -> bool {
        self.stopped
    }

    /// Drain parsed overlay draw / written answer commands queued by `computer.commands`.
    pub fn drain_draws(&mut self) -> Vec<DrawCommand> {
        std::mem::take(&mut self.pending_draws)
    }

    /// Returns `true` (and clears the flag) if an `open` command succeeded since the last check.
    pub fn last_executed_open(&mut self) -> bool {
        std::mem::take(&mut self.executed_open)
    }

    /// Coordinate mapping of the most recently captured frame (frame pixels -> screen region).
    pub fn latest_mapping(&self) -> Option<Mapping> {
        self.frames.back().map(|(_, m)| *m)
    }

    /// Capture only when no frame has been sent yet or the OS backend reports
    /// a fresh frame waiting. Keeps fast polling loops near-zero cost when idle.
    pub fn capture_if_changed(&mut self) -> Result<bool, String> {
        if self.frames.is_empty() || self.b.capture.has_pending_frame() {
            self.capture_once()
        } else {
            Ok(false)
        }
    }

    fn send(&mut self, kind: &str, data: &impl Serialize) -> Result<(), String> {
        self.ids += 1;
        let text = encode(kind, self.session.as_deref(), self.now(), self.ids, data);
        self.t.send_text(text)
    }

    fn binding(&self) -> Option<TargetBinding> {
        self.cfg.scope.binding()
    }

    /// Send `session.create` and wait for `session.created`.
    pub fn start(&mut self, timeout: Duration) -> Result<SessionCreated, String> {
        let mut modes = vec![Mode::DryRun, Mode::Guide];
        if !modes.contains(&self.cfg.mode) {
            modes.push(self.cfg.mode);
        }
        let target_app = match &self.cfg.scope {
            CaptureScope::Private { name, .. } => Some(name.clone()),
            CaptureScope::FullScreen { .. } => None,
        };
        let mut capabilities = vec![CAPABILITIES[0].to_string()];
        if target_app.is_some() {
            capabilities.push(CAPABILITIES[1].to_string()); // element tables need a bound target
        }
        if self.cfg.live_capable || self.voice_out.is_some() {
            capabilities.push(CAPABILITIES[2].to_string()); // "live"
        }
        if self.voice_out.is_some() {
            capabilities.push(CAPABILITIES[3].to_string()); // "voice.out" only when playback enabled
        }
        if self.cfg.draw_capable {
            capabilities.push(CAPABILITIES[4].to_string()); // "draw"
        }
        let create = SessionCreate {
            client: self.cfg.client_name.clone(),
            displays: self.b.capture.displays(),
            modes,
            mode: self.cfg.mode,
            input_backend: if self.cfg.mode.posts_nothing() {
                "dry-run".into()
            } else {
                self.b.input.name().into()
            },
            target_app,
            capabilities,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
            platform: self.cfg.platform.clone(),
        };
        self.send(ev::SESSION_CREATE, &create)?;
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(BrainEvent::SessionCreated(c)) = self.pump(deadline - Instant::now())? {
                return Ok(c);
            }
        }
        Err("no session.created from the brain".into())
    }

    pub fn send_text(&mut self, text: &str) -> Result<(), String> {
        self.stop_speech();
        self.flush_voice_out();
        self.active_task = None;
        self.task_stopped = false;
        self.send(ev::INPUT_TEXT_APPEND, &json!({ "text": text }))
    }

    /// Ask the brain to type a written answer into the user's focused field (`answer.insert`).
    pub fn send_answer_insert(&mut self, text: &str) -> Result<(), String> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        let clipped: String = trimmed.chars().take(lines::MAX_TYPE_CHARS).collect();
        self.send(ev::ANSWER_INSERT, &AnswerInsert { text: clipped })
    }

    /// Notify the brain about user/client overlay drawing events (`draw.event`).
    pub fn send_draw_event(&mut self, kind: &str, ids: Vec<String>, by: &str) -> Result<(), String> {
        let ev_data = DrawEvent {
            kind: kind.to_string(),
            ids,
            by: Some(by.to_string()),
        };
        self.send(ev::DRAW_EVENT, &ev_data)
    }

    /// Stream one PCM16 24 kHz mono microphone chunk to the brain.
    pub fn send_audio_chunk(&mut self, pcm: &[u8]) -> Result<(), String> {
        if pcm.is_empty() {
            return Ok(());
        }
        self.audio_seq = self.audio_seq.wrapping_add(1);
        self.t.send_binary(media::encode(MediaKind::AudioIn, self.now(), self.audio_seq, pcm))
    }

    /// Finish a push-to-talk utterance and optionally include the cursor position.
    pub fn send_audio_end(&mut self, pointer: Option<Point>) -> Result<(), String> {
        let data = match pointer {
            Some(p) => json!({ "pointer": { "x": p.x, "y": p.y } }),
            None => json!({}),
        };
        self.send(ev::INPUT_AUDIO_END, &data)
    }

    /// Start hands-free Live voice mode on the brain (`speak: false` keeps replies silent on screen).
    pub fn start_live(&mut self, provider: Option<&str>, speak: bool) -> Result<(), String> {
        let data = LiveStart {
            provider: provider
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string),
            speak: Some(speak),
        };
        self.send(ev::LIVE_START, &data)
    }

    /// Stop hands-free Live voice mode on the brain and flush queued voice playback.
    pub fn stop_live(&mut self) -> Result<(), String> {
        self.flush_voice_out();
        self.send(ev::LIVE_STOP, &json!({}))
    }

    /// Reply to an interactive confirmation prompt.
    pub fn reply_confirm(&mut self, confirm_id: &str, approved: bool) -> Result<(), String> {
        self.log.push(format!("confirm reply {confirm_id}: {approved}"));
        self.send(
            ev::CONFIRM_REPLY,
            &ConfirmReply {
                confirm_id: confirm_id.to_string(),
                approved,
            },
        )
    }

    /// Silence local TTS and flush any buffered Live voice audio immediately.
    pub fn stop_speech_now(&mut self) {
        self.stop_speech();
        self.flush_voice_out();
    }

    /// Clear a previous Esc×2 kill latch so a long-lived daemon can accept new tasks.
    pub fn clear_stop(&mut self) {
        self.stopped = false;
        self.task_stopped = false;
        self.arbiter.kill.reset();
    }

    /// Update the local session mode and drive consent safely.
    pub fn set_session_mode(&mut self, mode: Mode, drive_consent: bool) {
        self.cfg.mode = mode;
        self.cfg.drive_consent = mode == Mode::Drive && drive_consent;
    }

    /// Trigger an explicit Escape-scoped NACK (used by HUD/Tray Stop button).
    pub fn send_escape_nack(&mut self) -> Result<(), String> {
        self.stop_speech();
        self.flush_voice_out();
        let released = self.release_input();
        let nack = InputNack {
            scope: NackScope::Escape,
            cmd_ids: self.in_flight.clone(),
            released,
        };
        self.send(ev::INPUT_NACK, &nack)
    }

    fn flush_voice_out(&mut self) {
        if let Some(out) = &mut self.voice_out {
            out.flush();
        }
    }

    fn stop_speech(&mut self) {
        if self.speech_pending
            && let Some(voice) = &mut self.speech
        {
            voice.stop();
            self.speech_pending = false;
        }
    }

    pub(crate) fn speaking(&mut self) -> bool {
        self.speech_pending = self.speech_pending && self.speech.as_ref().is_some_and(|v| v.speaking());
        self.speech_pending
    }

    pub(crate) fn current_task(&self, t: &TaskUpdated, request: Option<&str>) -> bool {
        // An instant command can fail before the first active update.
        match &self.active_task {
            Some(id) => id == &t.task_id,
            None => request == Some(t.title.as_str()),
        }
    }

    /// Capture and send one frame if the scope allows it, then the target's
    /// element table (Private mode). Returns whether a frame was sent.
    pub fn capture_once(&mut self) -> Result<bool, String> {
        if self.stopped || self.guard.tripped().is_some() {
            return Ok(false);
        }
        let display = self.cfg.scope.display();
        let bounds = self.b.capture.display_bounds(display).ok_or("unknown display")?;
        let windows = self.b.capture.windows();
        let plan = match privacy::plan_capture(&self.cfg.scope, bounds, &windows) {
            Ok(p) => p,
            Err(why) => {
                self.log.push(format!("no frame: {why:?}"));
                return Ok(false);
            }
        };
        let frame = self.b.capture.grab(display, &plan)?;
        if !self.guard.allow(frame.owner, self.b.probe.as_ref()) {
            self.log
                .push(format!("capture stopped: {}", self.guard.tripped().unwrap_or("guard")));
            return Ok(false);
        }
        self.seq += 1;
        let seq = self.seq;
        let size = [frame.width, frame.height];
        self.t
            .send_binary(media::encode(MediaKind::ScreenFrame, self.now(), seq, &frame.jpeg))?;
        let private = plan.keep.is_some();
        let meta = FrameMeta {
            seq,
            width: frame.width,
            height: frame.height,
            display,
            scale: frame.width as f64 / plan.region[2],
            changed_rect: None,
            region: private.then_some(plan.region),
            windows: plan.windows,
        };
        self.send(ev::FRAME_META, &meta)?;
        self.frames.push_back((
            seq,
            Mapping {
                region: plan.region,
                frame: size,
            },
        ));
        while self.frames.len() > KEEP_FRAMES {
            self.frames.pop_front();
        }
        if let Some(target) = self.binding() {
            self.send_table(target, seq, plan.region, size)?;
        }
        Ok(true)
    }

    fn send_table(&mut self, target: TargetBinding, seq: u32, region: [f64; 4], size: [u32; 2]) -> Result<(), String> {
        let tree = self.b.ax.tree(target, region, size)?;
        let (elements, truncated) = privacy::element_table(&tree, target, size);
        if self.last_table.as_ref() == Some(&(elements.clone(), size))
            && let Some((table, _)) = self.tables.back()
        {
            let table = table.clone();
            return self.send(
                ev::AX_ELEMENTS,
                &AxElements {
                    table,
                    frame_seq: seq,
                    frame: size,
                    elements: None,
                    truncated: None,
                    unchanged: Some(true),
                },
            );
        }
        self.table_serial += 1;
        let table = format!("t{}", self.table_serial);
        self.tables.push_back((table.clone(), elements.clone()));
        while self.tables.len() > KEEP_TABLES {
            self.tables.pop_front();
        }
        self.last_table = Some((elements.clone(), size));
        self.send(
            ev::AX_ELEMENTS,
            &AxElements {
                table,
                frame_seq: seq,
                frame: size,
                elements: Some(elements),
                truncated: truncated.then_some(true),
                unchanged: None,
            },
        )
    }

    /// Receive and handle at most one message.
    pub fn pump(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let event = self.receive(timeout)?;
        if let Some(event) = &event {
            self.handle(event)?;
        }
        Ok(event)
    }

    /// The one-shot CLI is done acting. Keep listening for cancellation or
    /// disconnect while the last line plays, without handling more commands.
    pub(crate) fn poll_speech(&mut self, timeout: Duration) -> Result<(), String> {
        if let Some(event @ BrainEvent::TaskUpdated(_)) = self.receive(timeout)? {
            self.handle(&event)?;
        }
        Ok(())
    }

    fn receive(&mut self, timeout: Duration) -> Result<Option<BrainEvent>, String> {
        let deadline = Instant::now() + timeout;
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            match self.t.recv(rem) {
                Ok(None) => return Ok(None),
                Ok(Some(Incoming::Binary(bytes))) => {
                    if let Ok((MediaKind::VoiceOut, _ts, _seq, payload)) = media::decode(&bytes)
                        && !self.stopped
                        && let Some(out) = &mut self.voice_out
                    {
                        out.play_pcm(payload);
                    }
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    continue;
                }
                Ok(Some(Incoming::Closed)) => {
                    self.stop_speech();
                    self.flush_voice_out();
                    return Err("brain closed the session".into());
                }
                Err(e) => {
                    self.stop_speech();
                    self.flush_voice_out();
                    return Err(e);
                }
                Ok(Some(Incoming::Text(t))) => return BrainEvent::parse(&t).map(Some),
            }
        }
    }

    fn handle(&mut self, event: &BrainEvent) -> Result<(), String> {
        match event {
            BrainEvent::SessionCreated(c) => self.session = Some(c.session.clone()),
            BrainEvent::Label(l) => self.labels.push(l.label.clone()),
            BrainEvent::Say(s) => {
                // The same line also arrives in computer.commands for acknowledgement.
                self.said.push(s.text.clone());
                let text = s.text.trim();
                if !self.stopped
                    && !self.task_stopped
                    && !text.is_empty()
                    && let Some(voice) = &mut self.speech
                {
                    if voice.speak(text).is_ok() {
                        self.speech_pending = true;
                    } else {
                        self.log.push("speech unavailable".into());
                    }
                }
            }
            BrainEvent::Error(e) => self.log.push(format!("brain error {}: {}", e.code, e.message)),
            BrainEvent::Commands(c) => {
                let mut results: Vec<CommandResult> = Vec::new();
                for (i, cmd) in c.cmds.iter().enumerate() {
                    // In flight: this command and the ones after it.
                    self.in_flight = c.cmds[i..].iter().map(|c| c.cmd_id.clone()).collect();
                    // The user moves first: a takeover or Esc twice since the
                    // last command NACKs the rest, which then never run.
                    if self.poll_user()? != Decision::Ignore {
                        let at = self.now();
                        results.extend(c.cmds[i..].iter().map(|c| CommandResult {
                            cmd_id: c.cmd_id.clone(),
                            ok: false,
                            at,
                            error: Some("bad_command: interrupted by the user".into()),
                            observed: None,
                        }));
                        break;
                    }
                    results.push(self.execute(cmd));
                }
                self.in_flight.clear();
                self.results.extend(results.iter().cloned());
                self.send(ev::COMMAND_RESULTS, &CommandResults { results })?;
            }
            BrainEvent::ConfirmRequest(r) => {
                if self.cfg.confirm == ConfirmPolicy::Interactive {
                    self.log.push(format!("confirm pending {}: {}", r.confirm_id, r.summary));
                } else {
                    let approved = self.cfg.confirm == ConfirmPolicy::Approve && !self.stopped;
                    self.log.push(format!("confirm {:?}: {}", approved, r.summary));
                    self.send(
                        ev::CONFIRM_REPLY,
                        &ConfirmReply {
                            confirm_id: r.confirm_id.clone(),
                            approved,
                        },
                    )?;
                }
            }
            BrainEvent::AxQuery(q) => {
                // Only the bound target's elements; without one, nothing (no other app is read).
                let (elements, frame) = match (self.binding(), self.frames.back().map(|(_, m)| *m)) {
                    (Some(target), Some(m)) => {
                        let tree = self.b.ax.tree(target, m.region, m.frame)?;
                        (privacy::element_table(&tree, target, m.frame).0, Some(m.frame))
                    }
                    _ => (Vec::new(), None),
                };
                let app = match &self.cfg.scope {
                    CaptureScope::Private { name, .. } => Some(name.clone()),
                    CaptureScope::FullScreen { .. } => None,
                };
                self.send(
                    ev::AX_RESULT,
                    &AxResult {
                        query_id: q.query_id.clone(),
                        app,
                        elements,
                        frame,
                    },
                )?;
            }
            // The brain republishes the whole task list, including old stops.
            BrainEvent::TaskUpdated(t) if t.state == "active" => {
                if self.active_task.is_some() && !self.current_task(t, None) {
                    self.stop_speech();
                }
                self.active_task = Some(t.task_id.clone());
                self.task_stopped = false;
            }
            BrainEvent::TaskUpdated(t)
                if t.state == "stopped"
                    && (self.current_task(t, None) || (self.active_task.is_none() && self.speech_pending)) =>
            {
                self.task_stopped = true;
                self.stop_speech();
            }
            BrainEvent::LiveActivity(a) => {
                if a.interrupted == Some(true) {
                    self.flush_voice_out();
                    self.stop_speech();
                }
            }
            BrainEvent::LiveState(s) => {
                if !s.on {
                    self.flush_voice_out();
                }
            }
            BrainEvent::LiveTranscript(_)
            | BrainEvent::InkDraw(_)
            | BrainEvent::TaskUpdated(_)
            | BrainEvent::Other(_) => {}
        }
        Ok(())
    }

    fn execute(&mut self, c: &WireCommand) -> CommandResult {
        let outcome = self.run(c);
        let at = self.now();
        match outcome {
            Ok(observed) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: true,
                at,
                error: None,
                observed: Some(observed),
            },
            Err(error) => CommandResult {
                cmd_id: c.cmd_id.clone(),
                ok: false,
                at,
                error: Some(error),
                observed: None,
            },
        }
    }

    fn run(&mut self, c: &WireCommand) -> Result<Value, String> {
        if self.stopped {
            return Err("bad_command: stopped by the user".into());
        }
        let line = lines::parse(&c.line).map_err(|e| format!("bad_command: {e}"))?;
        if let Line::Draw(draw) = line {
            self.pending_draws.push(draw);
            return Ok(json!({ "via": "overlay" }));
        }
        if !line.posts_input() {
            return Ok(json!({ "via": "noop" }));
        }
        let target = self.binding();
        safety::check_mode(self.cfg.mode, c.mode, self.cfg.drive_consent, target.is_some())?;
        if line.is_element() {
            return self.run_element(c, &line);
        }
        if matches!(&line, Line::Release { key } if key == "all") {
            if self.cfg.mode == Mode::DryRun {
                return Ok(json!({ "via": "dry-run", "planned": ["release all"] }));
            }
            let released = self.release_input();
            return Ok(json!({ "via": "hid-events", "released": released }));
        }
        if let Line::Open { target } = &line {
            return self.open(target);
        }
        let seq = c.frame_seq.or(c.seq).ok_or("no_frame_mapping")?;
        let mapping = self
            .frames
            .iter()
            .find(|(s, _)| *s == seq)
            .map(|(_, m)| *m)
            .ok_or("no_frame_mapping")?;
        let events = plan::plan(&line, &mapping)?;
        if self.cfg.mode == Mode::DryRun {
            let planned: Vec<String> = events.iter().map(ToString::to_string).collect();
            return Ok(json!({ "via": "dry-run", "planned": planned }));
        }
        match self.b.input.post(&events, self.cfg.mode, target) {
            Ok(via) => Ok(json!({ "via": via })),
            Err(e) => {
                // Part of the events may have gone out: let go of anything
                // the agent still holds before reporting the failure.
                let released = self.release_input();
                if !released.is_empty() {
                    self.log.push(format!("released after a failed post: {released:?}"));
                }
                Err(e)
            }
        }
    }

    /// Let go of every key and button the agent holds (drive mode). Returns
    /// the names released; a failure is logged, never fatal.
    pub fn release_input(&mut self) -> Vec<String> {
        if self.cfg.mode.posts_nothing() {
            return Vec::new();
        }
        match self.b.input.release_all() {
            Ok(names) => names,
            Err(e) => {
                self.log.push(format!("release failed: {e}"));
                Vec::new()
            }
        }
    }

    /// The OS user-input monitor, polled between brain messages and before
    /// every command.
    pub fn set_user_monitor(&mut self, monitor: UserMonitor) {
        self.monitor = Some(monitor);
    }

    /// Feed everything the user did since the last poll to the session.
    /// Returns the strongest decision (KillAll over Interrupt over Ignore).
    pub fn poll_user(&mut self) -> Result<Decision, String> {
        let events = match self.monitor.as_mut() {
            Some(m) => m(),
            None => return Ok(Decision::Ignore),
        };
        let mut strongest = Decision::Ignore;
        for e in events {
            match self.on_user_event(e)? {
                Decision::KillAll => strongest = Decision::KillAll,
                Decision::Interrupt if strongest == Decision::Ignore => strongest = Decision::Interrupt,
                _ => {}
            }
        }
        Ok(strongest)
    }

    /// `open "name"`: no input events. A session with a target app opens only
    /// that app (`Notepad` is `notepad.exe`). Dry-run plans it; acting modes
    /// delegate to the platform backend.
    fn open(&mut self, name: &str) -> Result<Value, String> {
        let app = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
        if let CaptureScope::Private { name: target, .. } = &self.cfg.scope
            && app(name) != app(target)
        {
            return Err("off_target_app".into());
        }
        if self.cfg.mode == Mode::DryRun {
            return Ok(json!({ "via": "dry-run", "planned": ["open"] }));
        }
        let via = self.b.input.open(name, self.cfg.mode)?;
        self.executed_open = true;
        Ok(json!({ "via": via }))
    }

    fn run_element(&mut self, c: &WireCommand, line: &Line) -> Result<Value, String> {
        let target = self.binding().ok_or("no_target_app")?;
        let r = c.element.as_ref().ok_or("bad_command: element line without a table")?;
        let n = match line {
            Line::PressElement { n } | Line::TypeElement { n, .. } | Line::FocusElement { n } => *n,
            _ => unreachable!(),
        };
        if n != r.n {
            return Err("bad_command: element id differs from the table reference".into());
        }
        let (_, table) = self.tables.iter().find(|(t, _)| *t == r.table).ok_or("stale_target")?;
        let el = table.iter().find(|e| e.n == Some(n)).cloned().ok_or("stale_target")?;
        // Re-read: the element must still be there with the same role, name and frame.
        let m = self.frames.back().map(|(_, m)| *m).ok_or("no_frame_mapping")?;
        let tree = self.b.ax.tree(target, m.region, m.frame)?;
        let (now, _) = privacy::element_table(&tree, target, m.frame);
        let same = |e: &AxElement| {
            e.role == el.role
                && (
                    e.title.as_ref(),
                    e.label.as_ref(),
                    e.placeholder.as_ref(),
                    e.id.as_ref(),
                ) == (
                    el.title.as_ref(),
                    el.label.as_ref(),
                    el.placeholder.as_ref(),
                    el.id.as_ref(),
                )
                && (e.x - el.x).abs() <= 1
                && (e.y - el.y).abs() <= 1
                && (e.w - el.w).abs() <= 1
                && (e.h - el.h).abs() <= 1
        };
        let current = now.into_iter().find(same).ok_or("stale_target")?;
        let action = match line {
            Line::PressElement { .. } => AxAction::Press,
            Line::FocusElement { .. } => AxAction::Focus,
            Line::TypeElement { text, .. } => AxAction::Insert(text.clone()),
            _ => unreachable!(),
        };
        if current.enabled == Some(false) && action != AxAction::Focus {
            return Err("element_disabled".into());
        }
        let read_back = json!({ "role": current.role, "title": current.title, "label": current.label });
        if self.cfg.mode == Mode::DryRun {
            let verb = match action {
                AxAction::Press => "press",
                AxAction::Focus => "focus",
                AxAction::Insert(_) => "insert",
            };
            return Ok(json!({ "via": "dry-run", "planned": [format!("ax {verb} #{n}")], "element": read_back }));
        }
        let via = self.b.ax.act(target, &current, &action)?;
        Ok(json!({ "via": via, "element": read_back }))
    }

    /// Feed one user input event from the OS monitor. Esc twice stops the
    /// session for good; other user input NACKs what is in flight.
    ///
    /// Takeover follows the macOS client: it applies while commands are in
    /// flight or the agent holds a key or button, and not in background or
    /// guide mode (the user keeps working elsewhere there). Esc twice applies
    /// in every mode. Both let go of whatever the agent holds.
    pub fn on_user_event(&mut self, e: UserEvent) -> Result<Decision, String> {
        let interrupts = !matches!(self.cfg.mode, Mode::Background | Mode::Guide);
        let busy = interrupts && (!self.in_flight.is_empty() || !self.b.input.held().is_empty());
        let d = self.arbiter.observe(e, busy);
        let scope = match d {
            Decision::Ignore => return Ok(d),
            Decision::Interrupt => NackScope::UserInput,
            Decision::KillAll => {
                self.stopped = true;
                NackScope::Escape
            }
        };
        self.stop_speech();
        self.flush_voice_out();
        let released = self.release_input();
        let nack = InputNack {
            scope,
            cmd_ids: self.in_flight.clone(),
            released,
        };
        self.send(ev::INPUT_NACK, &nack)?;
        Ok(d)
    }

    /// `client.state` with the pointer and held keys. `frontmost` is the
    /// frontmost app instance; only the target's name is ever sent.
    pub fn send_state(
        &mut self,
        held: Vec<String>,
        pointer: Point,
        frontmost: Option<TargetBinding>,
    ) -> Result<(), String> {
        let state = ClientState {
            held,
            frontmost_app: privacy::frontmost_for_wire(frontmost, &self.cfg.scope),
            pointer,
            drive_consent: (self.cfg.mode == Mode::Drive).then_some(self.cfg.drive_consent),
        };
        self.send(ev::CLIENT_STATE, &state)
    }
}

/// Exit, an error or a panic: never leave a key or button down.
impl<T: Transport> Drop for Client<T> {
    fn drop(&mut self) {
        let _ = self.release_input();
        self.stop_speech();
        self.flush_voice_out();
    }
}
