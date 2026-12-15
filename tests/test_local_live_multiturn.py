"""Regression tests for multi-turn LocalLiveAgent voice, barge-in without busy/stale-frame
deadlocks, EnergyVAD noise clamp, LocalWhisperSTT prompt safety, and Windows silent on-screen
reply sessions with Portuguese language hint, open "App Name", answer "...", and TASK_HISTORY."""

from __future__ import annotations

import array
import asyncio
import json
import math
from io import BytesIO

import pytest
from PIL import Image

from freefall.audio.stt import LocalWhisperSTT, voice_stays_local
from freefall.audio.vad import EnergyVAD, rms_dbfs
from freefall.brain.loop import Brain, BrainConfig
from freefall.capture.ring import FrameRing
from freefall.clock import SessionClock
from freefall.config import Config
from freefall.decide.fake import FakeDecider
from freefall.live.local_live import LocalLiveAgent
from freefall.providers.fake import FakeProvider
from freefall.safety.gate import SafetyGate
from freefall.safety.killswitch import KillSwitch
from freefall.server import Hub
from freefall.server.session import HEADER, HISTORY_START, Session
from freefall.types import Frame
from test_server import ack, send, until
from ws_test_server import socket_dir, ws_connection


def _tone_dbfs(seconds: float, dbfs: float, *, rate: int = 24000, freq: float = 220.0) -> bytes:
    """Mono PCM16LE sine wave calibrated to exact `dbfs` RMS."""
    rms_norm = 10.0 ** (dbfs / 20.0)
    peak = min(0.99, rms_norm * math.sqrt(2.0))
    n = int(rate * seconds)
    return array.array(
        "h", (int(peak * 32767 * math.sin(2 * math.pi * freq * i / rate)) for i in range(n))
    ).tobytes()


def _silence(seconds: float, *, rate: int = 24000) -> bytes:
    return b"\x00\x00" * int(rate * seconds)


def _jpeg(w: int = 128, h: int = 96) -> bytes:
    buf = BytesIO()
    Image.new("RGB", (w, h), "white").save(buf, "JPEG")
    return buf.getvalue()


def _feed_utterance(agent: LocalLiveAgent, *, dbfs: float = -28.0, speech_s: float = 0.18, silence_s: float = 0.45) -> None:
    loud = _tone_dbfs(speech_s, dbfs, rate=24000)
    quiet = _silence(silence_s, rate=24000)
    for off in range(0, len(loud), 4800):
        agent.feed_audio(loud[off : off + 4800])
    for off in range(0, len(quiet), 4800):
        agent.feed_audio(quiet[off : off + 4800])


# ------------------------------------------------ 1. Multi-turn LocalLiveAgent (-28 dBFS, speak=False)
def test_local_live_three_consecutive_utterances_at_minus_28_dbfs_after_say_answer():
    """With speak=False (default silent on-screen replies), note_tts_text after say/answer
    must NEVER suppress subsequent normal-volume (-28 dBFS) utterances."""
    utterances = ["abre o Chrome", "rola pra baixo", "qual a capital do Brasil"]

    class QueueSTT:
        name = "fake:queue"

        def __init__(self, items):
            self._items = list(items)
            self.calls = 0

        async def transcribe(self, pcm: bytes, rate: int) -> str:
            self.calls += 1
            return self._items.pop(0) if self._items else ""

    class RecordingSession:
        def __init__(self):
            self.cfg = Config(provider="fake:ok", stt="fake:unused", live_provider="local")
            self.ring = FrameRing()
            self.ring.push(Frame(_jpeg(), 128, 96, 0.0))
            self.job = None
            self.stopping = False
            self.pending_confirm = None
            self.state = {}
            self.emitted = []
            self.started = []

        async def label(self, text: str) -> None:
            self.emitted.append(("label", text))

        async def emit(self, kind: str, **data) -> None:
            self.emitted.append((kind, data))

        async def start(self, text: str, *, pointer=None, user=False) -> None:
            self.started.append((text, user))

        async def stop(self, notify=True, *, reset_fresh=True) -> None:
            return None

    async def run():
        sess = RecordingSession()
        agent = LocalLiveAgent(sess, silence_ms=100, partial_every_s=10.0)
        assert agent.speak is False
        agent._stt = QueueSTT(utterances)
        await agent.start()

        # Verify tone level is right around -28 dBFS (well below old -22 dBFS gate!).
        sample = _tone_dbfs(0.18, -28.0, rate=24000)
        assert -29.0 <= rms_dbfs(sample) <= -27.0

        for idx in range(3):
            # Simulate a long `say` / `answer` reply right before each utterance.
            agent.note_tts_text("Esta e uma resposta longa exibida silenciosamente na tela para o usuario ler.")
            _feed_utterance(agent, dbfs=-28.0)
            # Wait for this utterance to dispatch.
            async with asyncio.timeout(2.0):
                while len(sess.started) < idx + 1:
                    await asyncio.sleep(0.01)

        await agent.close()
        return sess.started, agent._stt.calls

    started, stt_calls = asyncio.run(run())
    assert stt_calls == 3
    assert started == [(u, True) for u in utterances]


# ------------------------------------------------ 2. Barge-in on real Session without busy / fresh-frame deadlock
def test_local_live_barge_in_cancels_running_job_cleanly_on_static_desktop(monkeypatch):
    """Utterance #2 arriving while Utterance #1's Session.job is still running must cleanly
    stop #1 via finally cleanup (no 'busy'), must NOT deadlock waiting for a fresh frame on
    a static desktop, and must execute Utterance #2."""
    turn1_entered = asyncio.Event()
    turn2_ran = asyncio.Event()
    seen_tasks: list[str] = []

    class SlowThenFastPlanner(FakeProvider):
        async def stream(self, messages, *a, **kw):
            task_line = messages[-1].content.splitlines()[0]
            seen_tasks.append(task_line)
            if "primeiro comando" in task_line:
                turn1_entered.set()
                await asyncio.sleep(30.0)  # stays in flight until barged in
                yield 'done "never"\n'
            else:
                turn2_ran.set()
                yield 'answer "Segunda resposta pronta na tela"\n'
                yield 'done "respondido"\n'

    class TwoUttSTT:
        name = "local-whisper:small"

        def __init__(self):
            self._items = ["executa o primeiro comando demorado", "responde o segundo comando agora"]

        async def transcribe(self, pcm: bytes, rate: int) -> str:
            return self._items.pop(0) if self._items else ""

    monkeypatch.setattr("freefall.server.session.get_provider", lambda *a, **kw: SlowThenFastPlanner())
    monkeypatch.setattr("freefall.live.local_live.make_stt", lambda *a, **kw: TwoUttSTT())

    async def run():
        cfg = Config(
            provider="openrouter:test/planner",
            decider="local",
            stt="local-whisper:small",
            stt_language="pt",
            live_provider="local",
            max_seconds=5.0,
        )
        hub = Hub(cfg)
        with socket_dir() as tmp:
            async with ws_connection(hub.websocket, tmp + "/ws") as ws:
                await send(
                    ws,
                    "session.create",
                    client="freefall-windows/0.1",
                    mode="dry-run",
                    modes=["dry-run"],
                    platform="windows",
                    capabilities=["ax.query", "live", "draw"],
                )
                created = await until(ws, "session.created")
                assert created["voice_local"] is True
                # Push ONE static desktop frame (no second frame will ever arrive!).
                await ws.send(HEADER.pack(1, 0.5, 1) + _jpeg())
                s = next(iter(hub.sessions))
                await s.ring.wait_first()

                # Start local live mode (must be allowed even though voice_stays_local is True!).
                await send(ws, "live.start", provider="local")
                state = await until(ws, "live.state", on=True)
                assert state["provider"] == "local"
                assert isinstance(s.live, LocalLiveAgent) and s.live.speak is False

                # Utterance #1 starts and blocks inside provider.stream().
                _feed_utterance(s.live, dbfs=-28.0)
                await asyncio.wait_for(turn1_entered.wait(), 3.0)
                first_task_id = s.current
                assert first_task_id is not None

                # Utterance #2 arrives while #1 is STILL running!
                _feed_utterance(s.live, dbfs=-28.0)
                await asyncio.wait_for(turn2_ran.wait(), 3.0)

                # Acknowledge Utterance #2's commands (`answer` and `done`).
                cmds_seen = []
                async with asyncio.timeout(5.0):
                    while True:
                        ev = json.loads(await ws.recv())
                        if ev["type"] == "computer.commands":
                            for c in ev["data"]["cmds"]:
                                cmds_seen.append(c["line"])
                                await ack(ws, c)
                        elif ev["type"] == "error":
                            raise AssertionError(f"unexpected error during barge-in: {ev['data']}")
                        elif (
                            ev["type"] == "task.updated"
                            and ev["data"]["title"] == "responde o segundo comando agora"
                            and ev["data"]["state"] == "done"
                        ):
                            break

                # Task #1 was cleanly finalized (marked stopped & done via finally), and current is cleared.
                t1 = s.tasks.get(first_task_id)
                assert t1 is not None and t1.status == "done" and first_task_id in s.stopped
                assert s.current is None
                assert any(line.startswith('answer "Segunda resposta') for line in cmds_seen)
                await send(ws, "live.stop")

    asyncio.run(run())
    assert len(seen_tasks) == 2
    assert "primeiro comando" in seen_tasks[0]
    assert "segundo comando" in seen_tasks[1]


# ------------------------------------------------ 3. EnergyVAD ambient noise floor clamp
def test_energy_vad_clamps_ambient_noise_floor_so_normal_speech_still_triggers():
    """Sustained room noise (~-42 dBFS) must not drag EnergyVAD.noise_db past -48 dBFS,
    so normal speech at -28 dBFS still opens and completes an utterance reliably."""
    vad = EnergyVAD(rate=24000, start_ms=90, hangover_ms=120, min_db=-42.0)
    ambient = _tone_dbfs(0.05, -43.0, rate=24000, freq=60.0)
    # Feed 10 seconds of steady ambient room noise (200 chunks).
    for _ in range(200):
        assert vad.feed(ambient) == []
    assert vad.noise_db <= -48.0

    # Even if noise_db starts higher or gets nudged by louder non-voiced frames, clamp holds.
    vad_hi = EnergyVAD(rate=24000, start_ms=90, hangover_ms=120, min_db=-42.0, noise_db=-35.0)
    for _ in range(5):
        vad_hi.feed(_tone_dbfs(0.05, -43.0, rate=24000))
    assert vad_hi.noise_db <= -48.0

    # Normal speech at -28 dBFS triggers start + end cleanly.
    events = []
    speech = _tone_dbfs(0.18, -28.0, rate=24000)
    quiet = _silence(0.20, rate=24000)
    for off in range(0, len(speech), 2400):
        events.extend(vad.feed(speech[off : off + 2400]))
    for off in range(0, len(quiet), 2400):
        events.extend(vad.feed(quiet[off : off + 2400]))
    kinds = [e.kind for e in events]
    assert "start" in kinds and "end" in kinds


# ------------------------------------------------ 4. LocalWhisperSTT default prompt is None
def test_local_whisper_stt_default_prompt_is_none(monkeypatch):
    monkeypatch.delenv("FREEFALL_STT_PROMPT", raising=False)
    rec = LocalWhisperSTT("small", language="pt")
    assert rec._resolve_prompt("pt") is None
    assert rec._resolve_prompt("en") is None
    assert rec._resolve_prompt(None) is None

    # Explicit constructor argument or env var still works when requested.
    rec_explicit = LocalWhisperSTT("small", language="pt", initial_prompt="Freefall")
    assert rec_explicit._resolve_prompt("pt") == "Freefall"
    monkeypatch.setenv("FREEFALL_STT_PROMPT", "Custom Env Prompt")
    assert rec._resolve_prompt("pt") == "Custom Env Prompt"

    # voice_stays_local returns True for local-whisper specs.
    assert voice_stays_local(Config(stt="local-whisper:small")) is True
    assert voice_stays_local(Config(stt="local-whisper:base")) is True


# ------------------------------------------------ 5. Windows session prompt + answer 1-turn + TASK_HISTORY
def test_windows_session_prompt_portuguese_open_answer_and_task_history(monkeypatch):
    """Session.create with freefall-windows/0.1, platform='windows', capabilities=['ax.query','live','draw']
    produces a planner prompt with Portuguese hint, open 'Name' (Windows ctrl), answer '...',
    completes a 1-turn answer without looping, and preserves TASK_HISTORY across sequential tasks."""
    seen: list[tuple[str, str]] = []
    scripts = [
        # Turn 1 (Task 1): single-turn written answer without `done` -> completes in 1 turn via _asked()!
        'answer "A capital do Brasil é Brasília."\n',
        # Turn 1 (Task 2): follow-up referencing Task 1
        'answer "Brasília foi inaugurada em 1960."\ndone "respondido"\n',
    ]

    class RecordingPlanner(FakeProvider):
        async def stream(self, messages, *a, **kw):
            seen.append((messages[0].content, messages[-1].content))
            yield scripts.pop(0)

    monkeypatch.setattr("freefall.server.session.get_provider", lambda *a, **kw: RecordingPlanner())

    async def run():
        cfg = Config(
            provider="openrouter:test/planner",
            decider="local",
            stt="local-whisper:small",
            stt_language="pt",
            live_provider="local",
        )
        hub = Hub(cfg)
        with socket_dir() as tmp:
            async with ws_connection(hub.websocket, tmp + "/ws") as ws:
                await send(
                    ws,
                    "session.create",
                    client="freefall-windows/0.1",
                    mode="dry-run",
                    modes=["dry-run"],
                    platform="windows",
                    capabilities=["ax.query", "live", "draw"],
                )
                created = await until(ws, "session.created")
                assert created["voice_local"] is True
                await ws.send(HEADER.pack(1, 0.5, 1) + _jpeg())
                s = next(iter(hub.sessions))
                await s.ring.wait_first()
                assert s.client_name == "freefall-windows/0.1"

                # Enable session memory so TASK_HISTORY flows into follow-up tasks.
                await send(ws, "memory.set", text="Preferencias: responder por escrito na tela em portugues.")

                # Command 1: question answered with `answer "..."` alone (no `done`) -> must finish in 1 turn!
                await send(ws, "input.text.append", text="qual a capital do Brasil")
                c1 = (await until(ws, "computer.commands"))["cmds"][0]
                assert c1["line"] == 'answer "A capital do Brasil é Brasília."'
                await ack(ws, c1)
                await until(ws, "task.updated", state="done", title="qual a capital do Brasil")
                await until(ws, "computer.label.updated", label="Listening")
                assert len(seen) == 1  # did NOT loop 6 turns!

                # Command 2: follow-up sees Command 1 in TASK_HISTORY!
                await send(ws, "input.text.append", text="quando ela foi inaugurada")
                c2a = (await until(ws, "computer.commands"))["cmds"][0]
                assert c2a["line"] == 'answer "Brasília foi inaugurada em 1960."'
                await ack(ws, c2a)
                c2b = (await until(ws, "computer.commands"))["cmds"][0]
                assert c2b["line"] == 'done "respondido"'
                await ack(ws, c2b)
                await until(ws, "task.updated", state="done", title="quando ela foi inaugurada")
                assert len(s.history) == 2

                # Verify cloud live is still refused while voice_stays_local is True,
                # whereas local live is allowed.
                with pytest.raises(ValueError, match="voice stays on this Mac"):
                    await s.live_start("gemini-live:gemini-4-live")

    asyncio.run(run())
    assert len(seen) == 2
    sys_prompt, ctx1 = seen[0]
    _, ctx2 = seen[1]

    # Prompt checks: Portuguese, Windows open "Name", answer "...", silent text replies vs type.
    assert "operates a Windows computer" in sys_prompt
    assert "the user speaks Portuguese" in sys_prompt
    assert 'open "Name"' in sys_prompt
    assert 'answer "text"' in sys_prompt
    assert "silently as text on screen" in sys_prompt
    assert "cmd+" not in sys_prompt

    # TASK_HISTORY check: Task 2 receives Task 1's question and written answer.
    assert HISTORY_START not in ctx1
    assert HISTORY_START in ctx2
    assert "qual a capital do Brasil" in ctx2
    assert "A capital do Brasil é Brasília." in ctx2
