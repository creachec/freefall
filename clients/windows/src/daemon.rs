//! Long-lived Windows daemon & Skydive voice session loop.
//!
//! Keeps a persistent, auto-reconnecting WebSocket session to the Freefall
//! brain for MCP + live voice + push-to-talk + floating Skydive HUD + Tray.
//! Double-Escape cancels the active task/live voice and immediately clears the
//! kill latch so the daemon stays ready for the next command.

use std::thread;
use std::time::{Duration, Instant};

use freefall_client_core::fakes;
use freefall_client_core::plan::Mapping;
use freefall_client_core::privacy::{ProcessProbe, TargetBinding};
use freefall_client_core::protocol::{BrainEvent, InkDraw, Mode, Point};
use freefall_client_core::runner::{self, Args, FAKE_TARGET};
use freefall_client_core::safety::{ConfirmPolicy, Decision};
use freefall_client_core::session::{Client, ClientConfig};
use freefall_client_core::transport::{Transport, WsTransport};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::WindowsAndMessaging::{
    GetCursorPos, GetForegroundWindow, GetWindowThreadProcessId,
};

use crate::audio_win::{WinMic, WinVoiceOut};
use crate::hook_win::{HotkeyEvent, WinInputMonitor};
use crate::hud_api::{ConfirmView, HudAction, HudHandle, HudPhase, HudUpdate, InkDrawItem, NullHud};
use crate::proc::WinProbe;

const PUMP_SLICE: Duration = Duration::from_millis(12);
const MIC_HUD_INTERVAL: Duration = Duration::from_millis(40);
const STATE_INTERVAL: Duration = Duration::from_millis(500);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

fn cursor_point() -> Option<Point> {
    let mut pt = POINT::default();
    unsafe { GetCursorPos(&mut pt) }
        .ok()
        .map(|()| Point { x: f64::from(pt.x), y: f64::from(pt.y) })
}

fn frontmost_binding() -> Option<TargetBinding> {
    let hwnd = unsafe { GetForegroundWindow() };
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
    let start_time = WinProbe.start_time(pid)?;
    Some(TargetBinding { pid, start_time })
}

fn mode_label_pt(mode: Mode) -> &'static str {
    match mode {
        Mode::DryRun => "Simulação",
        Mode::Guide => "Guia",
        Mode::Background => "Segundo plano",
        Mode::Drive => "Drive",
    }
}

pub(crate) fn phase_from_label(label: &str, live_active: bool) -> Option<HudPhase> {
    match label.trim().to_ascii_lowercase().as_str() {
        "listening" | "ouvindo" => Some(HudPhase::Listening),
        "thinking" | "pensando" => Some(HudPhase::Thinking),
        "working" | "acting" | "executando" => Some(HudPhase::Acting),
        "paused" | "waiting for you" | "pausado" | "aguardando" => Some(HudPhase::Paused),
        "idle" | "em espera" => Some(if live_active { HudPhase::Listening } else { HudPhase::Idle }),
        "done" | "pronto" => Some(HudPhase::Done),
        "error" | "erro" => Some(HudPhase::Error),
        _ => None,
    }
}

pub(crate) fn ink_to_item(ink: &InkDraw, mapping: Option<Mapping>) -> InkDrawItem {
    let kind = if ink.shape.trim().is_empty() {
        "rect".to_string()
    } else {
        ink.shape.clone()
    };
    let mut x = ink.param_f64("x").or_else(|| ink.param_f64("x1")).or(ink.x).unwrap_or(0.0);
    let mut y = ink.param_f64("y").or_else(|| ink.param_f64("y1")).or(ink.y).unwrap_or(0.0);
    let mut x2 = ink.param_f64("x2").or(ink.x2);
    let mut y2 = ink.param_f64("y2").or(ink.y2);
    let mut w = ink.param_f64("w").or_else(|| ink.param_f64("width")).or(ink.w);
    let mut h = ink.param_f64("h").or_else(|| ink.param_f64("height")).or(ink.h);
    let mut radius = ink.param_f64("radius").or_else(|| ink.param_f64("r")).or(ink.radius);

    // Brain `tool_find` sends `shape="circle"` with a bounding box `{x, y, w, h}`
    // rather than center + radius; convert to center + radius for the HUD SDF ring.
    if kind.eq_ignore_ascii_case("circle") && radius.is_none()
        && let (Some(bw), Some(bh)) = (w, h)
    {
        x += bw * 0.5;
        y += bh * 0.5;
        radius = Some(bw.max(bh) * 0.5);
    }

    let is_unit = |v: f64| (0.0..=1.0).contains(&v);
    let unit_coords = is_unit(x)
        && is_unit(y)
        && x2.is_none_or(is_unit)
        && y2.is_none_or(is_unit)
        && w.is_none_or(is_unit)
        && h.is_none_or(is_unit)
        && radius.is_none_or(is_unit);

    if !unit_coords
        && let Some(m) = mapping
        && m.frame[0] > 0
        && m.frame[1] > 0
    {
        let sx = m.region[2] / f64::from(m.frame[0]);
        let sy = m.region[3] / f64::from(m.frame[1]);
        x = m.region[0] + x * sx;
        y = m.region[1] + y * sy;
        x2 = x2.map(|v| m.region[0] + v * sx);
        y2 = y2.map(|v| m.region[1] + v * sy);
        w = w.map(|v| v * sx);
        h = h.map(|v| v * sy);
        radius = radius.map(|v| v * sx.min(sy));
    }

    InkDrawItem {
        kind,
        x,
        y,
        x2,
        y2,
        w,
        h,
        radius,
        text: ink.param_str("text").map(str::to_string).or_else(|| ink.text.clone()),
        color: ink.color.clone(),
        ttl_s: ink.ttl_seconds(),
    }
}

struct LiveControl<'a> {
    hud: &'a dyn HudHandle,
    provider: Option<&'a str>,
    mic: &'a mut Option<WinMic>,
    live_active: &'a mut bool,
    live_wanted: &'a mut bool,
    ptt_active: &'a mut bool,
    active_confirm: &'a mut Option<String>,
}

impl LiveControl<'_> {
    fn start_live<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), String> {
        client.clear_stop();
        if self.mic.is_none() {
            match WinMic::start() {
                Ok(m) => *self.mic = Some(m),
                Err(e) => {
                    *self.live_active = false;
                    *self.live_wanted = false;
                    self.hud.update(HudUpdate::LiveActive(false));
                    self.hud.update(HudUpdate::Phase(HudPhase::Error));
                    self.hud.update(HudUpdate::Label {
                        label: "Sem microfone".into(),
                        detail: Some(e),
                    });
                    return Ok(());
                }
            }
        }
        client.start_live(self.provider)?;
        *self.live_active = true;
        *self.live_wanted = true;
        self.hud.update(HudUpdate::LiveActive(true));
        self.hud.update(HudUpdate::Phase(HudPhase::Listening));
        self.hud.update(HudUpdate::Label {
            label: "Ouvindo".into(),
            detail: self.provider.map(str::to_string),
        });
        Ok(())
    }

    fn stop_live<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), String> {
        if *self.live_active {
            client.stop_live()?;
            *self.live_active = false;
        }
        *self.live_wanted = false;
        if !*self.ptt_active {
            *self.mic = None;
            self.hud.update(HudUpdate::MicLevel(0.0));
        }
        self.hud.update(HudUpdate::LiveActive(false));
        self.hud.update(HudUpdate::Phase(HudPhase::Idle));
        self.hud.update(HudUpdate::Label {
            label: "Em espera".into(),
            detail: None,
        });
        Ok(())
    }

    fn toggle_live<T: Transport>(&mut self, client: &mut Client<T>) -> Result<(), String> {
        if *self.live_active {
            self.stop_live(client)
        } else {
            self.start_live(client)
        }
    }

    fn kill_cleanup<T: Transport>(&mut self, client: &mut Client<T>, label: &str) {
        if *self.live_active {
            let _ = client.stop_live();
            *self.live_active = false;
        }
        *self.live_wanted = false;
        *self.ptt_active = false;
        *self.mic = None;
        *self.active_confirm = None;
        self.hud.update(HudUpdate::ConfirmClear);
        self.hud.update(HudUpdate::InkClear);
        self.hud.update(HudUpdate::LiveActive(false));
        self.hud.update(HudUpdate::MicLevel(0.0));
        self.hud.update(HudUpdate::Phase(HudPhase::Idle));
        self.hud.update(HudUpdate::Label {
            label: label.into(),
            detail: None,
        });
        client.clear_stop();
    }
}

/// Translate one brain event into HUD updates and daemon state changes.
/// Returns `true` when the event executed commands (prompting an immediate frame refresh).
#[allow(clippy::too_many_arguments)]
pub(crate) fn apply_brain_event(
    event: BrainEvent,
    hud: &dyn HudHandle,
    confirm_policy: ConfirmPolicy,
    mapping: Option<Mapping>,
    live_active: &mut bool,
    ptt_active: bool,
    mic: &mut Option<WinMic>,
    active_confirm: &mut Option<String>,
) -> bool {
    match event {
        BrainEvent::Label(l) => {
            if let Some(phase) = phase_from_label(&l.label, *live_active) {
                hud.update(HudUpdate::Phase(phase));
            }
            hud.update(HudUpdate::Label { label: l.label, detail: l.detail });
            false
        }
        BrainEvent::Commands(_) => {
            hud.update(HudUpdate::Phase(HudPhase::Acting));
            true
        }
        BrainEvent::ConfirmRequest(r) => {
            if confirm_policy == ConfirmPolicy::Interactive {
                *active_confirm = Some(r.confirm_id.clone());
                hud.update(HudUpdate::Phase(HudPhase::Paused));
                hud.update(HudUpdate::ConfirmShow(ConfirmView {
                    confirm_id: r.confirm_id,
                    summary: r.summary,
                    countdown_s: r.countdown_s,
                }));
            }
            false
        }
        BrainEvent::Say(s) => {
            hud.update(HudUpdate::Say(s.text));
            false
        }
        BrainEvent::Error(e) => {
            hud.update(HudUpdate::Phase(HudPhase::Error));
            hud.update(HudUpdate::Label {
                label: format!("Erro: {}", e.code),
                detail: Some(e.message),
            });
            false
        }
        BrainEvent::TaskUpdated(t) => {
            match t.state.as_str() {
                "active" => hud.update(HudUpdate::Phase(HudPhase::Thinking)),
                "done" => hud.update(HudUpdate::Phase(if *live_active {
                    HudPhase::Listening
                } else {
                    HudPhase::Done
                })),
                "stopped" => hud.update(HudUpdate::Phase(if *live_active {
                    HudPhase::Listening
                } else {
                    HudPhase::Idle
                })),
                _ => {}
            }
            false
        }
        BrainEvent::LiveState(s) => {
            *live_active = s.on;
            hud.update(HudUpdate::LiveActive(s.on));
            if s.on {
                hud.update(HudUpdate::Phase(HudPhase::Listening));
                hud.update(HudUpdate::Label {
                    label: "Ouvindo".into(),
                    detail: s.provider,
                });
            } else {
                if !ptt_active {
                    *mic = None;
                    hud.update(HudUpdate::MicLevel(0.0));
                }
                let detail = s.error.or(s.reason);
                if detail.is_some() {
                    hud.update(HudUpdate::Phase(HudPhase::Error));
                    hud.update(HudUpdate::Label {
                        label: "Voz encerrada".into(),
                        detail,
                    });
                } else {
                    hud.update(HudUpdate::Phase(HudPhase::Idle));
                    hud.update(HudUpdate::Label {
                        label: "Em espera".into(),
                        detail: None,
                    });
                }
            }
            false
        }
        BrainEvent::LiveTranscript(t) => {
            hud.update(HudUpdate::Transcript { role: t.role, text: t.text });
            false
        }
        BrainEvent::LiveActivity(a) => {
            if a.interrupted == Some(true)
                || (a.who.as_deref() == Some("user") && a.active == Some(true))
                || a.listening == Some(true)
            {
                hud.update(HudUpdate::Phase(HudPhase::Listening));
            } else if (a.who.as_deref() == Some("agent") && a.active == Some(true))
                || a.speaking == Some(true)
            {
                hud.update(HudUpdate::Phase(HudPhase::Acting));
            }
            false
        }
        BrainEvent::InkDraw(ink) => {
            if ink.is_clear() {
                hud.update(HudUpdate::InkClear);
            } else {
                hud.update(HudUpdate::InkAdd(ink_to_item(&ink, mapping)));
            }
            false
        }
        BrainEvent::SessionCreated(_) | BrainEvent::AxQuery(_) | BrainEvent::Other(_) => false,
    }
}

/// Sleep up to `delay` while keeping HUD actions responsive (e.g., Quit while disconnected).
fn wait_reconnect(
    delay: Duration,
    hud: &dyn HudHandle,
    a: &Args,
    has_hooks: bool,
    current_mode: &mut Mode,
    live_wanted: &mut bool,
    quit: &mut bool,
) {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline && !*quit {
        for act in hud.drain_actions() {
            match act {
                HudAction::Quit => {
                    *quit = true;
                    break;
                }
                HudAction::ToggleLive => {
                    *live_wanted = !*live_wanted;
                    hud.update(HudUpdate::LiveActive(*live_wanted));
                }
                HudAction::SwitchMode(m) => {
                    if can_switch_mode(m, a, has_hooks, hud, *current_mode) {
                        *current_mode = m;
                        hud.update(HudUpdate::ModeChanged(m));
                    }
                }
                HudAction::StopNow
                | HudAction::SubmitText(_)
                | HudAction::ConfirmReply { .. } => {}
            }
        }
        if !*quit {
            thread::sleep(Duration::from_millis(40));
        }
    }
}

fn can_switch_mode(
    target: Mode,
    a: &Args,
    has_hooks: bool,
    hud: &dyn HudHandle,
    current: Mode,
) -> bool {
    if target == Mode::Drive && (!a.allow_drive || (!a.fake && !has_hooks)) {
        hud.update(HudUpdate::Label {
            label: "Drive bloqueado".into(),
            detail: Some("Inicie com --allow-drive e hooks ativos".into()),
        });
        hud.update(HudUpdate::ModeChanged(current));
        return false;
    }
    if target == Mode::Background && a.private.is_none() {
        hud.update(HudUpdate::Label {
            label: "Background requer --private".into(),
            detail: None,
        });
        hud.update(HudUpdate::ModeChanged(current));
        return false;
    }
    true
}

/// Run the persistent Windows daemon + Skydive voice session loop.
pub fn run_daemon(a: &Args) -> Result<(), String> {
    crate::wnd::dpi_aware();

    let monitor = if a.fake {
        None
    } else {
        match WinInputMonitor::start() {
            Ok(mon) => Some(mon),
            Err(e) if a.mode == Mode::Drive => {
                return Err(format!("Drive mode refused without active safety hooks: {e}"));
            }
            Err(e) => {
                eprintln!("warning: Windows input hooks unavailable: {e}");
                None
            }
        }
    };
    let has_hooks = monitor.is_some();

    let hud: Box<dyn HudHandle> = if a.hud_enabled() {
        crate::hud_win::start(a.mode, a.live_voice)?
    } else {
        Box::new(NullHud)
    };

    let mut current_mode = a.mode;
    let mut live_wanted = a.live_voice;
    let mut pending_initial_text = a.text.clone();
    let mut quit = false;
    let refresh = Duration::from_millis(a.frame_interval_ms);

    while !quit {
        let backends = if a.fake {
            fakes::backends(a.private.as_ref().map(|_| FAKE_TARGET)).0
        } else {
            crate::real_backends()?
        };

        let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
        cfg.mode = current_mode;
        cfg.drive_consent = current_mode == Mode::Drive && a.allow_drive;
        cfg.confirm = if a.hud_enabled() && a.confirm != ConfirmPolicy::Approve {
            ConfirmPolicy::Interactive
        } else {
            a.confirm
        };
        cfg.live_capable = true;
        if let Some(name) = &a.private {
            cfg.scope = runner::private_scope(name, backends.capture.as_ref())?;
        }

        let transport = match WsTransport::connect(&a.brain, Duration::from_secs(2)) {
            Ok(t) => t,
            Err(e) => {
                hud.update(HudUpdate::Phase(HudPhase::Paused));
                hud.update(HudUpdate::Label {
                    label: "Conectando ao cérebro...".into(),
                    detail: Some(e),
                });
                wait_reconnect(
                    RECONNECT_DELAY,
                    hud.as_ref(),
                    a,
                    has_hooks,
                    &mut current_mode,
                    &mut live_wanted,
                    &mut quit,
                );
                continue;
            }
        };

        let speech = a.system_speech().then(crate::speech::system).flatten();
        let voice_out: Option<Box<dyn freefall_client_core::backend::VoiceOut>> =
            Some(Box::new(WinVoiceOut::new()));
        let mut client = Client::new(cfg, transport, backends)
            .with_speech(speech)
            .with_voice_out(voice_out);

        let created = match client.start(Duration::from_secs(5)) {
            Ok(c) => c,
            Err(e) => {
                hud.update(HudUpdate::Phase(HudPhase::Paused));
                hud.update(HudUpdate::Label {
                    label: "Conectando ao cérebro...".into(),
                    detail: Some(e),
                });
                wait_reconnect(
                    RECONNECT_DELAY,
                    hud.as_ref(),
                    a,
                    has_hooks,
                    &mut current_mode,
                    &mut live_wanted,
                    &mut quit,
                );
                continue;
            }
        };

        println!("session {} with {}", created.session, created.brain);
        hud.update(HudUpdate::ModeChanged(current_mode));
        hud.update(HudUpdate::Phase(HudPhase::Idle));
        hud.update(HudUpdate::Label {
            label: "Conectado".into(),
            detail: created.provider.clone(),
        });

        let _ = client.capture_once();
        let ptr = cursor_point().unwrap_or(Point { x: 0.0, y: 0.0 });
        let _ = client.send_state(Vec::new(), ptr, frontmost_binding());

        let mut mic: Option<WinMic> = None;
        let mut live_active = false;
        let mut ptt_active = false;
        let mut ptt_sent_audio = false;
        let mut active_confirm: Option<String> = None;
        let mut reconnect_now = false;
        let mut last_frame = Instant::now();
        let mut last_state = Instant::now();
        let mut last_mic_hud = Instant::now();

        if let Some(text) = pending_initial_text.take() {
            if client.send_text(&text).is_ok() {
                hud.update(HudUpdate::Phase(HudPhase::Thinking));
                hud.update(HudUpdate::Label {
                    label: "Pensando".into(),
                    detail: Some(text),
                });
            }
        }

        if live_wanted {
            let mut ctrl = LiveControl {
                hud: hud.as_ref(),
                provider: a.live_provider.as_deref(),
                mic: &mut mic,
                live_active: &mut live_active,
                live_wanted: &mut live_wanted,
                ptt_active: &mut ptt_active,
                active_confirm: &mut active_confirm,
            };
            if ctrl.start_live(&mut client).is_err() {
                reconnect_now = true;
            }
        }

        while !quit && !reconnect_now {
            let tick_start = Instant::now();

            // 1. OS low-level input safety monitor (Esc×2 KillAll + user takeover)
            if let Some(mon) = &monitor {
                for ev in mon.drain(client.started_at()) {
                    match client.on_user_event(ev) {
                        Ok(Decision::KillAll) => {
                            let mut ctrl = LiveControl {
                                hud: hud.as_ref(),
                                provider: a.live_provider.as_deref(),
                                mic: &mut mic,
                                live_active: &mut live_active,
                                live_wanted: &mut live_wanted,
                                ptt_active: &mut ptt_active,
                                active_confirm: &mut active_confirm,
                            };
                            ctrl.kill_cleanup(&mut client, "Parado (Esc×2)");
                        }
                        Ok(Decision::Interrupt) => {
                            hud.update(HudUpdate::Label {
                                label: "Interrompido".into(),
                                detail: None,
                            });
                        }
                        Ok(Decision::Ignore) => {}
                        Err(_) => {
                            reconnect_now = true;
                            break;
                        }
                    }
                }
            }
            if reconnect_now {
                break;
            }

            // 2. Global hotkeys (PTT, Live toggle, quick text, single-Esc silence)
            if let Some(mon) = &monitor {
                for hk in mon.drain_hotkeys() {
                    match hk {
                        HotkeyEvent::SingleEscape => {
                            client.stop_speech_now();
                            hud.update(HudUpdate::InkClear);
                        }
                        HotkeyEvent::ToggleLive => {
                            let mut ctrl = LiveControl {
                                hud: hud.as_ref(),
                                provider: a.live_provider.as_deref(),
                                mic: &mut mic,
                                live_active: &mut live_active,
                                live_wanted: &mut live_wanted,
                                ptt_active: &mut ptt_active,
                                active_confirm: &mut active_confirm,
                            };
                            if ctrl.toggle_live(&mut client).is_err() {
                                reconnect_now = true;
                                break;
                            }
                        }
                        HotkeyEvent::PttDown => {
                            client.clear_stop();
                            client.stop_speech_now();
                            if live_active {
                                let _ = client.stop_live();
                                live_active = false;
                                live_wanted = false;
                                hud.update(HudUpdate::LiveActive(false));
                            }
                            if mic.is_none() {
                                match WinMic::start() {
                                    Ok(m) => mic = Some(m),
                                    Err(e) => {
                                        hud.update(HudUpdate::Phase(HudPhase::Error));
                                        hud.update(HudUpdate::Label {
                                            label: "Sem microfone".into(),
                                            detail: Some(e),
                                        });
                                        continue;
                                    }
                                }
                            }
                            ptt_active = true;
                            ptt_sent_audio = false;
                            hud.update(HudUpdate::Phase(HudPhase::Listening));
                            hud.update(HudUpdate::Label {
                                label: "Ouvindo (PTT)".into(),
                                detail: None,
                            });
                        }
                        HotkeyEvent::PttUp => {
                            if !ptt_active {
                                continue;
                            }
                            ptt_active = false;
                            if let Some(m) = &mic {
                                for chunk in m.drain_chunks() {
                                    ptt_sent_audio = true;
                                    if client.send_audio_chunk(&chunk).is_err() {
                                        reconnect_now = true;
                                        break;
                                    }
                                }
                            }
                            if !live_active {
                                mic = None;
                                hud.update(HudUpdate::MicLevel(0.0));
                            }
                            if reconnect_now {
                                break;
                            }
                            if ptt_sent_audio {
                                if client.send_audio_end(cursor_point()).is_err() {
                                    reconnect_now = true;
                                    break;
                                }
                                hud.update(HudUpdate::Phase(HudPhase::Thinking));
                                hud.update(HudUpdate::Label {
                                    label: "Pensando".into(),
                                    detail: None,
                                });
                            } else {
                                hud.update(HudUpdate::Phase(HudPhase::Idle));
                                hud.update(HudUpdate::Label {
                                    label: "Em espera".into(),
                                    detail: None,
                                });
                            }
                            ptt_sent_audio = false;
                        }
                        HotkeyEvent::ToggleTextInput => {
                            hud.update(HudUpdate::ToggleTextInput);
                        }
                    }
                }
            }
            if reconnect_now {
                break;
            }

            // 3. HUD & System Tray actions
            for action in hud.drain_actions() {
                match action {
                    HudAction::ToggleLive => {
                        let mut ctrl = LiveControl {
                            hud: hud.as_ref(),
                            provider: a.live_provider.as_deref(),
                            mic: &mut mic,
                            live_active: &mut live_active,
                            live_wanted: &mut live_wanted,
                            ptt_active: &mut ptt_active,
                            active_confirm: &mut active_confirm,
                        };
                        if ctrl.toggle_live(&mut client).is_err() {
                            reconnect_now = true;
                            break;
                        }
                    }
                    HudAction::StopNow => {
                        let _ = client.send_escape_nack();
                        let mut ctrl = LiveControl {
                            hud: hud.as_ref(),
                            provider: a.live_provider.as_deref(),
                            mic: &mut mic,
                            live_active: &mut live_active,
                            live_wanted: &mut live_wanted,
                            ptt_active: &mut ptt_active,
                            active_confirm: &mut active_confirm,
                        };
                        ctrl.kill_cleanup(&mut client, "Parado");
                    }
                    HudAction::SubmitText(text) => {
                        let trimmed = text.trim();
                        if !trimmed.is_empty() {
                            client.clear_stop();
                            let _ = client.capture_if_changed();
                            if client.send_text(trimmed).is_err() {
                                reconnect_now = true;
                                break;
                            }
                            hud.update(HudUpdate::Phase(HudPhase::Thinking));
                            hud.update(HudUpdate::Label {
                                label: "Pensando".into(),
                                detail: Some(trimmed.to_string()),
                            });
                        }
                    }
                    HudAction::ConfirmReply { confirm_id, approved } => {
                        if client.reply_confirm(&confirm_id, approved).is_err() {
                            reconnect_now = true;
                            break;
                        }
                        if active_confirm.as_deref() == Some(confirm_id.as_str()) {
                            active_confirm = None;
                        }
                        hud.update(HudUpdate::ConfirmClear);
                    }
                    HudAction::SwitchMode(new_mode) => {
                        if can_switch_mode(new_mode, a, has_hooks, hud.as_ref(), current_mode)
                            && new_mode != current_mode
                        {
                            current_mode = new_mode;
                            client.set_session_mode(new_mode, new_mode == Mode::Drive && a.allow_drive);
                            hud.update(HudUpdate::ModeChanged(new_mode));
                            hud.update(HudUpdate::Label {
                                label: format!("Modo: {}", mode_label_pt(new_mode)),
                                detail: None,
                            });
                            // Re-create the session so the brain adopts the new mode cleanly.
                            reconnect_now = true;
                            break;
                        }
                    }
                    HudAction::Quit => {
                        if live_active {
                            let _ = client.stop_live();
                        }
                        mic = None;
                        hud.update(HudUpdate::Shutdown);
                        quit = true;
                        break;
                    }
                }
            }
            if quit || reconnect_now {
                break;
            }

            // 4. Stream microphone chunks and update HUD meter (~25 Hz)
            if let Some(m) = &mic {
                for chunk in m.drain_chunks() {
                    if ptt_active {
                        ptt_sent_audio = true;
                    }
                    if client.send_audio_chunk(&chunk).is_err() {
                        reconnect_now = true;
                        break;
                    }
                }
                if !reconnect_now && last_mic_hud.elapsed() >= MIC_HUD_INTERVAL {
                    hud.update(HudUpdate::MicLevel(m.level()));
                    last_mic_hud = Instant::now();
                }
            }
            if reconnect_now {
                break;
            }

            // 5. Pump incoming brain events (12 ms slice, draining any immediate bursts)
            let mut acted = false;
            let mut slice = PUMP_SLICE;
            for _ in 0..16 {
                match client.pump(slice) {
                    Ok(Some(ev)) => {
                        if apply_brain_event(
                            ev,
                            hud.as_ref(),
                            client.cfg.confirm,
                            client.latest_mapping(),
                            &mut live_active,
                            ptt_active,
                            &mut mic,
                            &mut active_confirm,
                        ) {
                            acted = true;
                        }
                        if tick_start.elapsed() >= Duration::from_millis(16) {
                            break;
                        }
                        slice = Duration::from_millis(1);
                    }
                    Ok(None) => break,
                    Err(e) => {
                        hud.update(HudUpdate::Phase(HudPhase::Paused));
                        hud.update(HudUpdate::LiveActive(false));
                        hud.update(HudUpdate::MicLevel(0.0));
                        hud.update(HudUpdate::ConfirmClear);
                        hud.update(HudUpdate::Label {
                            label: "Reconectando ao cérebro...".into(),
                            detail: Some(e),
                        });
                        reconnect_now = true;
                        break;
                    }
                }
            }
            if reconnect_now {
                break;
            }

            // 6. Refresh screen frames on acted commands or configured cadence
            if acted || last_frame.elapsed() >= refresh {
                if client.capture_if_changed().is_err() {
                    reconnect_now = true;
                    break;
                }
                last_frame = Instant::now();
            }

            // 7. Periodic pointer + frontmost app state every 500 ms
            if last_state.elapsed() >= STATE_INTERVAL {
                let ptr = cursor_point().unwrap_or(Point { x: 0.0, y: 0.0 });
                if client.send_state(Vec::new(), ptr, frontmost_binding()).is_err() {
                    reconnect_now = true;
                    break;
                }
                last_state = Instant::now();
            }

            // Keep idle tick gentle if transport returned immediately.
            let elapsed = tick_start.elapsed();
            if elapsed < Duration::from_millis(4) {
                thread::sleep(Duration::from_millis(4) - elapsed);
            }
        }

        drop(mic);
        drop(client);
        if !quit && reconnect_now {
            // Short pause before reconnecting unless we are switching modes intentionally.
            wait_reconnect(
                Duration::from_millis(250),
                hud.as_ref(),
                a,
                has_hooks,
                &mut current_mode,
                &mut live_wanted,
                &mut quit,
            );
        }
    }

    hud.update(HudUpdate::Shutdown);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use freefall_client_core::protocol::{
        ConfirmRequest, ErrorEvent, InkDraw, LabelUpdated, LiveActivity, LiveState, LiveTranscript,
        Say,
    };
    use std::sync::Mutex;

    #[derive(Default)]
    struct RecordingHud {
        updates: Mutex<Vec<HudUpdate>>,
    }

    impl HudHandle for RecordingHud {
        fn update(&self, msg: HudUpdate) {
            self.updates.lock().unwrap().push(msg);
        }
        fn drain_actions(&self) -> Vec<HudAction> {
            Vec::new()
        }
    }

    #[test]
    fn translates_brain_events_into_hud_updates() {
        let hud = RecordingHud::default();
        let mut live = false;
        let mut mic: Option<WinMic> = None;
        let mut confirm: Option<String> = None;

        let mapping = Some(Mapping { region: [0.0, 0.0, 2560.0, 1440.0], frame: [1280, 720] });

        apply_brain_event(
            BrainEvent::LiveState(LiveState {
                on: true,
                provider: Some("local".into()),
                ..Default::default()
            }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );
        assert!(live);

        apply_brain_event(
            BrainEvent::LiveTranscript(LiveTranscript {
                role: "user".into(),
                text: "abrir calculadora".into(),
                final_flag: Some(true),
            }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::ConfirmRequest(ConfirmRequest {
                confirm_id: "c42".into(),
                cmd_id: Some("cmd1".into()),
                summary: "enviar mensagem".into(),
                countdown_s: 60.0,
            }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );
        assert_eq!(confirm.as_deref(), Some("c42"));

        let ink_event = BrainEvent::parse(
            r##"{"type":"ink.draw","data":{"shape":"circle","params":{"x":100,"y":200,"w":28,"h":28},"color":"#4285ff","ttl_ms":900}}"##,
        )
        .unwrap();
        apply_brain_event(
            ink_event,
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::InkDraw(InkDraw { shape: "clear".into(), ..Default::default() }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::Say(Say { text: "Pronto".into() }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::Label(LabelUpdated { label: "Working".into(), detail: None }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::LiveActivity(LiveActivity {
                who: Some("agent".into()),
                active: Some(false),
                interrupted: Some(true),
                ..Default::default()
            }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        apply_brain_event(
            BrainEvent::Error(ErrorEvent {
                code: "audio".into(),
                message: "falha".into(),
            }),
            &hud,
            ConfirmPolicy::Interactive,
            mapping,
            &mut live,
            false,
            &mut mic,
            &mut confirm,
        );

        let updates = hud.updates.lock().unwrap();
        assert!(updates.contains(&HudUpdate::LiveActive(true)));
        assert!(updates.contains(&HudUpdate::Transcript {
            role: "user".into(),
            text: "abrir calculadora".into(),
        }));
        assert!(updates.contains(&HudUpdate::ConfirmShow(ConfirmView {
            confirm_id: "c42".into(),
            summary: "enviar mensagem".into(),
            countdown_s: 60.0,
        })));
        // Circle bbox (100,200,28,28) -> center (114,214), r=14 -> scaled 2x to (228,428), r=28.
        assert!(updates.contains(&HudUpdate::InkAdd(InkDrawItem {
            kind: "circle".into(),
            x: 228.0,
            y: 428.0,
            x2: None,
            y2: None,
            w: Some(56.0),
            h: Some(56.0),
            radius: Some(28.0),
            text: None,
            color: Some("#4285ff".into()),
            ttl_s: 0.9,
        })));
        assert!(updates.contains(&HudUpdate::InkClear));
        assert!(updates.contains(&HudUpdate::Say("Pronto".into())));
        assert!(updates.contains(&HudUpdate::Phase(HudPhase::Acting)));
        assert!(updates.contains(&HudUpdate::Phase(HudPhase::Error)));
    }
}
