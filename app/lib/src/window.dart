import 'dart:async';
import 'dart:io';
import 'dart:math' as math;
import 'dart:ui'
    as ui
    show ImageByteFormat, PlatformDispatcher, instantiateImageCodec;
import 'dart:ui' show AppExitResponse;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:screen_retriever/screen_retriever.dart';
import 'package:tray_manager/tray_manager.dart';
import 'package:window_manager/window_manager.dart';

import 'host.dart';
import 'icons.dart';
import 'l10n.dart';
import 'moving.dart';
import 'console.dart' show consoleLogDir;
import 'report.dart' show flushAppErrors, noteAppError, noteAppErrorNow;
import 'rust/api/tray.dart' as linux_tray;
import 'shown.dart';
import 'test_switches.dart';
import 'theme.dart';
import 'widgets.dart';

/// The application draws its own title bar inside its header: on Windows and Linux with
/// its own window buttons on the right, on macOS around the system's traffic lights.
bool get ownTitleBar =>
    Platform.isLinux || Platform.isWindows || Platform.isMacOS;

/// Prepares the window before the first frame. Linux and macOS hide the system title bar
/// in their runners; Windows does it here. The window opens as the splash
/// (splash.dart): Linux and macOS make it so in their runners, and on Windows the window
/// made for the main one shrinks around its middle here, before anything shows.
Future<void> setUpWindow() async {
  if (!ownTitleBar) return;
  await windowManager.ensureInitialized();
  if (Platform.isWindows) {
    await windowManager.setTitleBarStyle(TitleBarStyle.hidden);
    _mainBounds = await windowManager.getBounds();
    await windowManager.setResizable(false);
    await windowManager.setBounds(
      Rect.fromCenter(
        center: _mainBounds!.center,
        width: splashSize.width,
        height: splashSize.height,
      ),
    );
  }
  if (Platform.isMacOS) windowManager.addListener(_FullScreenWatcher());
  windowManager.addListener(_ShownWatcher());
}

/// The splash window's size.
const splashSize = Size(300, 360);

/// The radius of the main window's corners that the application rounds itself: on Linux
/// where the desktop composites windows and the window is not maximized, tiled or full
/// screen (the runner says so: desktop_channel.cc); 0 elsewhere, and on Windows and macOS,
/// whose systems round their windows' own.
final windowCorner = ValueNotifier<double>(0);

/// Follows what the Linux runner says of the corners.
void _followCorners() {
  const MethodChannel('fogata/desktop').setMethodCallHandler((call) async {
    if (call.method == 'windowCorner' && call.arguments is num) {
      windowCorner.value = (call.arguments as num).toDouble();
    }
  });
}

/// Where Windows put the main window, while the splash shows in its middle.
Rect? _mainBounds;

/// The main window's smallest size, and the size it opens at, on a screen of [screen]
/// whose work area (the screen without the taskbar, the Dock or the menu bar) is [work]:
/// 960 by 640 at least, 1440 by 900 (or the screen less a margin, if smaller) when it
/// opens, and neither ever larger than the work area: a window that may not be made
/// smaller than the screen it is on has its bottom (the message box, the call's buttons)
/// under the taskbar, and cannot be brought back (a 1080p laptop at 175 %, 1280 by 800
/// at 125 %).
({Size minimum, Size opening}) mainWindowSizes({
  required Size screen,
  required Size work,
}) {
  final minimum = Size(math.min(960, work.width), math.min(640, work.height));
  return (
    minimum: minimum,
    opening: Size(
      math.min(
        work.width,
        math.max(minimum.width, math.min(1440, screen.width - 80)),
      ),
      math.min(
        work.height,
        math.max(minimum.height, math.min(900, screen.height - 80)),
      ),
    ),
  );
}

/// Where the main window opens: [size] around [center] (the splash's middle), moved as
/// little as it takes to lie whole within [area], the work area of its screen; from the
/// area's top left when it is larger than the area. The splash is not always in the
/// middle of the screen (the system may place it, a person may drag it), and a window
/// that opens around one near an edge had its bottom under the Dock or off the screen.
Rect mainWindowBounds({
  required Offset center,
  required Size size,
  required Rect area,
}) {
  double within(double start, double length, double from, double room) =>
      length >= room
      ? from
      : start.clamp(from, from + room - length).toDouble();
  return Rect.fromLTWH(
    within(center.dx - size.width / 2, size.width, area.left, area.width),
    within(center.dy - size.height / 2, size.height, area.top, area.height),
    size.width,
    size.height,
  );
}

/// The screen the window is on, its work area's size and, when the system says where it
/// is, its work area ([area]), in logical pixels: the display whose work area holds
/// [point], else the main one. Without an answer from the system, the whole first
/// display stands for both sizes.
Future<({Size screen, Size work, Rect? area})> _screenAt(Offset point) async {
  try {
    final displays = await screenRetriever.getAllDisplays();
    final primary = await screenRetriever.getPrimaryDisplay();
    final display = displays.firstWhere((d) {
      final at = d.visiblePosition;
      final size = d.visibleSize;
      return at != null && size != null && (at & size).contains(point);
    }, orElse: () => primary);
    final at = display.visiblePosition;
    final work = display.visibleSize;
    return (
      screen: display.size,
      work: work ?? display.size,
      area: at != null && work != null ? at & work : null,
    );
  } catch (_) {
    final display = ui.PlatformDispatcher.instance.displays.first;
    final screen = display.size / display.devicePixelRatio;
    return (screen: screen, work: screen, area: null);
  }
}

/// The splash window becomes the main one: its frame, window buttons, smallest size, and
/// 1440 by 900 (or the screen, if smaller) in the middle of the screen; on Wayland, where
/// the compositor places windows, wherever it puts it. See [mainWindowSizes].
Future<void> becomeMainWindow() async {
  if (!ownTitleBar) return;
  try {
    if (Platform.isLinux) {
      _followCorners();
      final corner = await const MethodChannel('fogata/desktop')
          .invokeMethod<Object?>('mainWindow');
      if (corner is num) windowCorner.value = corner.toDouble();
      return;
    }
    await windowManager.setResizable(true);
    final now = await windowManager.getBounds();
    final (:screen, :work, :area) = await _screenAt(
      (_mainBounds ?? now).center,
    );
    final sizes = mainWindowSizes(screen: screen, work: work);
    await windowManager.setMinimumSize(sizes.minimum);
    if (Platform.isMacOS) {
      await windowManager.setTitleBarStyle(
        TitleBarStyle.hidden,
        windowButtonVisibility: true,
      );
    }
    // Windows' runner already made it fit the work area (main.cpp).
    var bounds = _mainBounds;
    if (bounds == null) {
      final around = Rect.fromCenter(
        center: now.center,
        width: sizes.opening.width,
        height: sizes.opening.height,
      );
      bounds = area == null
          ? around
          : mainWindowBounds(
              center: now.center,
              size: sizes.opening,
              area: area,
            );
    }
    await windowManager.setBounds(bounds);
  } catch (_) {}
}

/// Keeps [windowShown] up to date as the window is minimized and brought back; a window
/// that gets the focus is surely seen. [windowFocused] follows the focus.
class _ShownWatcher with WindowListener {
  @override
  void onWindowMinimize() => windowShown.value = false;

  @override
  void onWindowRestore() => windowShown.value = true;

  @override
  void onWindowFocus() {
    windowShown.value = true;
    windowFocused.value = true;
  }

  @override
  void onWindowBlur() => windowFocused.value = false;
}

/// Runs [before] when the application quits (the tray's menu, its own menu, Cmd+Q, the
/// system), then lets it go. The room is left this way, so the others see this device
/// leave at once rather than when it stops answering. Closing the window only hides it
/// while [keepRunning] says so: the application goes on in the tray, which brings the
/// window back; otherwise closing it quits. However quitting begins, [lastResort] ends the
/// process if it is still there at its limit.
Future<void> beforeQuitting(
  Future<void> Function() before, {
  required bool Function() keepRunning,
  @visibleForTesting LastResort? lastResort,
}) async {
  final limit = lastResort ?? _lastResort;
  Future<void>? leaving;
  Future<void> leave() => leaving ??= () async {
    // Every way of quitting comes here, and only quitting does. Past this point the
    // process's end is up to the system (the window destroyed, the exit request answered),
    // which has once been seen not to come.
    limit.arm();
    // Off the screen at once, out of full screen first (up to 2 s on macOS, which would
    // otherwise leave an empty black space until the process ends), alongside the
    // shutdown rather than before it. Both get 6 s, for what the core runs one step after
    // another: the media bridge (up to 2 s), what this device just said in a room going
    // out (up to 2 s), the connections closing (0.8 s), the network's tasks (up to 2 s,
    // usually at once) and 0.2 s for the closes to leave, then the events it told before
    // stopping (up to 10 s, usually at once). Over a slow link without a call that is some
    // 3 to 3.5 s; past 6 s the application goes all the same.
    final hidden = _hideWindow().catchError((Object _) {});
    try {
      await Future.wait([hidden, before()]).timeout(const Duration(seconds: 6));
    } catch (_) {}
    // The window's errors of the last second wait to be noted: on the disk before it goes.
    try {
      await flushAppErrors().timeout(const Duration(seconds: 1));
    } catch (_) {}
    limit.left = true;
  }();
  // Whether closing the window hides it now: not once quitting has begun.
  bool hides() => leaving == null && _inTray && keepRunning();

  // The listener stays registered with the binding for the life of the application.
  AppLifecycleListener(
    // Hidden or minimized, as the system tells it.
    onStateChange: (state) => switch (state) {
      AppLifecycleState.hidden ||
      AppLifecycleState.paused => windowShown.value = false,
      AppLifecycleState.resumed ||
      AppLifecycleState.inactive => windowShown.value = true,
      AppLifecycleState.detached => null,
    },
    onExitRequested: () async {
      // Windows can turn closing the window into a request to quit, which comes here
      // before the window hears of it.
      if (Platform.isWindows && hides()) {
        await _hideWindow();
        return AppExitResponse.cancel;
      }
      await leave();
      limit.exitAnswered = true;
      return AppExitResponse.exit;
    },
  );
  // Ended from outside (`kill`, the session ending): quits as the tray's Quit does,
  // through [quitApplication] as it is by the time the signal comes.
  quitOnSignals(
    _endingSignals(),
    quit: () => quitApplication(),
    lastResort: limit,
  );
  if (!ownTitleBar) {
    quitApplication = () async {
      await leave();
      exit(0);
    };
    return;
  }
  var destroying = false;
  Future<void> quit() async {
    await leave();
    // On Linux destroying the window closes it once more, which comes back here.
    if (destroying) return;
    destroying = true;
    try {
      if (Platform.isLinux) {
        await linux_tray.hideTray();
      } else {
        await trayManager.destroy();
      }
    } catch (_) {}
    limit.trayGone = true;
    _stopWatchingSignals();
    limit.destroyAsked = true;
    await windowManager.destroy();
  }

  quitApplication = quit;
  await windowManager.setPreventClose(true);
  windowManager.addListener(
    _CloseWatcher(() async {
      if (hides()) {
        await _hideWindow();
      } else {
        await quit();
      }
    }),
  );
  await _setUpTray(quit);
}

/// Quits the application as the tray's menu does: leaving the room first.
Future<void> Function() quitApplication = () async => exit(0);

/// Quits with [quit] at the first of [signals], and has [lastResort] end the process at
/// once if [quit] fails, or at its limit from the signal if [quit] has not ended it. A
/// signal that comes while quitting changes nothing.
@visibleForTesting
void quitOnSignals(
  Stream<ProcessSignal> signals, {
  required Future<void> Function() quit,
  LastResort? lastResort,
}) {
  final limit = lastResort ?? _lastResort;
  var quitting = false;
  signals.listen((_) async {
    if (quitting) return;
    quitting = true;
    limit.arm();
    try {
      await quit();
    } catch (_) {
      limit.now();
    }
  });
}

/// Ends the process with [end] [within] of the first [arm], as long as the application's
/// event loop runs, once however many times it is armed or told to end [now]. Armed as
/// quitting begins, whichever way (the tray's Quit, the window's close, Cmd+Q, a signal,
/// [quitApplication]): the window's destruction and the system's answer to it end the
/// process only as long as nothing stalls there, and one quit from the tray was once seen
/// to leave it running. [within] covers the 6 s leaving gives the shutdown, the second for
/// the window's last errors, and three for the tray and the window to go, which have no
/// limit of their own: once leaving's 6 s and 1 s are over, the tray's and the window's
/// going and the engine's own teardown get the remaining 3 s. Past them a slow teardown is
/// ended (status 137 on macOS and Linux) where before it would have ended by itself a
/// little later; nothing is lost by it, the shutdown and the errors' flush having finished
/// within leaving. Never armed while the application is not quitting, so it never ends
/// one that goes on (a close that only hides the window, Windows' exit request turned down
/// for it).
///
/// Before ending the process it has [note] write one line, at once, of why and of how far
/// quitting had come ([left], [trayGone], [destroyAsked], [exitAnswered]): a case it ends
/// was never explained, and would otherwise leave no trace.
@visibleForTesting
class LastResort {
  LastResort({
    this.end = _killNow,
    this.note = _noteNow,
    this.within = const Duration(seconds: 10),
  });

  final void Function() end;
  final void Function(String line) note;
  final Duration within;
  Timer? _late;
  var _ended = false;

  /// Whether leaving (the shutdown, hiding the window, the errors' flush) had finished.
  var left = false;

  /// Whether the tray's icon had been taken away.
  var trayGone = false;

  /// Whether the window's destruction had been asked for.
  var destroyAsked = false;

  /// Whether the system's request to exit had been answered with exit (Cmd+Q, Windows'
  /// own), a way of quitting that neither takes the tray away nor destroys the window.
  var exitAnswered = false;

  /// Starts the wait, the first time.
  void arm() {
    if (_late != null || _ended) return;
    _late = Timer(within, () => _end(late: true));
  }

  /// Ends the process now, unless it was ended already.
  void now() => _end(late: false);

  void _end({required bool late}) {
    if (_ended) return;
    _ended = true;
    _late?.cancel();
    String yes(bool done) => done ? 'yes' : 'no';
    try {
      note(
        '${late ? 'quitting was still running ${within.inSeconds} s after it began' : 'quitting failed'}'
        ' and the process was ended (leaving finished: ${yes(left)}, tray taken away: '
        '${yes(trayGone)}, window destruction asked: ${yes(destroyAsked)}, '
        'exit request answered: ${yes(exitAnswered)})',
      );
    } catch (_) {}
    end();
  }
}

final _lastResort = LastResort();

/// Writes [line] in the day's log of the window's errors, handed to the system before this
/// returns. A quit before the data folder is known writes nothing.
void _noteNow(String line) {
  final dir = consoleLogDir;
  if (dir != null) noteAppErrorNow(dir, line);
}

// Not exit(): it runs the exit handlers that the runner itself avoids (main.cc). On
// Windows, which has no SIGKILL, Dart ends the process with TerminateProcess.
void _killNow() => Process.killPid(pid, ProcessSignal.sigkill);

/// SIGTERM and SIGINT, which end the process at once unless watched. Not SIGHUP: watching
/// it would undo an "ignore" the application was started with (`nohup`). None on Windows,
/// which has no SIGTERM and gives a windowed application no SIGINT, nor in widget tests:
/// their runner's own would be taken.
Stream<ProcessSignal> _endingSignals() {
  if (Platform.isWindows || testSwitch('FLUTTER_TEST') != null) {
    return const Stream.empty();
  }
  final all = StreamController<ProcessSignal>();
  for (final signal in [ProcessSignal.sigterm, ProcessSignal.sigint]) {
    _signalWatches.add(signal.watch().listen(all.add, onError: (Object _) {}));
  }
  return all.stream;
}

final _signalWatches = <StreamSubscription<ProcessSignal>>[];

/// Gives SIGTERM and SIGINT back their default action, which ends the process at once, as
/// the window is destroyed: a teardown that hangs once Dart has stopped would otherwise
/// keep every later one from ending it.
void _stopWatchingSignals() {
  for (final watch in _signalWatches) {
    unawaited(watch.cancel());
  }
  _signalWatches.clear();
}

class _CloseWatcher with WindowListener {
  _CloseWatcher(this.close);
  final Future<void> Function() close;

  @override
  void onWindowClose() => close();
}

/// Whether a minimized window goes untold here: Linux on Wayland, whose xdg-shell has no
/// minimized state, so neither GTK nor window_manager ever says the window was minimized.
/// Tests set it.
@visibleForTesting
bool minimizeUntold = () {
  if (!Platform.isLinux) return false;
  final env = Platform.environment;
  final backend = env['GDK_BACKEND'] ?? '';
  return (env['WAYLAND_DISPLAY'] ?? '').isNotEmpty &&
      (backend.isEmpty || backend.startsWith('wayland'));
}();

/// Where a minimized window goes untold, a window without the focus counts as away,
/// tray icon or not: minimized, it would otherwise count as seen, and what came would be
/// marked read with no sound and no mark on the icon (audit 21-Dec, UI101).
void _away() => windowAway.value =
    !windowShown.value || (minimizeUntold && !windowFocused.value);

var _followingAway = false;

/// Keeps [windowAway] following the window and its focus, once.
void followAway() {
  if (!_followingAway) {
    _followingAway = true;
    windowShown.addListener(_away);
    windowFocused.addListener(_away);
  }
  _away();
}

/// Whether the tray icon is there to bring the window back; the setting to keep running
/// shows only then.
bool get hasTray => _inTray;
var _inTray = false;

/// The desktop shows no tray icons (Linux without a StatusNotifier host, as GNOME without
/// its AppIndicator extension): an icon made there is never seen, so none is made, and
/// closing the window quits.
bool get trayNotShown => _trayNotShown;
var _trayNotShown = false;

/// The icon in the system tray (Windows' notification area, a StatusNotifier host on
/// Linux, macOS's menu bar), with a menu to open the window or quit. A click on the icon
/// opens the window.
Future<void> _setUpTray(Future<void> Function() quit) async {
  if (Platform.isLinux) {
    // followLinuxTray says when there is an icon to bring the window back.
    _trayNotShown = !await _setUpLinuxTray(quit);
    return;
  }
  try {
    await trayManager.setIcon(
      Platform.isWindows
          ? 'assets/tray/tray.ico'
          : 'assets/tray/tray-template.png',
      // Drawn by macOS in the menu bar's colour, like the system's own icons.
      isTemplate: Platform.isMacOS,
    );
    await trayManager.setToolTip('Fogata');
    await _trayMenu();
    trayManager.addListener(_TrayWatcher(quit));
    _inTray = true;
    _away();
  } catch (_) {}
}

/// How many new things (the bell's news: messages, missed calls, requests; and the others'
/// messages in group rooms) came while the window was hidden or minimized; 0 while it shows. The application keeps it (AppState),
/// and the tray icon shows it ([markTray]), or the window itself with no icon
/// ([askAttention]).
final newWhileHidden = ValueNotifier<int>(0);

/// What [markTray] last showed, to show again when the icon is made again (Linux, a new
/// language).
var _marked = 0;

/// Shows on the tray icon that [count] new things came while the window was hidden, or
/// nothing more with 0: on Linux a red dot drawn on the icon and its name, on Windows the
/// icon with its dot (assets/tray/tray-new.ico) and its tooltip, on macOS the count beside
/// the menu bar's icon and on the Dock's. No system notification: Fogata has none yet.
///
/// On Linux the icon is made again with its mark through [updateLinuxTray]: one at a time,
/// the latest mark last, and a window hidden in the tray comes back should the desktop show
/// no icon any more. [linuxShow] stands in for Linux's icon in tests.
Future<void> markTray(
  int count, {
  @visibleForTesting Future<bool> Function()? linuxShow,
}) async {
  if (count == _marked || !_inTray) return;
  _marked = count;
  if (linuxShow != null || Platform.isLinux) {
    return updateLinuxTray(linuxShow ?? _showLinuxTray);
  }
  final name = count > 0 ? l10n.windowTrayNew(count) : 'Fogata';
  try {
    if (Platform.isWindows) {
      await trayManager.setIcon(
        count > 0 ? 'assets/tray/tray-new.ico' : 'assets/tray/tray.ico',
      );
      await trayManager.setToolTip(name);
    } else if (Platform.isMacOS) {
      await trayManager.setTitle(count > 0 ? '$count' : '');
      await trayManager.setToolTip(name);
      await windowManager.setBadgeLabel(count > 0 ? '$count' : '');
    }
  } catch (e) {
    debugPrint('the tray icon could not be marked: $e');
  }
}

/// Whether the window asked the desktop to mark it ([askAttention]).
var _attention = false;

/// With no tray icon to mark ([markTray] marks nothing then: Linux desktops that show no
/// tray icons, where the window can only be minimized), asks the desktop to mark the
/// window itself while [count] new things came while it was hidden or minimized, and to
/// stop with 0, as when the window shows again: on Linux the window's urgency hint, on
/// Windows its taskbar button flashing (the runners do it: desktop_channel.cc,
/// flutter_window.cpp). Asked once each way. Nothing on macOS, whose tray icon is always
/// made, with the count on the Dock's icon. [ask] stands in for the runner in tests.
Future<void> askAttention(
  int count, {
  @visibleForTesting Future<void> Function(bool on)? ask,
}) async {
  final want = count > 0 && !_inTray;
  if (want == _attention) return;
  if (ask == null && !Platform.isLinux && !Platform.isWindows) return;
  _attention = want;
  await (ask ?? _askDesktopAttention)(want);
}

Future<void> _askDesktopAttention(bool on) async {
  try {
    await const MethodChannel('fogata/desktop').invokeMethod('attention', on);
  } on MissingPluginException {
    // A runner from before the call.
  } on PlatformException catch (e) {
    debugPrint('the window could not be marked: $e');
  }
}

/// [rgba], a `width` × `height` picture in rows of red, green, blue and alpha bytes, with
/// the red dot of something new in its lower right corner, set apart from the picture by a
/// clear ring (as assets/tray/tray-new.ico, which tool/tray_new_icon.py draws).
@visibleForTesting
Uint8List withNewDot(int width, int height, Uint8List rgba) {
  final out = Uint8List.fromList(rgba);
  final radius = width * .46 / 2;
  final cx = width - radius, cy = height - radius;
  final edge = math.max(1.0, width / 32);
  for (var y = 0; y < height; y++) {
    for (var x = 0; x < width; x++) {
      final dx = x + .5 - cx, dy = y + .5 - cy;
      final d = math.sqrt(dx * dx + dy * dy);
      if (d > radius + edge) continue;
      final at = (y * width + x) * 4;
      if (d <= radius) {
        out.setAll(at, const [0xDA, 0x2F, 0x35, 0xFF]);
      } else {
        out.setAll(at, const [0, 0, 0, 0]);
      }
    }
  }
  return out;
}

Future<void> _trayMenu() => trayManager.setContextMenu(
  Menu(
    items: [
      MenuItem(key: 'open', label: l10n.windowTrayOpen),
      MenuItem.separator(),
      MenuItem(key: 'quit', label: l10n.windowTrayQuit),
    ],
  ),
);

/// Says the tray icon's menu again in the language in use.
Future<void> relabelTray() async {
  if (!_inTray) return;
  try {
    if (Platform.isLinux) {
      await updateLinuxTray(_showLinuxTray);
    } else {
      await _trayMenu();
    }
  } catch (_) {}
}

/// The update of Linux's icon under way, and whether another was asked for meanwhile.
Future<void>? _linuxTrayUpdate;
var _linuxTrayAgain = false;

/// Shows Linux's icon again with `show` ([relabelLinuxTray]), one update at a time: each
/// one makes a whole new icon in place of the one before, so two at once could finish in
/// the wrong order and leave an older mark or language showing. One asked for while
/// another runs is made after it, and several asked for meanwhile make one, since `show`
/// reads what to show when it runs.
@visibleForTesting
Future<void> updateLinuxTray(Future<bool> Function() show) {
  if (_linuxTrayUpdate case final running?) {
    _linuxTrayAgain = true;
    return running;
  }
  return _linuxTrayUpdate = () async {
    try {
      do {
        _linuxTrayAgain = false;
        try {
          await relabelLinuxTray(show);
        } catch (e) {
          debugPrint('the tray icon could not be shown again: $e');
        }
      } while (_linuxTrayAgain && _inTray);
    } finally {
      _linuxTrayAgain = false;
      _linuxTrayUpdate = null;
    }
  }();
}

/// Shows Linux's icon again with `show`. Should no icon be left (the library keeps the one
/// shown before when it cannot make the new one, so this is a desktop that took it away),
/// closing the window quits from then on, and a window hidden in the tray comes back.
@visibleForTesting
Future<void> relabelLinuxTray(Future<bool> Function() show) async {
  if (await show() || !_inTray) return;
  _inTray = false;
  _away();
  try {
    if (!await windowManager.isVisible()) await showWindow();
  } catch (_) {}
}

/// Linux's icon picture, read once: its size and its pixels in rows of red, green, blue
/// and alpha bytes.
(int, int, Uint8List)? _linuxIcon;

/// Shows Linux's icon with its menu in the language in use, in place of one shown before;
/// false when the desktop shows none.
Future<bool> _showLinuxTray() async {
  final icon = _linuxIcon ??= await () async {
    final png = await rootBundle.load('assets/tray/tray.png');
    final codec = await ui.instantiateImageCodec(png.buffer.asUint8List());
    final image = (await codec.getNextFrame()).image;
    final pixels = await image.toByteData(
      format: ui.ImageByteFormat.rawStraightRgba,
    );
    final width = image.width, height = image.height;
    image.dispose();
    if (pixels == null) return null;
    return (
      width,
      height,
      pixels.buffer.asUint8List(pixels.offsetInBytes, pixels.lengthInBytes),
    );
  }();
  if (icon == null) return false;
  final marked = _marked > 0;
  return linux_tray.showTray(
    title: marked ? l10n.windowTrayNew(_marked) : 'Fogata',
    width: icon.$1,
    height: icon.$2,
    rgba: marked ? withNewDot(icon.$1, icon.$2, icon.$3) : icon.$3,
    items: [
      linux_tray.UiTrayItem(key: 'open', label: l10n.windowTrayOpen),
      const linux_tray.UiTrayItem(key: '', label: ''),
      linux_tray.UiTrayItem(key: 'quit', label: l10n.windowTrayQuit),
    ],
  );
}

/// Linux's icon, which the Rust library serves on the session bus as a StatusNotifierItem
/// with its menu; false when the desktop shows none. The menu opens from the other mouse
/// button.
Future<bool> _setUpLinuxTray(Future<void> Function() quit) async {
  try {
    final shown = await _showLinuxTray();
    // Listened to only once there is an icon: the bridge's stream is never let go of (a
    // cancel would wait for an event that never comes).
    if (shown) followLinuxTray(linux_tray.trayEvents(), quit);
    return shown;
  } catch (_) {
    return false;
  }
}

/// Follows the clicks on Linux's icon and its menu. Should they end, or fail, the icon
/// brings nothing back any more: closing the window quits from then on, a window hidden in
/// the tray comes back, and a failure is noted as the window's other errors are.
@visibleForTesting
void followLinuxTray(
  Stream<linux_tray.UiTrayEvent> events,
  Future<void> Function() quit,
) {
  _inTray = true;
  _away();
  void ended() {
    if (!_inTray) return;
    _inTray = false;
    _away();
    unawaited(() async {
      try {
        if (!await windowManager.isVisible()) await showWindow();
      } catch (_) {}
    }());
  }

  events.listen(
    (event) {
      switch (event.kind) {
        case linux_tray.UiTrayEventKind.activate:
          showWindow();
        case linux_tray.UiTrayEventKind.item:
          _chosen(event.key, quit);
      }
    },
    onError: (Object e, StackTrace stack) {
      ui.PlatformDispatcher.instance.onError?.call(
        'the tray icon\'s events failed: $e',
        stack,
      );
      ended();
    },
    onDone: ended,
    cancelOnError: true,
  );
}

/// The tray menu's entry [key] was chosen.
void _chosen(String key, Future<void> Function() quit) {
  switch (key) {
    case 'open':
      showWindow();
    case 'quit':
      quit();
  }
}

class _TrayWatcher with TrayListener {
  _TrayWatcher(this.quit);
  final Future<void> Function() quit;

  @override
  void onTrayIconMouseDown() => showWindow();

  @override
  void onTrayIconRightMouseDown() {
    // Windows closes the menu on a click elsewhere only when the application is in front.
    // ignore: deprecated_member_use
    trayManager.popUpContextMenu(bringAppToFront: Platform.isWindows);
  }

  @override
  void onTrayMenuItemClick(MenuItem menuItem) =>
      _chosen(menuItem.key ?? '', quit);
}

/// What this copy wrote to ask the copy already running to show its window ([onlyCopy]),
/// to know its answer ([otherCopyAnswered]); null when it asked nothing.
String? _showAsked;

/// Makes this the only copy of the application on [dataDir], where two copies of one
/// device would each write its state. Returns false when another copy runs there: that
/// one is asked to show its window, and this one should quit before showing its own, once
/// that one answered ([otherCopyAnswered]). With [wait], another copy is given that long to
/// quit first (it is starting this one again).
Future<bool> onlyCopy(String dataDir, {Duration wait = Duration.zero}) async {
  final folder = Directory('$dataDir/window');
  await folder.create(recursive: true);
  final running = await File('${folder.path}/running')
      .open(mode: FileMode.append);
  final until = DateTime.now().add(wait);
  while (true) {
    try {
      // The system lets go of the lock when this copy ends, however it ends.
      await running.lock(FileLock.exclusive);
      break;
    } on FileSystemException {
      if (DateTime.now().isBefore(until)) {
        await Future<void>.delayed(const Duration(milliseconds: 200));
        continue;
      }
    }
    await running.close();
    final asked = '${DateTime.now().microsecondsSinceEpoch}';
    await File('${folder.path}/show').writeAsString(asked);
    _showAsked = asked;
    return false;
  }
  _running = running;
  await sayAnswers(folder);
  watchForShow(
    folder,
    () {
      showWindow();
      answerShow(folder);
    },
    (error) =>
        noteAppError(dataDir, 'watching for another copy failed: $error', null),
  );
  return true;
}

/// Says, in [folder], that the copy running there answers when asked to show its window
/// ([answerShow]): copies from before that never do, and one started after them must not
/// take their silence for being stuck. Written by every copy that runs, before it watches.
/// The file stays locked while this copy runs: a copy from before, run on the folder later
/// (an older version installed again, or one an update undid), leaves the file a newer copy
/// wrote, and the lock tells that no copy that answers runs now (audit 21-Dec, BA105).
@visibleForTesting
Future<RandomAccessFile?> sayAnswers(Directory folder) async {
  RandomAccessFile? file;
  try {
    file = await File('${folder.path}/answers').open(mode: FileMode.write);
    await file.writeString('shown');
    await file.flush();
    await file.lock(FileLock.exclusive);
    _answering = file;
    return file;
  } on Exception {
    // A copy that cannot say so is taken for one from before: the other quits quietly,
    // as all did then.
    await file?.close().catchError((Object _) => file!);
    return null;
  }
}

/// The locked `answers` file of [sayAnswers], kept open while this copy runs.
@pragma('vm:entry-point')
// ignore: unused_element
RandomAccessFile? _answering;

/// Whether a copy that answers holds the `answers` file in [folder] ([sayAnswers]).
Future<bool> _answersHeld(Directory folder) async {
  RandomAccessFile? file;
  try {
    file = await File('${folder.path}/answers').open(mode: FileMode.append);
    await file.lock(FileLock.exclusive);
    await file.unlock();
    return false;
  } on FileSystemException {
    return true;
  } finally {
    await file?.close().catchError((Object _) => file!);
  }
}

/// Tells the copy that asked this one to show its window that it did: what it wrote in
/// `show`, written back in `shown`. A copy that cannot answer (its window's thread stuck)
/// leaves the other to say so. A failure to answer is let go: the other copy then says
/// that this one did not answer, which is all it can say.
@visibleForTesting
Future<void> answerShow(Directory folder) async {
  try {
    final asked = await File('${folder.path}/show').readAsString();
    await File('${folder.path}/shown').writeAsString(asked);
  } on Exception {
    // Nothing to answer, or no writing there.
  }
}

/// After [onlyCopy] found another copy running on [dataDir]: whether it answered, within
/// [within], that it showed its window. One stuck answers nothing, and this copy then says
/// so rather than quitting with nothing seen.
Future<bool> otherCopyAnswered(
  String dataDir, {
  Duration within = const Duration(seconds: 5),
  @visibleForTesting String? asked,
  @visibleForTesting Future<bool> Function(Directory folder)? answersHeld,
}) async {
  final token = asked ?? _showAsked;
  if (token == null) return true;
  // A copy from before answers were asked for ([sayAnswers]) shows its window and says
  // nothing: it answered all it could (an update installed under a copy that runs). So
  // does one from before run after a newer one, which left its file: nobody holds it.
  final folder = Directory('$dataDir/window');
  try {
    if (!await File('${folder.path}/answers').exists()) return true;
    if (!await (answersHeld ?? _answersHeld)(folder)) return true;
  } on Exception {
    return true;
  }
  final shown = File('$dataDir/window/shown');
  final until = DateTime.now().add(within);
  while (true) {
    try {
      if (await shown.readAsString() == token) return true;
    } on Exception {
      // Not answered yet.
    }
    if (!DateTime.now().isBefore(until)) return false;
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }
}

/// Calls [show] whenever another copy writes the `show` file in [folder]. When the watch
/// fails (the system's limit of watchers, or the folder gone) the error goes to [failed]
/// and the watch is made again after [retry], which doubles up to [longest] while it
/// keeps failing: a copy that stopped listening would not show its window when another
/// is started. A request written while the watch was down is answered when it is made
/// again. The result ends the watch. [watch] stands in for the system's watch in tests,
/// and [known] tells them when the request already there (none, or one answered before) is
/// known: one written after that is new.
@visibleForTesting
void Function() watchForShow(
  Directory folder,
  void Function() show,
  void Function(Object error) failed, {
  Duration retry = const Duration(seconds: 2),
  Duration longest = const Duration(minutes: 1),
  Stream<FileSystemEvent> Function(Directory folder)? watch,
  void Function()? known,
}) {
  StreamSubscription<FileSystemEvent>? watching;
  Timer? waiting;
  var ended = false;
  var delay = retry;
  var armedAt = DateTime.now();
  final request = File('${folder.path}/show');

  // The request as last answered: its time as the file system keeps it (to the second on
  // some) and what it says, which its writer makes new each time. Compared with that, and
  // not with the clock, a request is told whatever the resolution of the file's time.
  String? answered;
  Future<String?> signature() async {
    try {
      final time = (await request.lastModified()).microsecondsSinceEpoch;
      return '$time|${await request.readAsString()}';
    } on Exception {
      // No request, or no reading of it.
      return null;
    }
  }

  Future<void> settled = signature().then((now) {
    answered = now;
    known?.call();
  });

  Future<void> answerMissed() async {
    await settled;
    final now = await signature();
    if (ended || now == null || now == answered) return;
    answered = now;
    show();
  }

  void arm() {
    if (ended) return;
    armedAt = DateTime.now();

    void lost(Object error) {
      watching?.cancel();
      watching = null;
      if (ended || waiting != null) return;
      failed(error);
      // A watch that held for a while starts the delays again.
      if (DateTime.now().difference(armedAt) > longest) delay = retry;
      waiting = Timer(delay, () {
        waiting = null;
        delay = delay * 2 > longest ? longest : delay * 2;
        arm();
        unawaited(answerMissed());
      });
    }

    try {
      final events = watch != null
          ? watch(folder)
          : folder.watch(
              events: FileSystemEvent.create | FileSystemEvent.modify,
            );
      watching = events
          .where((event) => event.path.endsWith('show'))
          .listen(
            (_) {
              show();
              settled = settled.then((_) => signature()).then((now) {
                answered = now ?? answered;
              });
            },
            onError: lost,
            onDone: () => lost('the watch ended'),
            cancelOnError: true,
          );
    } on Object catch (error) {
      lost(error);
    }
  }

  arm();
  return () {
    ended = true;
    waiting?.cancel();
    watching?.cancel();
  };
}

/// The locked file that says this copy runs, kept open while it does: a file nothing
/// holds gets closed, and the lock goes with it. Nothing reads it, so the release build
/// would drop it without the pragma.
@pragma('vm:entry-point')
// ignore: unused_element
RandomAccessFile? _running;

/// Brings the window back from the tray, or from behind others, and gives it the focus.
Future<void> showWindow() async {
  if (await windowManager.isMinimized()) await windowManager.restore();
  await windowManager.show();
  await windowManager.focus();
  windowShown.value = true;
}

/// Shows the window if it is hidden in the tray, so a call ringing there is seen.
Future<void> showIfHidden() async {
  if (!_inTray || await windowManager.isVisible()) return;
  await showWindow();
}

/// Hides the window, the application going on in the tray. On macOS it leaves full screen
/// first, or its empty space would stay behind.
Future<void> _hideWindow() async {
  if (_fullScreen.value) {
    final left = Completer<void>();
    void check() {
      if (!_fullScreen.value && !left.isCompleted) left.complete();
    }

    _fullScreen.addListener(check);
    await windowManager.setFullScreen(false);
    await left.future.timeout(const Duration(seconds: 2), onTimeout: () {});
    _fullScreen.removeListener(check);
  }
  await windowManager.hide();
  windowShown.value = false;
}

/// Whether the macOS window is in full screen, where the traffic lights hide.
final _fullScreen = ValueNotifier(false);

class _FullScreenWatcher with WindowListener {
  @override
  void onWindowEnterFullScreen() => _fullScreen.value = true;

  @override
  void onWindowLeaveFullScreen() => _fullScreen.value = false;
}

/// Fills the screen with the window, or brings it back.
Future<void> setWindowFullScreen(bool on) async {
  if (await windowManager.isFullScreen() != on) {
    await windowManager.setFullScreen(on);
  }
}

Future<void> _toggleMaximized() async {
  if (await windowManager.isMaximized()) {
    await windowManager.unmaximize();
  } else {
    await windowManager.maximize();
  }
}

/// A header that works as the window's title bar: dragging its empty parts moves the
/// window and a double click maximizes it. The window buttons go at the end of [children];
/// on macOS the start leaves room for the traffic lights.
class TitleBar extends StatelessWidget {
  const TitleBar({
    super.key,
    required this.children,
    this.height = 40,
    this.padding = const EdgeInsets.only(left: 14, right: 8),
  });

  final List<Widget> children;
  final double height;
  final EdgeInsets padding;

  @override
  Widget build(BuildContext context) {
    final c = context.fg;
    return Container(
      height: height,
      decoration: BoxDecoration(
        // The grey of the side columns, so the bar reads as the window's frame.
        color: c.bg1,
        border: Border(bottom: BorderSide(color: c.border)),
      ),
      child: Stack(
        fit: StackFit.expand,
        children: [
          if (ownTitleBar)
            Positioned.fill(
              child: GestureDetector(
                behavior: HitTestBehavior.opaque,
                onPanStart: (_) => windowManager.startDragging(),
                onDoubleTap: _toggleMaximized,
              ),
            ),
          ValueListenableBuilder(
            valueListenable: _fullScreen,
            builder: (context, fullScreen, _) => Padding(
              // Room for the traffic lights, except in full screen.
              padding: padding.copyWith(
                left: padding.left + (onMacOS && !fullScreen ? 70 : 0),
              ),
              child: Row(
                children: [
                  ...children,
                  if (ownTitleBar && !onMacOS) const WindowButtons(),
                ],
              ),
            ),
          ),
        ],
      ),
    );
  }
}

/// Minimize, maximize or restore, and close, for Windows and Linux.
class WindowButtons extends StatefulWidget {
  const WindowButtons({super.key});

  @override
  State<WindowButtons> createState() => _WindowButtonsState();
}

class _WindowButtonsState extends State<WindowButtons> with WindowListener {
  bool _maximized = false;

  @override
  void initState() {
    super.initState();
    windowManager.addListener(this);
    windowManager.isMaximized().then((m) {
      if (mounted) setState(() => _maximized = m);
    });
  }

  @override
  void dispose() {
    windowManager.removeListener(this);
    super.dispose();
  }

  @override
  void onWindowMaximize() => setState(() => _maximized = true);

  @override
  void onWindowUnmaximize() => setState(() => _maximized = false);

  @override
  Widget build(BuildContext context) {
    final c = context.fg;
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        Container(
          width: 1,
          height: 18,
          color: c.border,
          margin: const EdgeInsets.only(left: 10, right: 6),
        ),
        _Button(
          icon: Ic.minimize,
          tip: l10n.windowMinimize,
          onTap: windowManager.minimize,
        ),
        const SizedBox(width: 4),
        _Button(
          icon: _maximized ? Ic.restore : Ic.maximize,
          tip: _maximized ? l10n.windowRestore : l10n.windowMaximize,
          onTap: _toggleMaximized,
        ),
        const SizedBox(width: 4),
        _Button(
          icon: Ic.close,
          tip: l10n.commonClose,
          onTap: windowManager.close,
          danger: true,
        ),
      ],
    );
  }
}

class _Button extends StatelessWidget {
  const _Button({
    required this.icon,
    required this.tip,
    required this.onTap,
    this.danger = false,
  });

  final Ic icon;
  final String tip;
  final VoidCallback onTap;
  final bool danger;

  @override
  Widget build(BuildContext context) {
    final c = context.fg;
    return Pressable(
      onTap: onTap,
      tooltip: tip,
      builder: (context, hovered) => AnimatedContainer(
        duration: const Duration(milliseconds: 140),
        width: 30,
        height: 28,
        alignment: Alignment.center,
        decoration: BoxDecoration(
          color: hovered ? (danger ? c.redSolid : c.hover) : null,
          borderRadius: BorderRadius.circular(999),
        ),
        child: FgIcon(
          icon,
          size: 14,
          color: hovered ? (danger ? Colors.white : c.fg) : c.fg2,
        ),
      ),
    );
  }
}
