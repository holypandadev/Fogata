#!/usr/bin/env python3
"""Checks that CocoaPods installed for a macOS build what app/macos/Podfile.lock names.

CocoaPods writes the lock again as it installs. The checksums of the pods that are folders of
the checkout or of pub's cache (`:path:` under EXTERNAL SOURCES) come out otherwise on each
computer, so those may differ: what those pods hold is pinned elsewhere (the checkout itself,
the SHA-256 of app/pubspec.lock, the Flutter SDK; see crates/fogata-update/build.rs). Every
other line must be as committed: which pods, their versions and where they come from, the
checksum of any that is not a folder (WebRTC-SDK), the Podfile's, and CocoaPods' version.

    python3 -I -B tools/podfile_lock.py          # the file as it is now against HEAD's
"""

import difflib
import pathlib
import re
import subprocess
import sys

LOCK = "app/macos/Podfile.lock"


def sections(text):
    """The file's sections by title, each its lines."""
    found, title = {}, None
    for line in text.splitlines():
        if line and not line.startswith(" "):
            title = line.split(":", 1)[0]
            found.setdefault(title, []).append(line)
        elif title is not None:
            found[title].append(line)
    return found


def local_pods(text):
    """The pods that are folders: those with a `:path:` under EXTERNAL SOURCES."""
    pods, pod = set(), None
    for line in sections(text).get("EXTERNAL SOURCES", []):
        named = re.fullmatch(r'  "?([^\s:"]+)"?:', line)
        if named:
            pod = named.group(1)
        elif re.match(r"    :path: ", line) and pod is not None:
            pods.add(pod)
    return pods


def settled(text):
    """The file's lines, without the checksums that differ on each computer."""
    local, out, title = local_pods(text), [], None
    for line in text.splitlines():
        if line and not line.startswith(" "):
            title = line.split(":", 1)[0]
        checksum = re.fullmatch(r'(  "?([^\s:"]+)"?: )[0-9a-f]{40}', line)
        if title == "SPEC CHECKSUMS" and checksum and checksum.group(2) in local:
            line = checksum.group(1) + "(of a folder)"
        out.append(line)
    return out


def differences(committed, installed):
    """What `installed` changes of `committed` that no other computer explains."""
    return list(difflib.unified_diff(settled(committed), settled(installed), "committed",
                                     "installed", lineterm="", n=0))


def main():
    root = pathlib.Path(__file__).resolve().parent.parent
    committed = subprocess.run(["git", "-C", str(root), "show", f"HEAD:{LOCK}"], check=True,
                               capture_output=True, text=True).stdout
    found = differences(committed, (root / LOCK).read_text())
    if found:
        print(f"CocoaPods installed something else than {LOCK} names:", file=sys.stderr)
        print("\n".join(found), file=sys.stderr)
        return 1
    print(f"CocoaPods installed what {LOCK} names")
    return 0


if __name__ == "__main__":
    sys.exit(main())
