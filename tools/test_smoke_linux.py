#!/usr/bin/env python3
"""Tests how tools/smoke-linux.sh judges its copies as they quit (audit 22-Dec), with stand-ins
of the application that quit in order, crash, hang or go at once: python3 tools/test_smoke_linux.py

Only what runs inside a session is tried, so nothing of a desktop is needed. The two copies
need bash 4 (macOS has 3.2): FOGATA_TEST_SHELL names another shell to run the script with."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parent / "smoke-linux.sh"
SHELL = os.environ.get("FOGATA_TEST_SHELL", "bash")

# A copy of the application: reaches its home page, passes, and stays open until SIGTERM, then
# ends as $QUIT says (of copy a; copy b always quits in order).
COPY = """#!/usr/bin/env python3
import os, resource, signal, sys, time
role, meet = os.environ["FOGATA_ROLE"], os.environ["FOGATA_SMOKE"]
how = os.environ["QUIT"] if role == "a" else "in order"
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
if how == "at once":
    signal.signal(signal.SIGTERM, signal.SIG_DFL)
else:
    def quit(*_):
        if how == "hangs":
            return
        if how == "its limit":
            os.kill(os.getpid(), signal.SIGKILL)
        if how == "crashes":
            os.kill(os.getpid(), signal.SIGABRT)
        os._exit(1 if how == "status 1" else 0)
    signal.signal(signal.SIGTERM, quit)
if how == "no OpenGL":
    print("** Message: OpenGL cannot draw the window (none): Flutter's", flush=True)
with open(f"{meet}/{role}.log", "a") as log:
    log.write("2026-12-22T00:00:00 home\\n")
if "ONLY_QUIT" not in os.environ:
    with open(f"{meet}/{role}-result.txt", "w") as result:
        result.write("passed\\n")
while True:
    time.sleep(0.05)
"""

# coreutils' timeout, where there is none: it passes SIGTERM on and ends as its command does.
TIMEOUT = """#!/usr/bin/env python3
import os, resource, signal, subprocess, sys
resource.setrlimit(resource.RLIMIT_CORE, (0, 0))
signal.signal(signal.SIGTERM, lambda *_: child.send_signal(signal.SIGTERM))
child = subprocess.Popen(sys.argv[2:])
status = child.wait()
if status < 0:
    signal.signal(-status, signal.SIG_DFL) if -status != signal.SIGKILL else None
    os.kill(os.getpid(), -status)
sys.exit(status)
"""


def two_copies_run() -> bool:
    return subprocess.run([SHELL, "-c", "declare -A a"], capture_output=True).returncode == 0


class SmokeLinuxTest(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.folder = Path(folder.name)
        self.bin = self.folder / "bin"
        self.bin.mkdir()
        self.program("pactl", "#!/bin/sh\nexit 0\n")
        self.program("fogata", COPY)
        if shutil.which("timeout") is None:
            self.program("timeout", TIMEOUT)

    def program(self, name: str, text: str) -> None:
        path = self.bin / name
        path.write_text(text)
        path.chmod(0o755)

    def run_inside(self, how: str, **more: str) -> tuple[int, str]:
        out = self.folder / how.replace(" ", "-")
        env = os.environ | {
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "SMOKE_INSIDE": "1",
            "SMOKE_OUT": str(out),
            "SMOKE_LIMIT": "60",
            "SMOKE_BUNDLE": str(self.bin / "fogata"),
            "FOGATA_SMOKE_QUIT_TIMEOUT": "3",
            "FOGATA_SMOKE_SETTLE": "0",
            "QUIT": how,
        }
        done = subprocess.run(
            [SHELL, str(SCRIPT)], env=env | more, capture_output=True, text=True, timeout=90
        )
        return done.returncode, done.stdout + done.stderr

    # How each quit ends, and what is said of it.
    ENDS = {
        "hangs": "HUNG as it quit: still running 3 s",
        "its limit": "HUNG as it quit: ended by its own limit",
        "crashes": "CRASHED as it quit: signal 6",
        "at once": "did not quit in order",
        "status 1": "quit with status 1",
    }

    def test_two_copies_must_quit(self) -> None:
        if not two_copies_run():
            self.skipTest(f"{SHELL} has no associative arrays")
        status, said = self.run_inside("in order")
        self.assertEqual(status, 0, said)
        self.assertIn("copy a passed, and quit", said)
        self.assertIn("copy b passed, and quit", said)
        for how in ("hangs", "crashes"):
            what = self.ENDS[how]
            with self.subTest(how):
                status, said = self.run_inside(how)
                self.assertEqual(status, 1, said)
                self.assertIn(f"copy a {what}", said)
                self.assertIn("copy b passed, and quit", said)

    def test_the_quit_alone(self) -> None:
        only = {"SMOKE_QUIT_ONLY": "1", "ONLY_QUIT": "1"}
        status, said = self.run_inside("in order", **only)
        self.assertEqual(status, 0, said)
        for how, what in self.ENDS.items():
            with self.subTest(how):
                status, said = self.run_inside(how, **only)
                self.assertEqual(status, 1, said)
                self.assertIn(f"copy a {what}", said)
        # Drawn without OpenGL, nothing was tried: neither passed nor failed.
        status, said = self.run_inside("no OpenGL", **only)
        self.assertEqual(status, 3, said)
        self.assertIn("gave the window no OpenGL", said)


if __name__ == "__main__":
    unittest.main()
