"""Instant commands: a small English & Brazilian Portuguese grammar matched
before any model call.

    open <app or folder>       -> open "<name>"
    scroll up|down [N]         -> scroll X Y 0 DY   (N notches of 3 lines, default 3)
    scroll down a [full] page | page down | scroll up 2 pages | half a page
                               -> scroll X Y 0 DY   (a page is 85% of the frame height)
    next tab | previous tab    -> press control+tab | press control+shift+tab
    zoom in | zoom out         -> press cmd+= | press cmd+-   (ctrl on Windows and Linux)
    press <key chord>          -> press <chord>
    click | double click | right click   -> at the pointer
    type <text>                -> type "<text>"
    again | a little more      -> within 15 s of a scroll: the same scroll
                                  (a little more: half of it)
    another page | one more page -> the same scroll again within 15 s, else one page down

A match becomes ordinary command lines. The session runs them through the
safety gate and its mode (dry-run, background, drive) exactly like lines a
model wrote. Anything else, including a phrase that only looks like one of
these ("open the settings and turn on dark mode", "type a reply to Anna",
"digita oi no whatsapp"), returns None and goes to the model as before.
No model, network or key is needed for a match.
"""

from __future__ import annotations

import math
import re
import sys
import unicodedata
from dataclasses import dataclass

from .act.keys import command_key, parse_combo
from .platforms import resolve_platform
from .commands import MAX_TYPE_CHARS, quote

REPEAT_WINDOW_S = 15.0
NOTCH_PX = 120  # one scroll notch: 3 lines of 40 px in screenshot space
DEFAULT_NOTCHES = 3
MAX_NOTCHES = 30
MAX_OPEN_CHARS = 60
PAGE_FRACTION = 0.85  # a page: this much of the frame height, so a little context stays
MAX_PAGES = 10

# App commands use cmd on macOS and ctrl on Windows.
PRIMARY_MODIFIER = "control" if sys.platform == "win32" else "cmd"

# Words that make a phrase a task for the model rather than an instant command.
_TASKY = re.compile(
    r"\b(and|then|in|into|on|onto|to|with|for|from|at|about|after|before|until|so|that|which|if)\b|[,;:!?]", re.I
)
_ARTICLE = re.compile(r"^(a|an|the|my|some|this|that|new)\b", re.I)
_PT_TASKY = re.compile(
    r"\b(e|entao|depois|antes|no|na|nos|nas|em|para|pra|pro|com|por|sobre|ate|que|se|onde|quando)\b|[,;:!?]",
    re.I,
)
_PT_TYPE_ARTICLE = re.compile(r"^(um|uma|uns|umas|o|a|os|as|meu|minha|esse|essa|este|esta|novo|nova)\b", re.I)
_PT_OPEN_ARTICLE = re.compile(r"^(um|uma|uns|umas|esse|essa|este|esta|novo|nova)\b", re.I)
_OPEN_NAME = re.compile(r"^[\w .'&+~/-]+$")
_POLITE = re.compile(
    r"^(?:"
    r"please\s+"
    r"|hey\s+freefall[,\s]+"
    r"|ei\s+freefall[,\s]+"
    r"|oi\s+freefall[,\s]+"
    r"|freefall[,\s]+"
    r"|can\s+you\s+"
    r"|could\s+you\s+"
    r"|por\s+favor[,\s]+"
    r"|voc[eê]\s+pode\s+"
    r"|pode\s+"
    r"|consegue\s+"
    r"|faz\s+um\s+favor[,\s]+"
    r")+",
    re.I,
)
_SCROLL = re.compile(
    r"^scroll\s+(up|down)(?:\s+(?:by\s+)?(\d{1,3})(?:\s+(?:times|notches|steps|lines))?|\s+(a\s+(?:little\s+)?bit|a\s+little|a\s+lot|more))?$",
    re.I,
)
_NUM = {"a": 1, "one": 1, "1": 1, "two": 2, "three": 3, "four": 4, "five": 5}
_PAGE_SCROLL = re.compile(
    r"^(?:scroll|go|move)\s+(up|down)\s+(?:by\s+)?"
    r"(?:(half)\s+(?:a\s+|of\s+a\s+)?|(a|one|two|three|four|five|\d{1,2})\s+(?:full\s+|whole\s+|entire\s+)?)"
    r"(?:page|screen)s?$",
    re.I,
)
_PAGE_KEY = re.compile(r"^page\s+(up|down)$", re.I)
_ANOTHER_PAGE = re.compile(r"^(?:another|one\s+more|next)\s+(?:full\s+)?(?:page|screen)$|^another(?:\s+one)?$", re.I)
_TAB = re.compile(r"^(?:(?:go|switch)\s+to\s+)?(?:the\s+)?(next|previous|prev)\s+tab$", re.I)
_CLOSE = re.compile(r"^close\s+(?:the\s+|this\s+)?(window|tab)$", re.I)
_NEW_TAB = re.compile(r"^new\s+tab$", re.I)
_ENTER = re.compile(r"^(?:hit|press)\s+(?:the\s+)?(?:enter|return)(?:\s+key)?$", re.I)
_NAV = re.compile(r"^(?:go\s+)?(back|forward)$", re.I)
_RELOAD = re.compile(r"^(?:refresh|reload)(?:\s+(?:the\s+)?page)?$", re.I)
_EDIT_CMD = re.compile(r"^(copy|paste|undo|redo|select\s+all)$", re.I)
_SWITCH_APP = re.compile(r"^(?:switch\s+to|go\s+to)\s+(.+)$", re.I)
_ZOOM = re.compile(r"^zoom\s+(in|out)$", re.I)
_CLICK = re.compile(r"^(double[\s-]?click|right[\s-]?click|click)(?:\s+(?:here|there|it|that))?$", re.I)
_REPEAT = re.compile(
    r"^(?:(again|once\s+more|one\s+more\s+time|keep\s+going|keep\s+scrolling|scroll\s+more|more)"
    r"|((?:a\s+)?(?:little|tiny|bit|wee)(?:\s+bit)?\s+more))$",
    re.I,
)

# Brazilian Portuguese patterns (matched against accent-folded text unless
# noted otherwise, so "próxima"/"proxima" and "botão"/"botao" both match).
_PT_TYPE_VERBS = frozenset({"digita", "digite", "digitar", "escreve", "escreva", "escrever"})
_PT_NEW_TAB = re.compile(r"^(?:(?:abre|abrir|abra)\s+(?:uma\s+)?)?nova\s+aba$")
_PT_CLOSE_TAB = re.compile(r"^(?:fecha|fechar|feche)\s+(?:a\s+|essa\s+|esta\s+)?aba$")
_PT_NEXT_TAB = re.compile(r"^(?:(?:vai|muda|ir|mudar)\s+(?:pra|para)\s+(?:a\s+)?)?proxima\s+aba$")
_PT_PREV_TAB = re.compile(
    r"^(?:(?:volta|voltar)\s+(?:(?:a|pra|para)\s+(?:a\s+)?)?aba(?:\s+anterior)?"
    r"|(?:(?:vai|muda|ir|mudar)\s+(?:pra|para)\s+(?:a\s+)?)?aba\s+anterior)$"
)
_PT_CLOSE_WIN = re.compile(r"^(?:fecha|fechar|feche)\s+(?:a\s+|essa\s+|esta\s+)?janela$")
_PT_SWITCH_WIN = re.compile(r"^(?:muda|mudar|troca|trocar|alterna|alternar)(?:\s+de)?\s+janela$")
_PT_MINIMIZE = re.compile(r"^(?:minimiza|minimizar|minimize)(?:\s+(?:a\s+|essa\s+|esta\s+)?janela)?$")
_PT_MAXIMIZE = re.compile(r"^(?:maximiza|maximizar|maximize)(?:\s+(?:a\s+|essa\s+|esta\s+)?janela)?$")
_PT_DESKTOP = re.compile(
    r"^(?:(?:mostra|mostrar|vai\s+(?:pra|para)\s+(?:a\s+)?)?area\s+de\s+trabalho"
    r"|(?:mostra|mostrar)\s+(?:o\s+)?desktop)$"
)
_PT_NAV = re.compile(r"^(volta|voltar|avanca|avancar)$")
_PT_RELOAD = re.compile(r"^(?:atualiza|atualizar|recarrega|recarregar)(?:\s+(?:a\s+)?pagina)?$")
_PT_COPY = re.compile(r"^(?:copia|copiar|copie)(?:\s+isso)?$")
_PT_PASTE = re.compile(r"^(?:cola|colar|cole)(?:\s+isso)?$")
_PT_UNDO = re.compile(r"^(?:desfaz|desfazer|desfaca)(?:\s+isso)?$")
_PT_REDO = re.compile(r"^(?:refaz|refazer|refaca)(?:\s+isso)?$")
_PT_SELECT_ALL = re.compile(r"^(?:seleciona|selecionar|selecione)\s+tudo$")
_PT_BACKSPACE = re.compile(r"^(?:apaga|apagar|apague)$")
_PT_ENTER = re.compile(r"^(?:(?:da|dar|aperta|apertar|pressiona|pressionar)\s+(?:o\s+)?)?enter$")
_PT_ZOOM_IN = re.compile(r"^(?:(?:da|dar)\s+zoom|aumenta(?:r)?\s+(?:o\s+)?zoom)$")
_PT_ZOOM_OUT = re.compile(r"^(?:tira(?:r)?\s+(?:o\s+)?zoom|diminui(?:r)?\s+(?:o\s+)?zoom)$")
_PT_ZOOM_RESET = re.compile(r"^(?:zoom\s+normal|reseta(?:r)?\s+(?:o\s+)?zoom)$")
_PT_SCROLL_AMT = r"(?:\s+(?:(\d{1,3})(?:\s+(?:vezes|linhas|passos))?|(um\s+pouquinho|um\s+pouco|pouquinho|pouco|bastante|muito|mais)))?"
_PT_SCROLL_DOWN = re.compile(
    r"^(?:(?:rola|rolar|role)\s+(?:(?:pra|para)\s+)?baixo|(?:desce|descer|desca)(?:\s+(?:(?:pra|para)\s+)?baixo)?)"
    + _PT_SCROLL_AMT
    + r"$"
)
_PT_SCROLL_UP = re.compile(
    r"^(?:(?:rola|rolar|role)\s+(?:(?:pra|para)\s+)?cima|(?:sobe|subir|suba)(?:\s+(?:(?:pra|para)\s+)?cima)?)"
    + _PT_SCROLL_AMT
    + r"$"
)
_PT_OPEN = re.compile(
    r"^(?:abre|abrir|abra|vai\s+(?:pro|pra|para)|muda\s+(?:pro|pra|para)|mostra|mostrar)\s+(.+)$",
    re.I,
)
_PT_DOUBLE_CLICK = re.compile(r"^(?:clique\s+duplo|duplo\s+clique|clica(?:r)?\s+duas\s+vezes)(?:\s+(?:aqui|ai|nisso))?$")
_PT_RIGHT_CLICK = re.compile(r"^(?:botao\s+direito|clica(?:r)?\s+com\s+(?:o\s+)?botao\s+direito)(?:\s+(?:aqui|ai|nisso))?$")
_PT_CLICK = re.compile(r"^(?:clica|clicar|clique)(?:\s+(?:aqui|ai|nisso))?$")
_PT_REPEAT = re.compile(
    r"^(?:(de\s+novo|novamente|mais|continua|continua\s+rolando|rola\s+mais)"
    r"|(mais\s+um\s+pouco|um\s+pouquinho\s+mais|pouco\s+mais|um\s+pouco\s+mais))$"
)
_PT_OPEN_STOP = frozenset({
    "aba", "nova aba", "janela", "isso", "aqui", "ai", "desktop", "area de trabalho", "pagina",
})


class InstantError(ValueError):
    """A matched command that cannot run here; the message is for the user."""


@dataclass(frozen=True)
class Intent:
    kind: str  # open | scroll | press | click | type | repeat
    text: str = ""  # open: the name; type: the text
    keys: tuple[str, ...] = ()
    dx: int = 0
    dy: int = 0
    button: str = "left"
    count: int = 1
    scale: float = 1.0  # repeat: 1 = again, 0.5 = a little more
    pages: float = 0.0  # scroll: signed pages (down > 0); plan() turns it into pixels of the frame


def _fold(text: str) -> str:
    """Lowercase and fold diacritics for accent-tolerant pt-BR command matching."""
    nfd = unicodedata.normalize("NFD", text.lower())
    return "".join(ch for ch in nfd if unicodedata.category(ch) != "Mn")


def _clean(text: str) -> str:
    s = text.strip().replace("’", "'")
    s = _POLITE.sub("", s)
def _clean(text: str) -> str:
    s = text.strip().replace("’", "'")
    s = _POLITE.sub("", s)
    s = s.rstrip(" .!").strip()
    s = re.sub(r"[,\s]+(?:please|por\s+favor)$", "", s, flags=re.I)
    return s.rstrip(" .!,").strip()


def _pt_scroll_notches(num: str | None, word: str | None) -> int | None:
    if num:
        notches = int(num)
        return notches if 1 <= notches <= MAX_NOTCHES else None
    if word:
        if word in ("bastante", "muito"):
            return 8
        if word == "mais":
            return DEFAULT_NOTCHES
        return 1
    return DEFAULT_NOTCHES


def _quoted(s: str) -> str | None:
    s = s.strip()
    if len(s) >= 2 and s[0] == s[-1] and s[0] in "\"'“":
        return s[1:-1]
    if len(s) >= 2 and s[0] == "“" and s[-1] == "”":
        return s[1:-1]
    return None


def match(
    text: str,
    *,
    last_scroll: tuple[float, int, int] | None = None,
    now: float | None = None,
    platform: str | None = None,
) -> Intent | None:
    """The instant command `text` asks for, or None (send it to the model).

    `last_scroll` is (time, dx, dy) of the last scroll that ran in this
    session; "again" and "a little more" match only within 15 s of it.
    `platform` (session.create; None: the brain's own OS): zoom uses ctrl off macOS.
    """
    if not isinstance(text, str) or "\n" in text.strip() or len(text) > MAX_TYPE_CHARS + 16:
        return None
    s = _clean(text)
    if not s:
        return None
    low = s.lower()
    folded = _fold(s)
    verb, _, rest = s.partition(" ")
    verb = verb.lower()
    verb_folded = _fold(verb)
    rest = rest.strip()

    if verb == "type" and rest:
        q = _quoted(rest)
        if q is not None:
            body = q
        else:
            # Unquoted: literal text only when it does not read like a task
            # ("type a reply to Anna" goes to the model; quote it to type it).
            body = rest
            if _ARTICLE.match(body) or _TASKY.search(body):
                return None
        if not body or len(body) > MAX_TYPE_CHARS or "\n" in body or not body.isprintable():
            return None
        return Intent("type", text=body)

    if verb_folded in _PT_TYPE_VERBS and rest:
        q = _quoted(rest)
        if q is not None:
            body = q
        else:
            # Preserve accents in `body`, inspect folded copy for tasky phrases
            # ("digita oi no whatsapp" / "escreve um email para joão" -> planner).
            body = rest
            body_folded = _fold(body)
            if _PT_TYPE_ARTICLE.match(body_folded) or _PT_TASKY.search(body_folded):
                return None
        if not body or len(body) > MAX_TYPE_CHARS or "\n" in body or not body.isprintable():
            return None
        return Intent("type", text=body)

    if verb == "open" and rest:
        name = re.sub(r"^(the|my)\s+", "", rest, flags=re.I).strip()
        name = re.sub(r"\s+(app|application|tab|window)$", "", name, flags=re.I).strip()
        name = re.sub(r"\s+folder$", "", name, flags=re.I).strip()
        if (
            not name
            or len(name) > MAX_OPEN_CHARS
            or len(name.split()) > 4
            or not _OPEN_NAME.match(name)
            or _ARTICLE.match(name)
            or _TASKY.search(name)
            or name.lower() in {"tab", "window", "it", "this", "that", "up", "a new tab", "new tab"}
        ):
            return None
        return Intent("open", text=name)

    m = _SCROLL.match(low)
    if m:
        sign = 1 if m.group(1) == "down" else -1
        notches = DEFAULT_NOTCHES
        if m.group(2):
            notches = int(m.group(2))
            if not 1 <= notches <= MAX_NOTCHES:
                return None
        elif m.group(3):
            word = m.group(3)
            notches = 8 if "lot" in word else DEFAULT_NOTCHES if word == "more" else 1
        return Intent("scroll", dy=sign * notches * NOTCH_PX)

    m = _PAGE_SCROLL.match(low)
    if m:
        sign = 1 if m.group(1) == "down" else -1
        if m.group(2):
            return Intent("scroll", pages=sign * 0.5)
        n = _NUM.get(m.group(3)) or int(m.group(3))
        if not 1 <= n <= MAX_PAGES:
            return None
        return Intent("scroll", pages=float(sign * n))

    m = _PAGE_KEY.match(low)
    if m:
        return Intent("scroll", pages=1.0 if m.group(1) == "down" else -1.0)

    if _ANOTHER_PAGE.match(low):
        if last_scroll is not None and now is not None:
            t, dx, dy = last_scroll
            if 0 <= now - t <= REPEAT_WINDOW_S and (dx or dy):
                return Intent("repeat", dx=dx, dy=dy)
        if low.startswith("another") and "page" not in low and "screen" not in low:
            return None  # a bare "another" means nothing without a scroll just before
        return Intent("scroll", pages=1.0)

    m = _TAB.match(low)
    if m:
        keys = ("control", "tab") if m.group(1) == "next" else ("control", "shift", "tab")
        return Intent("press", keys=keys)

    plat = resolve_platform(platform)
    mod = "cmd" if plat == "macos" else "control"
    is_win = plat == "windows"

    m = _CLOSE.match(low)
    if m:
        if is_win and m.group(1) == "window":
            return Intent("press", keys=("option", "f4"))
        return Intent("press", keys=(mod, "w"))

    if _NEW_TAB.match(low):
        return Intent("press", keys=(mod, "t"))

    if _ENTER.match(low):
        return Intent("press", keys=("return",))

    m = _NAV.match(low)
    if m:
        if is_win:
            return Intent("press", keys=("option", "left" if m.group(1) == "back" else "right"))
        return Intent("press", keys=("cmd", "[" if m.group(1) == "back" else "]"))

    if _RELOAD.match(low):
        return Intent("press", keys=(mod, "r"))

    m = _EDIT_CMD.match(low)
    if m:
        op = re.sub(r"\s+", " ", m.group(1).lower())
        key_map = {
            "copy": (mod, "c"),
            "paste": (mod, "v"),
            "undo": (mod, "z"),
            "redo": ("control", "y") if is_win else ("cmd", "shift", "z"),
            "select all": (mod, "a"),
        }
        return Intent("press", keys=key_map[op])

    m = _SWITCH_APP.match(s)
    if m:
        name = re.sub(r"^(the|my)\s+", "", m.group(1).strip(), flags=re.I).strip()
        name = re.sub(r"\s+(app|application|tab|window)$", "", name, flags=re.I).strip()
        if (
            name
            and len(name) <= MAX_OPEN_CHARS
            and len(name.split()) <= 3
            and _OPEN_NAME.match(name)
            and not _ARTICLE.match(name)
            and not _TASKY.search(name)
            and name.lower() not in {"tab", "window", "it", "this", "that", "back", "forward", "next tab", "previous tab"}
        ):
            return Intent("open", text=name)

    m = _ZOOM.match(low)
    if m:
        return Intent("press", keys=(mod, "=") if m.group(1) == "in" else (mod, "-"))

    if verb == "press" and rest:
        chord = re.sub(r"^(the\s+)", "", rest, flags=re.I)
        chord = re.sub(r"\s+(key|keys)$", "", chord, flags=re.I).strip()
        words = chord.replace("+", " ").split()
        if not words or len(words) > 5:
            return None
        keys = parse_combo("+".join(words))
        if keys is None:
            return None
        return Intent("press", keys=tuple(keys))

    m = _CLICK.match(low)
    if m:
        word = m.group(1).replace("-", "").replace(" ", "")
        if word == "doubleclick":
            return Intent("click", count=2)
        if word == "rightclick":
            return Intent("click", button="right")
        return Intent("click")

    m = _REPEAT.match(low)
    if m and last_scroll is not None and now is not None:
        t, dx, dy = last_scroll
        if 0 <= now - t <= REPEAT_WINDOW_S and (dx or dy):
            return Intent("repeat", dx=dx, dy=dy, scale=0.5 if m.group(2) else 1.0)

    # --- Brazilian Portuguese instant commands ---
    if _PT_NEW_TAB.match(folded):
        return Intent("press", keys=(mod, "t"))
    if _PT_CLOSE_TAB.match(folded):
        return Intent("press", keys=(mod, "w"))
    if _PT_NEXT_TAB.match(folded):
        return Intent("press", keys=("control", "tab"))
    if _PT_PREV_TAB.match(folded):
        return Intent("press", keys=("control", "shift", "tab"))
    if _PT_CLOSE_WIN.match(folded):
        if is_win:
            return Intent("press", keys=("option", "f4"))
        return Intent("press", keys=(mod, "w"))
    if _PT_SWITCH_WIN.match(folded):
        return Intent("press", keys=("option", "tab"))
    if _PT_MINIMIZE.match(folded):
        return Intent("press", keys=("cmd", "down"))
    if _PT_MAXIMIZE.match(folded):
        return Intent("press", keys=("cmd", "up"))
    if _PT_DESKTOP.match(folded):
        return Intent("press", keys=("cmd", "d"))

    m = _PT_NAV.match(folded)
    if m:
        is_back = m.group(1).startswith("volt")
        if is_win:
            return Intent("press", keys=("option", "left" if is_back else "right"))
        return Intent("press", keys=("cmd", "[" if is_back else "]"))
    if _PT_RELOAD.match(folded):
        return Intent("press", keys=(mod, "r"))
    if _PT_COPY.match(folded):
        return Intent("press", keys=(mod, "c"))
    if _PT_PASTE.match(folded):
        return Intent("press", keys=(mod, "v"))
    if _PT_UNDO.match(folded):
        return Intent("press", keys=(mod, "z"))
    if _PT_REDO.match(folded):
        return Intent("press", keys=("control", "y") if is_win else ("cmd", "shift", "z"))
    if _PT_SELECT_ALL.match(folded):
        return Intent("press", keys=(mod, "a"))
    if _PT_BACKSPACE.match(folded):
        return Intent("press", keys=("delete",))
    if _PT_ENTER.match(folded):
        return Intent("press", keys=("return",))
    if _PT_ZOOM_IN.match(folded):
        return Intent("press", keys=(mod, "="))
    if _PT_ZOOM_OUT.match(folded):
        return Intent("press", keys=(mod, "-"))
    if _PT_ZOOM_RESET.match(folded):
        return Intent("press", keys=(mod, "0"))

    m = _PT_SCROLL_DOWN.match(folded)
    if m:
        notches = _pt_scroll_notches(m.group(1), m.group(2))
        if notches is None:
            return None
        return Intent("scroll", dy=notches * NOTCH_PX)
    m = _PT_SCROLL_UP.match(folded)
    if m:
        notches = _pt_scroll_notches(m.group(1), m.group(2))
        if notches is None:
            return None
        return Intent("scroll", dy=-notches * NOTCH_PX)

    if _PT_DOUBLE_CLICK.match(folded):
        return Intent("click", count=2)
    if _PT_RIGHT_CLICK.match(folded):
        return Intent("click", button="right")
    if _PT_CLICK.match(folded):
        return Intent("click")

    m = _PT_REPEAT.match(folded)
    if m and last_scroll is not None and now is not None:
        t, dx, dy = last_scroll
        if 0 <= now - t <= REPEAT_WINDOW_S and (dx or dy):
            return Intent("repeat", dx=dx, dy=dy, scale=0.5 if m.group(2) else 1.0)

    m = _PT_OPEN.match(s)
    if m:
        name = m.group(1).strip()
        name = re.sub(r"^(?:(?:o|a|os|as)\s+)?(?:(?:meu|minha)\s+)?", "", name, flags=re.I).strip()
        name = re.sub(r"^(?:pasta|aplicativo|programa|app)\s+", "", name, flags=re.I).strip()
        name = re.sub(r"\s+(?:app|aplicativo|programa|pasta|janela)$", "", name, flags=re.I).strip()
        name_folded = _fold(name)
        if (
            name
            and len(name) <= MAX_OPEN_CHARS
            and len(name.split()) <= 4
            and _OPEN_NAME.match(name)
            and not _PT_OPEN_ARTICLE.match(name_folded)
            and not _PT_TASKY.search(name_folded)
            and name_folded not in _PT_OPEN_STOP
        ):
            return Intent("open", text=name)

    return None


def _scaled(v: int, k: float) -> int:
    """`v` times `k`, at least one 40 px line, same direction."""
    if not v:
        return 0
    return int(math.copysign(max(40, round(abs(v) * k)), v))


def plan(intent: Intent, width: int, height: int, pointer: tuple[int, int] | None = None) -> list[str]:
    """Command lines for `intent` on a frame of `width` x `height` pixels.

    `pointer` is the user's pointer in that frame's pixels, or None when it
    is unknown or outside the frame. Scrolls land at the pointer when known
    (the pointer then does not jump), else at the frame centre. A click
    needs the pointer.
    """
    if width <= 0 or height <= 0:
        raise InstantError("no screen frame yet")
    if pointer is not None and not (0 <= pointer[0] < width and 0 <= pointer[1] < height):
        pointer = None
    x, y = pointer if pointer is not None else (width // 2, height // 2)
    k = intent.kind
    if k == "scroll":
        dy = intent.dy
        if intent.pages:
            dy = int(math.copysign(max(NOTCH_PX, round(abs(intent.pages) * height * PAGE_FRACTION)), intent.pages))
        return [f"scroll {x} {y} {intent.dx} {dy}"]
    if k == "repeat":
        return [f"scroll {x} {y} {_scaled(intent.dx, intent.scale)} {_scaled(intent.dy, intent.scale)}"]
    if k == "press":
        return ["press " + "+".join(map(command_key, intent.keys))]
    if k == "type":
        return ["type " + quote(intent.text)]
    if k == "open":
        return ["open " + quote(intent.text)]
    if k == "click":
        if pointer is None:
            raise InstantError(
                "Point at what to click, then hold the talk keys and say “click”: "
                "the pointer is not over the screen Freefall sees."
            )
        if intent.count == 2:
            return [f"double {x} {y}"]
        return [f"click {x} {y}" + (" right" if intent.button == "right" else "")]
    raise InstantError(f"unknown instant command {k!r}")


def pointer_in_frame(gx: float, gy: float, frame, displays: dict) -> tuple[int, int] | None:
    """Global Quartz point -> pixels of `frame`, or None when outside it.

    A cropped frame (target-app capture) carries `region` [x, y, w, h] in
    global points; a whole-display frame maps through its display's origin
    and size from `session.create`.
    """
    if not (isinstance(gx, (int, float)) and isinstance(gy, (int, float)) and math.isfinite(gx) and math.isfinite(gy)):
        return None
    region = frame.meta.get("region")
    if isinstance(region, list) and len(region) == 4 and all(isinstance(v, (int, float)) for v in region):
        ox, oy, w_pt, h_pt = region
    else:
        d = displays.get(frame.meta.get("display"))
        if not d:
            return None
        try:
            ox, oy = float(d["origin"][0]), float(d["origin"][1])
            w_pt, h_pt = float(d["width_pt"]), float(d["height_pt"])
        except (KeyError, IndexError, TypeError, ValueError):
            return None
    if not (w_pt > 0 and h_pt > 0):
        return None
    lx, ly = gx - ox, gy - oy
    if not (0 <= lx < w_pt and 0 <= ly < h_pt):
        return None
    return int(lx * frame.width / w_pt), int(ly * frame.height / h_pt)
