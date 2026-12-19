#!/usr/bin/env python3
"""Checks that the libwebrtc this commit builds the app with holds this commit's own WebRTC
and wrapper patches, on every system it is taken for.

Every archive tools/webrtc packs carries PATCHES.txt, the list of the patches it was built
with: one line per patch, `<sha256>  <set>/<file>`, the SHA-256 taken over the patch from
its first `diff --git` line on (a patch's header, its explanation, can be reworded without
a new library). This script reads the list of each of the three archives the app takes:
Linux and Windows, which app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini
names (`sha256_linux-x64`, `sha256_win-x64`), and macOS's WebRTC.xcframework.zip, which
app/macos/WebRTC-SDK.podspec names (its `sha256`). Each is downloaded from the ini's
`download_url` (or the file --linux, --windows or --macos gives) and checked against its
SHA-256; the script fails unless tools/webrtc/patches/webrtc and patches/wrapper hold
exactly the patches each list names, and, for macOS, patches/apple too. A branch that adds
or changes a patch must first have a library built and published with it (README.md,
"Building on Linux"), or its CI would test the app on a library without it.

The list also records the pins.sh the library was built from (from 8154.5 on), as lines
`# pins.sh: <NAME>=<value>` that the patch list's reader skips: the version, WebRTC's
branch and commit, and the wrapper and webrtc-sdk commits. The script fails unless the ini's
`binary_version` is pins.sh's LIBWEBRTC_VERSION, and unless every archive that records the
pins records this tree's. Libraries published before the record (8154.4 and older) are
checked by their name instead: the version pins.sh names, on pins.sh's branch-head
(`.m<milestone>.<branch-head>.<n>`); the output says so.

The list is written by the packing step from the checkout that packs (package.py,
build-macos.sh), which is the checkout whose patches prepare.sh applied unless a build was
run again with --no-prepare after the patches changed by hand: this check cannot see that
case, and a published library is always built without --no-prepare.

Libraries published before the list existed (8127.3 to 8127.5) are known by the table
below: the patches main or its branch had when each was taken (webrtc and wrapper; their
macOS patches/apple are not known and not checked).

    check-own-library.py [--linux <zip>] [--windows <zip>] [--macos <zip>] [--cache <dir>]
                                               the check (CI runs it first; --archive is
                                               --linux)

An archive with a given SHA-256 never changes, so --cache <dir> keeps each one downloaded as
<dir>/<sha256>.zip and reads it from there next time (a workflow keeps the folder with
actions/cache, keyed by the ini and the podspec): what is read is checked against the
SHA-256 the app names either way, so a kept file changes nothing the check can tell.
    check-own-library.py manifest [--apple]    the list of this tree's patches (package.py,
                                               build-macos.sh with --apple)
    check-own-library.py pins                  the pins.sh lines of the list (package.py,
                                               build-macos.sh); none for a version
                                               published before the record
"""

import argparse
import hashlib
import io
import re
import sys
import time
import urllib.request
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent.parent
INI = REPO / "app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini"
PODSPEC = REPO / "app/macos/WebRTC-SDK.podspec"
PINS = HERE / "pins.sh"
CHECKED = ("webrtc", "wrapper")
LIST_NAME = "PATCHES.txt"
# The pins.sh names a list records, and the first library that records them: those
# published before (8154.4 and older) have none, and are checked by their name instead.
RECORDED = ("LIBWEBRTC_VERSION", "WEBRTC_BRANCH", "WEBRTC_COMMIT", "WRAPPER_COMMIT",
            "SDK_COMMIT")
RECORDED_FROM = (159, 8154, 5)
PIN_PREFIX = "# pins.sh: "
VERSION_NAME = re.compile(r"fogata-libwebrtc\.m(\d+)\.(\d+)\.(\d+)")

# The patches of the libraries published without PATCHES.txt (webrtc and wrapper sets),
# as the list would have given them.
# 8127.3 and 8127.4 differ only in patches/apple; 8127.5 (lab/lib-8127-5) adds one WebRTC patch.
_MAIN_8127_4 = """\
a450429e4696aa39453177b7eb49066c07de2f0bd53a0eb837f202a23e8d62d5  webrtc/0001-libwebrtc-target.patch
ac3186323f39a883a5f19c92358ca038740bfe316869f70bf34a0861b91a84ce  webrtc/0002-custom-audio-transport.patch
0e267a53f0eed909f928786e3c496314ab8326c18b1f0054aec96c8111a884c4  webrtc/0003-audio-device-observer.patch
0b40f8f0b5fe1ddf3916ae23f4856b7abe2da755b1d9983c6bbb05da71019bad  webrtc/0004-windows-shared-mode-rates.patch
fbeb4a6da415c9e47efd98dd82d1c50f30a99da57aa4a2b49d87c4a038f72dc5  webrtc/0005-pipewire-cameras-coming-and-going.patch
ff2437342022b585bd66f71eaf8cef5a273a802e7d7297810533e3eb32f9f858  webrtc/0006-pulseaudio-connect-again-to-a-sound-server-that-went-away.patch
b594622ce3a20c74310247e64a6e420d612df5698b2acb705533c0c4ead6084e  webrtc/0007-keep-the-voice-engine-up-without-its-audio-device.patch
7bbcf573bd3d605d6556e13ef01e9d32973bcecd40192174d97dcdd1024f0fed  webrtc/0008-tell-the-audio-processing-its-output-is-unused-only-when-no-channel-sends.patch
51c16d05922aa01e50c52b7678fc32b52081e89cd5e2e0c0c1a34dd6854cb4c3  webrtc/0009-make-the-echo-controller-anew-when-recording-starts-for-a-call.patch
ba1ae5a57f6ccaaff8457f825aab7f3b814bd044f3aa82563c53189ca6e4ab6b  webrtc/0010-align-the-echo-canceller-anew-when-recording-starts.patch
d3ccde44b3eeb6976c147740ef24de660a15c683f302964799f532749fe196b8  webrtc/0011-make-the-echo-controller-anew-after-a-change-of-audio-devices.patch
280dd290107260c2de1cd163522d7aa128ed99a0ceb1945a79edd400949b0a3e  webrtc/0012-start-the-playout-and-recording-asked-for-while-no-sound-server-answered.patch
219edde45bb29a343df2d63045e0f1db35f7dc7b7d6f392b581ce48de6f308bb  webrtc/0013-keep-webrtc-s-own-echo-canceller-on-windows.patch
1f7990363e0bc2f34fbd90c5b2acffb3af5e28fee30fd741cf695aea699b8d4e  webrtc/0014-align-the-echo-controller-again-when-the-audio-device-restarts-recording.patch
c19a9846bdeb1a376551b143736c91acc9346721996d872d284db132ec953b8d  webrtc/0015-align-the-echo-controller-again-when-pulseaudio-starts-or-moves-a-stream-by-itself.patch
f44d49a106d657e3d88d74fe900ff3167296d636f3f00e9ecba1941871894a06  webrtc/0016-align-the-echo-controller-again-at-an-unmute-after-a-change-of-devices.patch
f2a11999d2232f4f1987c6d098b4917b0b6e7914b54acd364bc1f313593babb3  wrapper/0001-build-against-webrtc-m158-branch-head-8127.patch
b7c8cf5d08dd01a7735616ea821bb8250d0623c77be99369e9cefc8275da0ddd  wrapper/0002-build-in-vp8-and-opus-only-the-codecs-calls-use.patch
b2e75fc7ea829555f35a04b67fb31602ea377c7c3ba466a78a3de245bf38a77e  wrapper/0003-refuse-vp8-pictures-larger-than-8k-before-they-are.patch
36064954df1f0356703680e6b4e22233ef26d68a99add80b3c86a721872a65f7  wrapper/0004-keep-the-rust-parts-of-webrtc-out-of-the-linux-lib.patch
e9c24a76de5c1147492e0b5351ddb9338c7abed2374ec733412f944ae544b7af  wrapper/0005-build-the-wrapper-s-tests-only-with-webrtc-s-tests.patch
fc20212b07e988e5ebdbc5d7bfe9a7b4c4d7e5d70e2e168ae05141d71abb41fd  wrapper/0006-leave-out-the-frame-and-data-packet-cryptor.patch
2bad7d7a15410f7f419de8e21d52ef7d503ef1a4d79dc5c3d19d3ee706d99d12  wrapper/0007-start-list-and-capture-desktop-sources-only-with-a-capturer.patch
3b3e427282f0811cbd5db503588e22c4fa70452032081de51ab0cb85bd54f5a6  wrapper/0008-capture-desktop-frames-at-the-rate-asked.patch
b7e2a4d13873ce9911e0a33ea151ce5eda65ef0fe7d1e914c00d1e83a82ba4fc  wrapper/0009-cameras-through-the-camera-portal.patch
6bb2345896273bd1d2b859336fd6ce3da0ba23dd24a4e1898f9c6ae08c77ac35  wrapper/0010-list-and-tell-audio-devices-from-safe-threads.patch
db574826587f41ae3bffaa82120886daf85b75b7094f43e0afaf0ceb75e52bf1  wrapper/0011-process-the-microphone-in-the-channels-a-voice-is-sent-in.patch
907fe1359d4a065c31daa74a500d04e4c265f952fcd0792b79a763f070b45819  wrapper/0013-microphone-options-reach-the-audio-processing.patch
f88983b802d5f79ca27d433d7066a6f5adc3947b7fa2c5922001f081e6ab4ec0  wrapper/0014-test-the-muted-state-of-every-channel.patch
8896fa71263b23f889ff17d77dca76c43816bcf24164f1919f4a219452b22547  wrapper/0015-audio-processing-with-the-factory-s-field-trials.patch
d2a5499a08ee6cc2581b8197bbda74522982892d8740bb00bec11756249518b0  wrapper/0016-let-go-of-what-every-statistics-read-made.patch
0f64722bcce6a157079da4d3a3345bf672d0f2a996ad8b27e7397be6a4ab2667  wrapper/0017-encode-a-shared-screen-once-for-every-connection.patch
883a7bbeeeac63494e3839d7a43424b48b08beaa3feffb8981621d0317cc9d16  wrapper/0018-test-the-echo-controller-made-anew-when-recording-starts.patch
a6d466a4ccc224fc12bd8fa2cb96c0c700836b11287729bcb5f5c4dcc9f3b3c6  wrapper/0019-give-the-echo-canceller-room-for-an-echo-that-comes-earlier.patch
79dd6b7464a7f6349ef213b946f093d637867d530dbcf15f493e5ab4df5a1602  wrapper/0020-test-that-the-echo-controller-restarts-for-recording.patch
1d01704a4465eecf736ca04fd7c649f8ac6bfed7b7146828610d70a16b9db4c3  wrapper/0021-mark-changes-of-audio-devices-and-test-when-the-echo-controller-restarts.patch
29358215e46196261d80502126ec702bf0923c0ddf4076da91a033f35641d9da  wrapper/0022-drive-the-audio-device-on-the-network-thread-and-cameras-on-their-own.patch
5f6f8fcc6008bdd7beb2776e23eae5ac623e664ba2e07e77e83c684e247a3215  wrapper/0023-hold-a-connection-for-each-call-and-take-it-out-before-a-close.patch
3bbe14c69b834230e2a4d46ff2b8fe336ff9c11645cacbadf16fa024449aa022  wrapper/0024-test-the-microphone-recorded-with-windows-conversion.patch
d705a0ca20f7aa06369abef072a58f3c0a84ec375d3c51f9b43d63fa0d201dd7  wrapper/0025-test-the-echo-controller-after-the-device-restarts-recording.patch
7ec3488bfb6e6598dee3feb486c272ffb9837cf336924d64193f1f208cb1be02  wrapper/0026-mark-the-restarts-of-playout-and-recording-for-another-device.patch
3728d7f432a09dfdf28a0e142781b55de7d8e276a35aaf40249b88df5ca61a5f  wrapper/0027-test-the-restart-after-a-change-of-devices.patch
"""
KNOWN = {
    "fogata-libwebrtc.m158.8127.3": _MAIN_8127_4,
    "fogata-libwebrtc.m158.8127.4": _MAIN_8127_4,
    "fogata-libwebrtc.m158.8127.5": _MAIN_8127_4
    + "aeac28fea5c3fc93bd11d07a2ca5bc05fc4529e5e53ddd70e1a6ac99e852fcfd  webrtc/0017-hold-the-microphone-s-gain-through-the-pauses-between-words.patch\n",
}


def patch_digest(data: bytes) -> str:
    if data.startswith(b"diff --git "):
        start = 0
    else:
        start = data.find(b"\ndiff --git ") + 1  # 0 when there is none: the whole file
    return hashlib.sha256(data[start:]).hexdigest()


def manifest(root: Path, sets) -> str:
    lines = []
    for name in sets:
        for patch in sorted((root / name).glob("*.patch")):
            lines.append(f"{patch_digest(patch.read_bytes())}  {name}/{patch.name}")
    return "\n".join(lines) + "\n"


def parse(text: str, sets=CHECKED) -> dict:
    entries = {}
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        digest, name = line.split(None, 1)
        if name.split("/", 1)[0] in sets:
            entries[name] = digest
    return entries


def pins_values() -> dict:
    values = {}
    for line in PINS.read_text().splitlines():
        line = line.strip()
        if line and not line.startswith("#") and "=" in line:
            key, value = line.split("=", 1)
            values[key.strip()] = value.strip()
    return values


def version_numbers(version: str):
    """(milestone, branch-head, n) of fogata-libwebrtc.m<milestone>.<branch-head>.<n>."""
    match = VERSION_NAME.fullmatch(version)
    return tuple(int(n) for n in match.groups()) if match else None


def records_pins(version: str) -> bool:
    numbers = version_numbers(version)
    return numbers is None or numbers >= RECORDED_FROM


def pin_lines() -> str:
    """The pins.sh lines of the list package.py and build-macos.sh write; none for a
    version published before the record, so that it still builds to the same bytes."""
    values = pins_values()
    if not records_pins(values["LIBWEBRTC_VERSION"]):
        return ""
    return "".join(f"{PIN_PREFIX}{key}={values[key]}\n" for key in RECORDED)


def recorded_pins(text: str) -> dict:
    values = {}
    for line in text.splitlines():
        line = line.strip()
        if line.startswith(PIN_PREFIX) and "=" in line:
            key, value = line[len(PIN_PREFIX):].split("=", 1)
            values[key.strip()] = value.strip()
    return values


def check_pins(system, version, recorded: dict) -> list:
    """What is wrong with the pins.sh an archive records: an empty list when it records
    every one of this tree's."""
    pins = pins_values()
    wrong = []
    for key in RECORDED:
        if key not in recorded:
            wrong.append(f"{system}: {version} records no {key} in its {LIST_NAME}")
        elif recorded[key] != pins.get(key):
            wrong.append(f"{system}: {version} was built with {key}={recorded[key]}, "
                         f"pins.sh names {pins.get(key)}")
    return wrong


def ini_values() -> dict:
    values = {}
    for line in INI.read_text().splitlines():
        if "=" in line and not line.lstrip().startswith(("#", "[")):
            key, value = line.split("=", 1)
            values[key.strip()] = value.strip()
    return values


def fetch(url: str) -> bytes:
    for attempt in range(4):
        try:
            with urllib.request.urlopen(url, timeout=120) as answer:
                return answer.read()
        except OSError as error:
            if attempt == 3:
                raise SystemExit(f"could not download {url}: {error}")
            time.sleep(10 * (attempt + 1))


def podspec_values() -> dict:
    values = {}
    for line in PODSPEC.read_text().splitlines():
        line = line.strip()
        for key in ("s.version", "sha256"):
            if line.startswith(key) and line[len(key):].lstrip().startswith("="):
                values[key] = line.split("=", 1)[1].strip().strip("'\"")
    return values


def check_archive(system, version, source, data, named, member, sets) -> list:
    """What is wrong with one system's archive: an empty list when it holds this tree's
    patches of [sets]."""
    got = hashlib.sha256(data).hexdigest()
    if got != named:
        return [f"{system}: {source} has SHA-256 {got}, not the {named} the app names"]
    pinned = None
    with zipfile.ZipFile(io.BytesIO(data)) as zf:
        if member in zf.namelist():
            text = zf.read(member).decode()
            theirs = parse(text, sets)
            how = f"its {LIST_NAME}"
            pinned = recorded_pins(text)
        elif version in KNOWN:
            sets = CHECKED
            theirs = parse(KNOWN[version], sets)
            how = "the table of libraries published without a list"
        else:
            return [f"{system}: {version} has no {LIST_NAME} and is not in this script's "
                    "table: take a library built with the list (8127.6 or later)"]
    ours = parse(manifest(HERE / "patches", sets), sets)
    wrong = []
    for name in sorted(set(ours) | set(theirs)):
        if name not in theirs:
            wrong.append(f"{system}: not in {version}: {name}")
        elif name not in ours:
            wrong.append(f"{system}: in {version} but not in this branch: {name}")
        elif ours[name] != theirs[name]:
            wrong.append(f"{system}: changed since {version} was built: {name}")
    if pinned:
        pin_wrong = check_pins(system, version, pinned)
        if not pin_wrong:
            print(f"{system}: {version} was built from this commit's pins.sh "
                  f"(WebRTC {pinned['WEBRTC_COMMIT'][:12]} on {pinned['WEBRTC_BRANCH']}, "
                  f"wrapper {pinned['WRAPPER_COMMIT'][:12]}, sdk {pinned['SDK_COMMIT'][:12]})")
        wrong += pin_wrong
    elif records_pins(version):
        wrong.append(f"{system}: {version} records no pins.sh in its {LIST_NAME}: take a "
                     "library packed by this commit's package.py or build-macos.sh")
    else:
        print(f"{system}: {version} was published before its {LIST_NAME} recorded pins.sh: "
              "checked by its name only (version and branch-head), not its WebRTC commit")
    if not wrong:
        print(f"{system}: {version} holds this commit's {len(ours)} "
              f"{', '.join(sets[:-1])} and {sets[-1]} patches ({how})")
    return wrong


def check_name(version: str) -> list:
    """What is wrong with the library's name against pins.sh: an empty list when the ini
    names the version pins.sh builds, on pins.sh's branch-head."""
    pins = pins_values()
    wrong = []
    if version != pins.get("LIBWEBRTC_VERSION"):
        wrong.append(f"libwebrtc_version.ini takes {version}, tools/webrtc/pins.sh builds "
                     f"{pins.get('LIBWEBRTC_VERSION')}")
    branch = pins.get("WEBRTC_BRANCH", "").rsplit("/", 1)[-1]
    numbers = version_numbers(version)
    if numbers is None or str(numbers[1]) != branch:
        wrong.append(f"{version} is not a library of branch-head {branch}, the "
                     f"WEBRTC_BRANCH of tools/webrtc/pins.sh")
    if not wrong:
        print(f"{version} is the version tools/webrtc/pins.sh builds, on branch-head {branch}")
    return wrong


def check(given: dict, cache=None) -> int:
    values = ini_values()
    version = values["binary_version"]
    pod = podspec_values()
    failed = False

    for line in check_name(version):
        print(line)
        failed = True

    # macOS takes the same version from its podspec (158.8127.N for fogata-libwebrtc.m158.8127.N).
    pod_version = pod.get("s.version", "")
    if not version.endswith(f".m{pod_version.split('.', 1)[0]}.{pod_version.split('.', 1)[-1]}"):
        print(f"app/macos/WebRTC-SDK.podspec takes {pod_version}, the ini {version}")
        failed = True

    systems = (
        ("Linux", "libwebrtc-linux-x64-release.zip", values.get("sha256_linux-x64", ""),
         f"linux-x64-release/{LIST_NAME}", CHECKED),
        ("Windows", "libwebrtc-win-x64-release.zip", values.get("sha256_win-x64", ""),
         f"win-x64-release/{LIST_NAME}", CHECKED),
        ("macOS", "WebRTC.xcframework.zip", pod.get("sha256", ""),
         f"WebRTC.xcframework/{LIST_NAME}", CHECKED + ("apple",)),
    )
    for system, asset, named, member, sets in systems:
        kept = cache / f"{named}.zip" if cache and len(named) == 64 else None
        if given.get(system):
            source = given[system]
            data = Path(source).read_bytes()
        elif kept and kept.is_file():
            # Kept by an earlier run under the SHA-256 the app names; checked again below.
            source = str(kept)
            data = kept.read_bytes()
        else:
            source = f"{values['download_url']}/{version}/{asset}"
            data = fetch(source)
            if kept and hashlib.sha256(data).hexdigest() == named:
                cache.mkdir(parents=True, exist_ok=True)
                kept.write_bytes(data)
        for line in check_archive(system, version, source, data, named, member, sets):
            print(line)
            failed = True

    if failed:
        print(f"The library this commit builds with ({version}) is not built from this "
              "commit's tools/webrtc/pins.sh and patches on every system: build and publish "
              "one that is "
              "(tools/webrtc/README.md) and name it in libwebrtc_version.ini and the macOS "
              "podspec.")
        return 1
    return 0


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("what", nargs="?", default="check",
                        choices=["check", "manifest", "pins"])
    parser.add_argument("--linux", "--archive", dest="linux")
    parser.add_argument("--windows")
    parser.add_argument("--macos")
    parser.add_argument("--cache", type=Path)
    parser.add_argument("--apple", action="store_true")
    args = parser.parse_args()
    if args.what == "manifest":
        sets = CHECKED + (("apple",) if args.apple else ())
        sys.stdout.write(manifest(HERE / "patches", sets))
        return 0
    if args.what == "pins":
        sys.stdout.write(pin_lines())
        return 0
    return check({"Linux": args.linux, "Windows": args.windows, "macOS": args.macos}, args.cache)


if __name__ == "__main__":
    sys.exit(main())
