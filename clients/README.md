# Freefall clients for Windows and Linux

Rust workspace: `core` (shared, OS-neutral), `windows`, `linux`. The macOS
client is the Swift package in `app/` (moving to `clients/macos/`). Layout,
technology choice and first tasks: `MONOREPO.md`.

```
make test-clients       # every Rust test, plus end-to-end runs against the real brain with the fake model
make test-windows       # Windows crate only
make test-linux         # Linux crate only
make build-clients      # release binaries
```

Every test runs on any OS: the OS seams (`core/src/backend.rs`: capture,
accessibility, input, process identity) have fakes (`core/src/fakes.rs`) that
never capture the real screen or touch the real pointer or keyboard. The
end-to-end tests start the brain with the scripted fake model
(`scripts/fake_brain.py`, loopback only, no key) when `FREEFALL_PYTHON` points
at a Python with the brain installed; `make test-clients` sets it.

Try a client against a local brain, with the fakes:

```
cargo run --manifest-path clients/Cargo.toml -p freefall-linux -- --fake --text "show me a dry run"
```

On Windows, see what the built backends (process identity, window list, UI
Automation, capture) read on your machine. They print here only, send nothing
and act on nothing; `snap` writes the one frame a session would send to the
file you name:

```
cargo run --manifest-path clients/Cargo.toml -p freefall-windows -- windows
cargo run --manifest-path clients/Cargo.toml -p freefall-windows -- elements notepad   # add --raw for the unfiltered tree
cargo run --manifest-path clients/Cargo.toml -p freefall-windows -- snap --private notepad --out frame.jpg
cargo run --manifest-path clients/Cargo.toml -p freefall-windows -- snap --screen --out frame.jpg
```

Then a dry-run session with the real capture and UI Automation, against a
brain on this machine (`freefall serve`). It plans every click and key and
posts nothing; the Windows input backend is not built yet, so outside dry-run
only what UI Automation can do is acted on:

```
cargo run --manifest-path clients/Cargo.toml -p freefall-windows -- --private notepad --text "what is in this window?"
```

Without `--private` a session streams the whole primary display. Windows
draws a border around whatever is being captured.

Dependencies are pinned exactly in `Cargo.toml` and fixed with checksums in
`Cargo.lock`; build with `--locked`. Add one only pinned, with a reason.
