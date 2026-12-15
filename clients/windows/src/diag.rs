//! `freefall-windows windows`, `freefall-windows elements <app>` and
//! `freefall-windows snap`: show on this terminal what process identity, UI
//! Automation and capture read, so the built backends can be checked on a
//! real machine. Nothing is sent anywhere and nothing is acted on; `snap`
//! writes one frame to the file it is given.

use crate::{proc, wnd};

/// List the top-level windows with their owning app instance.
pub fn windows() -> i32 {
    wnd::dpi_aware();
    println!("{:>7}  {:>20}  {:<24}  {:<6}  rect (x y w h, physical px)", "pid", "start (FILETIME)", "exe", "shown");
    for w in wnd::list() {
        let o = w.info.owner;
        let exe = proc::image_path(o.pid).map(|p| proc::exe_name(&p).to_string()).unwrap_or_default();
        let [x, y, width, height] = w.info.rect;
        println!(
            "{:>7}  {:>20}  {:<24}  {:<6}  {x} {y} {width} {height}",
            o.pid,
            o.start_time,
            exe,
            if w.info.on_screen { "yes" } else { "no" }
        );
    }
    0
}

/// Print the numbered element table the brain would get for one app.
#[cfg(windows)]
pub fn elements(args: &[String]) -> i32 {
    use freefall_client_core::backend::Accessibility;
    use freefall_client_core::privacy::element_table;

    let raw = args.iter().any(|a| a == "--raw");
    let Some(query) = args.iter().find(|a| !a.starts_with("--")).map(String::as_str) else {
        eprintln!("usage: freefall-windows elements <pid | exe name> [--raw]");
        return 2;
    };
    wnd::dpi_aware();
    let windows = wnd::list();
    let Some((target, exe)) = wnd::resolve(&windows, query, &proc::image_path) else {
        eprintln!("no on-screen window of {query:?}");
        return 1;
    };
    // One frame pixel per physical pixel over the union of the target's windows.
    let rects: Vec<[f64; 4]> =
        windows.iter().filter(|w| w.info.owner == target && w.info.on_screen).map(|w| w.info.rect).collect();
    let (x1, y1) = rects.iter().fold((f64::MAX, f64::MAX), |(a, b), r| (a.min(r[0]), b.min(r[1])));
    let (x2, y2) = rects.iter().fold((f64::MIN, f64::MIN), |(a, b), r| (a.max(r[0] + r[2]), b.max(r[1] + r[3])));
    let region = [x1, y1, x2 - x1, y2 - y1];
    let frame = [region[2] as u32, region[3] as u32];
    let mut ax = match crate::uia_win::UiaAccessibility::new() {
        Ok(ax) => ax,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let t0 = std::time::Instant::now();
    let tree = match ax.tree(target, region, frame) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let read_ms = t0.elapsed().as_millis();
    if raw {
        // The tree before the core's filter: every node with its owner, to
        // see why something is or is not listed. Values are never printed.
        fn dump(n: &freefall_client_core::privacy::AxNode, depth: usize, count: &mut usize) {
            *count += 1;
            if *count > 400 {
                return;
            }
            let owner = n.owner.map(|o| o.pid.to_string()).unwrap_or_else(|| "?".into());
            let name = n.title.as_deref().or(n.label.as_deref()).unwrap_or("");
            let secure = if n.secure { " SECURE" } else { "" };
            println!("{:indent$}{} {name:?} pid {owner}{secure} @ {:?}", "", n.role, n.rect, indent = depth * 2);
            for c in &n.children {
                dump(c, depth + 1, count);
            }
        }
        let mut count = 0;
        for r in &tree {
            dump(r, 0, &mut count);
        }
        return 0;
    }
    let (table, truncated) = element_table(&tree, target, frame);
    println!(
        "{exe} pid {} start {}: {} windows, region {region:?}, {} elements{} ({read_ms} ms)",
        target.pid,
        target.start_time,
        rects.len(),
        table.len(),
        if truncated { " (truncated)" } else { "" }
    );
    for e in table {
        let name = e.title.or(e.label).or(e.id).unwrap_or_default();
        let value = e.value.map(|v| format!(" = {v:?}")).unwrap_or_default();
        let off = if e.enabled == Some(false) { " (disabled)" } else { "" };
        println!("#{:<4} {:<9} {name:?}{value}{off}  @ {} {} {} {}", e.n.unwrap_or(0), e.role, e.x, e.y, e.w, e.h);
    }
    0
}

#[cfg(not(windows))]
pub fn elements(_args: &[String]) -> i32 {
    eprintln!("UI Automation is only available on Windows");
    1
}

/// `snap --private <pid | exe name> --out FILE` or `snap --screen [--display
/// N] --out FILE`: write the one frame a session would send, as a JPEG, to a
/// local file. The steps are the session's: plan, grab, then the frame guard.
#[cfg(windows)]
pub fn snap(args: &[String]) -> i32 {
    use freefall_client_core::backend::Capture;
    use freefall_client_core::privacy::{CaptureScope, FrameGuard, plan_capture};

    const USAGE: &str = "usage: freefall-windows snap (--private <pid | exe name> | --screen [--display N]) --out FILE";
    let value = |flag: &str| args.iter().position(|a| a == flag).and_then(|i| args.get(i + 1)).map(String::as_str);
    let screen = args.iter().any(|a| a == "--screen");
    let (Some(out), true) = (value("--out"), screen != value("--private").is_some()) else {
        // The whole screen is never the silent default here: it is asked for by name.
        eprintln!("{USAGE}");
        return 2;
    };
    let mut capture = match crate::capture_win::WinCapture::new() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let scope = match value("--private") {
        Some(name) => match capture.find_app(name) {
            Some(app) => CaptureScope::Private { display: app.display, binding: app.binding, name: app.name },
            None => {
                eprintln!("no app named {name:?} has a window on screen; nothing is captured instead");
                return 1;
            }
        },
        None => match value("--display").map_or(Ok(1), str::parse::<u32>) {
            Ok(display) => CaptureScope::FullScreen { display },
            Err(_) => {
                eprintln!("{USAGE}");
                return 2;
            }
        },
    };
    let display = scope.display();
    let Some(bounds) = capture.display_bounds(display) else {
        eprintln!("unknown display {display}");
        return 1;
    };
    let t0 = std::time::Instant::now();
    let windows = capture.windows();
    let plan = match plan_capture(&scope, bounds, &windows) {
        Ok(p) => p,
        Err(why) => {
            eprintln!("no frame: {why:?}");
            return 1;
        }
    };
    let frame = match capture.grab(display, &plan) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    let first_ms = t0.elapsed().as_millis();
    let mut guard = FrameGuard::new(&scope);
    if !guard.allow(frame.owner, &proc::WinProbe) {
        eprintln!("no frame: {}", guard.tripped().unwrap_or("guard"));
        return 1;
    }
    // A second frame, now that the captures are running: what a session pays per frame.
    let t1 = std::time::Instant::now();
    let again = plan_capture(&scope, bounds, &capture.windows()).ok().and_then(|p| capture.grab(display, &p).ok());
    let next_ms = t1.elapsed().as_millis();
    if let Err(e) = std::fs::write(out, &frame.jpeg) {
        eprintln!("cannot write {out}: {e}");
        return 1;
    }
    let what = match &scope {
        CaptureScope::Private { binding, name, .. } => {
            format!("private {name} pid {} start {}, windows: {}", binding.pid, binding.start_time, plan.windows.unwrap_or(0))
        }
        CaptureScope::FullScreen { .. } => "full screen".to_string(),
    };
    println!(
        "{what}, display {display}, region {:?}, frame {}x{}, {} bytes, first frame {first_ms} ms, next {}",
        plan.region,
        frame.width,
        frame.height,
        frame.jpeg.len(),
        if again.is_some() { format!("{next_ms} ms") } else { "failed".into() }
    );
    0
}

#[cfg(not(windows))]
pub fn snap(_args: &[String]) -> i32 {
    eprintln!("capture is only available on Windows");
    1
}
