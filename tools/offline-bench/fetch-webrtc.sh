#!/bin/bash
# Fetches only what the offline bench builds from, for a computer without a WebRTC work
# folder (GitHub's): WebRTC's src at one commit (shallow) and, from chromium/src/third_party
# at the commit WebRTC's DEPS names, abseil-cpp, pffft and rnnoise (shallow, those folders
# only). build.py then reads them with git archive (--webrtc-git DIR/webrtc).
#     fetch-webrtc.sh DIR COMMIT...
set -euo pipefail
dir=$1; shift
mkdir -p "$dir"
w="$dir/webrtc"
[ -d "$w/.git" ] || { git init -q "$w"; git -C "$w" remote add origin https://webrtc.googlesource.com/src; }
for c in "$@"; do
  if ! git -C "$w" cat-file -e "$c^{commit}" 2>/dev/null; then
    git -C "$w" fetch -q --depth 1 origin "$c"
    git -C "$w" update-ref "refs/pins/$c" "$c"
  fi
  tpc=$(git -C "$w" show "$c:DEPS" | sed -n "s|.*'https://chromium.googlesource.com/chromium/src/third_party@\([0-9a-f]\{40\}\)'.*|\1|p" | head -1)
  [ -n "$tpc" ] || { echo "no src/third_party in DEPS of $c"; exit 1; }
  t="$w/third_party"
  [ -d "$t/.git" ] || { git init -q "$t"; git -C "$t" remote add origin https://chromium.googlesource.com/chromium/src/third_party; }
  if ! git -C "$t" rev-parse -q --verify "refs/pins/$tpc" >/dev/null; then
    git -C "$t" fetch -q --depth 1 --filter=blob:none origin "$tpc"
    git -C "$t" update-ref "refs/pins/$tpc" "$tpc"
    git -C "$t" sparse-checkout set --no-cone abseil-cpp pffft rnnoise >/dev/null
    git -C "$t" checkout -q "$tpc"   # brings the blobs of those folders in one go
  fi
  # any blob of those folders still missing, in one fetch (git archive would fetch them one by one)
  missing=$(git -C "$t" rev-list --objects --missing=print "$tpc" -- abseil-cpp pffft rnnoise | sed -n 's/^?//p')
  if [ -n "$missing" ]; then
    echo "$missing" | git -C "$t" fetch -q --no-tags --no-write-fetch-head --stdin origin
  fi
  echo "WebRTC $c, third_party $tpc"
done
