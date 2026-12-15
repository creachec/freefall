"""LocalLiveAgent: offline continuous hands-free voice mode with speculative vision prefill.

Uses Freefall's EnergyVAD + configured STT to detect utterances continuously,
supports barge-in (speaking cancels any running task), and fires a background
`max_tokens=1` vision prefix prefill on `VAD(start)` so local OpenAI-compatible
servers (e.g. llama-server with LCP prefix caching) encode the screenshot while
the user is still speaking.
"""
from __future__ import annotations

import asyncio
import time
from dataclasses import dataclass

from ..audio.stt import make_stt
from ..audio.vad import EnergyVAD
from ..brain.prompt import system_prompt
from ..providers import get_provider
from ..providers.base import Message


@dataclass
class _LocalLiveBackend:
    name: str = "local:vad-live"
    max_fps: float = 4.0


class LocalLiveAgent:
    def __init__(self, session, *, silence_ms: int = 450, partial_every_s: float = 0.4):
        self.session = session
        self.backend = _LocalLiveBackend(max_fps=float(getattr(session.cfg, "fps", 4.0) or 4.0))
        self.vad = EnergyVAD(rate=24000, start_ms=90, hangover_ms=silence_ms, min_db=-42.0)
        self._stt = make_stt(session.cfg.stt, session.cfg)
        self._provider = get_provider(session.cfg.provider, session.cfg)
        self._partial_every_s = partial_every_s
        self._last_partial_t = 0.0
        self._partial_inflight = False
        self._prefill_seq: int = -1
        self._prefill_task: asyncio.Task | None = None
        self._closed = False
        self._tasks: set[asyncio.Task] = set()

    async def start(self) -> None:
        return None

    def _trigger_vision_prefill(self) -> None:
        """Speculatively prefill [system_prompt + latest_frame] into the provider's KV cache."""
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
            if self._closed:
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
        for ev in self.vad.feed(pcm):
            if ev.kind == "start":
                if self.session.job and not self.session.job.done():
                    self.session.job.cancel()
                self._last_partial_t = time.monotonic()
                self._trigger_vision_prefill()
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
                await self.session.emit("live.transcript", role="user", text=partial)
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
            await self.session.emit("live.transcript", role="user", text=text)
            await self.session.start(text)
        except asyncio.CancelledError:
            raise
        except Exception:
            if not self._closed:
                await self.session.label("Listening")

    def cancel_tools(self) -> None:
        if self.session.job and not self.session.job.done():
            self.session.job.cancel()

    async def close(self) -> None:
        self._closed = True
        for t in list(self._tasks):
            t.cancel()
        if self._tasks:
            await asyncio.gather(*self._tasks, return_exceptions=True)
        self._tasks.clear()
