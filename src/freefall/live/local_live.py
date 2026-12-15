"""LocalLiveAgent: offline continuous hands-free voice mode with speculative vision prefill.

Uses Freefall's EnergyVAD + configured STT to detect utterances continuously,
supports barge-in (speaking cancels any running task), instant voice stop and
voice confirmation replies, optional wake word, TTS echo suppression, and
speculative `max_tokens=1` vision prefix prefill for local OpenAI-compatible
servers (e.g. ollama / lmstudio / vllm / llama-server).
"""
from __future__ import annotations

import asyncio
import math
import re
import time
import unicodedata
from dataclasses import dataclass

from ..audio.stt import make_stt
from ..audio.vad import EnergyVAD, rms_dbfs
from ..brain.prompt import system_prompt
from ..config import split_spec
from ..providers import get_provider
from ..providers.base import Message
from ..redact import redact

# Only local OpenAI-compatible HTTP servers (plus the offline test stub) benefit
# from speculative KV-cache vision prefill; never waste CLI spawns or cloud calls.
_PREFILL_VENDORS = frozenset({"ollama", "lmstudio", "vllm", "openai-compatible", "fake"})

_STOP_WORDS = frozenset({
    "para", "parar", "pare", "cancela", "cancelar", "cancele",
    "stop", "cancel", "silencio",
})
_CONFIRM_YES = frozenset({
    "sim", "confirma", "confirmar", "confirme", "pode", "pode ir", "pode fazer",
    "vai", "yes", "confirm", "ok", "okay", "claro", "beleza", "manda",
    "yes please", "sim pode", "sim por favor",
})
_CONFIRM_NO = frozenset({
    "nao", "cancela", "cancelar", "cancele", "para", "parar", "pare",
    "no", "cancel", "deny", "stop", "nega", "negar", "nao faz", "nao pode",
})


def _fold_phrase(text: str) -> str:
    nfd = unicodedata.normalize("NFD", (text or "").lower())
    plain = "".join(ch for ch in nfd if unicodedata.category(ch) != "Mn")
    return " ".join(re.findall(r"[^\W_]+", plain, flags=re.UNICODE))


@dataclass
class _LocalLiveBackend:
    name: str = "local"
    max_fps: float = 4.0


class LocalLiveAgent:
    def __init__(
        self,
        session,
        *,
        silence_ms: int = 450,
        partial_every_s: float = 0.4,
        barge_in_db: float = -22.0,
    ):
        self.session = session
        self.backend = _LocalLiveBackend(max_fps=float(getattr(session.cfg, "fps", 4.0) or 4.0))
        self.vad = EnergyVAD(rate=24000, start_ms=90, hangover_ms=silence_ms, min_db=-42.0)
        self._stt = make_stt(session.cfg.stt, session.cfg)
        vendor, _ = split_spec(getattr(session.cfg, "provider", "") or "")
        self._prefill_enabled = vendor in _PREFILL_VENDORS
        self._provider = get_provider(session.cfg.provider, session.cfg) if self._prefill_enabled else None
        self._partial_every_s = partial_every_s
        self._last_partial_t = 0.0
        self._partial_inflight = False
        self._prefill_seq: int = -1
        self._prefill_task: asyncio.Task | None = None
        self._closed = False
        self._started = False
        self._tasks: set[asyncio.Task] = set()
        # Simple acoustic + textual TTS echo guard.
        self._barge_in_db = barge_in_db
        self._tts_until = 0.0
        self._last_tts_text = ""
        self._last_tts_t = 0.0

    async def start(self) -> None:
        self._started = True
        await self.session.emit(
            "live.state",
            on=True,
            provider="local",
            fps=self.backend.max_fps,
            audio_rate=24000,
        )
        await self.session.label("Listening")
        if hasattr(self._stt, "warmup"):
            self._track(asyncio.create_task(self._warmup_stt()))

    async def _warmup_stt(self) -> None:
        try:
            if not self._closed:
                await self._stt.warmup()
        except asyncio.CancelledError:
            raise
        except Exception:
            pass

    def note_tts_text(self, text: str) -> None:
        """Record a recent `say` utterance so speaker echo does not re-trigger VAD."""
        cleaned = (text or "").strip()
        if not cleaned:
            return
        now = time.monotonic()
        duration_s = min(15.0, max(1.2, len(cleaned) / 13.0 + 0.8))
        self._tts_until = max(self._tts_until, now + duration_s)
        self._last_tts_text = _fold_phrase(cleaned)
        self._last_tts_t = now

    def _is_tts_echo(self, folded: str) -> bool:
        if not folded or not self._last_tts_text:
            return False
        if time.monotonic() > self._tts_until + 1.5:
            return False
        if folded in _STOP_WORDS or folded in _CONFIRM_YES or folded in _CONFIRM_NO:
            return False
        if len(folded) >= 4 and folded in self._last_tts_text:
            return True
        said_words = set(self._last_tts_text.split())
        heard_words = folded.split()
        if heard_words and sum(1 for w in heard_words if w in said_words) / len(heard_words) >= 0.75:
            return True
        return False

    def _has_pending_confirm(self) -> bool:
        return bool(getattr(self.session, "pending_confirm", None))

    def _resolve_confirm(self, approved: bool) -> bool:
        reply = getattr(self.session, "reply_confirm", None)
        if callable(reply):
            return bool(reply(approved))
        key = getattr(self.session, "pending_confirm", None)
        resolve = getattr(self.session, "resolve", None)
        if key and callable(resolve):
            resolve(key, bool(approved))
            self.session.pending_confirm = None
            return True
        return False

    def _strip_wake_word(self, text: str) -> str | None:
        wake = (getattr(self.session.cfg, "wake_word", "") or "").strip()
        if not wake:
            return text
        wake_tokens = _fold_phrase(wake).split()
        if not wake_tokens:
            return text
        matches = list(re.finditer(r"[^\W_]+", text, flags=re.UNICODE))
        if len(matches) < len(wake_tokens):
            return None
        if text[: matches[0].start()].strip(" ,.!?:;-'\""):
            return None
        head = [_fold_phrase(m.group(0)) for m in matches[: len(wake_tokens)]]
        if head != wake_tokens:
            return None
        return text[matches[len(wake_tokens) - 1].end() :].lstrip(" ,.!?:;-").strip()

    def _current_pointer(self) -> tuple[float, float] | None:
        raw = None
        state = getattr(self.session, "state", None)
        if isinstance(state, dict):
            raw = state.get("pointer")
        if raw is None:
            p = getattr(self.session, "pointer", None)
            if p is not None and not callable(p):
                raw = p
        if isinstance(raw, (tuple, list)) and len(raw) == 2:
            x, y = raw
            if type(x) in (int, float) and type(y) in (int, float) and math.isfinite(x) and math.isfinite(y):
                return float(x), float(y)
        if isinstance(raw, dict):
            x, y = raw.get("x"), raw.get("y")
            if type(x) in (int, float) and type(y) in (int, float) and math.isfinite(x) and math.isfinite(y):
                return float(x), float(y)
        return None

    def _trigger_vision_prefill(self) -> None:
        """Speculatively prefill [system_prompt + latest_frame] into local servers' KV cache."""
        if not self._prefill_enabled or self._provider is None:
            return
        frame = self.session.ring.newest()
        if frame is None or not getattr(frame, "jpeg", None) or frame.seq == self._prefill_seq:
            return
        if self._prefill_task and not self._prefill_task.done():
            self._prefill_task.cancel()
        self._prefill_seq = frame.seq
        t = asyncio.create_task(self._run_prefill(frame))
        self._prefill_task = t
        self._track(t)

    async def _run_prefill(self, frame) -> None:
        try:
            if self._closed or self._provider is None:
                return
            space = self.session.cfg.coordinate_space
            if space == "auto":
                space = getattr(self._provider, "coordinate_space", "pixels")
            prompt = system_prompt(space, pointer=bool(self.session.cfg.pointer), elements=False)
            msgs = [Message("system", prompt), Message("user", "")]
            async for _ in self._provider.stream(msgs, images=[frame], max_tokens=1):
                break
        except asyncio.CancelledError:
            raise
        except Exception:
            pass

    def feed_audio(self, pcm: bytes) -> None:
        if self._closed or not pcm:
            return
        # Suppress quiet speaker echo during TTS unless louder barge-in occurs.
        if time.monotonic() < self._tts_until and not self.vad._active:
            if rms_dbfs(pcm) <= self._barge_in_db:
                return
        for ev in self.vad.feed(pcm):
            if ev.kind == "start":
                # Keep a running job alive while waiting on a voice confirmation reply.
                if not self._has_pending_confirm() and self.session.job and not self.session.job.done():
                    self.session.job.cancel()
                self._last_partial_t = time.monotonic()
                self._trigger_vision_prefill()
                self._track(asyncio.create_task(self.session.emit("live.activity", who="user", active=True)))
                self._track(asyncio.create_task(self.session.label("Listening")))
            elif ev.kind == "speech" and ev.pcm:
                now = time.monotonic()
                if (
                    not self._partial_inflight
                    and (now - self._last_partial_t) >= self._partial_every_s
                    and len(ev.pcm) >= 24000 * 2 * 0.4
                ):
                    self._last_partial_t = now
                    self._partial_inflight = True
                    self._track(asyncio.create_task(self._handle_partial(ev.pcm)))
            elif ev.kind == "end" and ev.pcm:
                self._track(asyncio.create_task(self.session.emit("live.activity", who="user", active=False)))
                self._track(asyncio.create_task(self._handle_utterance(ev.pcm)))

    def _track(self, task: asyncio.Task) -> None:
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    async def _handle_partial(self, pcm: bytes) -> None:
        try:
            if self._closed:
                return
            partial = (await self._stt.transcribe(pcm, 24000)).strip()
            if len(partial) >= 2:
                await self.session.emit("live.transcript", role="user", text=partial, final=False)
        except asyncio.CancelledError:
            raise
        except Exception:
            pass
        finally:
            self._partial_inflight = False

    async def _handle_utterance(self, pcm: bytes) -> None:
        if self._closed:
            return
        try:
            if self._prefill_task and not self._prefill_task.done():
                try:
                    await asyncio.wait_for(asyncio.shield(self._prefill_task), timeout=0.3)
                except Exception:
                    self._prefill_task.cancel()
            await self.session.label("Thinking")
            text = (await self._stt.transcribe(pcm, 24000)).strip()
            if len(text) < 2:
                await self.session.label("Listening")
                return
            folded = _fold_phrase(text)

            # 1) Voice confirmation reply while a confirm.request is active (#260).
            if self._has_pending_confirm():
                if folded in _CONFIRM_YES:
                    await self.session.emit("live.transcript", role="user", text=text, final=True)
                    self._resolve_confirm(True)
                    return
                if folded in _CONFIRM_NO:
                    await self.session.emit("live.transcript", role="user", text=text, final=True)
                    self._resolve_confirm(False)
                    await self.session.label("Listening")
                    return

            # 2) Instant voice stop / cancel without calling any LLM.
            if folded in _STOP_WORDS:
                if self.session.job and not self.session.job.done():
                    self.session.job.cancel()
                await self.session.emit("live.transcript", role="user", text=text, final=True)
                await self.session.emit("live.activity", who="agent", active=False, interrupted=True)
                await self.session.label("Listening")
                return

            # 3) Drop residual TTS echo right after spoken `say` output.
            if self._is_tts_echo(folded):
                await self.session.label("Listening")
                return

            # 4) Optional wake word gating (#279).
            command_text = self._strip_wake_word(text)
            if command_text is None:
                await self.session.label("Listening")
                return
            await self.session.emit("live.transcript", role="user", text=text, final=True)
            if len(command_text) < 2:
                await self.session.label("Listening")
                return

            # 5) Dispatch to session with latest pointer coordinates when available.
            ptr = self._current_pointer()
            if ptr is not None:
                await self.session.start(command_text, pointer=ptr)
            else:
                await self.session.start(command_text)
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            try:
                self.session.last_error = f"{type(exc).__name__}: {exc}"[:300]
            except Exception:
                pass
            if not self._closed:
                msg = redact(str(exc) or type(exc).__name__)[:200]
                await self.session.emit("error", code="live", message=msg)
                await self.session.label("Listening")

    def cancel_tools(self) -> None:
        if self.session.job and not self.session.job.done():
            self.session.job.cancel()

    async def close(self, *, notify: bool = True) -> None:
        was_closed = self._closed
        self._closed = True
        for t in list(self._tasks):
            t.cancel()
        if self._tasks:
            await asyncio.gather(*self._tasks, return_exceptions=True)
        self._tasks.clear()
        if notify and not was_closed:
            await self.session.emit("live.state", on=False, provider="local")
