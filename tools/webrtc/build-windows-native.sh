#!/usr/bin/env bash
# Builds libwebrtc for Windows x64 on Windows itself (in Git's bash), with the Visual Studio
# and Windows SDK installed there (DEPOT_TOOLS_WIN_TOOLCHAIN=0), in a work folder made by
# fetch.sh with the Windows dependencies, and packs the archive the plugin unpacks into
# <work>/dist (with its SHA-256). The GitHub workflow libwebrtc.yml runs it on GitHub's
# Windows runner; build-windows.sh is the cross-compiled build on Linux (WINDOWS.md).
#
#     tools/webrtc/build-windows-native.sh <work> [--no-prepare]
#
# JOBS (default 8) is how many compilers run at once; KEEP_GOING=1 lets ninja go on past
# failed steps, to see every error of a build at once.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
. "$here/pins.sh"
. "$here/layout.sh"

work=${1:?usage: build-windows-native.sh <work> [--no-prepare]}
work=$(cd "$work" && pwd)
export DEPOT_TOOLS_WIN_TOOLCHAIN=0
"$here/fetch.sh" "$work" win
[[ ${2:-} == --no-prepare ]] || "$here/prepare.sh" "$work"

export DEPOT_TOOLS_UPDATE=0 DEPOT_TOOLS_METRICS=0 PATH="$work/depot_tools:$PATH"
src=$work/webrtc/src
out=$work/out/win-x64
mkdir -p "$out"
same_layout "$out"
cat "$here/args/common.gn" "$here/args/win-x64.gn" > "$out/args.gn"
(cd "$src" && gn gen "$out")
keep=()
[[ ${KEEP_GOING:-0} == 1 ]] && keep=(-k 0)
(cd "$src" && ninja -C "$out" -j "${JOBS:-8}" "${keep[@]}" libwebrtc libwebrtc_cpp_api_unittests)
(cd "$out" && ./libwebrtc_cpp_api_unittests.exe \
    --gtest_filter='Vp8SizeGate.*:CustomAudioTransport.*:VoiceEngineMuted.*:EchoRestart.*:EchoRoom.*:EchoCall*:PortableVector.*:SharedEncoder*:SharedEncodeSlots.*:DesktopMediaLists.*:ClosedConnection.*:AudioDeviceThread.*:CaptureConversion.*:StatsCallback.*')
python3 -I "$here/package.py" --os win --arch x64 --src "$src" --out "$out" \
    --into "$work/dist"
