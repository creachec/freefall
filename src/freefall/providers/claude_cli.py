"""Zero-key Claude CLI provider: plans through the user's logged-in `claude` CLI.

Runs `claude -p` in locked-down headless stream-json mode:
- Empty ephemeral working directory (`~/.freefall/claude-cli-workdir`)
- Empty MCP config (`--strict-mcp-config --mcp-config <empty-mcp.json>`)
- All built-in tools and slash commands disabled (`--tools "" --disable-slash-commands`)
- No session persistence (`--no-session-persistence --setting-sources local`)
- Trimmed child environment with all provider API keys stripped so `claude` uses
  only the user's existing `claude.ai` subscription login.
- 1-slot pre-warmer (`_WarmPool`) keyed by `(model, sha256(system_text))` that
  pre-spawns one idle child right after a turn completes for ~0 ms spawn delay
  on the next turn.
"""
from __future__ import annotations

import asyncio
import atexit
import hashlib
import json
import os
import shutil
import subprocess
import sys
from collections import deque
from dataclasses import dataclass
from pathlib import Path
from typing import Any, AsyncIterator, Awaitable, Callable, Sequence

from .base import Frame, Message, ProviderError, StreamTiming, ToolSpec

DEFAULT_MODEL = "haiku"
INSTALL_HINT = (
    "Freefall could not find the `claude` CLI. Install Claude Code, run `claude login`, "
    "or set FREEFALL_CLAUDE_BIN to its executable path."
)

# Provider API keys stripped from the child environment so `claude` always uses
# the user's logged-in claude.ai subscription and never leaks brain secrets.
_STRIP_ENV_EXACT = frozenset({
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "CLAUDE_API_KEY",
    "OPENROUTER_API_KEY",
    "OPENAI_COMPATIBLE_API_KEY",
    "DEEPGRAM_API_KEY",
    "TYPESAFE_API_KEY",
    "DASHSCOPE_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "ANTHROPIC_BASE_URL",
    "FREEFALL_MCP_TOKEN",
})

_LIVE_PROCS: set[Any] = set()


@atexit.register
def _kill_leftovers() -> None:
    for proc in list(_LIVE_PROCS):
        try:
            if getattr(proc, "returncode", None) is None:
                proc.kill()
        except Exception:
            pid = getattr(proc, "pid", None)
            if isinstance(pid, int):
                try:
                    os.kill(pid, 15)
                except OSError:
                    pass
    _LIVE_PROCS.clear()


def find_claude(config: Any = None, env: dict[str, str] | None = None) -> str | None:
    """Locate the `claude` CLI executable without downloading or installing anything."""
    env = os.environ if env is None else env
    explicit = (getattr(config, "claude_bin", "") or env.get("FREEFALL_CLAUDE_BIN") or "").strip()
    if explicit:
        p = Path(os.path.expanduser(explicit))
        return str(p) if p.is_file() else None
    found = shutil.which("claude", path=env.get("PATH"))
    if found:
        return found
    exe = "claude.exe" if sys.platform == "win32" else "claude"
    fallback = Path.home() / ".local" / "bin" / exe
    if fallback.is_file():
        return str(fallback)
    return None


def child_env(env: dict[str, str] | None = None) -> dict[str, str]:
    """Return a copy of `env` stripped of all provider API keys."""
    src = os.environ if env is None else env
    out: dict[str, str] = {}
    for k, v in src.items():
        ku = k.upper()
        if ku in _STRIP_ENV_EXACT or ku.endswith("_API_KEY"):
            continue
        out[k] = v
    return out


def ensure_workdir(workdir: Path) -> Path:
    """Create the isolated empty workdir and its empty MCP config file."""
    workdir.mkdir(parents=True, exist_ok=True)
    empty_mcp = workdir / "empty-mcp.json"
    want = '{"mcpServers":{}}'
    try:
        if not empty_mcp.is_file() or empty_mcp.read_text(encoding="utf-8") != want:
            empty_mcp.write_text(want, encoding="utf-8")
    except OSError as exc:
        raise ProviderError(f"cannot prepare claude-cli workdir: {exc.strerror or exc}") from exc
    return empty_mcp


def build_argv(claude_bin: str, model: str, empty_mcp: Path, system_text: str) -> list[str]:
    """Build the locked-down headless `claude -p` stream-json argv."""
    return [
        claude_bin,
        "-p",
        "--model",
        model,
        "--strict-mcp-config",
        "--mcp-config",
        str(empty_mcp),
        "--disable-slash-commands",
        "--tools",
        "",
        "--no-session-persistence",
        "--setting-sources",
        "local",
        "--system-prompt",
        system_text,
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--include-partial-messages",
    ]


def build_payload(messages: Sequence[Message], images: Sequence[Frame]) -> tuple[str, dict[str, Any]]:
    """Return `(system_text, user_stream_json_payload)` for one planner turn."""
    system_text = "\n\n".join(m.content for m in messages if m.role == "system" and m.content)
    convo = [m for m in messages if m.role != "system" and m.content]
    if len(convo) == 1:
        convo_text = convo[0].content
    elif convo:
        convo_text = "\n\n".join(f"[{m.role}]\n{m.content}" for m in convo)
    else:
        convo_text = "Look at the screen and choose the next commands."

    content: list[dict[str, Any]] = [
        {
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": "image/jpeg",
                "data": frame.b64(),
            },
        }
        for frame in images
    ]
    content.append({"type": "text", "text": convo_text})
    payload = {
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        },
    }
    return system_text, payload


SpawnFn = Callable[[list[str], str, dict[str, str]], Awaitable[Any]]


async def _default_spawn(argv: list[str], cwd: str, env: dict[str, str]) -> asyncio.subprocess.Process:
    kwargs: dict[str, Any] = dict(
        cwd=cwd,
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.PIPE,
        limit=32 * 1024 * 1024,
    )
    if sys.platform == "win32":
        flags = getattr(subprocess, "CREATE_NO_WINDOW", 0)
        if flags:
            kwargs["creationflags"] = flags
    try:
        return await asyncio.create_subprocess_exec(*argv, **kwargs)
    except OSError as exc:
        raise ProviderError(f"could not start claude CLI ({exc.strerror or exc})") from exc


async def _terminate_proc(proc: Any, err_task: asyncio.Task | None = None) -> None:
    try:
        if getattr(proc, "returncode", None) is None:
            stdin = getattr(proc, "stdin", None)
            if stdin is not None and not stdin.is_closing():
                try:
                    stdin.close()
                except Exception:
                    pass
            try:
                proc.kill()
            except ProcessLookupError:
                pass
            except Exception:
                pass
            try:
                await asyncio.wait_for(proc.wait(), timeout=2.0)
            except Exception:
                pass
    finally:
        _LIVE_PROCS.discard(proc)
        if err_task is not None and not err_task.done():
            err_task.cancel()
            await asyncio.gather(err_task, return_exceptions=True)


async def _drain_stderr(stream: Any, buf: deque[str]) -> None:
    if stream is None:
        return
    try:
        while line := await stream.readline():
            buf.append(line.decode("utf-8", "replace").rstrip())
    except asyncio.CancelledError:
        raise
    except Exception:
        pass


@dataclass
class _WarmSlot:
    key: tuple[str, str]  # (model, sha256(system_text))
    loop: asyncio.AbstractEventLoop
    proc: Any
    err_buf: deque[str]
    err_task: asyncio.Task | None


class _WarmPool:
    """Single-slot process pre-warmer keyed by `(model, sha256(system_text))`.

    After a turn completes, pre-spawns one idle `claude` child waiting on stdin
    so the next turn starts with ~0 ms process launch latency.
    """

    def __init__(self) -> None:
        self._slot: _WarmSlot | None = None
        self._warm_task: asyncio.Task | None = None

    async def _spawn_slot(
        self,
        key: tuple[str, str],
        argv: list[str],
        cwd: str,
        env: dict[str, str],
        spawn_fn: SpawnFn,
    ) -> _WarmSlot:
        loop = asyncio.get_running_loop()
        proc = await spawn_fn(argv, cwd, env)
        _LIVE_PROCS.add(proc)
        err_buf: deque[str] = deque(maxlen=20)
        err_task = loop.create_task(_drain_stderr(getattr(proc, "stderr", None), err_buf))
        return _WarmSlot(key=key, loop=loop, proc=proc, err_buf=err_buf, err_task=err_task)

    async def acquire(
        self,
        key: tuple[str, str],
        argv: list[str],
        cwd: str,
        env: dict[str, str],
        spawn_fn: SpawnFn,
    ) -> _WarmSlot:
        loop = asyncio.get_running_loop()
        if self._warm_task is not None and not self._warm_task.done():
            if self._warm_task.get_loop() is loop:
                try:
                    await asyncio.wait_for(asyncio.shield(self._warm_task), timeout=0.05)
                except Exception:
                    pass
        slot = self._slot
        if slot is not None:
            self._slot = None
            if slot.loop is loop and slot.key == key and getattr(slot.proc, "returncode", None) is None:
                return slot
            await _terminate_proc(slot.proc, slot.err_task)
        return await self._spawn_slot(key, argv, cwd, env, spawn_fn)

    def schedule_prewarm(
        self,
        key: tuple[str, str],
        argv: list[str],
        cwd: str,
        env: dict[str, str],
        spawn_fn: SpawnFn,
    ) -> None:
        try:
            loop = asyncio.get_running_loop()
        except RuntimeError:
            return
        if loop.is_closed():
            return
        if self._warm_task is not None and not self._warm_task.done():
            if self._warm_task.get_loop() is loop:
                self._warm_task.cancel()

        async def _warm() -> None:
            try:
                old, self._slot = self._slot, None
                if old is not None:
                    await _terminate_proc(old.proc, old.err_task)
                slot = await self._spawn_slot(key, argv, cwd, env, spawn_fn)
                if self._slot is not None:
                    await _terminate_proc(slot.proc, slot.err_task)
                else:
                    self._slot = slot
            except asyncio.CancelledError:
                raise
            except Exception:
                pass

        self._warm_task = loop.create_task(_warm())

    async def close_all(self) -> None:
        task, self._warm_task = self._warm_task, None
        if task is not None and not task.done():
            try:
                if task.get_loop() is asyncio.get_running_loop():
                    task.cancel()
                    await asyncio.gather(task, return_exceptions=True)
            except Exception:
                pass
        slot, self._slot = self._slot, None
        if slot is not None:
            await _terminate_proc(slot.proc, slot.err_task)


_POOL = _WarmPool()


async def close_all() -> None:
    """Terminate any pre-warmed `claude` child process cleanly."""
    await _POOL.close_all()


class ClaudeCLIProvider:
    """Plans through the user's logged-in `claude` CLI without any API key."""

    supports_images = True
    supports_audio_in = False
    coordinate_space = "pixels"

    def __init__(
        self,
        model: str = "",
        *,
        claude_bin: str | None = None,
        workdir: str | Path | None = None,
        spawn: SpawnFn | None = None,
        pool: _WarmPool | None = None,
        prewarm: bool = True,
        turn_timeout_s: float = 90.0,
    ):
        self.model = (model or DEFAULT_MODEL).strip() or DEFAULT_MODEL
        self.name = f"claude-cli:{self.model}"
        self.claude_bin = claude_bin
        self.workdir = Path(workdir) if workdir is not None else (Path.home() / ".freefall" / "claude-cli-workdir")
        self._spawn: SpawnFn = spawn or _default_spawn
        self._pool: _WarmPool = pool if pool is not None else _POOL
        self.prewarm = prewarm
        self.turn_timeout_s = turn_timeout_s
        self.timing = StreamTiming()

    async def stream(
        self,
        messages: list[Message],
        *,
        images: Sequence[Frame] = (),
        tools: Sequence[ToolSpec] = (),
        max_tokens: int = 800,
    ) -> AsyncIterator[str]:
        del tools, max_tokens
        self.timing = StreamTiming()
        claude_bin = self.claude_bin or find_claude()
        if not claude_bin:
            raise ProviderError(INSTALL_HINT)

        empty_mcp = ensure_workdir(self.workdir)
        system_text, payload = build_payload(messages, images)
        argv = build_argv(claude_bin, self.model, empty_mcp, system_text)
        env = child_env()
        sys_hash = hashlib.sha256(system_text.encode("utf-8")).hexdigest()
        pool_key = (self.model, sys_hash)

        slot = await self._pool.acquire(pool_key, argv, str(self.workdir), env, self._spawn)
        proc = slot.proc
        turn_ok = False
        emitted_deltas = False
        saw_result = False
        fallback_parts: list[str] = []

        try:
            assert proc.stdin is not None and proc.stdout is not None
            raw_line = (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8")
            proc.stdin.write(raw_line)
            try:
                await proc.stdin.drain()
                proc.stdin.close()
            except (BrokenPipeError, ConnectionResetError) as exc:
                raise ProviderError("the claude CLI closed its input unexpectedly") from exc

            loop = asyncio.get_running_loop()
            deadline = loop.time() + self.turn_timeout_s

            while True:
                left = deadline - loop.time()
                if left <= 0:
                    raise TimeoutError
                try:
                    line = await asyncio.wait_for(proc.stdout.readline(), timeout=left)
                except (ValueError, asyncio.LimitOverrunError):
                    continue
                if not line:
                    break
                try:
                    msg = json.loads(line)
                except ValueError:
                    continue
                if not isinstance(msg, dict):
                    continue
                mtype = msg.get("type")
                if mtype == "stream_event":
                    self.timing.mark_headers()
                    ev = msg.get("event") or {}
                    if not isinstance(ev, dict):
                        continue
                    ev_type = ev.get("type")
                    if ev_type == "message_start":
                        usage = ((ev.get("message") or {}).get("usage") or {})
                        if isinstance(usage, dict) and isinstance(usage.get("input_tokens"), int):
                            self.timing.input_tokens = usage["input_tokens"]
                    elif ev_type == "message_delta":
                        usage = ev.get("usage") or {}
                        if isinstance(usage, dict) and isinstance(usage.get("output_tokens"), int):
                            self.timing.output_tokens = usage["output_tokens"]
                    elif ev_type == "content_block_delta":
                        delta = ev.get("delta") or {}
                        if isinstance(delta, dict) and delta.get("type") == "text_delta":
                            text = delta.get("text")
                            if isinstance(text, str) and text:
                                emitted_deltas = True
                                self.timing.mark_token()
                                yield text
                elif mtype == "assistant":
                    self.timing.mark_headers()
                    message = msg.get("message") or {}
                    if isinstance(message, dict):
                        usage = message.get("usage")
                        if isinstance(usage, dict):
                            if isinstance(usage.get("input_tokens"), int):
                                self.timing.input_tokens = usage["input_tokens"]
                            if isinstance(usage.get("output_tokens"), int):
                                self.timing.output_tokens = usage["output_tokens"]
                        for block in message.get("content") or ():
                            if isinstance(block, dict) and block.get("type") == "text" and isinstance(block.get("text"), str):
                                fallback_parts.append(block["text"])
                elif mtype == "result":
                    self.timing.mark_headers()
                    usage = msg.get("usage")
                    if isinstance(usage, dict):
                        if isinstance(usage.get("input_tokens"), int):
                            self.timing.input_tokens = usage["input_tokens"]
                        if isinstance(usage.get("output_tokens"), int):
                            self.timing.output_tokens = usage["output_tokens"]
                    if msg.get("is_error"):
                        detail = str(msg.get("result") or msg.get("error") or "unknown error")[:200]
                        raise ProviderError(f"claude-cli error: {detail}")
                    if not emitted_deltas:
                        fallback = "".join(fallback_parts)
                        if not fallback and isinstance(msg.get("result"), str):
                            fallback = msg["result"]
                        if fallback:
                            self.timing.mark_token()
                            yield fallback
                    saw_result = True
                    break
                elif mtype == "error":
                    err = msg.get("error")
                    detail = err.get("message") if isinstance(err, dict) else err
                    raise ProviderError(f"claude-cli error: {str(detail or 'unknown')[:200]}")

            if not emitted_deltas and not saw_result and fallback_parts:
                self.timing.mark_token()
                yield "".join(fallback_parts)

            try:
                rc = await asyncio.wait_for(proc.wait(), timeout=5.0)
            except TimeoutError:
                rc = None
            if rc not in (0, None) and not emitted_deltas and not saw_result:
                tail = " | ".join(list(slot.err_buf)[-3:])[-300:]
                raise ProviderError(
                    f"claude-cli exited with code {rc}" + (f": {tail}" if tail else "")
                )
            turn_ok = True
        except TimeoutError as exc:
            raise ProviderError(f"claude-cli turn took longer than {self.turn_timeout_s:.0f} s") from exc
        finally:
            await _terminate_proc(proc, slot.err_task)
            self.timing.mark_done()
            if turn_ok and self.prewarm:
                self._pool.schedule_prewarm(pool_key, argv, str(self.workdir), env, self._spawn)


def create(model: str, config: Any) -> ClaudeCLIProvider:
    data_dir = Path(getattr(config, "data_dir", "") or Path.home() / ".freefall").expanduser()
    return ClaudeCLIProvider(
        model,
        claude_bin=find_claude(config),
        workdir=data_dir / "claude-cli-workdir",
    )
