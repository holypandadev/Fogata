#!/usr/bin/env python3
"""Tests of check-own-library.py on a made-up tree: a library whose three archives' PATCHES.txt
list the branch's patches passes; a patch added, removed or changed below its header fails; a
reworded header passes; an apple patch changed fails on macOS only; a Windows or macOS archive
built from other patches fails; an archive the ini or the podspec does not name, a podspec on
another version and an unknown library without a list fail. Nothing is downloaded (--linux,
--windows, --macos)."""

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
    podspec(root, pod_version, "0" * 64)


def podspec(root: Path, pod_version: str, digest: str):
    (root / "app/macos/WebRTC-SDK.podspec").write_text(
        f"  s.version = '{pod_version}'\n  sha256 = '{digest}'\n"
        "  s.source = { :http => url, :sha256 => sha256 }\n")


def pack(root: Path, top: str, text) -> Path:
    archive = root / f"{top}.zip"
    with zipfile.ZipFile(archive, "w") as zf:
        zf.writestr(f"{top}/lib", b"lib")
        if text is not None:
            zf.writestr(f"{top}/PATCHES.txt", "# made up\n" + text)
    return archive


def library(root: Path, listed: bool = True) -> dict:
    """The three archives, each listing this tree's patches (macOS with patches/apple)."""
    script = root / "tools/webrtc/check-own-library.py"

    def listing(*extra):
        return subprocess.run([sys.executable, "-I", "-B", str(script), "manifest", *extra],
                              check=True, capture_output=True, text=True).stdout

    text = listing() if listed else None
    apple = listing("--apple") if listed else None
    archives = {
        "linux": pack(root, "linux-x64-release", text),
        "windows": pack(root, "win-x64-release", text),
        "macos": pack(root, "WebRTC.xcframework", apple),
    }
    name(root, VERSION, digest(archives["linux"]), digest(archives["windows"]))
    pod = (root / "app/macos/WebRTC-SDK.podspec").read_text().split("'")[1]
    podspec(root, pod, digest(archives["macos"]))
    return archives


def digest(archive: Path) -> str:
    return hashlib.sha256(archive.read_bytes()).hexdigest()


def name(root: Path, version: str, linux: str, windows: str):
    (root / "app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini").write_text(
        f"[libwebrtc]\nbinary_version = {version}\ndownload_url = https://invalid.example\n"
        f"sha256_linux-x64   = {linux}\nsha256_win-x64     = {windows}\n")


def repack(root: Path, archives: dict, system: str, text: str):
    """[system]'s archive listing [text] instead, still named by the ini or podspec."""
    top = {"linux": "linux-x64-release", "windows": "win-x64-release",
           "macos": "WebRTC.xcframework"}[system]
    archives[system] = pack(root, top, text)
    name(root, VERSION, digest(archives["linux"]), digest(archives["windows"]))
    pod = (root / "app/macos/WebRTC-SDK.podspec").read_text().split("'")[1]
    podspec(root, pod, digest(archives["macos"]))


def run(root: Path, archives: dict):
    script = root / "tools/webrtc/check-own-library.py"
    done = subprocess.run([sys.executable, "-I", "-B", str(script),
                           "--linux", str(archives["linux"]),
                           "--windows", str(archives["windows"]),
                           "--macos", str(archives["macos"])],
                          capture_output=True, text=True)
    return done.returncode, done.stdout + done.stderr


failures = 0


def expect(label, root, archives, code, words):
    global failures
    got, out = run(root, archives)
    if got != code or words not in out:
        failures += 1
        print(f"FAILED {label}: exit {got}, wanted {code} with {words!r}:\n{out}")


def case(label, change, code, words, listed=True, pod="158.8127.99"):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tree(root, pod)
        archives = library(root, listed)
        change(root, archives)
        expect(label, root, archives, code, words)


patches = Path("tools/webrtc/patches")
case("the same patches", lambda r, a: None, 0, "Linux: fogata-libwebrtc.m158.8127.99 holds "
     "this commit's 2 webrtc and wrapper patches")
case("the same patches, Windows", lambda r, a: None, 0, "Windows: fogata-libwebrtc.m158.8127.99 "
     "holds this commit's 2")
case("the same patches, macOS with apple", lambda r, a: None, 0, "macOS: "
     "fogata-libwebrtc.m158.8127.99 holds this commit's 3 webrtc, wrapper and apple patches")
case("an apple patch changed: macOS only",
     lambda r, a: (r / patches / "apple/0001-three.patch").write_text(PATCH.format("3", "e")),
     1, "macOS: changed since fogata-libwebrtc.m158.8127.99 was built: apple/0001-three.patch")
case("a patch added", lambda r, a: (r / patches / "webrtc/0002-new.patch").write_text(
    PATCH.format("new", "f")), 1, "Linux: not in fogata-libwebrtc.m158.8127.99: "
    "webrtc/0002-new.patch")
case("a patch removed", lambda r, a: (r / patches / "wrapper/0001-two.patch").unlink(),
     1, "in fogata-libwebrtc.m158.8127.99 but not in this branch: wrapper/0001-two.patch")
case("a patch changed", lambda r, a: (r / patches / "webrtc/0001-one.patch").write_text(
    PATCH.format("one", "z")), 1, "changed since fogata-libwebrtc.m158.8127.99")
case("a header reworded", lambda r, a: (r / patches / "webrtc/0001-one.patch").write_text(
    PATCH.format("one, said better", "b")), 0, "macOS: fogata-libwebrtc.m158.8127.99 holds")
OTHER = "0" * 64 + "  webrtc/0001-one.patch\n"
case("Windows built from other patches", lambda r, a: repack(r, a, "windows", OTHER), 1,
     "Windows: changed since fogata-libwebrtc.m158.8127.99 was built: webrtc/0001-one.patch")
case("macOS built from other patches", lambda r, a: repack(r, a, "macos", OTHER), 1,
     "macOS: changed since fogata-libwebrtc.m158.8127.99 was built: webrtc/0001-one.patch")
def named_otherwise(system):
    """The SHA-256 the app names for [system] is another; the error's whole line."""
    def change(r, a):
        if system == "linux":
            name(r, VERSION, "0" * 64, digest(a["windows"]))
        elif system == "windows":
            name(r, VERSION, digest(a["linux"]), "0" * 64)
        else:
            podspec(r, "158.8127.99", "0" * 64)
        label = {"linux": "Linux", "windows": "Windows", "macos": "macOS"}[system]
        WORDS[0] = (f"{label}: {a[system]} has SHA-256 {digest(a[system])}, not the "
                    f"{'0' * 64} the app names\n")
    return change


WORDS = [""]
for system in ("linux", "windows", "macos"):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        tree(root)
        archives = library(root)
        named_otherwise(system)(root, archives)
        expect(f"another {system} archive than the app names", root, archives, 1, WORDS[0])


def cached(root: Path, archives: dict):
    """Run with --cache on nothing given: every archive comes from the folder kept."""
    script = root / "tools/webrtc/check-own-library.py"
    cache = root / "kept"
    cache.mkdir()
    for a in archives.values():
        shutil.copy(a, cache / f"{digest(a)}.zip")
    done = subprocess.run([sys.executable, "-I", "-B", str(script), "--cache", str(cache)],
                          capture_output=True, text=True)
    return done.returncode, done.stdout + done.stderr, cache


with tempfile.TemporaryDirectory() as tmp:
    root = Path(tmp)
    tree(root)
    archives = library(root)
    got, out, cache = cached(root, archives)
    if got != 0 or out.count("holds this commit's") != 3:
        failures += 1
        print(f"FAILED archives kept under their SHA-256 are read: exit {got}:\n{out}")
    # A kept file that is not what its name says fails as a download would.
    (cache / f"{digest(archives['windows'])}.zip").write_bytes(b"not it")
    script = root / "tools/webrtc/check-own-library.py"
    done = subprocess.run([sys.executable, "-I", "-B", str(script), "--cache", str(cache)],
                          capture_output=True, text=True)
    if done.returncode != 1 or "Windows: " + str(cache) not in done.stdout:
        failures += 1
        print(f"FAILED a damaged kept archive is refused: exit {done.returncode}:\n{done.stdout}")
case("the podspec on another version", lambda r, a: None, 1, "podspec takes 158.8127.98",
     pod="158.8127.98")
case("no list and not in the table", lambda r, a: None, 1, "has no PATCHES.txt", listed=False)

if failures:
    sys.exit(1)
print("test-check-own-library: all passed")
