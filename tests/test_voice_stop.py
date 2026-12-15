"""Exercise the CLI's stop path without installing hooks or opening a real device."""
import asyncio
from types import SimpleNamespace

import pytest

from freefall import audio, cli
from freefall.act.interrupt import ESC_KEYCODE, UserInputMonitor
from freefall.brain import Brain
from freefall.capture import backends, displays
from freefall.capture.capturer import Capturer
from freefall.config import Config
from freefall.safety import KillSwitch
from freefall.types import DisplayGeometry


@pytest.mark.parametrize("when", ["listening", "transcribing", "late result", "monitor lost"])
def test_stop_during_voice_startup(monkeypatch, tmp_path, capsys, when):
    async def run():
        started = asyncio.Event()
        release = asyncio.Event()
        closed = asyncio.Event()
        monitors = []

        def start(monitor):
            monitors.append(monitor)
            return monitor

        async def microphone():
            try:
                if when in ("listening", "monitor lost"):
                    started.set()
                    await asyncio.Future()
                yield b"\x40\x1f" * 1600, 16000
                yield bytes(16000), 16000
                await asyncio.Future()
            finally:
                closed.set()

        async def transcribe(pcm, rate):
            started.set()
            await release.wait()
            return "open calendar"

        monkeypatch.setattr(UserInputMonitor, "start", start)
        monkeypatch.setattr(UserInputMonitor, "stop", lambda self: monitors.remove(self))
        monkeypatch.setattr(displays, "pick_display", lambda _: DisplayGeometry(1, 0, 0, 640, 480, 1, True))
        monkeypatch.setattr(backends, "make_backend", lambda *_: SimpleNamespace(name="fake"))
        monkeypatch.setattr(Capturer, "start", lambda self: self)
        monkeypatch.setattr(audio, "mic_chunks", microphone)
        monkeypatch.setattr(audio, "make_stt", lambda *_: SimpleNamespace(name="fake", transcribe=transcribe))
        monkeypatch.setattr(Brain, "run", lambda *_: pytest.fail("a stopped request started a task"))
        args = cli.build_parser().parse_args(["run", "--voice"])
        cfg = Config(provider="fake:demo", decider="local", data_dir=str(tmp_path), runs_dir=str(tmp_path))
        job = asyncio.create_task(cli._run_async(args, cfg))
        try:
            await asyncio.wait_for(started.wait(), 2)
            monitor, = monitors
            if when == "monitor lost":
                monitor.killswitch.trigger("input monitor stopped")
            else:
                # Real monitor logic, synthetic events only.
                monitor.handle("key_down", ESC_KEYCODE, False, now=1.0)
                assert not monitor.killswitch.stopped and not job.done()
                monitor.handle("key_down", ESC_KEYCODE, False, now=1.2)
                if when == "late result":
                    release.set()
            assert await asyncio.wait_for(job, 2) == 1
            assert closed.is_set() and not monitors
            output = capsys.readouterr().out
            assert "no utterance" not in output and "open calendar" not in output
            assert monitor.killswitch.reason in output
        finally:
            job.cancel()
            await asyncio.gather(job, return_exceptions=True)

    asyncio.run(run())


def test_cancelling_as_the_first_result_arrives_closes_the_source(monkeypatch):
    async def run():
        closed = asyncio.Event()

        async def microphone():
            try:
                yield b"\x40\x1f" * 16000, 16000
                yield bytes(16000), 16000
                await asyncio.Future()
            finally:
                closed.set()

        def output(line):
            if line.startswith("voice intent:"):
                startup.cancel()

        monkeypatch.setattr(audio, "mic_chunks", microphone)
        brain = SimpleNamespace(killswitch=KillSwitch(), add_utterance=lambda _: None)
        args = SimpleNamespace(voice_file=None)
        startup = asyncio.create_task(cli._voice_start(args, Config(stt="fake:open notes"), None, brain, output))
        with pytest.raises(asyncio.CancelledError):
            await asyncio.wait_for(startup, 2)
        assert closed.is_set() and brain._voice_task.done()

    asyncio.run(run())
