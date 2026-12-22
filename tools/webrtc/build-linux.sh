#!/usr/bin/env bash
# Builds libwebrtc for Linux x64 in a work folder made by fetch.sh, tests the parts Fogata
# added, and packs the archive the plugin unpacks into <work>/dist (with its SHA-256).
#
#     tools/webrtc/build-linux.sh <work> [--no-prepare]
#
# JOBS (default 8) is how many compilers run at once. --no-prepare keeps the tree as it is
# (to build again after changing it by hand); otherwise prepare.sh resets it first.
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
. "$here/pins.sh"
. "$here/layout.sh"

work=${1:?usage: build-linux.sh <work> [--no-prepare]}
work=$(cd "$work" && pwd)
[[ ${2:-} == --no-prepare ]] || "$here/prepare.sh" "$work"

export DEPOT_TOOLS_UPDATE=0 DEPOT_TOOLS_METRICS=0 PATH="$work/depot_tools:$PATH"
src=$work/webrtc/src
out=$work/out/linux-x64
mkdir -p "$out"
same_layout "$out"
cat "$here/args/common.gn" "$here/args/linux-x64.gn" > "$out/args.gn"
(cd "$src" && gn gen "$out")
# WebRTC's own tests that the patches add to or change (patches/webrtc 0009 to 0035): of the
# audio state and the audio streams, the echo canceller and the gain control.
aec3=modules/audio_processing/aec3
webrtc_tests=(audio:audio_state_unittest audio:audio_receive_stream_unittest
    audio:channel_send_unittest pc:audio_rtp_receiver_unittest
    $aec3:block_processor_unittest $aec3:comfort_noise_generator_unittest
    $aec3:echo_canceller3_unittest $aec3:echo_remover_unittest $aec3:subtractor_unittest
    modules/audio_processing/agc:agc_manager_direct_unittest)
(cd "$src" && nice -n 10 ninja -C "$out" -j "${JOBS:-8}" libwebrtc libwebrtc_cpp_api_unittests \
    "${webrtc_tests[@]/%/_bin}")
# Those of the whole audio processing are built only with protobuf, which the library leaves
# out: in a folder of their own.
apm_out=$work/out/linux-x64-tests
mkdir -p "$apm_out"
same_layout "$apm_out"
{ grep -v '^rtc_enable_protobuf' "$here/args/common.gn"; cat "$here/args/linux-x64.gn"
  echo "rtc_enable_protobuf = true"; } > "$apm_out/args.gn"
(cd "$src" && gn gen "$apm_out")
(cd "$src" && nice -n 10 ninja -C "$apm_out" -j "${JOBS:-8}" \
    modules/audio_processing:audio_processing_impl_unittest_bin)
LD_LIBRARY_PATH="$out" "$out/libwebrtc_cpp_api_unittests" \
    --gtest_filter='Vp8SizeGate.*:CustomAudioTransport.*:VoiceEngineMuted.*:EchoRestart.*:EchoRoom.*:EchoCall*:PortableVector.*:SharedEncoder*:SharedEncodeSlots.*:DesktopMediaLists.*:ClosedConnection.*:AudioDeviceThread.*:StatsCallback.*'
# Runs one of WebRTC's own tests, <folder>:<name>, from a build's folder.
run_test() {
    local name=${2//[\/:]/_}_bin found
    found=$(find "$1" -type f -name "$name" -perm -u+x | head -n 1)
    [[ -n $found ]] || { echo "build-linux.sh: no $name in $1" >&2; exit 1; }
    echo "== $name"
    "$found" --gtest_brief=1
}
# They look for their recordings (which gclient fetched) two folders above their own.
ln -sfn "$src/resources" "$work/resources"
for test in "${webrtc_tests[@]}"; do run_test "$out" "$test"; done
run_test "$apm_out" modules/audio_processing:audio_processing_impl_unittest
python3 -I "$here/package.py" --os linux --arch x64 --src "$src" --out "$out" \
    --into "$work/dist"
store=${FOGATA_LIBWEBRTC_DIR:-$HOME/fogata-libwebrtc}/$LIBWEBRTC_VERSION
mkdir -p "$store"
cp "$work/dist/$LIBWEBRTC_VERSION"/libwebrtc-linux-x64-release.zip* "$store/"
echo "copied into $store, where the app's build takes it from"
