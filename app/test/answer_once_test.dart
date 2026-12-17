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

  test('a call that rings again while the last answer waits for the microphone can be answered', () async {
    core
      ..accepted.clear()
      ..answer = (Completer()..complete());
    final state = fakeRoom(people: 2)..callState.call = null;
    // Entering the call waits, as for the system's question about the microphone.
    final asking = Completer<bool>();
    state.soundServer = () => asking.future;
    final call = _ringing();
    state.callState.calls = [call];
    unawaited(state.acceptCall(call).catchError((_) {}));
    await pumpEventQueue();
    expect(core.accepted, ['call']);
    // Answered again (it rang again, say): the core is asked, not ignored.
    unawaited(state.acceptCall(call).catchError((_) {}));
    await pumpEventQueue();
    expect(core.accepted, ['call', 'call']);
    asking.complete(false);
    await pumpEventQueue();
  });
}
