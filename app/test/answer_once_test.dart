// A call answered twice in a row (a double click on Accept) is answered once.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';

import 'fake_room.dart';

/// The core's side: answers are noted and wait for [answer]; what else is asked fails as
/// with no core.
class FakeCore implements RustLibApi {
  final accepted = <String>[];
  Completer<void> answer = Completer();

  @override
  Future<void> crateApiAppAcceptCall({required String groupId}) {
    accepted.add(groupId);
    return answer.future;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

final core = FakeCore();

UiCall _ringing() => UiCall(
  groupId: 'call',
  with_: other(0),
  outgoing: false,
  phase: UiCallPhase.incoming,
  sinceMs: DateTime.now().millisecondsSinceEpoch,
  members: [other(0)],
  adding: const [],
  away: const [],
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: core));

  test(
    'a call answered again while its answer goes is answered once',
    () async {
      final state = fakeRoom(people: 2);
      final call = _ringing();
      final first = state.acceptCall(call).catchError((_) {});
      final second = state.acceptCall(call).catchError((_) {});
      core.answer.complete();
      await Future.wait([first, second]);
      expect(core.accepted, ['call']);
      expect(state.played.where((s) => s == UiSound.join), hasLength(1));

      // Answered and over, the same call can be answered again.
      core.answer = Completer()..complete();
      await state.acceptCall(call).catchError((_) {});
      expect(core.accepted, ['call', 'call']);
    },
  );
}
