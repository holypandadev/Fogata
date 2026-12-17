// An older answer for the friends list that comes last does not put back what changed
// since, and a list that cannot be read is noted once until it is read again.

import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';

import 'fake_room.dart';

/// The core's side: each ask for the friends waits for the test to answer it.
class FakeCore implements RustLibApi {
  final asks = <Completer<List<UiFriend>>>[];

  @override
  Future<List<UiFriend>> crateApiAppFriends() {
    final ask = Completer<List<UiFriend>>();
    asks.add(ask);
    return ask.future;
  }

  @override
  Future<UiRequests> crateApiAppRequests() async =>
      const UiRequests(incoming: [], outgoing: []);

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

final core = FakeCore();

UiFriend _friend(int i) => UiFriend(
  person: other(i),
  fingerprint: 'AB0C D0EF 9PLD 3VH$i',
  presence: UiPresence.online,
  delivered: true,
);

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: core));

  test('the newest answer for the friends stays', () async {
    final state = fakeRoom(people: 1);
    final older = state.refreshFriends();
    final newer = state.refreshFriends();
    await pumpEventQueue();
    core.asks[1].complete([_friend(0), _friend(1)]);
    await newer;
    core.asks[0].complete([_friend(0)]);
    await older;
    expect(state.contacts.friends.map((f) => f.person.id), [
      other(0).id,
      other(1).id,
    ]);
  });

  test('a list that cannot be read is noted once, until it is read', () async {
    final printed = <String>[];
    final print = debugPrint;
    debugPrint = (message, {wrapWidth}) => printed.add(message ?? '');
    addTearDown(() => debugPrint = print);
    core.asks.clear();
    final state = fakeRoom(people: 1);
    for (var i = 0; i < 3; i++) {
      final asked = state.refreshFriends();
      await pumpEventQueue();
      core.asks.last.completeError(StateError('the core is away'));
      await asked;
    }
    expect(state.unreadLists, {'friends'});
    expect(printed.where((line) => line.contains('friends')), hasLength(1));
    final asked = state.refreshFriends();
    await pumpEventQueue();
    core.asks.last.complete([_friend(0)]);
    await asked;
    expect(state.unreadLists, isEmpty);
  });
}
