//! Frame pixels to global points, and a parsed line to the OS-neutral events
//! an input backend posts. Dry-run reports these as `observed.planned`.

use std::fmt;

use crate::lines::{Button, Line};

/// How the pixels of one frame map to global points.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mapping {
    /// Area the frame shows, `[x, y, w, h]` in global points.
    pub region: [f64; 4],
    /// `[width, height]` of the frame in pixels.
    pub frame: [u32; 2],
}

impl Mapping {
    pub fn to_global(&self, px: i64, py: i64) -> Result<(f64, f64), String> {
        let [w, h] = self.frame;
        if px < 0 || py < 0 || px >= w as i64 || py >= h as i64 {
            return Err("bad_command: point outside the frame".into());
        }
        let sx = self.region[2] / w as f64;
        let sy = self.region[3] / h as f64;
        Ok((self.region[0] + (px as f64 + 0.5) * sx, self.region[1] + (py as f64 + 0.5) * sy))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum PlannedEvent {
    MouseMove { x: f64, y: f64 },
    MouseDown { button: Button },
    MouseUp { button: Button },
    Scroll { dx: i64, dy: i64 },
    KeyDown { key: String },
    KeyUp { key: String },
    /// Text typed as Unicode (no clipboard, no layout dependence).
    Unicode { text: String },
    Sleep { ms: u64 },
}

impl fmt::Display for PlannedEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let b = |b: &Button| match b {
            Button::Left => "left",
            Button::Right => "right",
            Button::Middle => "middle",
        };
        match self {
            PlannedEvent::MouseMove { x, y } => write!(f, "mouse_move {x:.1} {y:.1}"),
            PlannedEvent::MouseDown { button } => write!(f, "mouse_down {}", b(button)),
            PlannedEvent::MouseUp { button } => write!(f, "mouse_up {}", b(button)),
            PlannedEvent::Scroll { dx, dy } => write!(f, "scroll {dx} {dy}"),
            PlannedEvent::KeyDown { key } => write!(f, "key_down {key}"),
            PlannedEvent::KeyUp { key } => write!(f, "key_up {key}"),
            PlannedEvent::Unicode { text } => write!(f, "unicode {} chars", text.chars().count()),
            PlannedEvent::Sleep { ms } => write!(f, "sleep {ms}"),
        }
    }
}

/// Events for a pixel line. Element lines go through accessibility instead.
pub fn plan(line: &Line, map: &Mapping) -> Result<Vec<PlannedEvent>, String> {
    use PlannedEvent::*;
    let at = |x, y| map.to_global(x, y).map(|(x, y)| MouseMove { x, y });
    let click = |button: Button, n: u32| (0..n).flat_map(move |_| [MouseDown { button }, MouseUp { button }]);
    Ok(match line {
        Line::Move { x, y } => vec![at(*x, *y)?],
        Line::Click { x, y, button, count } => std::iter::once(at(*x, *y)?).chain(click(*button, *count)).collect(),
        Line::Double { x, y } => std::iter::once(at(*x, *y)?).chain(click(Button::Left, 2)).collect(),
        Line::Drag { x1, y1, x2, y2 } => vec![
            at(*x1, *y1)?,
            MouseDown { button: Button::Left },
            at(*x2, *y2)?,
            MouseUp { button: Button::Left },
        ],
        Line::Scroll { x, y, dx, dy } => vec![at(*x, *y)?, Scroll { dx: *dx, dy: *dy }],
        Line::Type { text } => vec![Unicode { text: text.clone() }],
        Line::Press { keys } => keys
            .iter()
            .map(|k| KeyDown { key: k.clone() })
            .chain(keys.iter().rev().map(|k| KeyUp { key: k.clone() }))
            .collect(),
        Line::Hold { key } => vec![KeyDown { key: key.clone() }],
        Line::Release { key } => vec![KeyUp { key: key.clone() }],
        Line::Wait { ms } => vec![Sleep { ms: *ms }],
        Line::PressElement { .. }
        | Line::TypeElement { .. }
        | Line::FocusElement { .. }
        | Line::Open { .. }
        | Line::NoInput { .. } => vec![],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lines::parse;

    const MAP: Mapping = Mapping { region: [100.0, 50.0, 640.0, 400.0], frame: [1280, 800] };

    #[test]
    fn maps_frame_pixels_into_the_region() {
        assert_eq!(MAP.to_global(0, 0).unwrap(), (100.25, 50.25));
        assert_eq!(MAP.to_global(1279, 799).unwrap(), (739.75, 449.75));
        assert!(MAP.to_global(1280, 0).is_err());
        assert!(MAP.to_global(-1, 0).is_err());
    }

    #[test]
    fn plans_clicks_combos_and_text() {
        let click = plan(&parse("click 640 360").unwrap(), &MAP).unwrap();
        assert_eq!(click.iter().map(ToString::to_string).collect::<Vec<_>>(),
                   ["mouse_move 420.2 230.2", "mouse_down left", "mouse_up left"]);
        let combo = plan(&parse("press cmd+shift+t").unwrap(), &MAP).unwrap();
        assert_eq!(combo.iter().map(ToString::to_string).collect::<Vec<_>>(),
                   ["key_down cmd", "key_down shift", "key_down t", "key_up t", "key_up shift", "key_up cmd"]);
        // The plan never carries typed text into logs, only its length.
        let typed = plan(&parse(r#"type "secret words""#).unwrap(), &MAP).unwrap();
        assert_eq!(typed[0].to_string(), "unicode 12 chars");
        assert!(plan(&parse("click 5000 5").unwrap(), &MAP).is_err());
    }
}
