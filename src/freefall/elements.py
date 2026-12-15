"""Accessibility element tables from the client (`ax.elements`, PROTOCOL.md).

The client reads the target app's accessibility tree into a numbered table
(id, role, name, value, enabled, rect in the frame's pixels) and pushes it
when it changes. The planner gets it next to the screenshot and may act on an
element by id (`press #12`, `type #7 "Jev"`, `focus #3`) instead of guessing
pixels. The client re-reads the element before acting and refuses with
`stale_target` when its role, name or frame changed since the table.

Privacy: tables are accepted only from a client that limits capture and input
to one target app; the client reads only that app's process. Elements whose
centre is outside the frame are dropped here as well, so nothing the
screenshot does not show reaches a model through the table.
"""

from __future__ import annotations

import asyncio
import difflib
import re
import time
from collections.abc import Collection, Iterable
import unicodedata
from dataclasses import dataclass, field
from typing import Any

from .commands import element_name, element_role, quote

MAX_ELEMENTS = 150  # default prompt budget; the client sends at most this many
MAX_WIRE_ELEMENTS = 300  # a table longer than this is refused outright
MAX_TEXT = 200
PROMPT_VALUE_CHARS = 60
# help: the AX help text (tooltip); ancestor: the nearest named ancestor of an
# element without a name of its own; dialog: the title and text of the dialog,
# sheet or alert around it. The safety gate reads all three.
TEXT_KEYS = ("title", "label", "placeholder", "id", "value", "help", "ancestor", "dialog")
ACTIONABLE = {
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXMenuItem",
    "AXMenuButton",
    "AXPopUpButton",
    "AXLink",
    "AXDisclosureTriangle",
    "AXTab",
    "AXTextField",
    "AXTextArea",
    "AXSearchField",
    "AXComboBox",
    "AXCell",
    "AXRow",
    "AXSlider",
    "AXIncrementor",
    "AXColorWell",
}
_STOPWORDS = frozenset({
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "has", "have", "i", "in", "is", "it",
    "its", "me", "my", "of", "on", "or", "our", "please", "that", "the", "their", "them", "then", "there",
    "these", "they", "this", "those", "to", "was", "we", "were", "will", "with", "you", "your",
})
_WORD = re.compile(r"[^\W_]+", re.UNICODE)
_CAMEL = re.compile(r"(?<=[a-z0-9])(?=[A-Z])")


def _words(text: str) -> list[str]:
    return [w.lower() for w in _WORD.findall(_CAMEL.sub(" ", text))]


def _query_tokens(query: str) -> list[str]:
    out: list[str] = []
    seen: set[str] = set()
    for word in _words(query or ""):
        if word in _STOPWORDS or word in seen:
            continue
        seen.add(word)
        out.append(word)
    return out


def _element_words(el: dict) -> set[str]:
    parts = [element_role(el), str(el.get("role") or "")]
    parts.extend(el[k] for k in TEXT_KEYS if isinstance(el.get(k), str))
    words: set[str] = set()
    for part in parts:
        words.update(_words(part))
    return words


def _match_score(el: dict, tokens: list[str]) -> tuple[int, bool]:
    """Lexical relevance and whether any query word names the element."""
    if not tokens:
        return 0, False
    words = _element_words(el)
    total, direct = 0, False
    for q in tokens:
        best = 0
        for w in words:
            if not w:
                continue
            if q == w:
                best = max(best, 4)
                direct = True
            elif len(q) >= 2 and len(w) >= 2 and (w.startswith(q) or q.startswith(w)):
                best = max(best, 2)
            elif len(q) >= 3 and (q in w or w in q):
                best = max(best, 1)
            elif (
                len(q) >= 3 and len(w) >= 3 and q[0] == w[0] and abs(len(q) - len(w)) <= 2
                and difflib.SequenceMatcher(None, q, w).ratio() >= 0.8
            ):
                best = max(best, 1)
        total += best
    return total, direct


def _norm_role(value: Any) -> str:
    s = str(value or "").strip().lower()
    return s[2:] if s.startswith("ax") else s


def _norm_title(value: Any) -> str:
    return " ".join(str(value or "").split()).casefold()


def _clean_text(v: Any) -> str | None:
    """One line of printable text, capped; None when empty or not a string.
    Format characters (zero-width space and joiners, soft hyphen, direction
    marks) are dropped rather than spaced, so "Se\u200bnd" reads as Send for
    the safety gate instead of "Se nd"."""
    if not isinstance(v, str):
        return None
    kept = (ch for ch in v if unicodedata.category(ch) != "Cf")
    s = " ".join("".join(ch if ch.isprintable() else " " for ch in kept).split())
    return s[:MAX_TEXT] or None


def _int(v: Any) -> int | None:
    return v if type(v) is int and -(2**31) <= v < 2**31 else None


@dataclass
class ElementTable:
    table: str  # the client's id for this table; element commands carry it back
    frame_seq: int
    width: int  # the frame size the rects are in
    height: int
    elements: dict[int, dict]
    truncated: bool = False
    t: float = field(default_factory=time.monotonic)

    def get(self, n: int) -> dict | None:
        return self.elements.get(n)

    def __len__(self) -> int:
        return len(self.elements)

    def fits(self, width: int, height: int) -> bool:
        return (self.width, self.height) == (width, height)

    def _focused_ids(self, focused: dict | int | None) -> set[int]:
        ids = {n for n, el in self.elements.items() if el.get("focused") is True}
        if type(focused) is int:
            if focused in self.elements:
                ids.add(focused)
        elif isinstance(focused, dict):
            role, title = _norm_role(focused.get("role")), _norm_title(focused.get("title"))
            if title:
                for n, el in self.elements.items():
                    if role and _norm_role(el.get("role")) != role:
                        continue
                    titles = {
                        _norm_title(el.get(k)) for k in TEXT_KEYS if isinstance(el.get(k), str)
                    }
                    titles.add(_norm_title(element_name(el)))
                    if title in titles:
                        ids.add(n)
            elif role:
                # An untitled focus report (e.g. role="AXTextField", title="")
                # only identifies one unambiguous untitled element of that role.
                untitled = [
                    n for n, el in self.elements.items()
                    if _norm_role(el.get("role")) == role and not _norm_title(element_name(el))
                ]
                if len(untitled) == 1:
                    ids.add(untitled[0])
        return ids

    def select(
        self,
        query: str = "",
        *,
        budget: int = MAX_ELEMENTS,
        focused: dict | int | None = None,
        recent: Collection[int] = (),
    ) -> tuple[list[tuple[int, dict]], int]:
        """Rows for the prompt and how many were hidden by the budget.

        Under budget the rows keep their exact table order. Over budget,
        focused, directly named and recently used rows are kept first, then
        the rest by relevance; selected rows sort by score with on-screen
        reading order as the tie-break. Original `#N` ids never change.
        """
        items = list(self.elements.items())
        if budget <= 0:
            return [], len(items)
        if len(items) <= budget:
            return items, 0
        tokens = _query_tokens(query)
        focused_ids = self._focused_ids(focused)
        recent_order = {n: idx for idx, n in enumerate(recent) if type(n) is int}
        ranked = []
        for n, el in items:
            score, direct = _match_score(el, tokens)
            order = (round(el.get("y", 0) / 8), el.get("x", 0), n)
            ranked.append((n, el, score, direct, order))

        def keep_key(row):
            n, _el, score, direct, order = row
            if n in focused_ids:
                return (0, -score, 0, order)
            if direct:
                return (1, -score, 0, order)
            if n in recent_order:
                return (2, -score, -recent_order[n], order)
            return (3, -score, 0, order)

        chosen = sorted(ranked, key=keep_key)[:budget]
        chosen.sort(key=lambda row: (-row[2], row[4]))
        return [(n, el) for n, el, *_ in chosen], len(items) - len(chosen)

    def format_lines(self, items: Iterable[tuple[int, dict]], space: str = "pixels") -> list[str]:
        """Compact prompt lines: `#2 button "Search" @734,144`.

        The point is the element's centre in the coordinate space the model
        writes (pixels or the 0-1000 grid), so it can match ids to the image.
        """
        out = []
        for n, el in items:
            cx, cy = el["x"] + el["w"] // 2, el["y"] + el["h"] // 2
            if space == "norm1000":
                cx, cy = round(cx * 1000 / max(1, self.width)), round(cy * 1000 / max(1, self.height))
            name = element_name(el)
            line = f"#{n} {element_role(el)}"
            if name:
                line += " " + quote(name[:PROMPT_VALUE_CHARS])
            value = el.get("value")
            if value and value != name:
                line += " = " + quote(value[:PROMPT_VALUE_CHARS])
            if el.get("enabled") is False:
                line += " (disabled)"
            out.append(f"{line} @{cx},{cy}")
        return out

    def lines(
        self,
        space: str = "pixels",
        limit: int = MAX_ELEMENTS,
        *,
        query: str = "",
        focused: dict | int | None = None,
        recent: Collection[int] = (),
    ) -> list[str]:
        if query or focused is not None or recent:
            selected, _ = self.select(query, budget=limit, focused=focused, recent=recent)
            return self.format_lines(selected, space)
        return self.format_lines(list(self.elements.items())[:limit], space)

    def state_text(self, limit: int = 40) -> str:
        """Names and values for a decision question ("App state ...")."""
        parts = []
        for el in list(self.elements.values())[:limit]:
            name, value = element_name(el), el.get("value")
            if not (name or value):
                continue
            s = f"{element_role(el)} {quote(name[:40])}" if name else element_role(el)
            if value and value != name:
                s += f" = {quote(value[:PROMPT_VALUE_CHARS])}"
            parts.append(s)
        return "; ".join(parts)


def parse_table(data: dict) -> ElementTable:
    """Validate an `ax.elements` payload. Raises ValueError when malformed.

    Keeps elements whose centre lies inside the frame and caps the table at
    MAX_ELEMENTS in the client's order (actionable and enabled first).
    """
    table, seq, frame, els = data.get("table"), data.get("frame_seq"), data.get("frame"), data.get("elements")
    if not (isinstance(table, str) and 0 < len(table) <= 64 and table.isprintable()):
        raise ValueError("invalid element table id")
    if _int(seq) is None or seq < 0:
        raise ValueError("invalid element table frame_seq")
    if not (isinstance(frame, list) and len(frame) == 2 and all(_int(v) is not None and v > 0 for v in frame)):
        raise ValueError("invalid element table frame size")
    if not isinstance(els, list) or len(els) > MAX_WIRE_ELEMENTS:
        raise ValueError("invalid or oversized element list")
    w, h = frame
    out: dict[int, dict] = {}
    for e in els:
        if not isinstance(e, dict):
            raise ValueError("invalid element")
        n, role = _int(e.get("n")), _clean_text(e.get("role"))
        box = [_int(e.get(k)) for k in ("x", "y", "w", "h")]
        if n is None or n < 1 or role is None or None in box or n in out:
            raise ValueError("invalid element")
        x, y, ew, eh = box
        if ew <= 0 or eh <= 0 or not (0 <= x + ew // 2 < w and 0 <= y + eh // 2 < h):
            continue  # not on the frame: the model cannot see it, so it does not get it
        el: dict[str, Any] = {"role": role[:64], "x": x, "y": y, "w": ew, "h": eh}
        for k in TEXT_KEYS:
            v = _clean_text(e.get(k))
            if v:
                el[k] = v
        if e.get("enabled") is False:
            el["enabled"] = False
        if e.get("focused") is True:
            el["focused"] = True
        out[n] = el
        if len(out) >= MAX_ELEMENTS:
            break
    capped = len(out) >= MAX_ELEMENTS and len(els) > len(out)
    return ElementTable(table, seq, w, h, out, truncated=data.get("truncated") is True or capped)


class ElementStore:
    """The newest table from the client, and a way to wait for one that
    matches a frame (the client reads AX right after it sends the frame)."""

    def __init__(self) -> None:
        self.latest: ElementTable | None = None
        self._changed = asyncio.Event()  # frame updates, including unchanged tables
        self._replaced = asyncio.Event()  # Live lookups wait for new contents only
        self.received = 0

    def put(self, table: ElementTable) -> None:
        self.latest = table
        self.received += 1
        self._changed.set()
        self._replaced.set()

    def receive(self, data: dict) -> None:
        """An `ax.elements` payload: a full table, or `unchanged: true` saying
        the table it names still holds for a newer frame."""
        if data.get("unchanged") is True:
            t, seq, frame = self.latest, data.get("frame_seq"), data.get("frame")
            if (
                t is not None
                and data.get("table") == t.table
                and _int(seq) is not None
                and frame == [t.width, t.height]
            ):
                t.frame_seq = max(t.frame_seq, seq)
                self.received += 1
                self._changed.set()
            return
        self.put(parse_table(data))

    def clear(self) -> None:
        self.latest = None

    def for_frame(self, width: int, height: int) -> ElementTable | None:
        t = self.latest
        return t if t is not None and t.fits(width, height) else None

    async def next_table(self, previous: ElementTable | None) -> ElementTable:
        """Wait for new contents. An `unchanged` update only advances frame_seq."""
        while self.latest is None or self.latest is previous:
            self._replaced.clear()
            await self._replaced.wait()
        return self.latest

    async def wait_for(self, seq: int, width: int, height: int, timeout: float = 0.3) -> ElementTable | None:
        """The newest table for this frame size, waiting (bounded) for one
        read at or after frame `seq` when the newest is older."""
        loop = asyncio.get_running_loop()
        end = loop.time() + timeout
        while True:
            t = self.latest
            if t is not None and t.frame_seq >= seq:
                break
            left = end - loop.time()
            if left <= 0 or self.received == 0:
                break
            self._changed.clear()
            try:
                await asyncio.wait_for(self._changed.wait(), left)
            except TimeoutError:
                break
        return self.for_frame(width, height)
