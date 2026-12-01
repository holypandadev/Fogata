#!/usr/bin/env python3
"""Tests of check-own-library.py on a made-up tree: a library whose PATCHES.txt lists the
branch's patches passes; a patch added, removed or changed below its header fails; a reworded
header passes; an archive the ini does not name, a podspec on another version and an unknown
library without a list fail. Nothing is downloaded (--archive)."""

import hashlib
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
VERSION = "fogata-libwebrtc.m158.8127.99"
PATCH = "Subject: {}\n\nWhy.\n---\ndiff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-a\n+{}\n"


def tree(root: Path, pod_version="158.8127.99"):
    (root / "tools/webrtc/patches/webrtc").mkdir(parents=True)
    (root / "tools/webrtc/patches/wrapper").mkdir(parents=True)
    (root / "tools/webrtc/patches/apple").mkdir(parents=True)
    (root / "app/third_party/flutter_webrtc/third_party").mkdir(parents=True)
    (root / "app/macos").mkdir(parents=True)
    shutil.copy(HERE / "check-own-library.py", root / "tools/webrtc/")
    (root / "tools/webrtc/patches/webrtc/0001-one.patch").write_text(PATCH.format("one", "b"))
    (root / "tools/webrtc/patches/wrapper/0001-two.patch").write_text(PATCH.format("two", "c"))
    (root / "tools/webrtc/patches/apple/0001-three.patch").write_text(PATCH.format("3", "d"))
    (root / "app/macos/WebRTC-SDK.podspec").write_text(f"  s.version = '{pod_version}'\n")


def library(root: Path, listed: bool = True) -> Path:
    script = root / "tools/webrtc/check-own-library.py"
    text = subprocess.run([sys.executable, "-I", "-B", str(script), "manifest"],
                          check=True, capture_output=True, text=True).stdout
    archive = root / "lib.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr("linux-x64-release/lib/libwebrtc.so", b"lib")
        if listed:
            zf.writestr("linux-x64-release/PATCHES.txt", "# made up\n" + text)
    name(root, VERSION, hashlib.sha256(archive.read_bytes()).hexdigest())
    return archive


def name(root: Path, version: str, digest: str):
    (root / "app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini").write_text(
        f"[libwebrtc]\nbinary_version = {version}\ndownload_url = https://invalid.example\n"
        f"sha256_linux-x64   = {digest}\nsha256_win-x64     = {digest}\n")


def run(root: Path, archive: Path):
    script = root / "tools/webrtc/check-own-library.py"
    done = subprocess.run([sys.executable, "-I", "-B", str(script), "--archive", str(archive)],
                          capture_output=True, text=True)
    return done.returncode, done.stdout + done.stderr


failures = 0


def expect(label, root, archive, code, words):
    global failures
    got, out = run(root, archive)
    if got != code or words not in out:
        failures += 1
        print(f"FAILED {label}: exit {got}, wanted {code} with {words!r}:\n{out}")


def case(label, change, code, words, listed=True, pod="158.8127.99"):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tree(root, pod)
        archive = library(root, listed)
        change(root, archive)
        expect(label, root, archive, code, words)


patches = Path("tools/webrtc/patches")
case("the same patches", lambda r, a: None, 0, "holds this commit's 2")
case("an apple patch changed (not checked here)",
     lambda r, a: (r / patches / "apple/0001-three.patch").write_text(PATCH.format("3", "e")),
     0, "holds")
case("a patch added", lambda r, a: (r / patches / "webrtc/0002-new.patch").write_text(
    PATCH.format("new", "f")), 1, "not in fogata-libwebrtc.m158.8127.99: webrtc/0002-new.patch")
case("a patch removed", lambda r, a: (r / patches / "wrapper/0001-two.patch").unlink(),
     1, "in fogata-libwebrtc.m158.8127.99 but not in this branch: wrapper/0001-two.patch")
case("a patch changed", lambda r, a: (r / patches / "webrtc/0001-one.patch").write_text(
    PATCH.format("one", "z")), 1, "changed since fogata-libwebrtc.m158.8127.99")
case("a header reworded", lambda r, a: (r / patches / "webrtc/0001-one.patch").write_text(
    PATCH.format("one, said better", "b")), 0, "holds")
case("another archive than the ini names", lambda r, a: name(r, VERSION, "0" * 64),
     1, "not the " + "0" * 64)
case("the podspec on another version", lambda r, a: None, 1, "podspec takes 158.8127.98",
     pod="158.8127.98")
case("no list and not in the table", lambda r, a: None, 1, "has no PATCHES.txt", listed=False)

if failures:
    sys.exit(1)
print("test-check-own-library: all passed")
