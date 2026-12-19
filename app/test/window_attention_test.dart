// With no tray icon to mark, the window itself asks the desktop for attention while news
// came while it was minimized, and stops once it shows again.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/rust/api/tray.dart';
import 'package:fogata/src/window.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  Future<void> quit() async {}

  test('no tray icon: the window is marked while news waits', () async {
    expect(hasTray, isFalse);
    final asked = <bool>[];
    Future<void> ask(bool on) async => asked.add(on);

    await askAttention(0, ask: ask);
    expect(asked, isEmpty);
    await askAttention(2, ask: ask);
    expect(asked, [true]);
    // More news keeps the mark; it is not asked again.
    await askAttention(3, ask: ask);
    expect(asked, [true]);
    // The window shows: the count is 0 and the mark goes.
    await askAttention(0, ask: ask);
    expect(asked, [true, false]);
    await askAttention(0, ask: ask);
    expect(asked, [true, false]);
  });

  test('with a tray icon the window is not marked; the icon is', () async {
    final asked = <bool>[];
    Future<void> ask(bool on) async => asked.add(on);
    final events = StreamController<UiTrayEvent>();
    followLinuxTray(events.stream, quit);
    expect(hasTray, isTrue);
    await askAttention(4, ask: ask);
    expect(asked, isEmpty);

    // The icon goes away while news waits: the next news marks the window, and the
    // window shown clears it.
    await events.close();
    await pumpEventQueue();
    expect(hasTray, isFalse);
    await askAttention(5, ask: ask);
    expect(asked, [true]);
    await askAttention(0, ask: ask);
    expect(asked, [true, false]);
  });
}
