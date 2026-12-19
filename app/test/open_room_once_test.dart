// A room opened twice in a row (a double click) is opened once, a room opened while
// another is on its way keeps the window, and the rooms are entered one after another, so
// this device ends in the room the window shows.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';

import 'fake_room.dart';

/// The core's side: each join is noted and waits for the test to answer it; what else is
/// asked fails as with no core.
class FakeCore implements RustLibApi {
  final joins = <String, Completer<void>>{};
  final joined = <String>[];

  @override
  Future<void> crateApiAppJoinRoom({
    required String groupId,
    required String voice,
  }) {
    joined.add(groupId);
    return (joins[groupId] = Completer()).future;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

final core = FakeCore();

/// A call whose end waits for the test, as a close that hangs.
class SlowStop extends Call {
  SlowStop() : super(group: 'g', me: 'me');
  final stopped = Completer<void>();

  @override
  Future<void> stop() => stopped.future;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: core));
  setUp(() {
    core.joins.clear();
    core.joined.clear();
  });

  test('a room opened again while it opens is opened once', () async {
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    final first = state.openRoom('h').catchError((_) {});
    final second = state.openRoom('h').catchError((_) {});
    await pumpEventQueue();
    core.joins['h']!.complete();
    await Future.wait([first, second]);
    expect(core.joined, ['h']);
    expect(state.played.where((s) => s == UiSound.join), hasLength(1));
    expect(state.roomState.roomGroup, 'h');
  });

  test(
    'a room that could not be entered leaves alone the one opened since',
    () async {
      final state = fakeRoom(people: 2)..soundServer = () async => false;
      final first = state.openRoom('h').catchError((_) {});
      await pumpEventQueue();
      final second = state.openRoom('k').catchError((_) {});
      await pumpEventQueue();
      expect(state.roomState.roomGroup, 'k');
      // The first room was full: the window stays on the second, which is entered next.
      core.joins['h']!.completeError(
        'that voice room is full: 8 people at most',
      );
      await first;
      expect(state.roomState.roomGroup, 'k');
      await pumpEventQueue();
      core.joins['k']!.complete();
      await second;
      expect(core.joined, ['h', 'k']);
      expect(state.roomState.roomGroup, 'k');
    },
  );

  test('a room opened while the last call still ends is the one entered '
      '(audit 19-Dec BA1)', () async {
    final slow = SlowStop();
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    state.callState.call = slow;
    final a = state.openRoom('a').catchError((_) {});
    await pumpEventQueue();
    final b = state.openRoom('b').catchError((_) {});
    await pumpEventQueue();
    // No join goes out before the call this device was in has ended.
    expect(core.joined, isEmpty);
    slow.stopped.complete();
    await pumpEventQueue();
    // The first room was left for the second before it was entered: only that one is.
    expect(core.joined, ['b']);
    core.joins['b']!.complete();
    await Future.wait([a, b]);
    expect(core.joined, ['b']);
    expect(state.roomState.roomGroup, 'b');
  });

  test('a room opened while another is being entered is entered after it, '
      'even the one this device was in', () async {
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    final h = state.openRoom('h').catchError((_) {});
    await pumpEventQueue();
    expect(core.joined, ['h']);
    // Back to the room this device was in before 'h' is entered.
    final g = state.openRoom('g').catchError((_) {});
    await pumpEventQueue();
    expect(core.joined, ['h']);
    core.joins['h']!.complete();
    await pumpEventQueue();
    // 'h' took this device out of 'g': it goes back in, after.
    expect(core.joined, ['h', 'g']);
    core.joins['g']!.complete();
    await Future.wait([h, g]);
    expect(state.roomState.roomGroup, 'g');
  });
}
