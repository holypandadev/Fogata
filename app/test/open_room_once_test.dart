// A room opened twice in a row (a double click) is opened once, a room opened while
// another is on its way keeps the window, and the rooms are entered one after another, so
// this device ends in the room the window shows.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';
import 'package:fogata/src/state/navigation.dart';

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
    asked.add('join $groupId');
    return (joins[groupId] = Completer()).future;
  }

  /// Ends a direct call, once the test lets it.
  Completer<void>? ending;

  @override
  Future<void> crateApiAppEndCall({required String groupId}) async {
    asked.add('end $groupId');
    await ending?.future;
  }

  /// Holds the next reading of a room, which fails as with no core.
  Completer<void>? reading;

  @override
  Future<UiRoom?> crateApiAppRoom({
    required String groupId,
    required String voice,
  }) async {
    final held = reading;
    reading = null;
    await held?.future;
    throw UnimplementedError('room');
  }

  /// Every join and leave asked, in turn.
  final asked = <String>[];

  @override
  Future<void> crateApiAppLeaveRoom({required String groupId}) async {
    asked.add('leave $groupId');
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

/// A direct call under way.
const talking = UiCall(
  groupId: 'c',
  with_: me,
  outgoing: true,
  phase: UiCallPhase.connected,
  sinceMs: 0,
  members: [me],
  adding: [],
  away: [],
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: core));
  setUp(() {
    core.joins.clear();
    core.joined.clear();
    core.asked.clear();
    core.ending = null;
    core.reading = null;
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

  test('a room left while it is still being opened is not entered '
      '(audit 21-Dec BA102)', () async {
    final slow = SlowStop();
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    state.callState.call = slow;
    final a = state.openRoom('a').catchError((_) {});
    await pumpEventQueue();
    expect(state.roomState.roomGroup, 'a');
    // Left while the call this device was in still ends: no join goes out after.
    final left = state.leaveRoom().catchError((_) {});
    slow.stopped.complete();
    await Future.wait([a, left]);
    expect(core.joined, isEmpty);
    expect(state.roomState.roomGroup, isNull);
    // Out of the room it was in too, whose call ended to open the other.
    expect(core.asked, ['leave g', 'leave a']);
  });

  test('a call that cannot be answered while a room opens leaves the window on '
      'the room this device is in (audit 21-Dec BA201)', () async {
    final slow = SlowStop();
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    state.callState.call = slow;
    final a = state.openRoom('a').catchError((_) {});
    await pumpEventQueue();
    expect(state.roomState.roomGroup, 'a');
    // The core's side says no to the answer, as with no core.
    final answered = state
        .acceptCall(
          const UiCall(
            groupId: 'c',
            with_: me,
            outgoing: false,
            phase: UiCallPhase.incoming,
            sinceMs: 0,
            members: [me],
            adding: [],
            away: [],
          ),
        )
        .catchError((_) {});
    slow.stopped.complete();
    await Future.wait([a, answered]);
    expect(core.joined, isEmpty);
    expect(state.roomState.roomGroup, 'g');
  });

  test(
    'a room opened from a direct call, and another before that call has ended: '
    'the second keeps the window (audit 22-Dec M4)',
    () async {
      final state = fakeRoom(people: 2)..soundServer = () async => false;
      state.callState.calls = [talking];
      core.ending = Completer();
      final a = state.openRoom('a').catchError((_) {});
      await pumpEventQueue();
      // The call is over for the second, which does not wait for the core's answer.
      state.callState.calls = [];
      final b = state.openRoom('b').catchError((_) {});
      await pumpEventQueue();
      expect(state.roomState.roomGroup, 'b');
      core.ending!.complete();
      await pumpEventQueue();
      expect(state.roomState.roomGroup, 'b');
      core.joins['b']!.complete();
      await Future.wait([a, b]);
      expect(core.joined, ['b']);
      expect(state.roomState.roomGroup, 'b');
    },
  );

  test(
    'a room that cannot be entered goes back to the one entered while it was '
    'being opened (audit 22-Dec M5)',
    () async {
      final state = fakeRoom(people: 2)..soundServer = () async => false;
      // From the friends' page, not from a room.
      state.nav.page = Screen.home;
      state.nav.selectedGroup = null;
      final g = state.openRoom('g', voice: 'other').catchError((_) {});
      await pumpEventQueue();
      final k = state.openRoom('k').catchError((_) {});
      core.joins['g']!.complete();
      await pumpEventQueue();
      core.joins['k']!.completeError(
        'that voice room is full: 8 people at most',
      );
      await Future.wait([g, k]);
      expect(core.joined, ['g', 'k']);
      expect(state.nav.page, Screen.room);
      expect(state.roomState.roomGroup, 'g');
      expect(state.nav.selectedGroup, 'g');
    },
  );

  test('a call that cannot be answered just after a room was entered leaves '
      'that room with its call (audit 23-Dec)', () async {
    // The room's call is tried once the sound server was asked for.
    var tried = 0;
    final state = fakeRoom(people: 2)
      ..soundServer = () async {
        tried++;
        return false;
      };
    final g = state.openRoom('g', voice: 'other').catchError((_) {});
    await pumpEventQueue();
    final reading = core.reading = Completer();
    core.joins['g']!.complete();
    await pumpEventQueue();
    expect(core.reading, isNull);
    expect(tried, 0);
    final answered = state
        .acceptCall(
          const UiCall(
            groupId: 'c',
            with_: me,
            outgoing: false,
            phase: UiCallPhase.incoming,
            sinceMs: 0,
            members: [me],
            adding: [],
            away: [],
          ),
        )
        .catchError((_) {});
    await pumpEventQueue();
    reading.complete();
    await Future.wait([g, answered]);
    await pumpEventQueue();
    expect(state.roomState.roomGroup, 'g');
    expect(tried, 1);
  });

  test('a room left while its join is on its way is left after it '
      '(audit 21-Dec BA102)', () async {
    final state = fakeRoom(people: 2)..soundServer = () async => false;
    final h = state.openRoom('h').catchError((_) {});
    await pumpEventQueue();
    expect(core.asked, ['join h']);
    final left = state.leaveRoom().catchError((_) {});
    await pumpEventQueue();
    // The leave waits for the join already sent, so the core ends out of the room.
    expect(core.asked, ['join h']);
    core.joins['h']!.complete();
    await Future.wait([h, left]);
    expect(core.asked, ['join h', 'leave h']);
    expect(state.roomState.roomGroup, isNull);
  });
}
