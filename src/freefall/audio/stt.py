"""Pluggable speech-to-text (batch and real-time streaming). Specs:

  openai:<model>        OpenAI /v1/audio/transcriptions (e.g. gpt-4o-mini-transcribe)
  groq:<model>          Groq OpenAI-compatible transcription endpoint
  openai-compatible:<m> local or self-hosted OpenAI-compatible transcription endpoint
  gemini:<model>        Google Gemini generateContent with inline WAV audio
  deepgram:<model>      Deepgram WebSocket streaming ASR (e.g. deepgram:nova-3)
  ws-stt:<model>        local or self-hosted WebSocket streaming ASR (e.g. Sherpa-ONNX, WhisperLiveKit, FunASR)
  fake:<text>           batch fake recognizer (tests)
  fake-stream:<text>    streaming fake recognizer (tests)
"""
from __future__ import annotations

import asyncio
import base64
import io
import json
import os
import time
import wave
from dataclasses import dataclass
from typing import Any, AsyncIterator, Callable, Protocol, runtime_checkable
from urllib.parse import urlencode, urlsplit, urlunsplit

import httpx

from ..config import Config, _is_loopback, split_spec
from ..providers._http import _safe_error_text, client
from ..redact import redact


@dataclass(frozen=True)
class TranscriptChunk:
    """One incremental transcript update emitted by a streaming ASR session."""

    text: str
    is_final: bool = False
    speech_final: bool = False


class STT(Protocol):
    name: str

    async def transcribe(self, pcm: bytes, rate: int) -> str: ...


@runtime_checkable
class StreamingSession(Protocol):
    async def send(self, pcm: bytes) -> None: ...
    async def finish(self) -> None: ...
    def events(self) -> AsyncIterator[TranscriptChunk]: ...
    async def close(self) -> None: ...


@runtime_checkable
class StreamingSTT(STT, Protocol):
    def open_stream(self, rate: int) -> StreamingSession: ...


def pcm_to_wav(pcm: bytes, rate: int) -> bytes:
    buf = io.BytesIO()
    with wave.open(buf, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(rate)
        w.writeframes(pcm)
    return buf.getvalue()


# Local OpenAI-compatible servers (LiteLLM, vLLM, faster-whisper-server, ...)
# often run without a key, like the openai-compatible planner provider.
KEYLESS_VENDORS = {"openai-compatible"}


def _to_ws_url(vendor: str, raw: str, *, default_path: str = "") -> str:
    """Validate and convert an http(s) or ws(s) endpoint to ws(s).

    Refuses embedded credentials and cleartext ws:// to non-loopback hosts
    unless FREEFALL_ALLOW_CLEARTEXT_BASE_URL=1 is set.
    """
    try:
        parts = urlsplit(raw)
        host = parts.hostname
        _ = parts.port
    except ValueError:
        raise ValueError(f"STT URL for {vendor!r} is not a valid URL") from None
    if parts.username is not None or parts.password is not None or "@" in parts.netloc:
        raise ValueError(f"STT URL for {vendor!r} must not contain credentials")
    scheme = parts.scheme.lower()
    if scheme == "http":
        scheme = "ws"
    elif scheme == "https":
        scheme = "wss"
    if scheme not in ("ws", "wss") or not host:
        raise ValueError(f"STT URL for {vendor!r} must be ws://, wss://, http:// or https://")
    if scheme == "ws" and not _is_loopback(host) and os.environ.get("FREEFALL_ALLOW_CLEARTEXT_BASE_URL") != "1":
        raise ValueError(
            f"STT URL for {vendor!r} uses cleartext ws:// to {host!r}; "
            "use wss://, an SSH tunnel, or set FREEFALL_ALLOW_CLEARTEXT_BASE_URL=1"
        )
    path = parts.path.rstrip("/")
    if default_path and not path.endswith(default_path):
        path = f"{path}{default_path}"
    return urlunsplit((scheme, parts.netloc, path, parts.query, ""))


def _is_local_url(url: str) -> bool:
    try:
        return _is_loopback(urlsplit(url).hostname)
    except ValueError:
        return False


class OpenAITranscription:
    def __init__(self, model: str, api_key: str | None, base_url: str, vendor: str = "openai"):
        self.model = model
        self.vendor = vendor
        self.name = f"{vendor}:{model}"
        self._key = api_key
        self.base_url = base_url
        self.vendor = vendor
        self.last_ms = 0.0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        if not self._key and not (self.vendor in KEYLESS_VENDORS and _is_local_url(self.base_url)):
            raise RuntimeError(f"no API key for STT {self.name}")
        headers = {"authorization": f"Bearer {self._key}"} if self._key else {}
        t0 = time.perf_counter()
        resp = await client(self.base_url).post(
            f"{self.base_url}/audio/transcriptions",
            headers=headers,
            data={"model": self.model, "response_format": "json"},
            files={"file": ("audio.wav", pcm_to_wav(pcm, rate), "audio/wav")},
            timeout=httpx.Timeout(30.0),
        )
        self.last_ms = (time.perf_counter() - t0) * 1000
        if resp.status_code >= 400:
            raise RuntimeError(f"STT HTTP {resp.status_code}: {_safe_error_text(resp.content, 200)}")
        return (resp.json().get("text") or "").strip()


class GeminiTranscription:
    _PROMPT = (
        "Transcribe this audio verbatim. Return only the spoken words, "
        "or an empty string if there is no speech."
    )

    def __init__(self, model: str, api_key: str | None, base_url: str):
        self.model = (model or "gemini-3.5-flash-lite").removeprefix("models/")
        self.name = f"gemini:{self.model}"
        self._key = api_key
        self.base_url = base_url
        self.last_ms = 0.0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        if not self._key:
            raise RuntimeError(f"no API key for STT {self.name}")
        audio_b64 = base64.b64encode(pcm_to_wav(pcm, rate)).decode("ascii")
        payload = {
            "contents": [
                {
                    "role": "user",
                    "parts": [
                        {"inline_data": {"mime_type": "audio/wav", "data": audio_b64}},
                        {"text": self._PROMPT},
                    ],
                }
            ],
            "generationConfig": {"temperature": 0.0, "maxOutputTokens": 256},
        }
        t0 = time.perf_counter()
        resp = await client(self.base_url).post(
            f"{self.base_url}/models/{self.model}:generateContent",
            headers={"x-goog-api-key": self._key, "content-type": "application/json"},
            json=payload,
            timeout=httpx.Timeout(30.0),
        )
        self.last_ms = (time.perf_counter() - t0) * 1000
        if resp.status_code >= 400:
            raise RuntimeError(f"STT HTTP {resp.status_code}: {_safe_error_text(resp.content, 200)}")
        parts = [
            part.get("text", "")
            for cand in resp.json().get("candidates", [])
            for part in cand.get("content", {}).get("parts", [])
            if part.get("text") and not part.get("thought")
        ]
        return "".join(parts).strip()


async def _default_ws_connect(url: str, headers: dict[str, str]):
    import websockets

    return await websockets.connect(url, additional_headers=headers or None, open_timeout=10.0)


def _parse_deepgram_event(raw: str | bytes) -> TranscriptChunk | None:
    if isinstance(raw, bytes):
        return None
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict) or data.get("type") != "Results":
        return None
    alts = (data.get("channel") or {}).get("alternatives") or []
    text = (alts[0].get("transcript") if alts and isinstance(alts[0], dict) else "") or ""
    text = text.strip()
    is_final = bool(data.get("is_final"))
    speech_final = bool(data.get("speech_final"))
    if not text and not speech_final:
        return None
    return TranscriptChunk(text=text, is_final=is_final, speech_final=speech_final)


def _parse_generic_ws_event(raw: str | bytes) -> TranscriptChunk | None:
    """Parse common open-source streaming ASR JSON payloads (Sherpa-ONNX,
    WhisperLiveKit, FunASR, custom OpenAI-compatible gateways)."""
    if isinstance(raw, bytes):
        return None
    try:
        data = json.loads(raw)
    except json.JSONDecodeError:
        return None
    if not isinstance(data, dict):
        return None
    if data.get("type") == "error":
        raise RuntimeError(redact(str(data.get("message") or data.get("error") or "streaming STT error"))[:200])
    if "partial" in data and isinstance(data["partial"], str):
        text = data["partial"].strip()
        return TranscriptChunk(text=text, is_final=False, speech_final=False) if text else None
    if "final" in data and isinstance(data["final"], str):
        text = data["final"].strip()
        return TranscriptChunk(text=text, is_final=True, speech_final=True) if text else None
    text = data.get("text")
    if not isinstance(text, str):
        text = data.get("transcript")
    if not isinstance(text, str):
        return None
    text = text.strip()
    is_final = bool(data.get("is_final") or data.get("final") or data.get("type") == "final")
    speech_final = bool(data.get("speech_final") or (is_final and data.get("endpoint", True)))
    if not text and not speech_final:
        return None
    return TranscriptChunk(text=text, is_final=is_final, speech_final=speech_final)


class _WebSocketStreamSession:
    """Shared PCM16 WebSocket streaming session for Deepgram and open-source ASR."""

    def __init__(
        self,
        *,
        url: str,
        headers: dict[str, str],
        close_payload: str,
        parser: Callable[[str | bytes], TranscriptChunk | None],
        connect: Callable[[str, dict[str, str]], Any] = _default_ws_connect,
    ):
        self._url = url
        self._headers = headers
        self._close_payload = close_payload
        self._parser = parser
        self._connect = connect
        self._ws: Any = None
        self._connect_lock = asyncio.Lock()
        self._connected = asyncio.Event()
        self._closed = False
        self._finished = False

    async def _ensure_ws(self):
        if self._ws is not None:
            return self._ws
        async with self._connect_lock:
            if self._ws is None:
                if self._closed:
                    raise RuntimeError("streaming STT session is closed")
                try:
                    self._ws = await self._connect(self._url, self._headers)
                except Exception as exc:
                    raise RuntimeError(f"streaming STT connect failed: {redact(str(exc))[:200]}") from None
                self._connected.set()
            return self._ws

    async def send(self, pcm: bytes) -> None:
        if not pcm or self._closed or self._finished:
            return
        ws = await self._ensure_ws()
        await ws.send(pcm)

    async def finish(self) -> None:
        if self._closed or self._finished:
            return
        self._finished = True
        if self._ws is None:
            self._connected.set()
            return
        try:
            await self._ws.send(self._close_payload)
        except Exception:
            pass

    async def events(self) -> AsyncIterator[TranscriptChunk]:
        await self._connected.wait()
        ws = self._ws
        if ws is None:
            return
        try:
            async for raw in ws:
                chunk = self._parser(raw)
                if chunk is not None:
                    yield chunk
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            if not self._closed:
                raise RuntimeError(f"streaming STT error: {redact(str(exc))[:200]}") from None

    async def close(self) -> None:
        self._closed = True
        self._connected.set()
        ws, self._ws = self._ws, None
        if ws is not None:
            try:
                await ws.close()
            except Exception:
                pass


async def _collect_stream_transcript(stt: StreamingSTT, pcm: bytes, rate: int, chunk_ms: int = 100) -> str:
    """Batch fallback helper: feed `pcm` through `stt.open_stream` and collect final text."""
    session = stt.open_stream(rate)
    finals: list[str] = []
    last_partial = ""

    async def consume() -> None:
        nonlocal last_partial
        async for ev in session.events():
            if ev.is_final:
                if ev.text:
                    finals.append(ev.text)
                last_partial = ""
            elif ev.text:
                last_partial = ev.text

    reader = asyncio.create_task(consume())
    step = max(2, int(rate * chunk_ms / 1000) * 2)
    try:
        for i in range(0, len(pcm), step):
            await session.send(pcm[i : i + step])
        await session.finish()
        await reader
    finally:
        reader.cancel()
        await asyncio.gather(reader, return_exceptions=True)
        await session.close()
    parts = [*finals, *([last_partial] if last_partial else [])]
    return " ".join(parts).strip()


class DeepgramStreamingSTT:
    """Real-time WebSocket streaming ASR via Deepgram `/v1/listen`."""

    def __init__(
        self,
        model: str,
        api_key: str | None,
        base_url: str,
        *,
        connect: Callable[[str, dict[str, str]], Any] = _default_ws_connect,
    ):
        self.model = model or "nova-3"
        self.name = f"deepgram:{self.model}"
        self._key = api_key
        self.base_url = base_url
        self._connect = connect
        self.last_ms = 0.0

    def _stream_url(self, rate: int) -> str:
        ws_base = _to_ws_url("deepgram", self.base_url, default_path="/listen")
        qs = urlencode({
            "model": self.model,
            "encoding": "linear16",
            "sample_rate": rate,
            "channels": 1,
            "interim_results": "true",
            "smart_format": "true",
        })
        sep = "&" if "?" in ws_base else "?"
        return f"{ws_base}{sep}{qs}"

    def open_stream(self, rate: int) -> StreamingSession:
        if not self._key:
            raise RuntimeError(f"no API key for STT {self.name}")
        return _WebSocketStreamSession(
            url=self._stream_url(rate),
            headers={"Authorization": f"Token {self._key}"},
            close_payload=json.dumps({"type": "CloseStream"}),
            parser=_parse_deepgram_event,
            connect=self._connect,
        )

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        t0 = time.perf_counter()
        text = await _collect_stream_transcript(self, pcm, rate)
        self.last_ms = (time.perf_counter() - t0) * 1000
        return text


class WebSocketStreamingSTT:
    """Real-time WebSocket streaming ASR for local/open-source servers
    (e.g. Sherpa-ONNX, WhisperLiveKit, FunASR, or custom gateways).

    Sends raw PCM16 mono frames, terminates with `{"type": "eof"}`, and accepts
    JSON incremental messages carrying `text`/`transcript`/`partial`/`final`.
    """

    def __init__(
        self,
        model: str,
        api_key: str | None,
        base_url: str,
        vendor: str = "ws-stt",
        *,
        connect: Callable[[str, dict[str, str]], Any] = _default_ws_connect,
    ):
        self.model = model or "default"
        self.name = f"{vendor}:{self.model}"
        self._key = api_key
        self.base_url = base_url
        self.vendor = vendor
        self._connect = connect
        self.last_ms = 0.0

    def _stream_url(self, rate: int) -> str:
        ws_base = _to_ws_url(self.vendor, self.base_url)
        qs = urlencode({"model": self.model, "sample_rate": rate, "encoding": "pcm_s16le", "channels": 1})
        sep = "&" if "?" in ws_base else "?"
        return f"{ws_base}{sep}{qs}"

    def open_stream(self, rate: int) -> StreamingSession:
        url = self._stream_url(rate)
        headers = {"Authorization": f"Bearer {self._key}"} if self._key else {}
        return _WebSocketStreamSession(
            url=url,
            headers=headers,
            close_payload=json.dumps({"type": "eof"}),
            parser=_parse_generic_ws_event,
            connect=self._connect,
        )

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        t0 = time.perf_counter()
        text = await _collect_stream_transcript(self, pcm, rate)
        self.last_ms = (time.perf_counter() - t0) * 1000
        return text


class FakeSTT:
    def __init__(self, text: str = ""):
        self.text = text
        self.name = "fake"
        self.calls = 0

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        self.calls += 1
        # Partial transcripts grow with audio length, like a real recognizer.
        words = self.text.split()
        secs = len(pcm) / 2 / rate
        n = max(1, min(len(words), int(secs * 3)))
        return " ".join(words[:n])


class _FakeStreamingSession:
    def __init__(self, text: str, rate: int, parent: FakeStreamingSTT):
        self._words = text.split()
        self._rate = max(1, rate)
        self._parent = parent
        self._bytes = 0
        self._emitted = 0
        self._queue: asyncio.Queue[TranscriptChunk | None] = asyncio.Queue()
        self._closed = False

    async def send(self, pcm: bytes) -> None:
        if self._closed or not pcm:
            return
        self._parent.chunks_sent += 1
        self._bytes += len(pcm)
        secs = self._bytes / 2 / self._rate
        target = min(len(self._words), int(secs * 4))
        if target > self._emitted:
            self._emitted = target
            partial = " ".join(self._words[:target])
            await self._queue.put(TranscriptChunk(text=partial, is_final=False, speech_final=False))

    async def finish(self) -> None:
        if self._closed:
            return
        full = " ".join(self._words)
        if full:
            await self._queue.put(TranscriptChunk(text=full, is_final=True, speech_final=True))
        await self._queue.put(None)

    async def events(self) -> AsyncIterator[TranscriptChunk]:
        while True:
            item = await self._queue.get()
            if item is None:
                return
            yield item

    async def close(self) -> None:
        if not self._closed:
            self._closed = True
            await self._queue.put(None)


class FakeStreamingSTT:
    """Offline streaming ASR for tests: emits growing partials as PCM arrives."""

    def __init__(self, text: str = ""):
        self.text = text
        self.name = "fake-stream"
        self.streams_opened = 0
        self.chunks_sent = 0
        self.transcribe_calls = 0

    def open_stream(self, rate: int) -> StreamingSession:
        self.streams_opened += 1
        return _FakeStreamingSession(self.text, rate, self)

    async def transcribe(self, pcm: bytes, rate: int) -> str:
        self.transcribe_calls += 1
        return self.text


def make_stt(spec: str, config: Config) -> STT:
    vendor, model = split_spec(spec)
    if vendor == "fake":
        return FakeSTT(model)
    if vendor == "fake-stream":
        return FakeStreamingSTT(model)
    if vendor in {"openai", "groq", "openai-compatible"}:
        return OpenAITranscription(model, config.api_key(vendor), config.base_url(vendor), vendor)
    if vendor == "gemini":
        return GeminiTranscription(model, config.api_key("gemini"), config.base_url("gemini"))
    if vendor == "deepgram":
        return DeepgramStreamingSTT(model, config.api_key("deepgram"), config.base_url("deepgram"))
    if vendor in {"ws-stt", "streaming-stt"}:
        return WebSocketStreamingSTT(model, config.api_key(vendor), config.base_url(vendor), vendor)
    raise ValueError(f"unknown STT {spec!r}")
