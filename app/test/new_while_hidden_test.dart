// What came while the window was hidden is counted for the tray icon, and Linux's icon
// takes a red dot for it.

import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/window.dart';

const marta = UiPerson(
  id: 'marta',
  name: 'Marta',
  short: '7Q4M·K2XR',
  avatar: UiAvatar(preset: 1),
);

void main() {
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
