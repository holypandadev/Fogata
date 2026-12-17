import 'dart:async';

import 'piece.dart';

/// Something said in passing at the bottom of the window.
class Toast {
  Toast(this.text, {this.error = false, this.path, this.long = false});
  final String text;
  final bool error;

  /// Something to read, said once: it stays as long as one with a file.
  final bool long;

  /// A file the toast is about: it can be shown in its folder, and its path copied.
  final String? path;
  final int id = _next++;
  static int _next = 0;

  /// Fading out, about to be removed.
  bool leaving = false;
}

/// The toasts shown at the bottom of the window. Only they build again when one comes or
/// goes.
class ToastBoard extends Piece {
  final List<Toast> list = [];

  /// At most this many at once, the oldest going for a new one: more would climb past the
  /// top of the window, and many may come at once from others (requests, invitations).
  static const maxShown = 4;

  /// The toasts' timers, to stop with the window.
  final Set<Timer> _timers = {};

  /// Runs [then] after [wait], unless the window goes first.
  void _after(Duration wait, void Function() then) {
    late final Timer timer;
    timer = Timer(wait, () {
      _timers.remove(timer);
      then();
    });
    _timers.add(timer);
  }

  /// Toasts said while the splash shows wait for the main window ([release]): in the
  /// small splash they were cut short, and most were gone before the main window came.
  bool _held = false;
  final List<Toast> _waiting = [];

  /// Keeps what is said from showing until [release].
  void hold() => _held = true;

  /// Shows what was said while held, each for its whole time from now.
  void release() {
    if (!_held) return;
    _held = false;
    final waiting = [..._waiting];
    _waiting.clear();
    waiting.forEach(_show);
  }

  void say(String text, {bool error = false, String? path, bool long = false}) {
    final toast = Toast(text, error: error, path: path, long: long);
    if (_held) {
      _waiting.add(toast);
      if (_waiting.length > maxShown) _waiting.removeAt(0);
      return;
    }
    _show(toast);
  }

  void _show(Toast toast) {
    final error = toast.error;
    final path = toast.path;
    list.add(toast);
    while (list.length > maxShown) {
      list.removeAt(0);
    }
    changed();
    // One with a file stays long enough to use its buttons, one to read long enough to
    // read it.
    _after(
      Duration(seconds: error ? 7 : (path != null || toast.long ? 10 : 4)),
      () {
        // Gone already, for newer ones.
        if (!list.contains(toast)) return;
        toast.leaving = true;
        changed();
        _after(const Duration(milliseconds: 260), () {
          list.remove(toast);
          changed();
        });
      },
    );
  }

  @override
  void dispose() {
    for (final t in _timers) {
      t.cancel();
    }
    super.dispose();
  }
}
