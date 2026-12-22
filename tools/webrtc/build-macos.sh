#!/usr/bin/env bash
# Builds WebRTC.framework for macOS (arm64 and x86_64 in one) on a Mac, from a work folder
# made by `fetch.sh <work> mac`, with patches/webrtc and patches/apple, and packs
# WebRTC.xcframework (with WebRTC's licence, NOTICE.md and PATCHES.txt) into
# <work>/dist/<version>/WebRTC.xcframework.zip, printing its SHA-256. See MACOS.md.
#
#     tools/webrtc/build-macos.sh <work> [--no-prepare]
#
# JOBS (default 8) is how many compilers run at once.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
. "$here/pins.sh"
. "$here/layout.sh"

[[ $(uname -s) == Darwin ]] || { echo "build-macos.sh runs on a Mac" >&2; exit 1; }
work=${1:?usage: build-macos.sh <work> [--no-prepare]}
work=$(cd "$work" && pwd)
[[ ${2:-} == --no-prepare ]] || "$here/prepare.sh" "$work" "$here/patches/apple"

export DEPOT_TOOLS_UPDATE=0 DEPOT_TOOLS_METRICS=0 PATH="$work/depot_tools:$PATH"
src=$work/webrtc/src
for cpu in arm64 x64; do
    out=$work/out/mac-$cpu
    mkdir -p "$out"
    same_layout "$out"
    { cat "$here/args/common.gn" "$here/args/mac.gn"; echo "target_cpu = \"$cpu\""; } \
        > "$out/args.gn"
    (cd "$src" && gn gen "$out")
    # The bundle is put together by copying into it: files an earlier build of this folder
    # put there and this one no longer makes (the headers of codecs since left out) would
    # stay and go into the archive. ninja removes what it made before and no longer makes.
    (cd "$src" && ninja -C "$out" -t cleandead)
    (cd "$src" && nice -n 10 ninja -C "$out" -j "${JOBS:-8}" mac_framework_bundle)
done

# The audio device module's own thread (patches/apple 0014): its tests, built for this Mac
# in a folder of their own (the framework's builds leave tests out) and run here.
case $(uname -m) in arm64) host_cpu=arm64 ;; *) host_cpu=x64 ;; esac
test_out=$work/out/mac-tests
mkdir -p "$test_out"
same_layout "$test_out"
{ cat "$here/args/common.gn"; grep -v '^rtc_include_tests' "$here/args/mac.gn"
  echo "target_cpu = \"$host_cpu\""; } > "$test_out/args.gn"
(cd "$src" && gn gen "$test_out")
(cd "$src" && nice -n 10 ninja -C "$test_out" -j "${JOBS:-8}" fogata_audio_device_thread_unittests \
    media:media_engine_unittest_bin media:webrtc_voice_engine_unittest_bin)
"$test_out/fogata_audio_device_thread_unittests"
# And those patches/apple 0001 adds of what is processed by the platform and what by WebRTC.
run_added() {
    local found
    found=$(find "$test_out" -type f -name "$1" -perm -u+x | head -n 1)
    [[ -n $found ]] || { echo "build-macos.sh: no $1 in $test_out" >&2; exit 1; }
    "$found" --gtest_filter="$2" | tee "$test_out/$1.out"
    # A filter that matches nothing passes.
    ! grep -q '^\[  PASSED  \] 0 tests' "$test_out/$1.out"
}
run_added media_media_engine_unittest_bin '*'
# All of the voice engine's but five, of WebRTC's own rule for telling the audio processing
# of a mute, which patches/apple 0001 replaces with webrtc-sdk's (patches/apple 0018).
# And but the two that turn adaptive packet lengths on: WebRTC makes their configuration
# only when built with protobuf, which args/common.gn leaves out.
fake='*/WebRtcVoiceEngineTestFake'
run_added media_webrtc_voice_engine_unittest_bin "-$fake.SendStateMuteUnmuteAcrossMultipleChannels/*:\
$fake.RemoveUnmutedStreamWhileOtherChannelMutedUpdatesApm/*:\
$fake.UnconfiguredSendStreamDoesNotPreventMuteOrTriggerSpuriousApmUpdate/*:\
$fake.DestroyingChannelWithUnmutedAndMutedStreamsDoesNotTriggerSpuriousMute/*:\
$fake.DestroyUnmutedChannelWhileOtherChannelUnmuted/*:\
$fake.SetRtpParametersAdaptivePtime/*:\
*/WebRtcVoiceEngineTestWithAdaptivePtime.AdaptivePtimeFieldTrial/*"

joined=$work/out/mac-universal
rm -rf "${joined:?}"
mkdir -p "$joined"
cp -R "$work/out/mac-arm64/WebRTC.framework" "$joined/WebRTC.framework"
# The library itself, not the link to it a versioned framework has at its top.
binary=WebRTC
[[ -L $joined/WebRTC.framework/WebRTC ]] && binary=$(readlink "$joined/WebRTC.framework/WebRTC")
lipo -create -output "$joined/WebRTC.framework/$binary" \
    "$work/out/mac-arm64/WebRTC.framework/$binary" \
    "$work/out/mac-x64/WebRTC.framework/$binary"
lipo -info "$joined/WebRTC.framework/$binary"
# Opus and VP8 are the only codecs (patches/apple/0004), and there is no frame cryptor.
"$here/macos-codecs.sh" "$joined/WebRTC.framework/$binary"
xcodebuild -create-xcframework -framework "$joined/WebRTC.framework" \
    -output "$joined/WebRTC.xcframework"

# WebRTC's licence and the licences of every library built into the framework.
cp "$src/LICENSE" "$joined/WebRTC.xcframework/LICENSE"
notice=$(mktemp -d)
python3 -B "$src/tools_webrtc/libs/generate_licenses.py" --target //sdk:mac_framework_bundle \
    "$notice" "$work/out/mac-arm64"
python3 -I -c 'import html, sys; print(html.unescape(open(sys.argv[1]).read()), end="")' \
    "$notice/LICENSE.md" > "$joined/WebRTC.xcframework/NOTICE.md"
rm -rf "${notice:?}"
# The pins.sh and patches it was built with, which CI compares with a branch's
# (check-own-library.py).
{ printf '# The patches %s was built with (tools/webrtc/patches in Fogata): the\n' "$LIBWEBRTC_VERSION"
  printf '# SHA-256 of each from its first `diff --git` line, then its set and file.\n'
  python3 -I -B "$here/check-own-library.py" pins
  python3 -I -B "$here/check-own-library.py" manifest --apple; } > "$joined/WebRTC.xcframework/PATCHES.txt"

dist=$work/dist/$LIBWEBRTC_VERSION
mkdir -p "$dist"
rm -f "$dist/WebRTC.xcframework.zip"
# -y keeps the framework's links as links.
(cd "$joined" && find WebRTC.xcframework -exec touch -h -t 202601010000 {} + &&
    zip -q -X -r -y "$dist/WebRTC.xcframework.zip" WebRTC.xcframework)
(cd "$dist" && shasum -a 256 WebRTC.xcframework.zip | tee WebRTC.xcframework.zip.sha256)
store=${FOGATA_LIBWEBRTC_DIR:-$HOME/fogata-libwebrtc}/$LIBWEBRTC_VERSION
mkdir -p "$store"
cp "$dist"/WebRTC.xcframework.zip* "$store/"
echo "copied into $store, where the app's pod install takes it from"
