// What came while the window was hidden is counted for the tray icon, the others'
// messages in group rooms too, and Linux's icon takes a red dot for it.

import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/moving.dart' show windowFocused;
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/shown.dart';
import 'package:fogata/src/window.dart';

const marta = UiPerson(
  id: 'marta',
  name: 'Marta',
  short: '7Q4M·K2XR',
  avatar: UiAvatar(preset: 1),
);

UiEvent _line(String id, {String voice = 'v1', bool mine = false}) => UiEvent(
  kind: UiEventKind.room,
  group: 'g',
  voice: voice,
  room: UiRoomChange(
    kind: UiRoomChangeKind.chat,
    device: mine ? 'me' : 'ana',
    onPurpose: false,
    chat: UiChatLine(
      id: id,
      sender: mine ? 'me' : 'ana',
      nick: mine ? 'Me' : 'Ana',
      text: 'hola',
      timestampMs: 1000,
      mine: mine,
    ),
    fileSize: 0,
    startedMs: 0,
  ),
  received: 0,
  total: 0,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('the others\' room messages while hidden count, once each', () {
    final state = AppState('/nonexistent/fogata-hidden-room-test')
      ..followNewWhileHidden();
    addTearDown(() => windowShown.value = true);
    expect(newWhileHidden.value, 0);
    // Seen while the window shows: nothing to count.
    state.onEvent(_line('a'));
    expect(newWhileHidden.value, 0);

    windowShown.value = false;
    state.onEvent(_line('b'));
    expect(newWhileHidden.value, 1);
    // The same message again (the room read again) counts once.
    state.onEvent(_line('b'));
    expect(newWhileHidden.value, 1);
    // This device's own does not count; another voice room's does.
    state.onEvent(_line('c', mine: true));
    expect(newWhileHidden.value, 1);
    state.onEvent(_line('d', voice: 'v2'));
    expect(newWhileHidden.value, 2);

    // Shown again: the count goes, and the next time starts from nothing.
    windowShown.value = true;
    expect(newWhileHidden.value, 0);
    windowShown.value = false;
    expect(newWhileHidden.value, 0);
    state.onEvent(_line('e'));
    expect(newWhileHidden.value, 1);
  });

  test(
    'on Wayland, a window without the focus and no tray icon counts too',
    () {
      // Wayland tells nobody a window was minimized: there the focus says it.
      final state = AppState('/nonexistent/fogata-hidden-wayland-test')
        ..followNewWhileHidden();
      minimizeUntold = true;
      addTearDown(() {
        minimizeUntold = false;
        windowFocused.value = true;
        windowShown.value = true;
      });
      windowFocused.value = true;
      state.onEvent(_line('w1'));
      expect(newWhileHidden.value, 0);
      windowFocused.value = false;
      expect(windowAway.value, isTrue);
      state.onEvent(_line('w2'));
      expect(newWhileHidden.value, 1);
      // Back in the window: seen.
      windowFocused.value = true;
      expect(newWhileHidden.value, 0);
      // Elsewhere, where minimizing is told, the focus alone counts nothing.
      minimizeUntold = false;
      windowFocused.value = false;
      expect(windowAway.value, isFalse);
      state.onEvent(_line('w3'));
      expect(newWhileHidden.value, 0);
    },
  );

  test('on Wayland, the chat shown in a window without the focus is not read, '
      'tray icon or not (audit 21-Dec UI101)', () {
    final state = AppState('/nonexistent/fogata-hidden-reading-test');
    followAway();
    minimizeUntold = true;
    addTearDown(() {
      minimizeUntold = false;
      windowFocused.value = true;
      windowShown.value = true;
      state.nav.page = Screen.home;
    });
    state.direct.open = 'marta';
    state.nav.page = Screen.direct;
    windowFocused.value = true;
    expect(state.direct.reading('marta'), isTrue);
    // Minimized: Wayland says only that the focus went.
    windowFocused.value = false;
    expect(windowAway.value, isTrue);
    expect(state.direct.reading('marta'), isFalse);
    windowFocused.value = true;
    expect(state.direct.reading('marta'), isTrue);
    // Elsewhere, where minimizing is told, a window without the focus is still read.
    minimizeUntold = false;
    windowFocused.value = false;
    expect(state.direct.reading('marta'), isTrue);
  });

  test('only the news that came after a moment counts', () {
    final state = AppState('/nonexistent/fogata-hidden-test')
      ..contacts.friends = [
        const UiFriend(
          person: marta,
          fingerprint: '7Q4M K2XR',
          presence: UiPresence.online,
          delivered: true,
        ),
      ]
      ..notices.missedCalls['marta'] = 1000
      ..notices.firewallCommand = 'sudo ufw allow 4001'
      ..notices.firewallSinceMs = 3000;
    // The firewall's command is the computer's, not news.
    expect(state.notices.cameAfter(500), 1);
    expect(state.notices.cameAfter(1000), 0);
    state.contacts.requests = const UiRequests(
      incoming: [
        UiRequest(
          person: UiPerson(
            id: 'leo',
            name: 'Leo',
            short: '3H8N·W5PA',
            avatar: UiAvatar(preset: 2),
          ),
          fingerprint: '3H8N W5PA',
          sinceMs: 2000,
        ),
      ],
      outgoing: [],
    );
    expect(state.notices.cameAfter(1000), 1);
  });

  test('the dot sits in the lower right corner, the rest as it was', () {
    const side = 32;
    final plain = Uint8List.fromList(List.filled(side * side * 4, 0x80));
    final dotted = withNewDot(side, side, plain);
    List<int> at(int x, int y) =>
        dotted.sublist((y * side + x) * 4, (y * side + x) * 4 + 4);
    expect(at(side - 4, side - 4), [0xDA, 0x2F, 0x35, 0xFF]);
    expect(at(2, 2), [0x80, 0x80, 0x80, 0x80]);
    // The icon itself is left as it was.
    expect(plain.every((b) => b == 0x80), isTrue);
  });
}
