#!/usr/bin/env python3
"""tools/webrtc/pins.sh against Chrome's Stable channel: is Fogata's WebRTC behind?

    python3 -I tools/webrtc/check_stable.py

Asks chromiumdash (Chrome's release dashboard) for the newest releases on the Stable channel
for desktop, with the WebRTC commit each ships and when it came out, and which WebRTC
branch-head each milestone has, then compares them with the milestone, branch and commit
pins.sh pins. Security fixes of WebRTC land on the branch-head of the milestone Chrome
ships (docs/native-components.md), and Fogata takes them within a stated time of Chrome:

- the same milestone, the same commit: up to date;
- the same milestone, and a Chrome release later than every one that ships pins.sh's commit
  ships another: newer merges on the branch-head (fixes, as a rule): a warning for
  MOVE_FIX_DAYS after Chrome's Stable first shipped one, then a failure;
- the same milestone, and no release read ships pins.sh's commit: the branch-head's log
  (WebRTC's gitiles) tells which is newer, as chromiumdash gives no order of WebRTC commits:
  Chrome's merges after pins.sh's commit (one Chrome skipped, then newer ones) are newer
  merges to take, as above; none (pins.sh ahead of Chrome, a merge Chrome has not shipped
  yet) is up to date; a commit that is not on the branch-head is a failure; and when the log
  cannot be read, a warning;
- one milestone behind: a warning for MOVE_MILESTONE_DAYS after Chrome's Stable first
  shipped the new one (Chrome moves every four weeks; the move is planned), then a failure;
- two or more behind: a failure: that branch-head no longer takes fixes.

The milestone shipped is the newest among the releases read, and each clock starts at the
oldest release read that it counts, wherever it is: a respin of the older milestone after the
first release of the new one (Stable going back and forth between them), or a release without
a WebRTC commit, neither stops nor restarts a clock.

What cannot be told (no release names its WebRTC commit, or chromiumdash does not say when
one that counts came out) is a warning here, and release.py makes no release on it.

A failure is exit status 1. The weekly workflow runs it, and so does tools/beta/release.py
before it makes a release (docs/releasing-beta.md, "Checks before a release"). Prints
GitHub's ::warning:: and ::error:: lines, which the workflow shows.
"""

import json
import pathlib
import re
import sys
import time
import urllib.request

sys.dont_write_bytecode = True  # no __pycache__ in the repository
PINS = pathlib.Path(__file__).resolve().parent / "pins.sh"
DASH = "https://chromiumdash.appspot.com"
PLATFORMS = ("Linux", "Windows", "Mac")
# Days Fogata takes, after Chrome's Stable channel, to take newer merges of its branch-head,
# and to move to a new milestone.
MOVE_FIX_DAYS = 7
MOVE_MILESTONE_DAYS = 21
# Releases of each platform read: enough to reach back past both.
RELEASES = 40
DAY_MS = 24 * 60 * 60 * 1000
GITILES = "https://webrtc.googlesource.com/src/+log/refs/branch-heads"
# Commits of the branch-head's log read: a milestone's branch takes some dozens of merges.
LOG_COMMITS = 500


def pinned(text):
    """The milestone, branch-head number and commit pins.sh names."""
    version = re.search(r"^LIBWEBRTC_VERSION=fogata-libwebrtc\.m(\d+)\.(\d+)\.", text, re.M)
    branch = re.search(r"^WEBRTC_BRANCH=refs/branch-heads/(\d+)$", text, re.M)
    commit = re.search(r"^WEBRTC_COMMIT=([0-9a-f]{40})$", text, re.M)
    if not (version and branch and commit):
        raise SystemExit("check_stable.py: cannot read LIBWEBRTC_VERSION, WEBRTC_BRANCH and "
                         "WEBRTC_COMMIT in pins.sh")
    if version.group(2) != branch.group(1):
        raise SystemExit("check_stable.py: LIBWEBRTC_VERSION and WEBRTC_BRANCH name different "
                         "branch-heads")
    return int(version.group(1)), branch.group(1), commit.group(1)


def since(releases, newer):
    """When the oldest of `releases` for which `newer` holds came out, in ms, among all of
    them (one for which it does not hold between them changes nothing), and whether
    chromiumdash gave the time of every one: (None, False) when it gave none. Past the
    releases read, it is at least that old."""
    counted = [r.get("time") for r in releases if newer(r)]
    times = [t for t in counted if t is not None]
    return (min(times) if times else None), len(times) == len(counted)


def version_key(release):
    """Chrome's version as numbers, which orders the releases of one milestone."""
    return tuple(int(n) for n in re.findall(r"\d+", str(release.get("version", ""))))


def verdict(pins, releases, branches, now_ms, branch_log=None):
    """(level, text) for `pins` (milestone, branch, commit) against `releases`, the newest
    Stable releases of one platform as chromiumdash gives them (newest first), and
    `branches`, {milestone: WebRTC branch}, at `now_ms`. `branch_log()` gives the commits of
    pins.sh's branch-head, newest first, or None when they cannot be read; asked only when
    no release ships pins.sh's commit. Level is "ok", "warning", "unknown" (nothing could be
    compared, or not since when pins.sh is behind: a warning here, but a release is not made
    on it) or "error"."""
    milestone, branch, commit = pins
    # The newest milestone read, and its newest release: Stable can go back to the older
    # milestone for a while after the new one first shipped.
    shipped = max(r["milestone"] for r in releases)
    stable = max((r for r in releases if r["milestone"] == shipped), key=version_key)
    where = f"Chrome {stable['version']} ({stable['platform']} Stable)"
    if branches.get(milestone) not in (None, branch):
        return "error", (f"pins.sh says M{milestone} is branch-head {branch}, chromiumdash "
                         f"says {branches[milestone]}")

    def late(newer, days, text):
        first, all_dated = since(releases, newer)
        # The time already past may be over the limit: not known to be within it, so no
        # release is made on it (audit 22-Dec, RT203).
        undated = f"{text} (since when, chromiumdash does not say)"
        if first is None:
            return "unknown", undated
        age = (now_ms - first) // DAY_MS
        if age > days:
            return "error", f"{text}, for {age} days: past the {days} days to take it"
        if not all_dated:
            return "unknown", undated
        return "warning", f"{text}, for {age} days: to take within {days} days of Chrome"

    def webrtc(release):
        return release.get("hashes", {}).get("webrtc")

    if milestone >= shipped:
        same = [r for r in releases if r["milestone"] == milestone and webrtc(r)]
        if milestone == shipped and same:
            ours = [version_key(r) for r in same if webrtc(r) == commit]
            if not ours:
                log = branch_log() if branch_log else None
                if log is None:
                    return "unknown", (
                        f"no {stable['platform']} Stable release of M{milestone} read ships "
                        f"pins.sh's WebRTC {commit[:12]} ({where} ships "
                        f"{(webrtc(stable) or '?')[:12]}), and branch-head {branch}'s log cannot be "
                        "read: a merge Chrome has not shipped yet, or one it skipped")
                if commit not in log:
                    return "error", (f"pins.sh's WebRTC {commit[:12]} is not on branch-head "
                                     f"{branch} (among its {len(log)} newest commits)")
                after = set(log[:log.index(commit)])
                newer = [r for r in same if webrtc(r) in after]
            else:
                last = max(ours)
                newer = [r for r in same if webrtc(r) != commit and version_key(r) > last]
            if newer:
                latest = max(newer, key=version_key)
                return late(lambda r: r in newer, MOVE_FIX_DAYS,
                            f"Chrome {latest['version']} ({latest['platform']} Stable) ships "
                            f"WebRTC {webrtc(latest)[:12]} of branch-head {branch}; pins.sh "
                            f"has {commit[:12]}: newer merges to take")
        if milestone == shipped and not same:
            # Nothing to compare with: chromiumdash names no WebRTC commit of the milestone
            # (audit 21-Dec, RT105).
            return "unknown", (f"no {stable['platform']} Stable release of M{milestone} read "
                               "names its WebRTC commit: pins.sh's could not be compared")
        return "ok", f"M{milestone} (branch-head {branch}) is what {where} ships, or newer"
    behind = shipped - milestone
    text = (f"pins.sh has M{milestone} (branch-head {branch}); {where} is M{shipped} "
            f"(branch-head {branches.get(shipped, '?')}): {behind} milestone(s) behind")
    if behind > 1:
        return "error", text
    return late(lambda r: r["milestone"] > milestone, MOVE_MILESTONE_DAYS, text)


def check(fetch_json=None, now_ms=None, fetch_log=None):
    """[(platform, level, text)] for pins.sh now; `fetch_json` reads chromiumdash,
    `fetch_log` a URL's text (the branch-head's log)."""
    fetch_json = fetch_json or fetch
    now_ms = int(time.time() * 1000) if now_ms is None else now_ms
    pins = pinned(PINS.read_text())
    branches = {m["milestone"]: m.get("webrtc_branch")
                for m in fetch_json("fetch_milestones?only_branched=true")}
    read = []

    def branch_log():
        if not read:
            read.append(branch_commits(pins[1], fetch_log or fetch_text))
        return read[0]

    out = []
    for platform in PLATFORMS:
        releases = fetch_json(f"fetch_releases?channel=Stable&platform={platform}"
                              f"&num={RELEASES}")
        if not releases:
            out.append((platform, "error", f"chromiumdash lists no {platform} Stable release"))
            continue
        out.append((platform, *verdict(pins, releases, branches, now_ms, branch_log)))
    return out


def branch_commits(branch, fetch_text):
    """The commits of WebRTC's branch-head `branch`, newest first, from gitiles' log (JSON
    after a line that keeps it from running as script); None when it cannot be read."""
    try:
        text = fetch_text(f"{GITILES}/{branch}?format=JSON&n={LOG_COMMITS}")
        log = json.loads(text.split("\n", 1)[1] if text.startswith(")]}'") else text)
        commits = [c["commit"] for c in log["log"]]
    except Exception as e:  # noqa: BLE001 - any failure to read is "cannot tell"
        print(f"cannot read branch-head {branch}'s log: {e}", file=sys.stderr)
        return None
    return commits if all(re.fullmatch(r"[0-9a-f]{40}", c) for c in commits) else None


def fetch_text(url):
    request = urllib.request.Request(url, headers={"User-Agent": "fogata-webrtc-check"})
    with urllib.request.urlopen(request, timeout=60) as answer:
        return answer.read().decode()


def fetch(path):
    request = urllib.request.Request(f"{DASH}/{path}",
                                     headers={"User-Agent": "fogata-webrtc-check"})
    with urllib.request.urlopen(request, timeout=60) as answer:
        return json.load(answer)


def main():
    worst = "ok"
    for _, level, text in check():
        shown = "warning" if level == "unknown" else level
        print(text if level == "ok" else f"::{shown}::{text}")
        if level == "error" or (shown == "warning" and worst == "ok"):
            worst = level
    sys.exit(1 if worst == "error" else 0)


if __name__ == "__main__":
    main()
