"""Offline replays of Live's frame pump with a virtual clock."""
import asyncio
from types import SimpleNamespace

import pytest
from PIL import Image

from freefall.capture import FrameRing, encode_jpeg
from freefall.capture import ring as ring_module
from freefall.live import agent as live
from freefall.live.fake import FakeLiveBackend
from freefall.types import Frame


def screen(t, x=None):
    image = Image.new("RGB", (320, 160), "black")
    if x is not None:
        image.paste("white", (x, 64, x + 32, 96))
    return Frame(encode_jpeg(image), *image.size, t)


def replay(monkeypatch, frames, *, until, fps=1.0, active=True, first_send_s=0.0, refuse=None):
    """Feed captures during both waits and sends. Stop at the virtual deadline."""
    now = 0.0
    ring = FrameRing()
    clock = SimpleNamespace(now=lambda: now, time=lambda: now)
    backend = FakeLiveBackend()
    backend.max_fps = fps
    backend.prefers_crops = fps == 0.5  # Match Realtime's rate and crop preference.
    agent = live.LiveAgent(SimpleNamespace(clock=clock, ring=ring), backend, None, None, busy_hold_s=until)
    if active:
        agent.last_tool_t = now
    attempts, sent = [], []

    async def sleep(seconds):
        nonlocal now
        now += seconds
        if now > until:
            asyncio.current_task().cancel()
            await asyncio.sleep(0)
        while frames and frames[0].t <= now:
            ring.push(frames.pop(0))
        backend.idle_s = now - sent[-1][0] if sent else 0

    async def send(frame, note=""):
        attempts.append((now, frame.seq))
        if len(attempts) == refuse:
            return False
        assert not sent or now - sent[-1][0] >= 1 / fps
        sent.append((now, frame))
        if len(sent) == 1:
            await sleep(first_send_s)
        return True

    backend.send_frame = send
    # Advance both the ring poll and the pacing wait without changing asyncio's clock.
    monkeypatch.setattr(ring_module, "asyncio", SimpleNamespace(get_running_loop=lambda: clock, sleep=sleep))
    monkeypatch.setattr(live, "asyncio", SimpleNamespace(sleep=sleep))
    monkeypatch.setattr(live, "time", SimpleNamespace(monotonic=clock.now))
    ring.push(frames.pop(0))
    with pytest.raises(asyncio.CancelledError):
        asyncio.run(agent._frames())
    return attempts, sent, agent.metrics


@pytest.mark.parametrize("fps, active, gap", [(1.0, True, 1.0), (0.5, True, 2.0), (1.0, False, 3.0)])
def test_live_uses_newest_frame_at_next_slot(monkeypatch, fps, active, gap):
    # The transient box disappears before the slot. The final frame repeats once.
    frames = [screen(0), screen(0.375, 16), screen(gap - 0.125, 256), screen(gap + 0.5, 256)]
    attempts, sent, metrics = replay(
        monkeypatch, frames, until=2 * gap + 0.1, fps=fps, active=active, first_send_s=0.25
    )
    assert attempts == [(0, 1), (gap, 3)]
    assert sent[1][0] - sent[1][1].t == 0.125
    assert "crop" not in sent[0][1].meta
    assert ("crop" in sent[1][1].meta) == (fps == 0.5)
    assert (metrics.frames_sent, metrics.frames_skipped) == (2, 1)


def test_live_slow_send_does_not_add_another_gap(monkeypatch):
    frames = [screen(0), screen(0.5, 16), screen(1.125, 256)]
    attempts, _, _ = replay(monkeypatch, frames, until=2.5, first_send_s=1.25)
    assert attempts == [(0, 1), (1.25, 3)]


@pytest.mark.parametrize("active, due", [(True, 66), (False, 68)])
def test_live_keepalive_uses_a_frame_slot(monkeypatch, active, due):
    # First five-second timeout past the 60 s idle threshold. No further captures.
    attempts, _, metrics = replay(monkeypatch, [screen(0), screen(65.125, 16)], until=69, active=active)
    assert attempts == [(0, 1), (65, 1), (due, 2)]
    assert metrics.frames_sent == 3


def test_live_retries_a_declined_crop_without_advancing_the_baseline(monkeypatch):
    attempts, sent, metrics = replay(monkeypatch, [screen(0), screen(0.5, 16)], until=5, fps=0.5, refuse=2)
    assert attempts == [(0, 1), (2, 2), (4, 2)]
    assert "crop" in sent[-1][1].meta
    assert (metrics.frames_sent, metrics.crops_sent) == (2, 1)


def test_live_discards_declined_change_if_screen_reverts(monkeypatch):
    frames = [screen(0), screen(0.5, 16), screen(1.5)]
    attempts, _, metrics = replay(monkeypatch, frames, until=3, refuse=2)
    assert attempts == [(0, 1), (1, 2)]
    assert (metrics.frames_sent, metrics.frames_skipped) == (1, 1)


def test_live_cancel_while_paced_does_not_send_pending_frame(monkeypatch):
    attempts, _, metrics = replay(monkeypatch, [screen(0), screen(0.25, 16)], until=0.75)
    assert attempts == [(0, 1)]
    assert metrics.frames_sent == 1
