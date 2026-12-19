// The Linux tray icon's clicks: should their stream end or fail, or the icon not be shown
// again, the window no longer counts on the icon to come back.

import 'dart:async';
import 'dart:ui';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/rust/api/tray.dart';
import 'package:fogata/src/window.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  Future<void> quit() async {}

  test('the window stops counting on the icon when its events end', () async {
    final events = StreamController<UiTrayEvent>();
    followLinuxTray(events.stream, quit);
    expect(hasTray, isTrue);
    await events.close();
    await pumpEventQueue();
    expect(hasTray, isFalse);
  });

  test(
    'a failure of the icon\'s events is noted, and the icon let go',
    () async {
      final noted = <Object>[];
      final before = PlatformDispatcher.instance.onError;
      PlatformDispatcher.instance.onError = (error, stack) {
        noted.add(error);
        return true;
      };
      addTearDown(() => PlatformDispatcher.instance.onError = before);
      final events = StreamController<UiTrayEvent>();
      followLinuxTray(events.stream, quit);
      expect(hasTray, isTrue);
      events.addError(StateError('the bus went away'));
      await pumpEventQueue();
      expect(hasTray, isFalse);
      expect(noted.single.toString(), contains('the bus went away'));
      await events.close();
    },
  );
  test('an icon that cannot be shown again lets the window quit', () async {
    final events = StreamController<UiTrayEvent>();
    followLinuxTray(events.stream, quit);
    await relabelLinuxTray(() async => true);
    expect(hasTray, isTrue);
    await relabelLinuxTray(() async => false);
    expect(hasTray, isFalse);
    await events.close();
  });

  test(
    'a mark the desktop cannot show lets the window come back and quit',
    () async {
      final events = StreamController<UiTrayEvent>();
      followLinuxTray(events.stream, quit);
      await markTray(3, linuxShow: () async => false);
      expect(hasTray, isFalse);
      await events.close();
      // Back to no mark, for the tests after this one.
      final again = StreamController<UiTrayEvent>();
      followLinuxTray(again.stream, quit);
      await markTray(0, linuxShow: () async => true);
      expect(hasTray, isTrue);
      await again.close();
    },
  );

  test('marks are shown one at a time, the latest last', () async {
    final events = StreamController<UiTrayEvent>();
    followLinuxTray(events.stream, quit);
    var count = 0;
    final shown = <int>[];
    final pending = <Completer<bool>>[];
    var running = 0, most = 0;
    Future<bool> show() async {
      running++;
      most = running > most ? running : most;
      shown.add(count);
      final done = Completer<bool>();
      pending.add(done);
      final ok = await done.future;
      running--;
      return ok;
    }

    Future<void> mark(int n) {
      count = n;
      return markTray(n, linuxShow: show);
    }

    final first = mark(1);
    final second = mark(2);
    final third = mark(0);
    await pumpEventQueue();
    expect(shown, [1]);
    pending.removeAt(0).complete(true);
    await pumpEventQueue();
    // The marks asked for meanwhile make one icon, with the latest of them.
    expect(shown, [1, 0]);
    pending.removeAt(0).complete(true);
    await Future.wait([first, second, third]);
    expect(shown, [1, 0]);
    expect(most, 1);
    expect(hasTray, isTrue);
    await events.close();
  });
}
