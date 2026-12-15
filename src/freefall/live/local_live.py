"""LocalLiveAgent: offline continuous hands-free voice mode with speculative vision prefill.

Uses Freefall's EnergyVAD + configured STT to detect utterances continuously,
supports clean barge-in (speaking cleanly stops any running task via
`session.stop(notify=False, reset_fresh=False)`), instant voice stop and
voice confirmation replies, optional wake word, opt-in TTS echo suppression
(disabled when `speak=False`, the default silent-on-screen mode), and
speculative `max_tokens=1` vision prefix prefill for local OpenAI-compatible
servers (e.g. ollama / lmstudio / vllm / llama-server).
"""

from __future__ import annotations

import asyncio
import inspect
import math
import re
import time
import unicodedata
from dataclasses import dataclass
from typing import Any

from ..audio.local_speech import LocalTranscription
from ..audio.stt import LocalWhisperSTT, make_stt
from ..audio.utterance import clean_transcript, heard_speech, is_stop
from ..audio.vad import EnergyVAD, rms_dbfs
from ..brain.prompt import system_prompt
from ..config import split_spec
from ..providers import get_provider
from ..providers.base import Message
from ..redact import redact

# Only local OpenAI-compatible HTTP servers (plus the offline test stub) benefit
# from speculative KV-cache vision prefill; never waste CLI spawns or cloud calls.
_PREFILL_VENDORS = frozenset({"ollama", "lmstudio", "vllm", "openai-compatible", "fake"})

_STOP_WORDS = frozenset(
    {
        "para",
        "parar",
        "pare",
        "cancela",
        "cancelar",
        "cancele",
        "stop",
        "cancel",
        "silencio",
    }
)
_CONFIRM_YES = frozenset(
    {
        "sim",
        "confirma",
        "confirmar",
        "confirme",
        "pode",
        "pode ir",
        "pode fazer",
        "vai",
        "yes",
        "confirm",
        "ok",
        "okay",
        "claro",
        "beleza",
        "manda",
        "yes please",
        "sim pode",
        "sim por favor",
    }
)
_CONFIRM_NO = frozenset(
    {
        "nao",
        "cancela",
        "cancelar",
        "cancele",
        "para",
        "parar",
        "pare",
        "no",
        "cancel",
        "deny",
        "stop",
        "nega",
        "negar",
        "nao faz",
        "nao pode",
    }
)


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
        barge_in_db: float = -30.0,
        speak: bool = False,
    ):
        self.session = session
        self.speak = bool(speak)
        self.backend = _LocalLiveBackend(max_fps=float(getattr(session.cfg, "fps", 4.0) or 4.0))
        self.vad = EnergyVAD(rate=24000, start_ms=90, hangover_ms=silence_ms, min_db=-42.0)
        self._stt = make_stt(session.cfg.stt, session.cfg)
        # Batch local STT models (faster-whisper / onnx-asr) run on one local device:
        # skip competing partial calls so the device is 100% free at utterance end.
        self._partials_enabled = not isinstance(self._stt, (LocalWhisperSTT, LocalTranscription))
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
        self._dispatch_lock = asyncio.Lock()
        self._stop_task: asyncio.Task | None = None
        self._utt_seq = 0
        # Acoustic + textual TTS echo guard (active ONLY when self.speak is True).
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
        """Record a recent spoken `say` utterance so speaker echo does not re-trigger VAD.

        No-op when spoken output is off (`self.speak is False`), so silent on-screen
        replies never block the next voice command.
        """
        if not self.speak:
            return
        cleaned = (text or "").strip()
        if not cleaned:
            return
        now = time.monotonic()
        duration_s = min(15.0, max(1.2, len(cleaned) / 13.0 + 0.8))
        self._tts_until = max(self._tts_until, now + duration_s)
        self._last_tts_text = _fold_phrase(cleaned)
        self._last_tts_t = now

    def _is_tts_echo(self, folded: str) -> bool:
        if not self.speak or not folded or not self._last_tts_text:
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

    def _job_active(self) -> bool:
        job = getattr(self.session, "job", None)
        return bool((job is not None and not job.done()) or getattr(self.session, "stopping", False))

    def _schedule_stop(self) -> None:
        if self._stop_task is None or self._stop_task.done():
            self._stop_task = asyncio.create_task(self._do_stop_active_job())
            self._track(self._stop_task)

    async def _do_stop_active_job(self) -> None:
        stop_fn = getattr(self.session, "stop", None)
        if callable(stop_fn):
            try:
                sig = inspect.signature(stop_fn)
                if "reset_fresh" in sig.parameters:
                    await stop_fn(notify=False, reset_fresh=False)
                else:
                    await stop_fn(notify=False)
                return
            except TypeError:
                await stop_fn()
                return
        job = getattr(self.session, "job", None)
        if job is not None and not job.done():
            job.cancel()
            await asyncio.gather(job, return_exceptions=True)

    async def _ensure_idle(self) -> None:
        if self._stop_task is not None and not self._stop_task.done():
            await asyncio.gather(self._stop_task, return_exceptions=True)
        if self._job_active():
            await self._do_stop_active_job()

    def feed_audio(self, pcm: bytes) -> None:
        if self._closed or not pcm:
            return
        # Suppress quiet speaker echo during spoken TTS unless louder barge-in occurs.
        if self.speak and time.monotonic() < self._tts_until and not self.vad._active:
            if rms_dbfs(pcm) <= self._barge_in_db:
                return
        for ev in self.vad.feed(pcm):
            if ev.kind == "start":
                # User started speaking: lift any TTS echo gate immediately.
                self._tts_until = 0.0
                # Keep a running job alive while waiting on a voice confirmation reply;
                # otherwise start a clean async stop so session.start() never hits "busy".
                if not self._has_pending_confirm() and self._job_active():
                    self._schedule_stop()
                self._last_partial_t = time.monotonic()
                self._trigger_vision_prefill()
                self._track(asyncio.create_task(self.session.emit("live.activity", who="user", active=True)))
                self._track(asyncio.create_task(self.session.label("Listening")))
            elif ev.kind == "speech" and ev.pcm:
                now = time.monotonic()
                if (
                    self._partials_enabled
                    and not self._partial_inflight
                    and (now - self._last_partial_t) >= self._partial_every_s
                    and len(ev.pcm) >= 24000 * 2 * 0.4
                ):
                    self._last_partial_t = now
                    self._partial_inflight = True
                    self._track(asyncio.create_task(self._handle_partial(ev.pcm, self._utt_seq)))
            elif ev.kind == "end" and ev.pcm:
                self._utt_seq += 1
                seq = self._utt_seq
                self._track(asyncio.create_task(self.session.emit("live.activity", who="user", active=False)))
                self._track(asyncio.create_task(self._handle_utterance(ev.pcm, seq=seq)))

    def _track(self, task: asyncio.Task) -> None:
        self._tasks.add(task)
        task.add_done_callback(self._tasks.discard)

    async def _handle_partial(self, pcm: bytes, seq: int) -> None:
        try:
            if self._closed or seq != self._utt_seq:
                return
            partial = clean_transcript(await self._stt.transcribe(pcm, 24000))
            if len(partial) >= 2 and seq == self._utt_seq:
                await self.session.emit("live.transcript", role="user", text=partial, final=False)
        except asyncio.CancelledError:
            raise
        except Exception:
            pass
        finally:
            self._partial_inflight = False

    async def _start_session_task(self, command_text: str, ptr: tuple[float, float] | None) -> None:
        kwargs: dict[str, Any] = {}
        if ptr is not None:
            kwargs["pointer"] = ptr
        try:
            if "user" in inspect.signature(self.session.start).parameters:
                kwargs["user"] = True
        except (TypeError, ValueError):
            pass
        await self.session.start(command_text, **kwargs)

    async def _handle_utterance(self, pcm: bytes, *, seq: int | None = None) -> None:
        if self._closed:
            return
        if seq is None:
            self._utt_seq += 1
        async with self._dispatch_lock:
            if self._closed:
                return
            try:
                if self._prefill_task and not self._prefill_task.done():
                    try:
                        await asyncio.wait_for(asyncio.shield(self._prefill_task), timeout=0.3)
                    except Exception:
                        self._prefill_task.cancel()
                if not heard_speech(pcm, 24000):
                    await self.session.label("Listening")
                    return
                await self.session.label("Thinking")
                text = clean_transcript(await self._stt.transcribe(pcm, 24000))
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
                if is_stop(text) or folded in _STOP_WORDS:
                    self._tts_until = 0.0
                    await self._ensure_idle()
                    await self.session.emit("live.transcript", role="user", text=text, final=True)
                    await self.session.emit("live.activity", who="agent", active=False, interrupted=True)
                    await self.session.label("Listening")
                    return

                # 3) Drop residual TTS echo right after spoken `say` output (only when speak=True).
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

                # 5) Cleanly finish stopping any prior task before starting the new one so
                # session.idle() never raises "busy" and static desktops never time out.
                await self._ensure_idle()
                ptr = self._current_pointer()
                await self._start_session_task(command_text, ptr)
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
        self._tts_until = 0.0
        if self._job_active():
            self._schedule_stop()

    async def close(self, *, notify: bool = True) -> None:
        was_closed = self._closed
        self._closed = True
        self._tts_until = 0.0
        for t in list(self._tasks):
            t.cancel()
        if self._tasks:
            await asyncio.gather(*self._tasks, return_exceptions=True)
        self._tasks.clear()
        if notify and not was_closed:
            await self.session.emit("live.state", on=False, provider="local")
