#!/usr/bin/env bash
# Whether Fogata's window, minimized with news and no tray icon, gets KDE Plasma Wayland to
# mark it (askAttention in app/lib/src/window.dart, desktop_channel.cc's attention): GTK 3
# sets no urgency on Wayland, so the runner asks through xdg-activation, with a token that
# no input of a person stands behind. In a session of session.sh (KWin on a virtual
# output), the Flatpak given (of `flutter build linux --debug -t
# integration_test/attention_test.dart`, made by tools/beta/flatpak.sh --unsigned
# --test-bundle) starts, then a window of another application (other_window.c), the one a
# person works in; a KWin script minimizes the copy's window and makes the other one
# active, a click lands in it (fake_pointer.c: KWin marks a window only once a person's
# input came, and takes an unserialed activation as theirs while none has), the copy asks
# for attention, and a KWin script reports what KWin then holds of
# the copy's window, on the session bus to a listener here. It must want attention, and
# must still be minimized and not the active window: the copy may not take the focus by
# asking. (With no other window active, KWin lets any activation through.)
#
# Usage: tools/smoke-wayland/attention.sh <out> <Fogata.flatpak>
# Needs what session.sh needs, flatpak with the org.freedesktop.Platform 26.08 runtime,
# python3 with dbus and gi, a C compiler, GTK 3's headers, wayland-scanner and
# plasma-wayland-protocols' fake-input.xml. <out>/summary.txt has one line a check. Exits 0 when the
# window was marked as it should be, 1 when not, 3 when it cannot run here.
set -uo pipefail
APP_ID=dev.holypanda.fogata
here=$(cd "$(dirname "$0")" && pwd)

if [[ ${ATTENTION_INSIDE:-} == 1 ]]; then
  out=$ATTENTION_OUT
  : > "$out/summary.txt"
  say() { echo "$*" | tee -a "$out/summary.txt"; }

  # What KWin reports, each call one line of $out/kwin-said.txt.
  python3 -I -c '
import sys, dbus, dbus.service, dbus.mainloop.glib
from gi.repository import GLib
dbus.mainloop.glib.DBusGMainLoop(set_as_default=True)
NAME = "dev.holypanda.AttentionProbe"
class Probe(dbus.service.Object):
    @dbus.service.method(NAME, in_signature="s", out_signature="")
    def Report(self, line):
        with open(sys.argv[1], "a") as f:
            f.write(line + "\n")
bus = dbus.SessionBus()
name = dbus.service.BusName(NAME, bus)
Probe(bus, "/")
GLib.MainLoop().run()' "$out/kwin-said.txt" > "$out/probe.log" 2>&1 &
  for _ in $(seq 50); do
    gdbus introspect --session --dest dev.holypanda.AttentionProbe --object-path / > /dev/null 2>&1 && break
    sleep 0.1
  done

  # A KWin script, run once in the session's KWin.
  kwin() {
    python3 -I -c '
import os, sys, time, dbus
path = os.path.join(sys.argv[1], "kwin.js")
with open(path, "w") as f:
    f.write(sys.argv[2])
bus = dbus.SessionBus()
n = bus.get_object("org.kde.KWin", "/Scripting").loadScript(
    path, dbus_interface="org.kde.kwin.Scripting")
script = bus.get_object("org.kde.KWin", "/Scripting/Script%d" % n)
script.run(dbus_interface="org.kde.kwin.Script")
time.sleep(0.5)
script.stop(dbus_interface="org.kde.kwin.Script")' "$out" "$1"
  }
  # Each of Fogata's windows, as KWin holds it, reported with <label>.
  report() {
    kwin 'for (const w of workspace.windowList()) {
  if (!w.normalWindow) continue;
  if (w.desktopFileName.indexOf("fogata") < 0 && w.resourceClass.indexOf("fogata") < 0) {
    callDBus("dev.holypanda.AttentionProbe", "/", "dev.holypanda.AttentionProbe", "Report",
      "'"$1"'-other active=" + (workspace.activeWindow === w) + " caption=" + w.caption);
    continue;
  }
  callDBus("dev.holypanda.AttentionProbe", "/", "dev.holypanda.AttentionProbe", "Report",
    "'"$1"' attention=" + w.demandsAttention + " minimized=" + w.minimized +
    " active=" + (workspace.activeWindow === w) + " class=" + w.resourceClass);
}'
  }

  flatpak install --user --noninteractive -y --reinstall --bundle "$ATTENTION_BUNDLE" > "$out/install.log" 2>&1 ||
    { cat "$out/install.log" >&2; exit 1; }
  flatpak run --user --filesystem="$out" --env=FOGATA_TEST_OUT="$out" --env=LP_NUM_THREADS=2 \
    --env=WAYLAND_DEBUG=client "$APP_ID" > "$out/app.log" 2>&1 &
  app=$!
  for _ in $(seq 900); do
    [[ -e $out/attention-ready ]] && break
    kill -0 "$app" 2> /dev/null || break
    sleep 0.2
  done
  if [[ ! -e $out/attention-ready ]]; then
    say "the copy never got ready (see $out/app.log)"
    tail -n 40 "$out/app.log" >&2
    exit 1
  fi
  "$out/other_window" > "$out/other.log" 2>&1 &
  other=$!
  sleep 2
  report before
  kwin 'for (const w of workspace.windowList()) {
  if (!w.normalWindow) continue;
  if (w.desktopFileName.indexOf("fogata") >= 0 || w.resourceClass.indexOf("fogata") >= 0) w.minimized = true;
}
for (const w of workspace.windowList()) {
  if (w.normalWindow && w.caption.indexOf("other window") >= 0) workspace.activeWindow = w;
}'
  kwin 'for (const w of workspace.windowList()) {
  if (w.normalWindow && w.caption.indexOf("other window") >= 0) w.frameGeometry = {x: 100, y: 100, width: 400, height: 300};
}'
  sleep 1
  "$out/tools/fake_pointer" to 300 250 wait 300 press wait 100 release wait 300 > "$out/pointer.log" 2>&1 ||
    { say "WRONG: the click could not be made (see $out/pointer.log)"; exit 1; }
  sleep 1
  report minimized
  touch "$out/attention-go"
  for _ in $(seq 100); do [[ -e $out/attention-asked ]] && break; sleep 0.1; done
  [[ -e $out/attention-asked ]] || { say "the copy never asked (see $out/app.log)"; exit 1; }
  sleep 2
  report asked
  touch "$out/attention-end"
  # The test ends; the window of an integration test on the desktop stays until closed.
  sleep 2
  kill "$app" "$other" 2> /dev/null
  flatpak kill "$APP_ID" > /dev/null 2>&1
  wait "$app" "$other" 2> /dev/null
  failed=0
  grep -q "All tests passed" "$out/app.log" || { say "WRONG: the copy's test did not pass (see $out/app.log)"; failed=1; }
  said() { grep "^$1 " "$out/kwin-said.txt" | head -n 1; }
  before=$(said before) minimized=$(said minimized) asked=$(said asked)
  say "before: ${before:-nothing reported}"
  say "minimized: ${minimized:-nothing reported}"
  say "asked: ${asked:-nothing reported}"
  say "others: $(grep -- "-other " "$out/kwin-said.txt" | tr '\n' ';')"
  [[ $minimized == *"attention=false minimized=true active=false"* ]] ||
    { say "WRONG: the window was not minimized, or wanted attention before it asked"; failed=1; }
  [[ $asked == *"attention=true minimized=true active=false"* ]] ||
    { say "WRONG: KWin did not mark the minimized window, or the copy took the focus"; failed=1; }
  # The requests the copy sent, from its own Wayland log.
  grep -E "xdg_activation_v1|xdg_activation_token_v1" "$out/app.log" | sed 's/^\[[^]]*\] *//' |
    head -n 8 > "$out/activation.txt"
  say "requests: $(tr '\n' ';' < "$out/activation.txt")"
  [[ $failed == 0 ]] && say "passed"
  exit $failed
fi

[[ $# -eq 2 ]] || { echo "usage: $0 <out> <Fogata.flatpak>" >&2; exit 2; }
out=$1
mkdir -p "$out"
out=$(cd "$out" && pwd)
bundle=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
[[ -f $bundle ]] || { echo "attention: no Flatpak at $2" >&2; exit 2; }
missing=()
for tool in flatpak gdbus python3; do
  command -v "$tool" > /dev/null || missing+=("$tool")
done
python3 -I -c 'import dbus, gi' 2> /dev/null || missing+=("python3's dbus and gi")
command -v cc > /dev/null || missing+=(cc)
command -v wayland-scanner > /dev/null || missing+=(wayland-scanner)
pkg-config --exists gtk+-3.0 wayland-client 2> /dev/null || missing+=("GTK 3's or Wayland's headers")
protocol=/usr/share/plasma-wayland-protocols/fake-input.xml
[[ -e $protocol ]] || missing+=("$protocol")
if [[ ${#missing[@]} -gt 0 ]]; then
  echo "attention: missing ${missing[*]}" >&2
  exit 3
fi
# shellcheck disable=SC2046
cc -O1 -Wall -o "$out/other_window" "$here/other_window.c" $(pkg-config --cflags --libs gtk+-3.0) ||
  exit 1
tools=$out/tools
mkdir -p "$tools"
wayland-scanner client-header "$protocol" "$tools/fake-input-client-protocol.h" &&
  wayland-scanner private-code "$protocol" "$tools/fake-input-protocol.c" || exit 1
# shellcheck disable=SC2046
cc -O1 -Wall -I"$tools" -o "$tools/fake_pointer" "$here/fake_pointer.c" "$tools/fake-input-protocol.c" \
  $(pkg-config --cflags --libs wayland-client) || exit 1
# KWin gives its fake input only to a program whose desktop file asks for it (KWin keeps its
# permission checks here): this one's, in the session's home (session.sh indexes it).
apps=$out/session/home/.local/share/applications
mkdir -p "$apps"
printf '%s\n' "[Desktop Entry]" "Type=Application" "Name=fake pointer" "Exec=$tools/fake_pointer" \
  "NoDisplay=true" "X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input" > "$apps/fogata-fake-pointer.desktop"
# As drop.sh: Qt's KDE theme crashes KWin at its start in a home folder with no Plasma
# settings. KWin keeps its permission checks: without them every client is privileged,
# and its activations go through as a person's would (the second run).
QT_QPA_PLATFORMTHEME=${QT_QPA_PLATFORMTHEME:-generic} \
SMOKE_SESSION_CHECK=0 SMOKE_NO_PERMISSION_CHECKS=0 "$here/session.sh" "$out/session" \
  env ATTENTION_INSIDE=1 ATTENTION_OUT="$out" ATTENTION_BUNDLE="$bundle" "$here/attention.sh"
status=$?
case $status in
  0) echo "attention: passed ($out/summary.txt)" ;;
  3) echo "attention: SKIPPED: this computer cannot run it (see above)" ;;
  *) echo "attention: FAILED ($out/summary.txt)" ;;
esac
exit $status
