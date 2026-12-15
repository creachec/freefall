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

If every build script fails on Windows with `LNK1104: cannot open file
...build_script_build-*.exe`, the checkout path is too long: files under
`clients\target` add about 130 characters, and the linker cannot open paths
over 260. Clone to a shorter path, or point Cargo at a short folder for the
session:

```powershell
$env:CARGO_TARGET_DIR = "C:\ft"
```
Dependencies are pinned exactly in `Cargo.toml` and fixed with checksums in
`Cargo.lock`; build with `--locked`. Add one only pinned, with a reason.

## Windows test window

From the repository root on Windows, run
`py -3.12 clients/windows/fixture/smoke.py`. This optional check builds a
small WinForms app with the .NET Framework C# compiler and tests its controls
without displaying a window. It adds no dependencies to the Rust client.

For manual testing, open `.scratch/windows-fixture/FreefallFixture.exe`,
enter `hello` in Message and press Apply. Expect `Applied 1: hello`.
Leave Password empty.

If your Windows build includes the `elements` diagnostic (see
[#75](https://github.com/walidboulanouar/freefall/pull/75)), also try:

```powershell
py -3.12 clients/windows/fixture/smoke.py --client clients/target/debug/freefall-windows.exe
```

This opens an offscreen fixture and asks the client to inspect that PID.
The raw tree must mark the password field secure. The filtered table must
contain Message, Apply and Ready, with Message as its only editable field.
The static Password label can remain. No screen capture, network, model
or simulated keyboard or mouse input is involved.

## Spoken replies

Windows speaks each `say` line with local SAPI voices. Use `--tts off`
for text only. Replies still print if no voice is available. Linux stays
silent until it has a speech backend.

If both US English and Simplified Chinese voices are installed and one is
the default, the client chooses one voice per line. Lines with Han characters
use Chinese, including names like Freefall in a Chinese sentence. Lines with
only ASCII letters and no other script use English. Other scripts keep the
default voice. This does not change Windows settings.

`--fake` stays silent by default. To hear two replies without capturing
the desktop or posting input, start the scripted brain in one terminal.
Run the second command in another terminal, replacing `PORT` with the
number the brain printed.

```powershell
$env:FREEFALL_FAKE_SCRIPT_FILE = (Resolve-Path clients/core/fixtures/speech.txt).Path
python clients/scripts/fake_brain.py --provider fake:speech --data-dir .scratch/fake-brain
cargo run --locked --manifest-path clients/Cargo.toml -p freefall-windows -- --fake --tts system --brain ws://127.0.0.1:PORT/v1/session --text "two replies"
```

During playback, press Escape twice within one second to stop the task
and discard queued speech. The CLI checks the console buffer for Escape
transitions without consuming input. In the background or with redirected
input, it samples Escape alone and can miss very short taps. It installs
no global hook. A new request also interrupts the previous reply.
