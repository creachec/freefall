import asyncio
import json

import httpx
import pytest

from freefall.audio import FakeStreamingSTT, VoicePipeline
from freefall.audio.stt import (
    DeepgramStreamingSTT,
    OpenAITranscription,
    WebSocketStreamingSTT,
    make_stt,
)
from freefall.config import Config
from freefall.decide.fake import FakeDecider
from freefall.providers.fake import FakeProvider
from test_server import HEADER, client, send, until


class FakeWebSocket:
    """In-memory async WebSocket for offline streaming STT tests."""

    def __init__(self, incoming: list[str], *, emit_after_close: list[str] | None = None):
        self.sent: list[bytes | str] = []
        self.closed = False
        self._queue: asyncio.Queue[str | None] = asyncio.Queue()
        self._after_close = list(emit_after_close or [])
        for msg in incoming:
            self._queue.put_nowait(msg)

    async def send(self, data: bytes | str) -> None:
        self.sent.append(data)
        if isinstance(data, str):
            for msg in self._after_close:
                await self._queue.put(msg)
            await self._queue.put(None)

    async def close(self) -> None:
        self.closed = True
        await self._queue.put(None)

    def __aiter__(self):
        return self

    async def __anext__(self) -> str:
        item = await self._queue.get()
        if item is None:
            raise StopAsyncIteration
        return item


def test_voice_pipeline_streams_chunks_and_acts_early_without_batch_transcribe():
    stt = FakeStreamingSTT("open safari and search for freefall")
    intents, finals = [], []
    pipe = VoicePipeline(
        stt,
        FakeDecider({"addressed_to_agent": 0.95, "intent_complete": 0.92}),
        on_intent=intents.append,
        on_final=finals.append,
    )

    async def pcm_stream():
        # 20 chunks of 100 ms each at 16 kHz (3200 bytes/chunk) = 2.0 s total.
        chunk = b"\x01\x00" * 1600
        for _ in range(20):
            yield chunk, 16000
            await asyncio.sleep(0.005)

    events = asyncio.run(pipe.run(pcm_stream()))
    assert stt.streams_opened == 1
    assert stt.chunks_sent == 20
    assert stt.transcribe_calls == 0

    partials = [e for e in events if e.kind == "partial"]
    intent_evs = [e for e in events if e.kind == "intent"]
    final_evs = [e for e in events if e.kind == "final"]
    assert len(partials) >= 4
    assert len(intent_evs) == 1
    assert len(final_evs) == 1
    assert intent_evs[0].t <= final_evs[0].t
    assert intents[0] != finals[0]  # acted on an early partial
    assert finals == ["open safari and search for freefall"]


def test_deepgram_streaming_stt_protocol_and_key_redaction():
    seen = {}
    ws = FakeWebSocket(
        [
            json.dumps({
                "type": "Results",
                "is_final": False,
                "speech_final": False,
                "channel": {"alternatives": [{"transcript": "open"}]},
            }),
            json.dumps({
                "type": "Results",
                "is_final": True,
                "speech_final": False,
                "channel": {"alternatives": [{"transcript": "open safari"}]},
            }),
        ],
        emit_after_close=[
            json.dumps({
                "type": "Results",
                "is_final": True,
                "speech_final": True,
                "channel": {"alternatives": [{"transcript": "right now"}]},
            }),
        ],
    )

    async def fake_connect(url: str, headers: dict[str, str]):
        seen["url"] = url
        seen["headers"] = headers
        return ws

    stt = DeepgramStreamingSTT("nova-3", "dg-secret-key-999", "https://api.deepgram.com/v1", connect=fake_connect)
    text = asyncio.run(stt.transcribe(b"\x01\x02" * 1600, 16000))

    assert text == "open safari right now"
    assert seen["url"].startswith("wss://api.deepgram.com/v1/listen?")
    assert "model=nova-3" in seen["url"]
    assert "encoding=linear16" in seen["url"]
    assert "sample_rate=16000" in seen["url"]
    assert seen["headers"] == {"Authorization": "Token dg-secret-key-999"}
    assert any(isinstance(frame, bytes) for frame in ws.sent)
    assert json.loads(ws.sent[-1]) == {"type": "CloseStream"}
    assert ws.closed

    # Connection errors scrub token shapes and never echo secrets.
    async def broken_connect(url: str, headers: dict[str, str]):
        raise RuntimeError("rejected Authorization: Token dg-secret-key-999")

    bad_stt = DeepgramStreamingSTT("nova-3", "dg-secret-key-999", "https://api.deepgram.com/v1", connect=broken_connect)
    with pytest.raises(RuntimeError) as exc:
        asyncio.run(bad_stt.transcribe(b"\x01\x02" * 160, 16000))
    assert "dg-secret-key-999" not in str(exc.value)


def test_ws_streaming_stt_open_source_server_and_url_safety():
    seen = {}
    ws = FakeWebSocket(
        [
            json.dumps({"partial": "check"}),
            json.dumps({"text": "check mail", "is_final": True}),
        ],
        emit_after_close=[json.dumps({"final": "please"})],
    )

    async def fake_connect(url: str, headers: dict[str, str]):
        seen["url"] = url
        seen["headers"] = headers
        return ws

    stt = WebSocketStreamingSTT("sherpa-onnx", None, "http://localhost:8000/v1/audio/stream", connect=fake_connect)
    text = asyncio.run(stt.transcribe(b"\x01\x02" * 1600, 16000))
    assert text == "check mail please"
    assert seen["url"].startswith("ws://localhost:8000/v1/audio/stream?")
    assert "model=sherpa-onnx" in seen["url"]
    assert seen["headers"] == {}
    assert json.loads(ws.sent[-1]) == {"type": "eof"}

    # Non-loopback cleartext ws:// and embedded credentials are rejected.
    remote_http = WebSocketStreamingSTT("whisper", None, "http://asr.example.com/v1/audio/stream")
    with pytest.raises(ValueError, match="cleartext ws://"):
        remote_http.open_stream(16000)

    cred_url = WebSocketStreamingSTT("whisper", None, "wss://user:pass@asr.example.com/v1/audio/stream")
    with pytest.raises(ValueError, match="credentials"):
        cred_url.open_stream(16000)


def test_openai_compatible_local_stt_allows_no_key_while_cloud_requires_key(monkeypatch):
    seen_headers = {}

    def handler(request: httpx.Request) -> httpx.Response:
        seen_headers.update(dict(request.headers))
        return httpx.Response(200, json={"text": "local whisper output"})

    async_client = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    monkeypatch.setattr("freefall.audio.stt.client", lambda _url: async_client)

    local_stt = OpenAITranscription("whisper-small", None, "http://localhost:8000/v1", vendor="openai-compatible")
    assert asyncio.run(local_stt.transcribe(b"\x00\x00" * 800, 16000)) == "local whisper output"
    assert "authorization" not in {k.lower() for k in seen_headers}

    cloud_stt = OpenAITranscription("gpt-4o-mini-transcribe", None, "https://api.openai.com/v1", vendor="openai")
    with pytest.raises(RuntimeError, match="no API key"):
        asyncio.run(cloud_stt.transcribe(b"\x00\x00" * 800, 16000))

    asyncio.run(async_client.aclose())


def test_make_stt_resolves_streaming_specs():
    cfg = Config()
    assert isinstance(make_stt("fake-stream:hello", cfg), FakeStreamingSTT)
    assert isinstance(make_stt("deepgram:nova-3", cfg), DeepgramStreamingSTT)
    assert isinstance(make_stt("ws-stt:sherpa", cfg), WebSocketStreamingSTT)


def test_session_streams_audio_chunks_in_realtime_on_websocket(monkeypatch):
    stt = FakeStreamingSTT("summarize the open document")
    seen_tasks: list[str] = []

    class Planner(FakeProvider):
        async def stream(self, messages, *a, **kw):
            seen_tasks.append(messages[-1].content)
            yield 'done "ok"\n'

    monkeypatch.setattr("freefall.server.session.make_stt", lambda *_: stt)
    monkeypatch.setattr("freefall.server.session.get_provider", lambda *_: Planner())

    async def run():
        async with client() as (ws, s):
            s.cfg.provider = "openrouter:test/planner"
            s.cfg.stt = "fake-stream:summarize the open document"
            # Stream 3 PCM16 audio frames before input.audio.end arrives.
            for seq in range(1, 4):
                await ws.send(HEADER.pack(2, float(seq) * 0.1, seq) + b"\x01\x00" * 2400)
                await asyncio.sleep(0.01)
            assert stt.streams_opened == 1
            assert stt.chunks_sent >= 1
            await send(ws, "input.audio.end")
            cmd = (await until(ws, "computer.commands"))["cmds"][0]
            assert cmd["line"] == 'done "ok"'
            await send(ws, "computer.command.results", results=[dict(cmd_id=cmd["cmd_id"], at=1, ok=True)])
            await until(ws, "task.updated", state="done")
            assert stt.transcribe_calls == 0
            assert "summarize the open document" in seen_tasks[0]

    asyncio.run(run())
