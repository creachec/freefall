"""Tests for Skydive-style local voice, pt-BR instant commands, Unicode AX,
LocalWhisperSTT, upgraded LocalLiveAgent, ClaudeCLIProvider, config & MCP tools."""
from __future__ import annotations

import array
import asyncio
import json
import math
import struct
import sys
import types
from io import BytesIO
from pathlib import Path
from unittest.mock import AsyncMock

import httpx
import pytest
from mcp.shared.memory import create_connected_server_and_client_session
from PIL import Image

from freefall import instant
from freefall.audio import stt as stt_mod
from freefall.audio.stt import (
    KEYLESS_VENDORS,
    DeepgramStreamingSTT,
    GeminiTranscription,
    LocalWhisperSTT,
    OpenAITranscription,
    WebSocketStreamingSTT,
    make_stt,
)
from freefall.audio.vad import EnergyVAD
from freefall.capture.ring import FrameRing
from freefall.cli import _key_vendor, build_parser, selected_key_report, serve_notes
from freefall.commands import Command, parse_line
from freefall.config import Config, load_config
from freefall.live.local_live import LocalLiveAgent
from freefall.live.resolve import match_ax, words
from freefall.mcp import Bridge, build
from freefall.providers import get_provider
from freefall.providers.base import Message, ProviderError
from freefall.providers.claude_cli import (
    ClaudeCLIProvider,
    _WarmPool,
    build_argv,
    build_payload,
    child_env,
)
from freefall.server import Hub
from freefall.server.session import HEADER, Session
from freefall.types import Frame
from test_server import client as ws_client
from test_server import send as ws_send
from test_server import until as ws_until


def _tone(seconds: float, *, rate: int = 24000, amp: float = 0.4, freq: float = 220.0) -> bytes:
    n = int(rate * seconds)
    return array.array(
        "h", (int(amp * 32767 * math.sin(2 * math.pi * freq * i / rate)) for i in range(n))
    ).tobytes()


def _silence(seconds: float, *, rate: int = 24000) -> bytes:
    return b"\x00\x00" * int(rate * seconds)


def _jpeg(w: int = 128, h: int = 96) -> bytes:
    buf = BytesIO()
    Image.new("RGB", (w, h), "white").save(buf, "JPEG")
    return buf.getvalue()


# ------------------------------------------------------------------ 1. pt-BR instant commands
@pytest.mark.parametrize(
    "text, kind, extra",
    [
        # Polite prefixes/suffixes + open/switch
        ("abre o Chrome", "open", dict(text="Chrome")),
        ("ei freefall, por favor, você pode abrir o Spotify por favor!", "open", dict(text="Spotify")),
        ("oi freefall, vai pro VS Code", "open", dict(text="VS Code")),
        ("muda pra Discord", "open", dict(text="Discord")),
        ("mostra o Bloco de Notas", "open", dict(text="Bloco de Notas")),
        ("abre a pasta Downloads", "open", dict(text="Downloads")),
        ("abre Downloads pasta", "open", dict(text="Downloads")),
        ("abre o Chrome aplicativo", "open", dict(text="Chrome")),
        ("consegue abrir Configurações", "open", dict(text="Configurações")),
        ("faz um favor, abre Obsidian", "open", dict(text="Obsidian")),
        # Scroll
        ("rola pra baixo", "scroll", dict(dy=360)),
        ("rolar para cima 5 vezes", "scroll", dict(dy=-600)),
        ("desce um pouco", "scroll", dict(dy=120)),
        ("desce pouquinho", "scroll", dict(dy=120)),
        ("sobe bastante", "scroll", dict(dy=-960)),
        ("sobe muito", "scroll", dict(dy=-960)),
        ("descer 2 linhas", "scroll", dict(dy=240)),
        ("rola pra baixo mais", "scroll", dict(dy=360)),
        # Type (preserving accents!)
        ("digita olá tudo bem", "type", dict(text="olá tudo bem")),
        ("escreve bom dia", "type", dict(text="bom dia")),
        ("digite ação rápida", "type", dict(text="ação rápida")),
        ('digita "oi no whatsapp, tudo bem?"', "type", dict(text="oi no whatsapp, tudo bem?")),
        # Tabs & windows
        ("nova aba", "press", dict(keys=(instant.PRIMARY_MODIFIER, "t"))),
        ("abre nova aba", "press", dict(keys=(instant.PRIMARY_MODIFIER, "t"))),
        ("abrir nova aba", "press", dict(keys=(instant.PRIMARY_MODIFIER, "t"))),
        ("fecha aba", "press", dict(keys=(instant.PRIMARY_MODIFIER, "w"))),
        ("fecha essa aba", "press", dict(keys=(instant.PRIMARY_MODIFIER, "w"))),
        ("próxima aba", "press", dict(keys=("control", "tab"))),
        ("proxima aba", "press", dict(keys=("control", "tab"))),
        ("aba anterior", "press", dict(keys=("control", "shift", "tab"))),
        ("volta aba", "press", dict(keys=("control", "shift", "tab"))),
        ("fecha essa janela", "press", dict(keys=("option", "f4") if sys.platform == "win32" else (instant.PRIMARY_MODIFIER, "w"))),
        ("muda de janela", "press", dict(keys=("option", "tab"))),
        ("troca de janela", "press", dict(keys=("option", "tab"))),
        ("alterna janela", "press", dict(keys=("option", "tab"))),
        ("minimiza", "press", dict(keys=("cmd", "down"))),
        ("maximizar", "press", dict(keys=("cmd", "up"))),
        ("área de trabalho", "press", dict(keys=("cmd", "d"))),
        ("area de trabalho", "press", dict(keys=("cmd", "d"))),
        ("mostra desktop", "press", dict(keys=("cmd", "d"))),
        # Navigation & editing
        ("volta", "press", dict(keys=("option", "left") if sys.platform == "win32" else ("cmd", "["))),
        ("avança", "press", dict(keys=("option", "right") if sys.platform == "win32" else ("cmd", "]"))),
        ("avanca", "press", dict(keys=("option", "right") if sys.platform == "win32" else ("cmd", "]"))),
        ("atualiza", "press", dict(keys=(instant.PRIMARY_MODIFIER, "r"))),
        ("recarregar", "press", dict(keys=(instant.PRIMARY_MODIFIER, "r"))),
        ("copia isso", "press", dict(keys=(instant.PRIMARY_MODIFIER, "c"))),
        ("cola isso", "press", dict(keys=(instant.PRIMARY_MODIFIER, "v"))),
        ("desfaz isso", "press", dict(keys=(instant.PRIMARY_MODIFIER, "z"))),
        ("refaz", "press", dict(keys=("control", "y") if sys.platform == "win32" else ("cmd", "shift", "z"))),
        ("seleciona tudo", "press", dict(keys=(instant.PRIMARY_MODIFIER, "a"))),
        ("apaga", "press", dict(keys=("delete",))),
        ("dá enter", "press", dict(keys=("return",))),
        ("aperta enter", "press", dict(keys=("return",))),
        ("enter", "press", dict(keys=("return",))),
        ("dá zoom", "press", dict(keys=(instant.PRIMARY_MODIFIER, "="))),
        ("aumenta o zoom", "press", dict(keys=(instant.PRIMARY_MODIFIER, "="))),
        ("tira o zoom", "press", dict(keys=(instant.PRIMARY_MODIFIER, "-"))),
        ("diminui zoom", "press", dict(keys=(instant.PRIMARY_MODIFIER, "-"))),
        ("zoom normal", "press", dict(keys=(instant.PRIMARY_MODIFIER, "0"))),
        ("reseta zoom", "press", dict(keys=(instant.PRIMARY_MODIFIER, "0"))),
        # Pointer clicks
        ("clica", "click", dict(count=1, button="left")),
        ("clica aqui", "click", dict(count=1, button="left")),
        ("clica aí", "click", dict(count=1, button="left")),
        ("clica ai", "click", dict(count=1, button="left")),
        ("clique duplo", "click", dict(count=2, button="left")),
        ("duplo clique", "click", dict(count=2, button="left")),
        ("clica duas vezes", "click", dict(count=2, button="left")),
        ("botão direito", "click", dict(count=1, button="right")),
        ("clica com botão direito", "click", dict(count=1, button="right")),
    ],
)
def test_ptbr_instant_commands_match_and_plan(text, kind, extra):
    m = instant.match(text)
    assert m is not None and m.kind == kind, (text, m)
    for k, v in extra.items():
        assert getattr(m, k) == v, (text, k, getattr(m, k), v)
    lines = instant.plan(m, 1280, 720, pointer=(300, 200))
    for line in lines:
        parsed = parse_line(line, width=1280, height=720)
        assert isinstance(parsed, Command), (text, line, parsed)
    if text == "apaga" and sys.platform == "win32":
        assert lines == ["press backspace"]


@pytest.mark.parametrize(
    "text",
    [
        "digita oi no whatsapp",
        "escreve um email para joão",
        "escreve uma mensagem pro Pedro",
        "abre o Chrome e pesquisa previsão do tempo",
        "rola pra baixo e clica em comprar",
        "desce 500",
        "clica no botão enviar",
        "de novo",  # no recent scroll
        "mais um pouco",  # no recent scroll
        "pode",
    ],
)
def test_ptbr_tasky_phrases_go_to_planner(text):
    assert instant.match(text) is None, text


def test_ptbr_repeat_scroll_within_window():
    last = (50.0, 0, 360)
    for phrase in ("de novo", "novamente", "mais", "continua", "continua rolando", "rola mais"):
        m = instant.match(phrase, last_scroll=last, now=60.0)
        assert m is not None and m.kind == "repeat" and m.scale == 1.0, phrase
    for phrase in ("mais um pouco", "um pouquinho mais", "pouco mais"):
        m = instant.match(phrase, last_scroll=last, now=60.0)
        assert m is not None and m.kind == "repeat" and m.scale == 0.5, phrase
        assert instant.plan(m, 200, 100) == ["scroll 100 50 0 180"]
    assert instant.match("de novo", last_scroll=last, now=66.0) is None


# ------------------------------------------------------------------ 2. Unicode & pt-BR AX resolution
def test_resolve_unicode_and_ptbr_roles_and_ordinals():
    assert words("Configurações") == words("configuracoes")
    assert words("Botão Ação") == ["botao", "acao"]

    cands = [
        dict(role="AXTextField", placeholder="Pesquisar", id="campo-busca", x=10, y=10, w=200, h=24),
        dict(role="AXButton", title="Configurações", id="btn-cfg", x=10, y=50, w=120, h=24),
        dict(role="AXButton", title="Ação Enviar", id="btn-send", x=10, y=90, w=120, h=24),
        dict(role="AXTab", title="Histórico", id="aba-hist", x=10, y=130, w=100, h=24),
        dict(role="AXButton", title="Resultado 1", id="res-1", x=10, y=200, w=100, h=20),
        dict(role="AXButton", title="Resultado 2", id="res-2", x=10, y=230, w=100, h=20),
        dict(role="AXButton", title="Resultado 3", id="res-3", x=10, y=260, w=100, h=20),
        dict(role="AXButton", title="Resultado 4", id="res-4", x=10, y=290, w=100, h=20),
    ]
    pick = lambda q: (match_ax(q, cands) or ({},))[0].get("id")  # noqa: E731
    assert pick("botão configuracoes") == "btn-cfg"
    assert pick("botao Configurações") == "btn-cfg"
    assert pick("acao enviar") == "btn-send"
    assert pick("campo pesquisar") == "campo-busca"
    assert pick("aba historico") == "aba-hist"
    assert pick("primeiro resultado") == "res-1"
    assert pick("segunda opção resultado") == "res-2"
    assert pick("terceiro resultado") == "res-3"
    assert pick("quarta resultado") == "res-4"
    assert pick("último resultado") == "res-4"
    assert pick("ultima resultado") == "res-4"


# ------------------------------------------------------------------ 3. VAD fixes (#225, #226)
def test_vad_retains_all_short_onset_frames_issue_226():
    # 5 ms chunks at 16 kHz = 80 samples (160 bytes). 90 ms onset = 18 chunks (> old 10-chunk cap).
    rate = 16000
    vad = EnergyVAD(rate=rate, start_ms=90, hangover_ms=100)
    chunk = _tone(0.005, rate=rate, amp=0.4)
    events = []
    for _ in range(20):
        events.extend(vad.feed(chunk))
    assert any(e.kind == "start" for e in events)
    end, = vad.flush()
    # All 20 voiced chunks (100 ms = 1600 samples = 3200 bytes) must be preserved in the buffer!
    assert len(end.pcm) == len(chunk) * 20


def test_vad_flush_resets_utterance_state_cleanly_issue_225():
    rate = 16000
    vad = EnergyVAD(rate=rate, start_ms=90, hangover_ms=500)
    # Partial onset (60 ms < 90 ms), then flush must wipe _voiced_samples and _pre.
    assert vad.feed(_tone(0.06, rate=rate, amp=0.4)) == []
    assert vad.flush() == []
    assert vad._voiced_samples == 0 and vad._pre == [] and vad._pre_bytes == 0
    # Next 40 ms burst alone must NOT prematurely trigger start (would have if 60+40 >= 90!).
    assert vad.feed(_tone(0.04, rate=rate, amp=0.4)) == []
    # Full utterance + flush also resets all state cleanly.
    vad.feed(_tone(0.10, rate=rate, amp=0.4))
    end, = vad.flush()
    assert end.kind == "end"
    assert not vad._active and vad._voiced_samples == 0 and vad._silent_samples == 0 and len(vad._buf) == 0


# ------------------------------------------------------------------ 4. LocalWhisperSTT & language support
def test_local_whisper_stt_spec_cache_resample_prompt_and_hallucinations(monkeypatch):
    assert "local-whisper" in KEYLESS_VENDORS and "whisper" in KEYLESS_VENDORS
    cfg = Config(stt_language="pt-BR")
    s_default = make_stt("local-whisper:", cfg)
    assert isinstance(s_default, LocalWhisperSTT) and s_default.model == "small" and s_default.language == "pt-BR"
    s_alias = make_stt("whisper:base", cfg)
    assert isinstance(s_alias, LocalWhisperSTT) and s_alias.name == "whisper:base"

    created: list[tuple[str, str, str]] = []
    calls: list[dict] = []

    class FakeSegment:
        def __init__(self, text: str, no_speech_prob: float = 0.05):
            self.text = text
            self.no_speech_prob = no_speech_prob

    next_segments: list[list[FakeSegment]] = [
        [FakeSegment("  Abre o Chrome  ", 0.05)],
        [FakeSegment("Obrigado.", 0.1)],  # near-silence hallucination -> dropped
        [FakeSegment("Obrigado.", 0.1)],  # loud real speech -> kept
        [FakeSegment("fantasma", 0.92)],  # high no_speech_prob -> dropped
        [FakeSegment("Legendas pela comunidade Amara.org", 0.2)],  # subtitle credit -> dropped
    ]

    class FakeWhisperModel:
        def __init__(self, model: str, *, device: str, compute_type: str):
            created.append((model, device, compute_type))

        def transcribe(self, audio, **kwargs):
            calls.append({"len": len(audio), "kwargs": kwargs})
            return iter(next_segments.pop(0)), types.SimpleNamespace(language="pt")

    fake_mod = types.ModuleType("faster_whisper")
    fake_mod.WhisperModel = FakeWhisperModel  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "faster_whisper", fake_mod)
    monkeypatch.setattr(stt_mod, "_WHISPER_CACHE", {})
    monkeypatch.setenv("FREEFALL_WHISPER_DEVICE", "cpu")
    monkeypatch.setenv("FREEFALL_WHISPER_COMPUTE", "int8")
    monkeypatch.delenv("FREEFALL_STT_PROMPT", raising=False)

    rec = LocalWhisperSTT("small", language="pt-BR")
    # 0.25s at 24 kHz -> resampled to 4000 samples at 16 kHz.
    out1 = asyncio.run(rec.transcribe(_tone(0.25, rate=24000, amp=0.3), 24000))
    assert out1 == "Abre o Chrome"
    assert calls[0]["len"] == 4000
    assert calls[0]["kwargs"]["language"] == "pt"
    assert calls[0]["kwargs"]["beam_size"] == 1
    assert calls[0]["kwargs"]["vad_filter"] is False
    # No default initial_prompt is sent (avoids hallucinations on quiet clips).
    assert "initial_prompt" not in calls[0]["kwargs"]

    # Second instance with same model/device/compute reuses cached WhisperModel!
    rec2 = LocalWhisperSTT("small", language="pt")
    monkeypatch.setenv("FREEFALL_STT_PROMPT", "Custom Hint")
    # Near-silence "Obrigado." dropped
    assert asyncio.run(rec2.transcribe(_tone(0.1, rate=16000, amp=0.001), 16000)) == ""
    assert calls[1]["kwargs"]["initial_prompt"] == "Custom Hint"
    # Normal volume "Obrigado." kept
    assert asyncio.run(rec2.transcribe(_tone(0.1, rate=16000, amp=0.3), 16000)) == "Obrigado."
    # High no_speech_prob dropped
    assert asyncio.run(rec2.transcribe(_tone(0.1, rate=16000, amp=0.3), 16000)) == ""
    # Subtitle credit on low audio dropped
    assert asyncio.run(rec2.transcribe(_tone(0.1, rate=16000, amp=0.01), 16000)) == ""
    assert created == [("small", "cpu", "int8")]


def test_local_whisper_cuda_auto_fallback_to_cpu_on_load_and_runtime_error(monkeypatch):
    attempts: list[tuple[str, str]] = []

    class FakeSeg:
        text = "rola pra baixo"
        no_speech_prob = 0.01

    class FailOnCudaLoad:
        def __init__(self, model: str, *, device: str, compute_type: str):
            attempts.append((device, compute_type))
            if device == "cuda":
                raise RuntimeError("Library cublas64_12.dll is not found")

        def transcribe(self, audio, **kwargs):
            return iter([FakeSeg()]), None

    fake_mod = types.ModuleType("faster_whisper")
    fake_mod.WhisperModel = FailOnCudaLoad  # type: ignore[attr-defined]
    monkeypatch.setitem(sys.modules, "faster_whisper", fake_mod)
    monkeypatch.setattr(stt_mod, "_WHISPER_CACHE", {})
    monkeypatch.setattr(stt_mod, "_cuda_available", lambda: True)
    monkeypatch.setenv("FREEFALL_WHISPER_DEVICE", "auto")
    monkeypatch.delenv("FREEFALL_WHISPER_COMPUTE", raising=False)

    rec = LocalWhisperSTT("tiny")
    assert asyncio.run(rec.transcribe(_tone(0.1, rate=16000), 16000)) == "rola pra baixo"
    assert attempts == [("cuda", "float16"), ("cpu", "int8")]
    assert rec.device == "cpu" and rec.compute_type == "int8"

    # Also test lazy DLL error surfacing only when iterating segments during transcribe().
    attempts.clear()

    class FailOnCudaTranscribe:
        def __init__(self, model: str, *, device: str, compute_type: str):
            self.device = device
            attempts.append((device, compute_type))

        def transcribe(self, audio, **kwargs):
            def gen():
                if self.device == "cuda":
                    raise RuntimeError("Could not locate cudnn_ops64_9.dll")
                yield FakeSeg()
            return gen(), None

    fake_mod.WhisperModel = FailOnCudaTranscribe  # type: ignore[attr-defined]
    monkeypatch.setattr(stt_mod, "_WHISPER_CACHE", {})
    rec2 = LocalWhisperSTT("tiny")
    assert asyncio.run(rec2.transcribe(_tone(0.1, rate=16000), 16000)) == "rola pra baixo"
    assert attempts == [("cuda", "float16"), ("cpu", "int8")]
    assert rec2.device == "cpu"


def test_stt_language_passed_across_all_backends(monkeypatch):
    seen: dict[str, object] = {}

    def handler(req: httpx.Request) -> httpx.Response:
        if "transcriptions" in str(req.url):
            seen["openai_body"] = req.content.decode("latin1")
            return httpx.Response(200, json={"text": "ok"})
        seen["gemini_body"] = json.loads(req.content)
        return httpx.Response(200, json={"candidates": [{"content": {"parts": [{"text": "ok"}]}}]})

    mock_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    monkeypatch.setattr(stt_mod, "client", lambda _url: mock_client)
    try:
        oa = OpenAITranscription("whisper-1", "k", "https://api.openai.com/v1", language="pt-BR")
        assert asyncio.run(oa.transcribe(_tone(0.05, rate=16000), 16000)) == "ok"
        assert 'name="language"' in str(seen["openai_body"]) and "\r\n\r\npt\r\n" in str(seen["openai_body"])

        gm = GeminiTranscription("gemini-3.5-flash-lite", "k", "https://generativelanguage.googleapis.com/v1beta", language="pt-BR")
        assert asyncio.run(gm.transcribe(_tone(0.05, rate=16000), 16000)) == "ok"
        prompt_text = seen["gemini_body"]["contents"][0]["parts"][1]["text"]  # type: ignore[index]
        assert "Portuguese" in prompt_text
    finally:
        asyncio.run(mock_client.aclose())

    dg = DeepgramStreamingSTT("nova-3", "k", "https://api.deepgram.com/v1", language="pt-BR")
    assert "language=pt-BR" in dg._stream_url(16000)

    ws = WebSocketStreamingSTT("sherpa", None, "http://localhost:8000/v1/audio/stream", language="pt")
    assert "language=pt" in ws._stream_url(16000)


# ------------------------------------------------------------------ 5. LocalLiveAgent & Session voice
class _LiveStubSession:
    def __init__(self, *, provider: str = "claude-cli:haiku", stt: str = "fake:abre o chrome", wake_word: str = ""):
        self.cfg = Config(provider=provider, stt=stt, live_provider="local", wake_word=wake_word)
        self.ring = FrameRing()
        self.ring.push(Frame(_jpeg(), 128, 96, 0.0))
        self.job: asyncio.Task | None = None
        self.pending_confirm: str | None = None
        self.confirm_replies: list[bool] = []
        self.state: dict = {}
        self.emitted: list[tuple[str, dict]] = []
        self.labels: list[str] = []
        self.started: list[tuple[str, object]] = []
        self.last_error: str | None = None

    async def label(self, text: str) -> None:
        self.labels.append(text)

    async def emit(self, kind: str, **data) -> None:
        self.emitted.append((kind, data))

    async def start(self, text: str, *, pointer=None) -> None:
        self.started.append((text, pointer))

    def reply_confirm(self, approved: bool) -> bool:
        if not self.pending_confirm:
            return False
        self.pending_confirm = None
        self.confirm_replies.append(approved)
        return True


def _speak(agent: LocalLiveAgent, *, amp: float = 0.5) -> None:
    loud = _tone(0.18, rate=24000, amp=amp)
    quiet = _silence(0.25, rate=24000)
    for off in range(0, len(loud), 4800):
        agent.feed_audio(loud[off : off + 4800])
    for off in range(0, len(quiet), 4800):
        agent.feed_audio(quiet[off : off + 4800])


def test_local_live_lifecycle_prefill_gating_pointer_and_stop():
    async def run():
        sess = _LiveStubSession(provider="claude-cli:haiku", stt="fake:clica aqui")
        sess.state["pointer"] = {"x": 320, "y": 240}
        agent = LocalLiveAgent(sess, silence_ms=100, partial_every_s=10.0)
        # claude-cli must NOT enable speculative vision prefill.
        assert agent._prefill_enabled is False and agent._provider is None

        await agent.start()
        assert ("live.state", {"on": True, "provider": "local", "fps": 4.0, "audio_rate": 24000}) in sess.emitted
        assert sess.labels[-1] == "Listening"

        # Utterance dispatches with latest client pointer.
        _speak(agent)
        await asyncio.sleep(0.15)
        assert sess.started == [("clica", (320.0, 240.0))] or any(
            "clica" in t and ptr == (320.0, 240.0) for t, ptr in sess.started
        )

        # Voice stop cancels running job and emits live.activity(interrupted=True) without calling start().
        sess.started.clear()
        agent._stt.text = "para"
        cancelled = asyncio.Event()

        async def running():
            try:
                await asyncio.sleep(10)
            except asyncio.CancelledError:
                cancelled.set()
                raise

        sess.job = asyncio.create_task(running())
        await asyncio.sleep(0)  # let running() enter its try block before cancellation
        await agent._handle_utterance(_tone(0.3, rate=24000))
        await asyncio.wait_for(cancelled.wait(), 1)
        assert sess.job.cancelled()
        assert sess.started == []
        assert any(
            k == "live.activity" and d.get("interrupted") is True and d.get("who") == "agent"
            for k, d in sess.emitted
        )

        await agent.close()
        assert ("live.state", {"on": False, "provider": "local"}) in sess.emitted

    asyncio.run(run())


def test_local_live_prefill_enabled_only_for_local_openai_compatible():
    for spec in ("ollama:qwen", "lmstudio:qwen", "vllm:qwen", "openai-compatible:qwen"):
        sess = _LiveStubSession(provider=spec, stt="fake:ok")
        agent = LocalLiveAgent(sess)
        assert agent._prefill_enabled is True and agent._provider is not None, spec
    for spec in ("claude-cli:haiku", "anthropic:claude-haiku-5-5", "openai:gpt-6-luna", "gemini:gemini-3.5-flash-lite"):
        sess = _LiveStubSession(provider=spec, stt="fake:ok")
        agent = LocalLiveAgent(sess)
        assert agent._prefill_enabled is False and agent._provider is None, spec


def test_local_live_voice_confirmation_and_wake_word_and_echo_guard():
    async def run():
        # 1) Voice confirmation (#260): speaking during pending_confirm does NOT cancel job on VAD(start).
        sess = _LiveStubSession(stt="fake:sim", wake_word="freefall")
        agent = LocalLiveAgent(sess, silence_ms=100, partial_every_s=10.0)
        job_cancelled = False

        async def waiting_confirm():
            nonlocal job_cancelled
            try:
                await asyncio.sleep(5)
            except asyncio.CancelledError:
                job_cancelled = True
                raise

        sess.job = asyncio.create_task(waiting_confirm())
        sess.pending_confirm = "conf_1"
        _speak(agent)
        await asyncio.sleep(0.15)
        assert not job_cancelled
        assert sess.confirm_replies == [True]
        assert sess.started == []  # did not dispatch "sim" as a task!

        # Deny via voice "não"
        agent._stt.text = "não"
        sess.pending_confirm = "conf_2"
        await agent._handle_utterance(_tone(0.3, rate=24000))
        assert sess.confirm_replies == [True, False]
        sess.job.cancel()
        await asyncio.gather(sess.job, return_exceptions=True)

        # 2) Wake word gating (#279)
        agent._stt.text = "abre o Chrome"
        await agent._handle_utterance(_tone(0.5, rate=24000))
        assert sess.started == []  # ignored without wake word

        agent._stt.text = "Freefall, abre Configurações"
        await agent._handle_utterance(_tone(1.5, rate=24000))
        assert sess.started == [("abre Configurações", None)]

        # 3) TTS echo guard (active only when speak=True) blocks quiet speaker echo & residual echoed transcript
        sess.started.clear()
        agent.speak = True
        agent.note_tts_text("Abrindo o Chrome agora")
        # Quiet echo (~ -33 dBFS, below default -30 dBFS barge-in) should not even open VAD.
        _speak(agent, amp=0.03)
        await asyncio.sleep(0.05)
        assert sess.started == []
        # Residual text echo in _handle_utterance is also dropped.
        agent._stt.text = "Abrindo o Chrome"
        await agent._handle_utterance(_tone(1.0, rate=24000))
        assert sess.started == []

        # 4) STT errors emit an error event and return to Listening cleanly.
        async def broken_stt(_pcm, _rate):
            raise RuntimeError("whisper crashed")

        agent._stt.transcribe = broken_stt  # type: ignore[method-assign]
        await agent._handle_utterance(_tone(0.3, rate=24000))
        assert any(k == "error" and d.get("code") == "live" for k, d in sess.emitted)
        assert sess.labels[-1] == "Listening"
        await agent.close()

    asyncio.run(run())


def test_session_input_audio_end_guard_issue_200(monkeypatch):
    async def run():
        started = asyncio.Event()
        release = asyncio.Event()
        calls = 0

        async def slow_transcribe(self, pcm, rate):
            nonlocal calls
            calls += 1
            started.set()
            await release.wait()
            return "scroll down"

        monkeypatch.setattr("freefall.audio.stt.FakeSTT.transcribe", slow_transcribe)
        async with ws_client() as (ws, s):
            # Empty input.audio.end is cleanly ignored (no bad_event error).
            await ws_send(ws, "input.audio.end")
            await asyncio.sleep(0.05)
            assert s.transcription is None and not s.audio

            # Start one transcription, then send overlapping audio + input.audio.end while busy.
            voiced = b"\x00\x10\x00\xf0" * 40
            await ws.send(HEADER.pack(2, 0, 1) + voiced)
            await ws_send(ws, "input.audio.end")
            await asyncio.wait_for(started.wait(), 1)
            await ws.send(HEADER.pack(2, 0.1, 2) + voiced)
            await ws_send(ws, "input.audio.end")
            await asyncio.sleep(0.05)
            # Overlapping buffer was cleanly cleared and did not trigger a second transcribe.
            assert len(s.audio) == 0 and calls == 1
            release.set()
            cmd = (await ws_until(ws, "computer.commands"))["cmds"][0]
            assert cmd["line"].startswith("scroll ")

    asyncio.run(run())


# ------------------------------------------------------------------ 6. ClaudeCLIProvider
class _FakeStdin:
    def __init__(self, on_close):
        self.buf = bytearray()
        self.closed = False
        self._on_close = on_close

    def write(self, data: bytes) -> None:
        self.buf.extend(data)

    async def drain(self) -> None:
        return None

    def is_closing(self) -> bool:
        return self.closed

    def close(self) -> None:
        self.closed = True
        self._on_close(bytes(self.buf))


class _FakeStream:
    def __init__(self, lines: list[bytes]):
        self._lines = list(lines)

    async def readline(self) -> bytes:
        if not self._lines:
            return b""
        return self._lines.pop(0)


class _FakeProc:
    def __init__(self, out_lines: list[dict], *, returncode: int = 0):
        self.received_payload: bytes = b""
        self.stdin = _FakeStdin(self._set_payload)
        self.stdout = _FakeStream([(json.dumps(x) + "\n").encode("utf-8") for x in out_lines])
        self.stderr = _FakeStream([])
        self.returncode: int | None = None
        self._final_rc = returncode
        self.killed = False

    def _set_payload(self, data: bytes) -> None:
        self.received_payload = data

    def kill(self) -> None:
        self.killed = True
        self.returncode = -9

    async def wait(self) -> int:
        if self.returncode is None:
            self.returncode = self._final_rc
        return self.returncode


def test_claude_cli_provider_registration_lockdown_streaming_and_warm_pool(tmp_path, monkeypatch):
    # Vendor registration & default model
    p_default = get_provider("claude-cli:", Config(data_dir=str(tmp_path)))
    assert isinstance(p_default, ClaudeCLIProvider)
    assert p_default.model == "haiku" and p_default.supports_images and p_default.coordinate_space == "pixels"
    p_alias = get_provider("claude-code:sonnet", Config(data_dir=str(tmp_path)))
    assert isinstance(p_alias, ClaudeCLIProvider) and p_alias.model == "sonnet"

    # Environment lockdown strips all provider API keys
    monkeypatch.setenv("GEMINI_API_KEY", "g-secret")
    monkeypatch.setenv("OPENAI_API_KEY", "o-secret")
    monkeypatch.setenv("ANTHROPIC_API_KEY", "a-secret")
    monkeypatch.setenv("OPENROUTER_API_KEY", "r-secret")
    monkeypatch.setenv("CUSTOM_API_KEY", "c-secret")
    env = child_env()
    for k in ("GEMINI_API_KEY", "OPENAI_API_KEY", "ANTHROPIC_API_KEY", "OPENROUTER_API_KEY", "CUSTOM_API_KEY"):
        assert k not in env

    # Payload includes base64 jpeg image block + text block
    frame = Frame(_jpeg(32, 24), 32, 24, 0.0)
    sys_txt, payload = build_payload([Message("system", "SYS"), Message("user", "click it")], [frame])
    assert sys_txt == "SYS"
    blocks = payload["message"]["content"]
    assert blocks[0]["type"] == "image" and blocks[0]["source"]["media_type"] == "image/jpeg"
    assert blocks[0]["source"]["data"] == frame.b64()
    assert blocks[1] == {"type": "text", "text": "click it"}

    # Streaming deltas + 1-slot warm pool reuse + fallback assistant text
    spawned: list[tuple[list[str], str, _FakeProc]] = []
    scripts = [
        # Turn 1: streams partial deltas AND emits final assistant/result -> must not duplicate!
        [
            {"type": "stream_event", "event": {"type": "message_start", "message": {"usage": {"input_tokens": 11}}}},
            {"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "click 10 "}}},
            {"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "20\n"}}},
            {"type": "stream_event", "event": {"type": "message_delta", "usage": {"output_tokens": 5}}},
            {"type": "assistant", "message": {"content": [{"type": "text", "text": "click 10 20\n"}]}},
            {"type": "result", "is_error": False, "result": "click 10 20\n"},
        ],
        # Pre-warmed child used by Turn 2: emits only final assistant message (fallback path)
        [
            {"type": "assistant", "message": {"content": [{"type": "text", "text": 'done "ok"\n'}]}},
            {"type": "result", "is_error": False, "result": 'done "ok"\n'},
        ],
        # Pre-warmed after Turn 2 (will be discarded when Turn 3 changes system prompt)
        [],
        # Turn 3 fresh child with different system prompt
        [
            {"type": "stream_event", "event": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "wait 10\n"}}},
            {"type": "result", "is_error": False},
        ],
        # Pre-warmed after Turn 3 (cleaned up by close_all)
        [],
    ]

    async def fake_spawn(argv, cwd, env_arg):
        proc = _FakeProc(scripts.pop(0))
        spawned.append((argv, cwd, proc))
        return proc

    async def run():
        pool = _WarmPool()
        prov = ClaudeCLIProvider(
            "haiku",
            claude_bin="/fake/claude",
            workdir=tmp_path / "workdir",
            spawn=fake_spawn,
            pool=pool,
            prewarm=True,
        )
        msgs = [Message("system", "SYS-1"), Message("user", "step 1")]
        chunks1 = [c async for c in prov.stream(msgs, images=[frame])]
        assert chunks1 == ["click 10 ", "20\n"]
        assert prov.timing.input_tokens == 11 and prov.timing.output_tokens == 5
        # Verify lockdown flags and empty-mcp.json
        argv0 = spawned[0][0]
        assert argv0[:4] == ["/fake/claude", "-p", "--model", "haiku"]
        for flag in (
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--verbose",
            "--include-partial-messages",
        ):
            assert flag in argv0
        assert argv0[argv0.index("--tools") + 1] == ""
        assert argv0[argv0.index("--setting-sources") + 1] == "local"
        mcp_path = Path(argv0[argv0.index("--mcp-config") + 1])
        assert json.loads(mcp_path.read_text(encoding="utf-8")) == {"mcpServers": {}}
        sent1 = json.loads(spawned[0][2].received_payload.decode("utf-8"))
        assert sent1["message"]["content"][0]["type"] == "image"

        # Let pre-warm task spawn the idle warm child (total spawns = 2).
        await asyncio.sleep(0.05)
        assert len(spawned) == 2

        # Turn 2 with SAME (model, system_text) MUST reuse warm child (no extra spawn before turn 2)!
        chunks2 = [c async for c in prov.stream(msgs)]
        assert chunks2 == ['done "ok"\n']
        assert spawned[1][2].received_payload  # warm child received Turn 2 payload!
        await asyncio.sleep(0.05)
        assert len(spawned) == 3  # pre-warmed slot #2 ready

        # Turn 3 with DIFFERENT system_text kills warm slot #2 and spawns fresh child!
        msgs3 = [Message("system", "SYS-2"), Message("user", "step 3")]
        chunks3 = [c async for c in prov.stream(msgs3)]
        assert chunks3 == ["wait 10\n"]
        assert spawned[2][2].killed  # stale warm slot terminated
        await asyncio.sleep(0.05)

        # close_all() terminates the remaining warm child cleanly!
        await pool.close_all()
        assert spawned[-1][2].killed

    asyncio.run(run())


# ------------------------------------------------------------------ 7. Config, CLI, & MCP upgrades
def test_config_freefall_config_env_voice_fields_and_keyless_vendors(tmp_path, monkeypatch):
    cfg_file = tmp_path / "custom.toml"
    cfg_file.write_text(
        'provider = "claude-cli:haiku"\nstt = "local-whisper:small"\n'
        'stt_language = "pt"\nwake_word = "freefall"\ndecider = "local"\n',
        encoding="utf-8",
    )
    monkeypatch.setenv("FREEFALL_CONFIG", str(cfg_file))
    monkeypatch.delenv("FREEFALL_STT_LANGUAGE", raising=False)
    monkeypatch.delenv("FREEFALL_WAKE_WORD", raising=False)

    cfg = load_config()
    assert cfg.provider == "claude-cli:haiku"
    assert cfg.stt == "local-whisper:small"
    assert cfg.stt_language == "pt"
    assert cfg.wake_word == "freefall"

    monkeypatch.setenv("FREEFALL_STT_LANGUAGE", "en")
    monkeypatch.setenv("FREEFALL_WAKE_WORD", "hey pc")
    cfg2 = load_config()
    assert cfg2.stt_language == "en" and cfg2.wake_word == "hey pc"

    for spec in ("claude-cli:haiku", "claude-code:sonnet", "local-whisper:small", "whisper:base"):
        assert _key_vendor(spec) is None
    assert serve_notes(Config(provider="claude-cli:haiku", decider="local")) == []
    assert "needs no key" in selected_key_report(Config(provider="claude-cli:haiku"), None, None)[0]

    args = build_parser().parse_args(["mcp", "--config", str(cfg_file)])
    assert args.cmd == "mcp" and args.config == str(cfg_file)


def test_mcp_draw_ink_and_say_live_and_offline(tmp_path):
    async def run():
        # Live connected client emits protocol-valid ink.draw and say!
        async with (
            ws_client() as (ws, s),
            create_connected_server_and_client_session(build(s)) as c,
        ):
            res_ink = await c.call_tool(
                "freefall_draw_ink",
                {
                    "kind": "circle",
                    "x": 200.0,
                    "y": 150.0,
                    "radius": 32.0,
                    "color": "#ff3366",
                    "ttl_s": 4.5,
                },
            )
            assert not res_ink.isError
            ink_payload = json.loads(res_ink.content[0].text)
            assert ink_payload["ok"] is True and ink_payload["shape"] == "circle" and ink_payload["ttl_ms"] == 4500
            ink_ev = await ws_until(ws, "ink.draw", shape="circle")
            assert ink_ev["params"]["x"] == 200.0 and ink_ev["params"]["radius"] == 32.0
            assert ink_ev["color"] == "#ff3366" and ink_ev["ttl_ms"] == 4500

            res_say = await c.call_tool("freefall_say", {"text": "Abrindo o Chrome!"})
            assert not res_say.isError
            assert json.loads(res_say.content[0].text) == {"ok": True, "text": "Abrindo o Chrome!"}
            say_ev = await ws_until(ws, "say", text="Abrindo o Chrome!")
            assert say_ev["text"] == "Abrindo o Chrome!"

        # Offline Hub.control returns clean offline note (no crash, no capture startup).
        hub = Hub(Config())
        reader = asyncio.StreamReader()
        reader.feed_data(json.dumps({"op": "say", "text": "olá"}).encode() + b"\n")
        reader.feed_eof()
        written = bytearray()

        class _Writer:
            def write(self, data: bytes) -> None:
                written.extend(data)

            async def drain(self) -> None:
                return None

            def close(self) -> None:
                return None

        await hub.control(reader, _Writer())
        resp = json.loads(written.decode("utf-8"))
        assert resp["value"]["ok"] is False and resp["value"]["offline"] is True

        # Local fallback Session also returns clean offline note without starting capture.
        local_sess = Session(Config())
        try:
            r1 = await local_sess.call("draw_ink", kind="rect", x=10, y=20, w=30, h=40)
            r2 = await local_sess.call("say", text="teste")
            assert r1["offline"] is True and r2["offline"] is True
            assert local_sess.capture is None
        finally:
            await local_sess.close()

    asyncio.run(run())
