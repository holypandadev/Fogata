#!/usr/bin/env bash
# The smoke test on Linux: two copies of the app do the main things a person does
# (app/integration_test/smoke_test.dart: profiles, friends, a direct chat both ways, a group,
# its voice room, the camera, the screen shared with the room's button and watched, a file,
# leaving), in the kinds of desktop people run it in:
#
#     tools/smoke-linux.sh [<desktop>...]   (by default all: wayland xwayland bare x11 quit)
#
#   wayland  a KDE Plasma Wayland session of its own (tools/smoke-wayland/session.sh: KWin
#            on a virtual output, Xwayland, its own session bus, PipeWire and desktop
#            portal); the copies start as Plasma starts an application, and the screen is
#            picked in the portal's own dialog, answered by the session's picker
#   xwayland the same session, with the copies on X11 through Xwayland (as with
#            GDK_BACKEND=x11 under Plasma): KWin manages their windows, so the system lists
#            the screen and the windows, and the app shows its own list
#   bare     the same session, with the copies started the way a service or a remote shell
#            starts them there: only WAYLAND_DISPLAY and the session bus, no
#            XDG_SESSION_TYPE and no DISPLAY; GTK still draws on Wayland, so the screen is
#            still picked in the portal's dialog
#   x11      an X display of its own (Xvfb) in a sound session of its own
#            (tools/call-lab/session.sh), with no session bus, as the other integration
#            tests run; with no window manager the system lists only the screen, which the
#            button shares at once, with no list
#   quit     only the quit, on Wayland where no GPU is needed: one copy, in a sound session as
#            x11's, on a Weston with no output, drawing through Mesa's software EGL. It makes
#            its profile and is asked to quit: the crash of item 64 happened only where the
#            application draws through EGL, which on X11 it does not. No screen is shared: that
#            is what KWin needs a GPU for (audit 22-Dec)
#
# In every desktop, a copy that is done is asked to quit (SIGTERM, which it takes as the
# tray's Quit) and must end by itself, in order and in time.
#
# Nothing reaches the computer's own screen, sound, camera or desktop session: see the two
# session scripts. The copies get a made-up camera (FOGATA_TEST_CAMERA=1) and no microphone.
# The bundle is built once (`flutter build linux --debug -t integration_test/smoke_test.dart`)
# unless FOGATA_SMOKE_BUNDLE names one already built.
#
# Exits 0 when every desktop passed, 1 when one failed (a copy that died is named with its
# signal: a crash; one that hangs as it quits fails too), and 3 when none could run here (each skipped one is named with why).
# A desktop that cannot be built here (no GPU render node for KWin's screen sharing, no
# unprivileged namespaces, a program missing) is skipped, not failed. FOGATA_SMOKE_OUT keeps
# each run's logs and folders there; without it they go in a folder of their own under
# $TMPDIR, where those of a desktop that failed (and a build that failed) are kept, and
# named, and the rest go. FOGATA_SMOKE_TIMEOUT is how long a copy may run, in seconds (900).
set -uo pipefail
cd "$(dirname "$0")/.."
repo=$PWD

if [ "${SMOKE_INSIDE:-}" = 1 ]; then
  # Inside a session: runs the two copies, with the settings in "$@", and judges them.
  out=$SMOKE_OUT
  limit=$SMOKE_LIMIT
  mkdir -p "$out/meet" "$out/a" "$out/b" "$out/dl-a" "$out/dl-b"
  # A silent default output for whatever plays.
  pactl load-module module-null-sink sink_name=smoke_out \
    sink_properties=device.description=FogataSmokeOut > /dev/null || exit 1
  pactl set-default-sink smoke_out
  # How long a copy asked to quit may take, in seconds: past 10 it ends itself with SIGKILL
  # (LastResort in app/lib/src/window.dart), unless its event loop hangs too.
  quit_limit=${FOGATA_SMOKE_QUIT_TIMEOUT:-30}
  # Whether a copy asked to quit ended in order, by its status (empty: it runs still).
  judge_quit() { # role status
    case $2 in
      0) return 0 ;;
      '') echo "  copy $1 HUNG as it quit: still running $quit_limit s after it was asked" ;;
      137) echo "  copy $1 HUNG as it quit: ended by its own limit (SIGKILL)" ;;
      143) echo "  copy $1 did not quit in order: SIGTERM ended it at once" ;;
      *)
        if [ "$2" -gt 128 ]; then
          echo "  copy $1 CRASHED as it quit: signal $(($2 - 128)) ($(kill -l $(($2 - 128)) 2> /dev/null))"
        else
          echo "  copy $1 quit with status $2"
        fi
        ;;
    esac
    return 1
  }

  if [ "${SMOKE_QUIT_ONLY:-}" = 1 ]; then
    env FOGATA_ROLE=a FOGATA_SMOKE="$out/meet" FOGATA_DATA_DIR="$out/a" \
      FOGATA_DOWNLOADS="$out/dl-a" FOGATA_TEST_CAMERA=1 LP_NUM_THREADS=2 RUST_LOG=warn \
      "$@" timeout "$limit" "$SMOKE_BUNDLE" > "$out/a.out" 2>&1 &
    copy=$!
    end=$((SECONDS + limit))
    until grep -qs ' home$' "$out/meet/a.log"; do
      if [ -e "$out/meet/a-result.txt" ] || ! kill -0 "$copy" 2> /dev/null || [ $SECONDS -ge $end ]; then
        echo "  the copy never got to its home page: $(tail -n 1 "$out/meet/a.log" 2> /dev/null)"
        kill -KILL $(pgrep -P "$copy") "$copy" 2> /dev/null
        exit 1
      fi
      sleep 0.5
    done
    # Some frames of its home page drawn.
    sleep "${FOGATA_SMOKE_SETTLE:-5}"
    kill -TERM "$copy" 2> /dev/null
    end=$((SECONDS + quit_limit))
    while kill -0 "$copy" 2> /dev/null && [ $SECONDS -lt $end ]; do sleep 0.2; done
    status=
    if ! kill -0 "$copy" 2> /dev/null; then
      wait "$copy"
      status=$?
    fi
    kill -KILL $(pgrep -P "$copy") "$copy" 2> /dev/null
    judge_quit a "$status" || exit 1
    # Without OpenGL the application starts again with Flutter's software renderer
    # (app/linux/runner/my_application.cc), and its quit says nothing of EGL's.
    if grep -q "OpenGL cannot draw the window" "$out/a.out"; then
      echo "smoke session: Mesa gave the window no OpenGL here, so its quit was not tried" >&2
      grep -m 1 "OpenGL cannot draw the window" "$out/a.out" >&2
      exit 3
    fi
    echo "  the copy quit"
    exit 0
  fi

  declare -A pid
  for role in a b; do
    env FOGATA_ROLE=$role FOGATA_SMOKE="$out/meet" FOGATA_DATA_DIR="$out/$role" \
      FOGATA_DOWNLOADS="$out/dl-$role" FOGATA_TEST_CAMERA=1 LP_NUM_THREADS=2 RUST_LOG=warn \
      "$@" timeout "$limit" nice -n 10 "$SMOKE_BUNDLE" > "$out/$role.out" 2>&1 &
    pid[$role]=$!
    sleep 2
  done
  # Until both copies wrote their result, or one is gone without one.
  declare -A status
  end=$((SECONDS + limit + 30))
  while [ $SECONDS -lt $end ]; do
    done=1
    for role in a b; do
      [ -e "$out/meet/$role-result.txt" ] && continue
      done=0
      if [ -z "${status[$role]:-}" ] && ! kill -0 "${pid[$role]}" 2> /dev/null; then
        wait "${pid[$role]}"
        status[$role]=$?
      fi
    done
    [ $done = 1 ] && break
    # A copy that failed leaves the other waiting for it: a minute more, then judged.
    if grep -qs '^failed' "$out/meet/a-result.txt" "$out/meet/b-result.txt" && [ -z "${gone_at:-}" ]; then
      gone_at=$SECONDS
    fi
    # Both gone, or one gone and the other waiting for it in vain.
    [ -n "${status[a]:-}" ] && [ -n "${status[b]:-}" ] && break
    if [ -n "${status[a]:-}${status[b]:-}" ] && [ -z "${gone_at:-}" ]; then gone_at=$SECONDS; fi
    [ -n "${gone_at:-}" ] && [ $((SECONDS - gone_at)) -gt 60 ] && break
    sleep 1
  done
  # A copy that wrote its result still has to quit, and a crash or a hang as it does counts
  # (item 64: every quit where Flutter drew through EGL ended in a crash, after the result). An
  # integration test's window stays open when its test ends, so it is asked to: before, the
  # copies were only waited for, then killed, and no quit was ever tried (audit 22-Dec).
  for role in a b; do
    [ -e "$out/meet/$role-result.txt" ] && kill -TERM "${pid[$role]}" 2> /dev/null
  done
  end=$((SECONDS + quit_limit))
  for role in a b; do
    [ -e "$out/meet/$role-result.txt" ] || continue
    while kill -0 "${pid[$role]}" 2> /dev/null && [ $SECONDS -lt $end ]; do sleep 0.2; done
  done
  ok=0
  for role in a b; do
    what=$(head -n 1 "$out/meet/$role-result.txt" 2> /dev/null)
    s=${status[$role]:-}
    if [ -z "$s" ] && ! kill -0 "${pid[$role]}" 2> /dev/null; then
      wait "${pid[$role]}"
      s=$?
    fi
    if [ "$what" = passed ] && ! judge_quit "$role" "$s"; then
      ok=1
    elif [ -n "$s" ] && [ "$s" -gt 128 ] && [ "$s" != 143 ]; then
      echo "  copy $role CRASHED: signal $((s - 128)) ($(kill -l $((s - 128)) 2> /dev/null))" \
        "after: $(tail -n 1 "$out/meet/$role.log" 2> /dev/null)"
      ok=1
    elif [ "$s" = 124 ]; then
      echo "  copy $role ran out of time after: $(tail -n 1 "$out/meet/$role.log" 2> /dev/null)"
      ok=1
    elif [ "$what" != passed ]; then
      echo "  copy $role: ${what:-no result} (exit ${s:-running})"
      ok=1
    else
      echo "  copy $role passed, and quit"
    fi
  done
  for role in a b; do
    kill -KILL $(pgrep -P "${pid[$role]}") "${pid[$role]}" 2> /dev/null
  done
  wait 2> /dev/null
  exit $ok
fi

all=(wayland xwayland bare x11 quit)
desktops=("$@")
[ ${#desktops[@]} -gt 0 ] || desktops=("${all[@]}")
limit=${FOGATA_SMOKE_TIMEOUT:-900}
work=$(mktemp -d "${TMPDIR:-/tmp}/fogata-smoke-XXXXXX")
runs=${FOGATA_SMOKE_OUT:-$work}
[[ $runs == /* ]] || runs=$PWD/$runs
mkdir -p "$runs"
# Without FOGATA_SMOKE_OUT, the folder goes at the end unless something in it failed.
keep=
trap '[ -n "$keep" ] || rm -rf "${work:?}"' EXIT

bundle=${FOGATA_SMOKE_BUNDLE:-}
if [ -z "$bundle" ]; then
  command -v flutter > /dev/null || { echo "smoke: flutter missing" >&2; exit 3; }
  echo "smoke: building integration_test/smoke_test.dart"
  if ! (cd app && flutter build linux --debug -t integration_test/smoke_test.dart --no-pub) \
    > "$runs/build.log" 2>&1; then
    tail -n 20 "$runs/build.log" >&2
    keep=1
    echo "smoke: build FAILED (log in $runs/build.log)" >&2
    exit 1
  fi
  bundle=$repo/app/build/linux/x64/debug/bundle/fogata
fi
[ -x "$bundle" ] || { echo "smoke: no bundle at $bundle" >&2; exit 1; }

passed=() failed=() skipped=()
for desktop in "${desktops[@]}"; do
  out=$runs/$desktop
  rm -rf "${out:?}"
  mkdir -p "$out"
  echo "smoke: $desktop"
  # Which way the screen must go there: the portal's dialog where GTK draws on Wayland,
  # else the app's own list (the test fails, named, if the app would take the other).
  case $desktop in
    wayland | bare) share=portal ;;
    *) share=list ;;
  esac
  common=(env SMOKE_INSIDE=1 SMOKE_OUT="$out" SMOKE_LIMIT="$limit" SMOKE_BUNDLE="$bundle"
    FOGATA_SMOKE_SHARE="$share")
  case $desktop in
    wayland)
      tools/smoke-wayland/session.sh "$out/session" "${common[@]}" "$0"
      ;;
    xwayland)
      tools/smoke-wayland/session.sh "$out/session" "${common[@]}" "$0" \
        env -u WAYLAND_DISPLAY XDG_SESSION_TYPE=x11 GDK_BACKEND=x11
      ;;
    bare)
      tools/smoke-wayland/session.sh "$out/session" "${common[@]}" "$0" \
        env -u XDG_SESSION_TYPE -u XDG_CURRENT_DESKTOP -u XDG_SESSION_DESKTOP -u DISPLAY \
        -u KDE_FULL_SESSION -u DESKTOP_SESSION
      ;;
    x11)
      if ! command -v Xvfb > /dev/null; then
        echo "smoke session: missing Xvfb" >&2
        (exit 3)
      else
        # A display number nobody uses, from :400 up (the other tests keep below that).
        n=400
        while [ -e /tmp/.X$n-lock ] || [ -e /tmp/.X11-unix/X$n ]; do n=$((n + 1)); done
        tools/call-lab/session.sh "$out/session" bash -c '
          Xvfb ":$2" -screen 0 1600x900x24 -nolisten tcp > "$1/xvfb.log" 2>&1 &
          for _ in $(seq 100); do [ -S "/tmp/.X11-unix/X$2" ] && break; sleep 0.1; done
          shift 2
          "$@"' _ "$out/session" "$n" "${common[@]}" "$0" env DISPLAY=":$n" \
          XDG_SESSION_TYPE=x11 GDK_BACKEND=x11 DBUS_SESSION_BUS_ADDRESS=disabled:
      fi
      ;;
    quit)
      if ! command -v weston > /dev/null; then
        echo "smoke session: missing weston" >&2
        (exit 3)
      else
        # shellcheck disable=SC2016 # expanded by the inner shell
        tools/call-lab/session.sh "$out/session" bash -c '
          out=$1
          shift
          weston --backend=headless --renderer=pixman --shell=kiosk --socket=wayland-smoke \
            --width=1600 --height=900 --idle-time=0 --no-config > "$out/weston.log" 2>&1 &
          for _ in $(seq 100); do [ -S "$XDG_RUNTIME_DIR/wayland-smoke" ] && break; sleep 0.1; done
          if ! [ -S "$XDG_RUNTIME_DIR/wayland-smoke" ]; then
            echo "smoke session: Weston did not start (see $out/weston.log)" >&2
            exit 1
          fi
          "$@"' _ "$out/session" env -u FOGATA_SMOKE_SHARE SMOKE_INSIDE=1 SMOKE_QUIT_ONLY=1 \
          SMOKE_OUT="$out" SMOKE_LIMIT="$limit" SMOKE_BUNDLE="$bundle" "$0" \
          env WAYLAND_DISPLAY=wayland-smoke XDG_SESSION_TYPE=wayland GDK_BACKEND=wayland
      fi
      ;;
    *)
      echo "smoke: no desktop $desktop ($(printf '%s ' "${all[@]}"))" >&2
      (exit 1)
      ;;
  esac
  case $? in
    0) passed+=("$desktop"); echo "smoke: $desktop passed" ;;
    3) skipped+=("$desktop"); echo "smoke: $desktop SKIPPED: this computer cannot build that desktop (see above)" ;;
    *) failed+=("$desktop"); keep=1; echo "smoke: $desktop FAILED (logs in $out)"; continue ;;
  esac
  # Only a failed desktop's folder stays, unless FOGATA_SMOKE_OUT keeps them all.
  [ "$runs" = "$work" ] && rm -rf "${out:?}"
done

echo "smoke: passed ${passed[*]:-none}; failed ${failed[*]:-none}; skipped ${skipped[*]:-none}"
[ ${#failed[@]} -gt 0 ] && echo "smoke: the failed desktops' logs are kept in $runs"
[ ${#failed[@]} -gt 0 ] && exit 1
[ ${#passed[@]} -eq 0 ] && exit 3
exit 0
