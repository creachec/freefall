"""Opt-in Windows fixture check. No capture, input injection, model or network."""
from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import time
from pathlib import Path

SOURCE = Path(__file__).resolve().with_name("FreefallFixture.cs")


def build() -> Path:
    framework = Path(os.environ["WINDIR"]) / "Microsoft.NET"
    for name in ("Framework64", "Framework"):
        compiler = framework / name / "v4.0.30319/csc.exe"
        if compiler.is_file():
            break
    else:
        raise RuntimeError("The .NET Framework C# compiler was not found")
    exe = SOURCE.parents[3] / ".scratch/windows-fixture/FreefallFixture.exe"
    exe.parent.mkdir(parents=True, exist_ok=True)
    subprocess.run([compiler, "/nologo", "/target:winexe", "/warnaserror+", "/reference:System.Drawing.dll",
                    "/reference:System.Windows.Forms.dll", f"/out:{exe}", SOURCE], check=True, timeout=30)
    subprocess.run([exe, "--self-test"], check=True, timeout=10)
    return exe


def check_elements(exe: Path, client: Path) -> None:
    """Check both sides of the privacy filter on a fresh fixture process."""
    with subprocess.Popen([exe, "--offscreen"]) as app:
        try:
            def read(*flags: str) -> str:
                if app.poll() is not None:
                    raise RuntimeError("Fixture exited before the check")
                result = subprocess.run([client, "elements", str(app.pid), *flags], capture_output=True,
                                        encoding="utf-8", timeout=5)
                if result.returncode == 2:
                    raise ValueError("Use a client build with the elements diagnostic")
                if result.returncode or app.poll() is not None:
                    raise RuntimeError(f"Could not read fixture elements (client exit {result.returncode})")
                return result.stdout

            # A window may not be listed yet while the form is being created.
            deadline = time.monotonic() + 5
            while True:
                try:
                    raw = read("--raw")
                except RuntimeError:
                    if app.poll() is not None or time.monotonic() >= deadline:
                        raise
                else:
                    if f'field "Password" pid {app.pid} SECURE' in raw:
                        break
                    if time.monotonic() >= deadline:
                        raise RuntimeError("Missing secure password field in fixture tree")
                time.sleep(0.1)

            table = read()
            # The separate static label "Password" can remain. Only one editable field can appear.
            fields = re.findall(r'^#\d+[ \t]+field\b(.*)$', table, re.MULTILINE)
            if len(fields) != 1 or not fields[0].strip().startswith('"Message"'):
                raise RuntimeError("Expected only the Message field in the filtered table")
            for role, name in (("button", "Apply"), ("text", "Ready")):
                if not re.search(rf'^#\d+\s+{role}\s+"{name}"', table, re.MULTILINE):
                    raise RuntimeError(f"Missing {name} in the filtered table")
        finally:
            if app.poll() is None:
                app.terminate()
            app.wait(timeout=5)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--client", type=Path, help="Optional freefall-windows.exe with the elements diagnostic")
    args = parser.parse_args()
    if sys.platform != "win32":
        parser.error("The fixture requires Windows")
    fixture = build()
    print(f"Fixture self-test passed: {fixture}")
    if args.client:
        check_elements(fixture, args.client.resolve(strict=True))
        print("Confirmed the secure field is excluded from the element table.")
