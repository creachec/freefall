//! The command lines the brain sends in `computer.commands`, the same grammar
//! as the Python and Swift parsers:
//!
//! ```text
//! move X Y            click X Y [left|right|middle] [xN]    double X Y
//! drag X1 Y1 X2 Y2    scroll X Y DX DY                       type "text"
//! press KEY[+KEY]     hold KEY | release KEY                 wait MS
//! press #N            type #N "text"                         focus #N
//! open "App or folder"
//! answer "markdown" | box/highlight/circle/ellipse/arrow/line/step/label/card/text/stroke/pen/marker/erase/clear
//! inspect/say/done/note/task/point ...   (no input: acknowledged as noop)
//! ```
//!
//! The brain strips bullets, backticks and `click(...)` brackets, then sends
//! most lines as the model wrote them: `hotkey ctrl+t`, `click 10, 20` and
//! `type hello` arrive like that and must mean here what the brain checked.
//! Element lines always arrive in the form above.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// A parsed screen-drawing or written-answer command (`x-draw` in protocol v1).
/// Never posts OS input; executed on the client overlay/HUD in every mode.
#[derive(Debug, Clone, PartialEq)]
pub enum DrawCommand {
    Answer {
        text: String,
    },
    Clear,
    Shape {
        kind: String,
        x: f64,
        y: f64,
        x2: Option<f64>,
        y2: Option<f64>,
        w: Option<f64>,
        h: Option<f64>,
        radius: Option<f64>,
        text: Option<String>,
        color: Option<String>,
        ttl_s: f64,
    },
    Noop,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    Move {
        x: i64,
        y: i64,
    },
    Click {
        x: i64,
        y: i64,
        button: Button,
        count: u32,
    },
    Double {
        x: i64,
        y: i64,
    },
    Drag {
        x1: i64,
        y1: i64,
        x2: i64,
        y2: i64,
    },
    Scroll {
        x: i64,
        y: i64,
        dx: i64,
        dy: i64,
    },
    Type {
        text: String,
    },
    Press {
        keys: Vec<String>,
    },
    Hold {
        key: String,
    },
    Release {
        key: String,
    },
    Wait {
        ms: u64,
    },
    PressElement {
        n: u32,
    },
    TypeElement {
        n: u32,
        text: String,
    },
    FocusElement {
        n: u32,
    },
    /// Open or bring forward an app, or open a folder, by name. Posts no input
    /// events, but it acts.
    Open {
        target: String,
    },
    /// On-screen overlay drawings and written answer cards (`via: "overlay"`).
    Draw(DrawCommand),
    /// say, done, note, task, inspect, point: nothing is posted.
    NoInput {
        verb: String,
    },
}

pub const MAX_TYPE_CHARS: usize = 2_000;
pub const MAX_ANSWER_CHARS: usize = 4_000;
pub const MAX_WAIT_MS: u64 = 10_000;
pub const MAX_OPEN_CHARS: usize = 200;

const DEFAULT_DRAW_TTL_S: f64 = 6.0;
const KEEP_DRAW_TTL_S: f64 = 30.0;

const DRAW_COLOR_NAMES: &[&str] = &[
    "red", "orange", "yellow", "green", "mint", "teal", "cyan", "blue", "indigo", "purple", "pink", "brown", "gray",
    "grey", "white", "black", "amber", "sky", "emerald", "crimson", "gold",
];

impl Line {
    pub fn is_element(&self) -> bool {
        matches!(
            self,
            Line::PressElement { .. } | Line::TypeElement { .. } | Line::FocusElement { .. }
        )
    }
    /// The frame-pixel point a pointer line acts on (first point for drag).
    pub fn point(&self) -> Option<(i64, i64)> {
        match *self {
            Line::Move { x, y } | Line::Click { x, y, .. } | Line::Double { x, y } | Line::Scroll { x, y, .. } => {
                Some((x, y))
            }
            Line::Drag { x1, y1, .. } => Some((x1, y1)),
            _ => None,
        }
    }
    pub fn posts_input(&self) -> bool {
        !matches!(self, Line::NoInput { .. } | Line::Wait { .. } | Line::Draw(_))
    }
}

/// Arguments, separated by spaces or commas.
fn tokens(rest: &str) -> impl Iterator<Item = &str> {
    rest.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|t| !t.is_empty())
}

/// A whole or decimal number in the i32 range, rounded half to even like the
/// Python and Swift parsers. No exponents.
fn int(tok: Option<&str>) -> Result<i64, String> {
    let t = tok.ok_or("missing number")?;
    let unsigned = t.strip_prefix('-').unwrap_or(t);
    let (whole, part) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if [whole, part]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err("not a number".into());
    }
    let v = t.parse::<f64>().map_err(|_| "not a number")?;
    if !(i32::MIN as f64..=i32::MAX as f64).contains(&v) {
        return Err("number out of range".into());
    }
    Ok(v.round_ties_even() as i64)
}

/// `#N` and what follows it.
fn element_id(rest: &str) -> Result<(u32, &str), String> {
    let digits = rest.strip_prefix('#').ok_or("missing #N")?;
    let end = digits.find(|c: char| !c.is_ascii_digit()).unwrap_or(digits.len());
    let (n, tail) = digits.split_at(end);
    match n.parse::<u32>() {
        Ok(n) if (1..=100_000).contains(&n) && !tail.starts_with(is_word) => Ok((n, tail.trim())),
        _ => Err("bad element id".into()),
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_quoted(s: &str) -> bool {
    s.len() >= 2 && s.starts_with(['"', '\'']) && s.chars().next() == s.chars().last()
}

/// The text of a line: quoted (`"` or `'`, with `\\ \" \' \n \t` escapes) or as
/// written. An unknown escape stays as it is, so the client types exactly the
/// text the brain checked.
fn unquote(s: &str) -> Result<String, String> {
    let s = s.trim();
    let Some(quote) = s.chars().next().filter(|c| matches!(c, '"' | '\'')) else {
        return Ok(s.into());
    };
    let mut escaped = false;
    let closed = s[1..].chars().any(|c| {
        let end = !escaped && c == quote;
        escaped = !escaped && c == '\\';
        end
    });
    if !closed {
        return Err("unterminated string".into());
    }
    if !is_quoted(s) {
        return Ok(s.into());
    }
    let mut out = String::new();
    let mut chars = s[1..s.len() - 1].chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(c @ ('"' | '\'' | '\\')) => out.push(c),
            Some(c) => out.extend(['\\', c]),
            None => out.push('\\'),
        }
    }
    Ok(out)
}

fn typed(text: String) -> Result<String, String> {
    match text.chars().count() {
        0 => Err("type needs text".into()),
        n if n > MAX_TYPE_CHARS => Err("text too long".into()),
        _ => Ok(text),
    }
}

/// `cmd+shift+t`, `ctrl + t`, `cmd++` (cmd and "+").
fn combo(rest: &str) -> Result<Vec<String>, String> {
    if !rest.contains('+') {
        return Ok(vec![tokens(rest).next().ok_or("missing key")?.to_ascii_lowercase()]);
    }
    let text = rest.split_whitespace().collect::<String>().to_ascii_lowercase();
    let mut keys: Vec<String> = text.split('+').map(String::from).collect();
    if text.ends_with("++") {
        keys.truncate(keys.len() - 2);
        keys.push("+".into());
    }
    if keys.iter().any(String::is_empty) {
        return Err("empty key in combo".into());
    }
    Ok(keys)
}

/// Other names the brain accepts for a verb and sends on unchanged.
fn canonical(verb: &str) -> &str {
    match verb {
        "doubleclick" | "double_click" | "dblclick" => "double",
        "rightclick" | "right_click" => "click",
        "mouse_move" | "hover" => "move",
        "key" | "hotkey" | "keypress" => "press",
        "sleep" => "wait",
        "finish" => "done",
        "write" => "type",
        v => v,
    }
}

fn is_draw_verb(verb: &str) -> bool {
    matches!(
        verb,
        "answer"
            | "box"
            | "highlight"
            | "rect"
            | "circle"
            | "ellipse"
            | "arrow"
            | "line"
            | "step"
            | "label"
            | "card"
            | "text"
            | "stroke"
            | "pen"
            | "marker"
            | "erase"
            | "clear"
    )
}

#[derive(Debug, Clone)]
enum DrawToken {
    Quoted(String),
    Bare(String),
}

fn tokenize_draw_args(rest: &str) -> Result<Vec<DrawToken>, String> {
    let mut out = Vec::new();
    let mut chars = rest.chars().peekable();
    while let Some(&c) = chars.peek() {
        if c.is_whitespace() || c == ',' {
            chars.next();
            continue;
        }
        if c == '"' || c == '\'' {
            let quote = c;
            chars.next();
            let mut s = String::new();
            let mut closed = false;
            while let Some(ch) = chars.next() {
                if ch == '\\' {
                    match chars.next() {
                        Some('n') => s.push('\n'),
                        Some('t') => s.push('\t'),
                        Some(esc @ ('"' | '\'' | '\\')) => s.push(esc),
                        Some(other) => s.extend(['\\', other]),
                        None => {
                            s.push('\\');
                            break;
                        }
                    }
                } else if ch == quote {
                    closed = true;
                    break;
                } else {
                    s.push(ch);
                }
            }
            if !closed {
                return Err("unterminated string".into());
            }
            out.push(DrawToken::Quoted(s));
        } else {
            let mut word = String::new();
            while let Some(&ch) = chars.peek() {
                if ch.is_whitespace() || ch == ',' {
                    break;
                }
                word.push(ch);
                chars.next();
            }
            if !word.is_empty() {
                out.push(DrawToken::Bare(word));
            }
        }
    }
    Ok(out)
}

fn parse_draw_num(tok: &str) -> Option<f64> {
    let unsigned = tok.strip_prefix('-').unwrap_or(tok);
    let (whole, part) = unsigned.split_once('.').unwrap_or((unsigned, "0"));
    if [whole, part]
        .iter()
        .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()))
    {
        return None;
    }
    let v = tok.parse::<f64>().ok()?;
    v.is_finite().then_some(v)
}

fn is_draw_option(tok: &str) -> bool {
    let low = tok.to_ascii_lowercase();
    low == "keep"
        || low == "straight"
        || tok.starts_with('@')
        || low.starts_with("color=")
        || low.starts_with("icon=")
        || low.starts_with("width=")
        || low.starts_with("speed=")
        || low.starts_with("ttl=")
        || low.starts_with("ttl_s=")
        || DRAW_COLOR_NAMES.contains(&low.as_str())
}

fn parse_draw(verb: &str, rest: &str) -> Result<Line, String> {
    if verb == "clear" {
        return Ok(Line::Draw(DrawCommand::Clear));
    }
    if verb == "erase" {
        return Ok(Line::Draw(DrawCommand::Noop));
    }

    let rest = rest.strip_prefix(':').unwrap_or(rest).trim();
    let toks = tokenize_draw_args(rest)?;

    let mut nums: Vec<f64> = Vec::new();
    let mut quoted_text: Option<String> = None;
    let mut color: Option<String> = None;
    let mut ttl_s = DEFAULT_DRAW_TTL_S;
    let mut bare_words: Vec<String> = Vec::new();
    let mut has_element_ref = false;

    for tok in toks {
        match tok {
            DrawToken::Quoted(s) => {
                if quoted_text.is_none() {
                    quoted_text = Some(s);
                }
            }
            DrawToken::Bare(w) => {
                let low = w.to_ascii_lowercase();
                if low == "keep" {
                    ttl_s = KEEP_DRAW_TTL_S;
                } else if low == "straight" || w.starts_with('@') || low.starts_with("icon=") || low.starts_with("width=") || low.starts_with("speed=") {
                    // Recognized protocol option; ignored on simple 2D overlay.
                } else if let Some(val) = low.strip_prefix("color=") {
                    if !val.is_empty() {
                        color = Some(val.to_string());
                    }
                } else if let Some(val) = low.strip_prefix("ttl=").or_else(|| low.strip_prefix("ttl_s=")) {
                    if let Ok(sec) = val.parse::<f64>()
                        && sec.is_finite()
                        && sec > 0.0
                    {
                        ttl_s = sec.clamp(0.5, 120.0);
                    }
                } else if DRAW_COLOR_NAMES.contains(&low.as_str()) && (verb != "answer" || quoted_text.is_some()) {
                    color = Some(low);
                } else if w.starts_with('#') && w[1..].bytes().all(|b| b.is_ascii_digit()) && w.len() > 1 {
                    has_element_ref = true;
                } else if quoted_text.is_none() && let Some(n) = parse_draw_num(&w) {
                    nums.push(n);
                } else if !is_draw_option(&w) {
                    bare_words.push(w);
                }
            }
        }
    }

    if verb == "answer" {
        let text = match quoted_text {
            Some(s) => s,
            None => bare_words.join(" "),
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err("answer needs text".into());
        }
        let clipped: String = trimmed.chars().take(MAX_ANSWER_CHARS).collect();
        return Ok(Line::Draw(DrawCommand::Answer { text: clipped }));
    }

    let make_shape = |kind: &str,
                      x: f64,
                      y: f64,
                      x2: Option<f64>,
                      y2: Option<f64>,
                      w: Option<f64>,
                      h: Option<f64>,
                      radius: Option<f64>,
                      text: Option<String>| {
        Line::Draw(DrawCommand::Shape {
            kind: kind.to_string(),
            x,
            y,
            x2,
            y2,
            w,
            h,
            radius,
            text,
            color: color.clone(),
            ttl_s,
        })
    };

    Ok(match verb {
        "box" | "highlight" | "rect" => {
            if nums.len() >= 4 {
                let kind = if verb == "highlight" { "highlight" } else { "box" };
                make_shape(
                    kind,
                    nums[0],
                    nums[1],
                    None,
                    None,
                    Some(nums[2].max(4.0)),
                    Some(nums[3].max(4.0)),
                    None,
                    quoted_text,
                )
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err(format!("{verb} needs X Y W H or #N"));
            }
        }
        "circle" => {
            if nums.len() >= 3 {
                make_shape(
                    "circle",
                    nums[0],
                    nums[1],
                    None,
                    None,
                    None,
                    None,
                    Some(nums[2].max(4.0)),
                    quoted_text,
                )
            } else if nums.len() == 2 {
                make_shape("circle", nums[0], nums[1], None, None, None, None, Some(36.0), quoted_text)
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err("circle needs X Y R or #N".into());
            }
        }
        "ellipse" => {
            if nums.len() >= 4 {
                let w = nums[2].max(4.0);
                let h = nums[3].max(4.0);
                make_shape(
                    "circle",
                    nums[0] + w * 0.5,
                    nums[1] + h * 0.5,
                    None,
                    None,
                    Some(w),
                    Some(h),
                    Some(w.max(h) * 0.5),
                    quoted_text,
                )
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err("ellipse needs X Y W H or #N".into());
            }
        }
        "arrow" | "line" => {
            if nums.len() >= 4 {
                make_shape(
                    verb,
                    nums[0],
                    nums[1],
                    Some(nums[2]),
                    Some(nums[3]),
                    None,
                    None,
                    None,
                    quoted_text,
                )
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err(format!("{verb} needs X1 Y1 X2 Y2"));
            }
        }
        "step" => {
            if nums.len() >= 3 {
                let k = nums[0].round() as i64;
                let badge = match quoted_text {
                    Some(lbl) if !lbl.trim().is_empty() => format!("{k}. {}", lbl.trim()),
                    _ => k.to_string(),
                };
                make_shape("label", nums[1], nums[2], None, None, None, None, None, Some(badge))
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err("step needs K X Y or K #N".into());
            }
        }
        "label" | "card" | "text" => {
            let txt = quoted_text.or_else(|| {
                let joined = bare_words.join(" ");
                (!joined.trim().is_empty()).then_some(joined)
            });
            if nums.len() >= 2 && txt.is_some() {
                make_shape("label", nums[0], nums[1], None, None, None, None, None, txt)
            } else if has_element_ref {
                Line::Draw(DrawCommand::Noop)
            } else {
                return Err(format!("{verb} needs X Y \"text\" or #N \"text\""));
            }
        }
        "stroke" => {
            if nums.len() >= 4 {
                let last_x = nums[nums.len() - 2];
                let last_y = nums[nums.len() - 1];
                make_shape("line", nums[0], nums[1], Some(last_x), Some(last_y), None, None, None, None)
            } else {
                Line::Draw(DrawCommand::Noop)
            }
        }
        "pen" | "marker" => {
            if nums.len() >= 4 {
                let x = nums[0];
                let y = nums[1];
                let mut ex = x;
                let mut ey = y;
                for pair in nums[2..].chunks_exact(2) {
                    ex += pair[0];
                    ey += pair[1];
                }
                make_shape("line", x, y, Some(ex), Some(ey), None, None, None, None)
            } else {
                Line::Draw(DrawCommand::Noop)
            }
        }
        _ => Line::Draw(DrawCommand::Noop),
    })
}

pub fn parse(line: &str) -> Result<Line, String> {
    let line = line.trim();
    let end = line
        .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
        .unwrap_or(line.len());
    let (word, rest) = line.split_at(end);
    if rest.starts_with(is_word) {
        return Err(format!(
            "unknown verb {}",
            line.split_whitespace().next().unwrap_or_default()
        ));
    }
    let word = word.to_ascii_lowercase();
    let rest = rest.trim();

    // Optional `ink ` prefix before any draw verb (e.g. `ink circle 100 200 30`, `ink clear`).
    if word == "ink" {
        let sub_end = rest
            .find(|c: char| !(c.is_ascii_alphabetic() || c == '_'))
            .unwrap_or(rest.len());
        let (sub_word, sub_rest) = rest.split_at(sub_end);
        let sub_verb = sub_word.to_ascii_lowercase();
        if is_draw_verb(&sub_verb) {
            return parse_draw(&sub_verb, sub_rest.trim());
        }
        return Err(format!("unknown ink verb {sub_verb}"));
    }

    if is_draw_verb(&word) {
        return parse_draw(&word, rest);
    }

    let right = matches!(word.as_str(), "rightclick" | "right_click");
    let verb = canonical(&word);
    if verb == "focus" || (matches!(verb, "press" | "click" | "type") && rest.starts_with('#')) {
        return element(verb, right, rest);
    }
    let quoted = rest.strip_prefix(':').unwrap_or(rest); // `type: "text"` is accepted too
    let mut toks = tokens(rest);
    Ok(match verb {
        "move" => Line::Move {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "click" => {
            let (x, y) = (int(toks.next())?, int(toks.next())?);
            let mut button = if right { Button::Right } else { Button::Left };
            let mut count = 1;
            for t in toks {
                match t.to_ascii_lowercase().as_str() {
                    "left" => button = Button::Left,
                    "right" => button = Button::Right,
                    "middle" => button = Button::Middle,
                    "x1" => count = 1,
                    "x2" => count = 2,
                    "x3" => count = 3,
                    _ => return Err(format!("unknown click option {t}")),
                }
            }
            Line::Click { x, y, button, count }
        }
        "double" => Line::Double {
            x: int(toks.next())?,
            y: int(toks.next())?,
        },
        "drag" => Line::Drag {
            x1: int(toks.next())?,
            y1: int(toks.next())?,
            x2: int(toks.next())?,
            y2: int(toks.next())?,
        },
        "scroll" => Line::Scroll {
            x: int(toks.next())?,
            y: int(toks.next())?,
            dx: int(toks.next())?,
            dy: int(toks.next())?,
        },
        "type" => Line::Type {
            text: typed(unquote(quoted)?)?,
        },
        "press" => Line::Press { keys: combo(rest)? },
        "hold" | "release" => {
            let mut key = toks.next().ok_or("missing key")?.to_ascii_lowercase();
            if key == "mouse" {
                // hold mouse [left|right|middle] / release mouse [...]: a button, left by default.
                let button = toks
                    .next()
                    .map(str::to_ascii_lowercase)
                    .unwrap_or_else(|| "left".into());
                if !matches!(button.as_str(), "left" | "right" | "middle") {
                    return Err(format!("unknown mouse button {button:?}"));
                }
                key = format!("mouse_{button}");
            }
            if verb == "hold" {
                Line::Hold { key }
            } else {
                Line::Release { key }
            }
        }
        "wait" => match int(toks.next())? {
            ms if (0..=MAX_WAIT_MS as i64).contains(&ms) => Line::Wait { ms: ms as u64 },
            _ => return Err("wait out of range".into()),
        },
        "open" => {
            let target = unquote(quoted)?;
            if target.trim().is_empty()
                || target.chars().count() > MAX_OPEN_CHARS
                || target.chars().any(char::is_control)
            {
                return Err("open needs an app or folder name".into());
            }
            Line::Open { target }
        }
        "inspect" | "say" | "done" | "note" | "task" | "point" => Line::NoInput { verb: verb.into() },
        "" => return Err("empty line".into()),
        other => return Err(format!("unknown verb {other}")),
    })
}

/// `press #N`, `click #N`, `type #N "text"`, `focus #N`.
fn element(verb: &str, right: bool, rest: &str) -> Result<Line, String> {
    let (n, tail) = element_id(rest)?;
    if verb == "type" {
        if !is_quoted(tail) {
            return Err("type #N needs quoted text".into());
        }
        return Ok(Line::TypeElement {
            n,
            text: typed(unquote(tail)?)?,
        });
    }
    if right || !tail.is_empty() {
        return Err(format!("{verb} #N takes no options"));
    }
    Ok(if verb == "focus" {
        Line::FocusElement { n }
    } else {
        Line::PressElement { n }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_demo_script_and_elements() {
        assert_eq!(parse("move 640 360").unwrap(), Line::Move { x: 640, y: 360 });
        assert_eq!(
            parse("click 640 360 right x2").unwrap(),
            Line::Click {
                x: 640,
                y: 360,
                button: Button::Right,
                count: 2
            }
        );
        assert_eq!(
            parse(r#"type "hello \"you\"\n""#).unwrap(),
            Line::Type {
                text: "hello \"you\"\n".into()
            }
        );
        assert_eq!(
            parse("press cmd+Space").unwrap(),
            Line::Press {
                keys: vec!["cmd".into(), "space".into()]
            }
        );
        assert_eq!(parse("press #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(parse("click #3").unwrap(), Line::PressElement { n: 3 });
        assert_eq!(
            parse(r#"type #2 "Jev""#).unwrap(),
            Line::TypeElement {
                n: 2,
                text: "Jev".into()
            }
        );
        assert_eq!(parse("focus #9").unwrap(), Line::FocusElement { n: 9 });
        assert_eq!(
            parse(r#"say "This is a dry run.""#).unwrap(),
            Line::NoInput { verb: "say".into() }
        );
        assert_eq!(parse("drag 1 2 3 4").unwrap().point(), Some((1, 2)));
        assert_eq!(parse("hold Control").unwrap(), Line::Hold { key: "control".into() });
        assert_eq!(
            parse("hold mouse").unwrap(),
            Line::Hold {
                key: "mouse_left".into()
            }
        );
        assert_eq!(
            parse("hold mouse right").unwrap(),
            Line::Hold {
                key: "mouse_right".into()
            }
        );
        assert_eq!(
            parse("release mouse").unwrap(),
            Line::Release {
                key: "mouse_left".into()
            }
        );
        assert_eq!(parse("release all").unwrap(), Line::Release { key: "all".into() });
        assert!(parse("hold mouse sideways").is_err());
    }

    /// Lines the Python parser accepts and sends on unchanged.
    #[test]
    fn reads_lines_as_models_write_them() {
        let click = |x, y, button| Line::Click { x, y, button, count: 1 };
        assert_eq!(parse("CLICK 10, 20").unwrap(), click(10, 20, Button::Left));
        assert_eq!(parse("click 10.6 20.5").unwrap(), click(11, 20, Button::Left)); // half to even
        assert_eq!(parse("right_click 3 4").unwrap(), click(3, 4, Button::Right));
        assert_eq!(parse("double_click 3 4").unwrap(), Line::Double { x: 3, y: 4 });
        assert_eq!(parse("hover 3 4").unwrap(), Line::Move { x: 3, y: 4 });
        assert_eq!(parse("sleep 250 ms").unwrap(), Line::Wait { ms: 250 });
        for (line, keys) in [
            ("hotkey ctrl + t", ["ctrl", "t"]),
            ("press cmd++", ["cmd", "+"]),
            ("press cmd+,", ["cmd", ","]),
        ] {
            assert_eq!(
                parse(line).unwrap(),
                Line::Press {
                    keys: keys.map(String::from).into()
                },
                "{line}"
            );
        }
        for (line, text) in [
            ("type hello", "hello"),
            ("write 'hi'", "hi"),
            (r#"type: "a""#, "a"),
            (r#"type "it\'s""#, "it's"),
            (r#"type "C:\dir""#, r"C:\dir"),
            (r#"type "a" b"#, r#""a" b"#),
        ] {
            assert_eq!(parse(line).unwrap(), Line::Type { text: text.into() }, "{line}");
        }
    }

    #[test]
    fn parses_open() {
        let open = parse(r#"open "Notepad""#).unwrap();
        assert_eq!(
            open,
            Line::Open {
                target: "Notepad".into()
            }
        );
        assert!(open.posts_input(), "open acts, so the mode gate applies");
    }

    #[test]
    fn parses_draw_and_answer_lines_without_posting_input() {
        let ans = parse(r#"answer "Resumo:\n- **Item 1**\n- Item 2" keep"#).unwrap();
        assert!(!ans.posts_input());
        assert_eq!(
            ans,
            Line::Draw(DrawCommand::Answer {
                text: "Resumo:\n- **Item 1**\n- Item 2".into()
            })
        );
        assert_eq!(
            parse(r#"answer 100 200 "Aqui está""#).unwrap(),
            Line::Draw(DrawCommand::Answer {
                text: "Aqui está".into()
            })
        );
        assert_eq!(
            parse(r#"answer #2 "Texto" color=cyan"#).unwrap(),
            Line::Draw(DrawCommand::Answer { text: "Texto".into() })
        );
        assert_eq!(parse("clear").unwrap(), Line::Draw(DrawCommand::Clear));
        assert_eq!(parse("ink clear").unwrap(), Line::Draw(DrawCommand::Clear));
        assert_eq!(parse("erase @save").unwrap(), Line::Draw(DrawCommand::Noop));

        assert_eq!(
            parse(r#"box 10 20 100 40 "Salvar" color=green keep"#).unwrap(),
            Line::Draw(DrawCommand::Shape {
                kind: "box".into(),
                x: 10.0,
                y: 20.0,
                x2: None,
                y2: None,
                w: Some(100.0),
                h: Some(40.0),
                radius: None,
                text: Some("Salvar".into()),
                color: Some("green".into()),
                ttl_s: KEEP_DRAW_TTL_S,
            })
        );
        assert_eq!(
            parse(r#"ink circle 200 150 30 "Aqui" red"#).unwrap(),
            Line::Draw(DrawCommand::Shape {
                kind: "circle".into(),
                x: 200.0,
                y: 150.0,
                x2: None,
                y2: None,
                w: None,
                h: None,
                radius: Some(30.0),
                text: Some("Aqui".into()),
                color: Some("red".into()),
                ttl_s: DEFAULT_DRAW_TTL_S,
            })
        );
        assert_eq!(
            parse(r#"arrow 10 20 80 90 "Clique" straight"#).unwrap(),
            Line::Draw(DrawCommand::Shape {
                kind: "arrow".into(),
                x: 10.0,
                y: 20.0,
                x2: Some(80.0),
                y2: Some(90.0),
                w: None,
                h: None,
                radius: None,
                text: Some("Clique".into()),
                color: None,
                ttl_s: DEFAULT_DRAW_TTL_S,
            })
        );
        assert_eq!(
            parse(r#"step 1 300 400 "Abrir menu""#).unwrap(),
            Line::Draw(DrawCommand::Shape {
                kind: "label".into(),
                x: 300.0,
                y: 400.0,
                x2: None,
                y2: None,
                w: None,
                h: None,
                radius: None,
                text: Some("1. Abrir menu".into()),
                color: None,
                ttl_s: DEFAULT_DRAW_TTL_S,
            })
        );
        assert_eq!(parse(r#"box #3 "Item""#).unwrap(), Line::Draw(DrawCommand::Noop));
        assert!(parse(r#"answer """#).is_err());
    }

    #[test]
    fn rejects_malformed_lines() {
        for bad in [
            "",
            "click",
            "click 1",
            "click 1 2 sideways",
            "click 1 2 x9",
            "click 1e3 2",
            "click1 2",
            r#"type "cut off"#,
            r#"type """#,
            "press",
            "press a++b",
            "press +",
            "focus 3",
            "press #0",
            "press #3 x2",
            "right_click #3",
            "type #2 hello",
            "hold mouse sideways",
            "wait 99999",
            "scroll 0 0 0 2147483648",
            r#"open """#,
            "open \"a\nb\"",
            "rm -rf /",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let long = format!("type \"{}\"", "a".repeat(MAX_TYPE_CHARS + 1));
        assert!(parse(&long).is_err());
    }
}
