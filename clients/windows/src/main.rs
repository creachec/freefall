#[cfg(windows)]
mod escape;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Local diagnostics: they print to this terminal only and send nothing.
    match args.first().map(String::as_str) {
        Some("windows") => std::process::exit(freefall_windows::diag::windows()),
        Some("elements") => std::process::exit(freefall_windows::diag::elements(&args[1..])),
        Some("snap") => std::process::exit(freefall_windows::diag::snap(&args[1..])),
        _ => {}
    }
    #[cfg(windows)]
    if let Ok(parsed) = freefall_client_core::runner::parse_args(&args)
        && (parsed.daemon || parsed.live_voice)
    {
        match freefall_windows::daemon::run_daemon(&parsed) {
            Ok(()) => std::process::exit(0),
            Err(e) => {
                eprintln!("error: {e}");
                std::process::exit(1);
            }
        }
    }
    #[cfg(windows)]
    let mut escape = escape::Escape::default();
    std::process::exit(freefall_client_core::runner::main_with_monitor(
        freefall_windows::CLIENT_NAME,
        freefall_windows::real_backends,
        freefall_windows::speech::system,
        #[cfg(windows)]
        |playing| escape.poll(playing),
        #[cfg(not(windows))]
        |_| 0,
        freefall_windows::input_monitor,
    ));
}
