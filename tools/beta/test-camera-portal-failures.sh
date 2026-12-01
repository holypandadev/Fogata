#!/usr/bin/env bash
# A camera through the Camera portal and PipeWire that cannot start, as the Flatpak reaches
# cameras, with the application's own test (app/integration_test/camera_portal_test.dart)
# in a plain build told to take the portal (FOGATA_CAMERA=portal), in a desktop session of
# its own (tools/smoke-wayland/session.sh: its own session bus, PipeWire, WirePlumber and
# desktop portal, KWin on a virtual output, nothing on the computer's screen):
#   failed  a made-up camera that refuses to start (tools/smoke-wayland/camera_source.c
#           --fail): opening it fails within the plugin's wait, told as a camera that
#           failed, with PipeWire's words in what goes to the day's log; and a made-up
#           camera that works still opens and gives pictures through the wait;
#   busy    a V4L2 camera another application streams (needs the v4l2loopback module
#           loaded by root, see below): ffmpeg writes a test picture into it, then
#             1. alone: the camera opens and gives pictures;
#             2. with a second ffmpeg reading it: opening fails with "another application
#                is using the camera" (CameraBusy), PipeWire's EBUSY (-16) in the log;
#             3. that reader gone: the camera opens again.
#           Only that one node comes into the session (SMOKE_VIDEO).
#
# Usage: tools/beta/test-camera-portal-failures.sh failed|busy|all [<bundle>]
#   <bundle>  `flutter build linux --debug -t integration_test/camera_portal_test.dart`'s
#             (app/build/linux/x64/debug/bundle), built when not given; it must be built
#             against a libwebrtc with RTCVideoCapturer::WaitForStart (wrapper patch 0028).
#   BUSY_CAMERA names the loopback's card label ("Fogata busy test"), loaded with
#     sudo modprobe v4l2loopback exclusive_caps=1 max_openers=10 card_label="Fogata busy test"
# Exits 0 when all passed, 1 when one failed, 3 when it cannot run here (busy: no such
# camera). FOGATA_CAMERA_TEST_OUT keeps the logs there, else under $TMPDIR (kept and named
# when something failed).
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
BUSY_CAMERA=${BUSY_CAMERA:-Fogata busy test}

if [[ ${PORTAL_FAILURES_INSIDE:-} == 1 ]]; then
    out=$CAMERA_TEST_OUT
    failed=0
    fail() { echo "FAIL: $*" | tee -a "$out/summary"; failed=1; }
    pass() { echo "ok: $*" | tee -a "$out/summary"; }
    echo share > "$SMOKE_PICKER/answer"
    listed() { pw-cli ls Node 2> /dev/null | grep -q "node.description = \"$1\""; }
    wait_listed() {
        for _ in $(seq 50); do listed "$1" && return 0; sleep 0.2; done
        return 1
    }
    has_camera() {
        gdbus introspect --session --dest org.freedesktop.portal.Desktop \
            --object-path /org/freedesktop/portal/desktop 2> /dev/null |
            grep -q 'interface org.freedesktop.portal.Camera '
    }
    # The portal offers its Camera interface only when it saw PipeWire's cameras as it
    # started (as tools/beta/test-flatpak-camera.sh).
    portal_ready() {
        if ! has_camera; then
            for pid in $(pgrep -f '(^|/)xdg-desktop-portal$'); do kill "$pid"; done
            for _ in $(seq 50); do has_camera && break; sleep 0.2; done
        fi
        has_camera || { echo "the desktop portal offers no Camera interface here" >&2; exit 3; }
    }
    # app <camera> <open> <log>: the application's test, until it tells.
    app() {
        rm -f "$out/camera-result.txt"
        env FOGATA_CAMERA=portal FOGATA_TEST_CAMERA_PORTAL=granted \
            FOGATA_TEST_CAMERA_NAME="$1" FOGATA_TEST_CAMERA_OPEN="$2" \
            FOGATA_TEST_OUT="$out" FOGATA_DATA_DIR="$out/data" FOGATA_WEBRTC_LOG=info \
            LP_NUM_THREADS=2 "$BUNDLE/fogata" > "$out/$3" 2>&1 &
        local pid=$!
        for _ in $(seq 240); do
            [[ -s $out/camera-result.txt ]] && break
            kill -0 "$pid" 2> /dev/null || break
            sleep 0.5
        done
        sleep 1
        kill "$pid" 2> /dev/null
        wait "$pid" 2> /dev/null
        cp "$out/camera-result.txt" "$out/$3.result" 2> /dev/null
        [[ $(head -n 1 "$out/camera-result.txt" 2> /dev/null) == passed ]]
    }
    said() { grep -h 'camera test: \(failure\|opened\|picture\)' "$out/$1" | head -n 2 | tr '\n' ' '; }

    case $PORTAL_FAILURES_CASE in
    failed)
        "$out/camera_source" "Fogata test camera" > "$out/camera.log" 2>&1 &
        good=$!
        "$out/camera_source" --fail "Fogata failing camera" > "$out/failing-camera.log" 2>&1 &
        bad=$!
        wait_listed "Fogata test camera" && wait_listed "Fogata failing camera" ||
            { echo "the made-up cameras did not start" >&2; exit 3; }
        portal_ready
        app "Fogata failing camera" failed app-failed.log &&
            pass "a camera that does not start: told so, PipeWire's words logged ($(said app-failed.log))" ||
            fail "a camera that does not start (see $out/app-failed.log, .result)"
        app "Fogata test camera" pictures app-working.log &&
            pass "a working camera through the portal still opens ($(said app-working.log))" ||
            fail "a working camera through the portal (see $out/app-working.log, .result)"
        kill "$good" "$bad" 2> /dev/null
        ;;
    busy-alone | busy-held | busy-again)
        # PipeWire's V4L2 monitor names the node after the card, with " (V4L2)".
        node="$BUSY_CAMERA (V4L2)"
        wait_listed "$node" ||
            { echo "PipeWire lists no \"$node\" in the session" >&2; pw-cli ls Node >&2; exit 3; }
        portal_ready
        open=pictures
        [[ $PORTAL_FAILURES_CASE == busy-held ]] && open=busy
        app "$node" "$open" "app-$PORTAL_FAILURES_CASE.log" &&
            pass "$PORTAL_FAILURES_CASE: $open ($(said "app-$PORTAL_FAILURES_CASE.log"))" ||
            fail "$PORTAL_FAILURES_CASE: expected $open (see $out/app-$PORTAL_FAILURES_CASE.log, .result)"
        ;;
    esac
    exit $failed
fi

what=${1:?usage: test-camera-portal-failures.sh failed|busy|all [<bundle>]}
missing=()
for tool in cc pkg-config pw-cli gdbus; do
    command -v "$tool" > /dev/null || missing+=("$tool")
done
[[ $what == failed ]] || command -v ffmpeg > /dev/null || missing+=(ffmpeg)
pkg-config --exists libpipewire-0.3 || missing+=("PipeWire's headers")
if [[ ${#missing[@]} -gt 0 ]]; then
    echo "test-camera-portal-failures: missing ${missing[*]}" >&2
    exit 3
fi
if [[ -n ${FOGATA_CAMERA_TEST_OUT:-} ]]; then
    out=$FOGATA_CAMERA_TEST_OUT
    mkdir -p "$out"
else
    out=$(mktemp -d "${TMPDIR:-/tmp}/fogata-portal-failures.XXXXXX")
fi
out=$(cd "$out" && pwd)
: > "$out/summary"

# The busy camera: the v4l2loopback node with that card label.
device=
if [[ $what != failed ]]; then
    for sys in /sys/class/video4linux/video*; do
        [[ -e $sys/name && $(cat "$sys/name") == "$BUSY_CAMERA" ]] && device=/dev/${sys##*/}
    done
    [[ -n $device ]] || {
        echo "test-camera-portal-failures: no V4L2 camera named \"$BUSY_CAMERA\"; as root:" >&2
        echo "  modprobe v4l2loopback exclusive_caps=1 max_openers=10 card_label=\"$BUSY_CAMERA\"" >&2
        exit 3
    }
fi

bundle=${2:-}
if [[ -z $bundle ]]; then
    (cd "$repo/app" && flutter build linux --debug -t integration_test/camera_portal_test.dart) \
        > "$out/flutter-build.log" 2>&1 ||
        { echo "the application's test did not build (see $out/flutter-build.log)" >&2; exit 1; }
    bundle=$repo/app/build/linux/x64/debug/bundle
fi
bundle=$(cd "$bundle" && pwd)
cc -O2 -o "$out/camera_source" "$repo/tools/smoke-wayland/camera_source.c" \
    $(pkg-config --cflags --libs libpipewire-0.3) || exit 1

status=0
session() { # <case> [SMOKE_VIDEO]
    PORTAL_FAILURES_INSIDE=1 PORTAL_FAILURES_CASE=$1 CAMERA_TEST_OUT=$out BUNDLE=$bundle \
        BUSY_CAMERA=$BUSY_CAMERA SMOKE_SESSION_CHECK=0 SMOKE_VIDEO=${2:-} \
        "$repo/tools/smoke-wayland/session.sh" "$out/session-$1" "$0"
    local s=$?
    ((s > status)) && status=$s
    return $s
}

if [[ $what == failed || $what == all ]]; then
    session failed
fi
if [[ $what == busy || $what == all ]]; then
    # The producer: a moving test picture, 1280x720 YUYV, 30 a second (with exclusive_caps
    # the node offers capture formats only while something writes).
    ffmpeg -nostdin -loglevel error -re -f lavfi -i testsrc2=size=1280x720:rate=30 \
        -pix_fmt yuyv422 -f v4l2 "$device" > "$out/producer.log" 2>&1 &
    producer=$!
    reader=
    stop() { kill $producer $reader 2> /dev/null; wait $producer $reader 2> /dev/null; }
    trap 'stop' EXIT
    sleep 2
    kill -0 $producer 2> /dev/null || { cat "$out/producer.log" >&2; exit 3; }
    session busy-alone "$device"
    ffmpeg -nostdin -loglevel error -f v4l2 -i "$device" -f null - > "$out/reader.log" 2>&1 &
    reader=$!
    sleep 2
    kill -0 $reader 2> /dev/null || { cat "$out/reader.log" >&2; exit 3; }
    session busy-held "$device"
    kill $reader
    wait $reader 2> /dev/null
    reader=
    sleep 1
    session busy-again "$device"
    stop
    trap - EXIT
fi

if [[ $status == 0 ]]; then
    echo "test-camera-portal-failures: all passed"
    [[ -n ${FOGATA_CAMERA_TEST_OUT:-} ]] || rm -rf "${out:?}"
else
    echo "test-camera-portal-failures: failed (status $status); logs in $out"
fi
exit $status
