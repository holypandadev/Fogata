// A room opened twice in a row (a double click) is opened once, and a room opened while
// another is on its way keeps the window.

import 'dart:async';

import 'package:flutter_test/flutter_test.dart';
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
      core.joins['k']!.complete();
      await second;
      expect(state.roomState.roomGroup, 'k');
      // The first room was full: the window stays on the second.
      core.joins['h']!.completeError(
        'that voice room is full: 8 people at most',
      );
      await first;
      expect(core.joined, ['h', 'k']);
      expect(state.roomState.roomGroup, 'k');
    },
  );
}
