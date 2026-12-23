// Coming back into a room: the call's first signals from those already in it, sent as soon
// as they hear this device came in, arrive while its call is still being made.

import 'dart:async';
import 'dart:convert';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';

import 'call_net.dart';
import 'fake_time.dart';
import 'fake_room.dart';
import 'wait.dart';

/// A connection that keeps the descriptions set on it, and goes no further.
class _Connection implements RTCPeerConnection {
  final remote = <String>[];

  @override
  Function(RTCPeerConnectionState state)? onConnectionState;

  @override
  Function(RTCTrackEvent event)? onTrack;

  @override
  Function(RTCIceGatheringState state)? onIceGatheringState;

  @override
  Function(RTCIceConnectionState state)? onIceConnectionState;

  @override
  Future<void> setRemoteDescription(RTCSessionDescription description) async =>
      remote.add(description.sdp ?? '');

  @override
  Future<void> close() async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

// Device ids are hex, as long as the logs shorten them to. Ana's is the smaller: she
// offers, and this device ([_zoe]) answers and asks her for offers.
const _ana = 'a000000000000000';
const _zoe = 'f000000000000000';

/// An offer of a call's four channels, in the codecs a call keeps.
String _offer(int n) => jsonEncode({
  't': 'offer',
  'sdp': [
    'v=0',
    for (final (i, kind) in ['audio', 'video', 'video', 'audio'].indexed) ...[
      'm=$kind 9 UDP/TLS/RTP/SAVPF 96',
      kind == 'audio' ? 'a=rtpmap:96 opus/48000/2' : 'a=rtpmap:96 VP8/90000',
      'a=mid:$i',
    ],
    '',
  ].join('\r\n'),
  'n': n,
});

const _bridge = UiMediaBridge(
  host: '127.0.0.1',
  port: 3478,
  username: 'u',
  password: 'p',
);

/// The core, as far as a call the room makes asks it: the media bridge, given when the test
/// says. A call with none does not start (audit 21-Dec, BA104).
class _Core implements RustLibApi {
  Completer<UiMediaBridge> bridge = Completer();

  @override
  Future<UiMediaBridge> crateApiAppMediaBridge() => bridge.future;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  final core = _Core();
  setUpAll(() => RustLib.initMock(api: core));
  var textures = 0;
  final sent = <(String, String)>[];

  setUp(() {
    // The pictures of a participant, made ready as it comes.
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      (call) async {
        if (call.method != 'createVideoRenderer') return <String, dynamic>{};
        // Its pictures' events, which a renderer stops listening to when let go of.
        final events = EventChannel('FlutterWebRTC/Texture${++textures}');
        messenger.setMockStreamHandler(
          events,
          MockStreamHandler.inline(onListen: (_, _) {}),
        );
        addTearDown(() => messenger.setMockStreamHandler(events, null));
        return <String, dynamic>{'textureId': textures};
      },
    );
    sent.clear();
    signalsForTests = (to, message) => sent.add((to, '${message['t']}'));
  });
  tearDown(() {
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      null,
    );
    signalsForTests = null;
  });

  test(
    'offers that come while the call starts are answered once it can',
    () async {
      final call = Call(group: 'g', me: _zoe);
      // Before the call has its media bridge, and before the room says who is in it.
      await call.onSignal(_ana, _offer(1));
      // The room says Ana is in it while the call still starts: no connection is made yet.
      await call.setParticipants([_zoe, _ana]);
      await call.onSignal(_ana, _offer(2));
      expect(call.peers, isEmpty);
      expect(call.signalsWaiting, 2);
      // Started: the connection with Ana is made, and her offers are answered.
      final made = <_Connection>[];
      call
        ..bridgeForTests = _bridge
        ..connectionsForTests = () async {
          final connection = _Connection();
          made.add(connection);
          return connection;
        };
      await call.setParticipants([_zoe, _ana]);
      await until(
        () => made.length == 2 && made.every((c) => c.remote.length == 1),
        what: 'both offers taken',
      );
      expect(call.signalsWaiting, 0);
      // And she is asked for an offer at once, in case she kept a connection from before.
      expect(sent.first, (_ana, 'again'));
    },
  );

  test('signals from someone not in the room still get nothing', () async {
    final call = Call(group: 'g', me: _zoe)..bridgeForTests = _bridge;
    final made = <_Connection>[];
    call.connectionsForTests = () async {
      final connection = _Connection();
      made.add(connection);
      return connection;
    };
    await call.onSignal(_ana, _offer(1));
    // The room says who is in it, without her: what she sent goes.
    await call.setParticipants([_zoe, 'b000000000000000']);
    expect(call.signalsWaiting, 0);
    expect(call.peers.keys.toList(), ['b000000000000000']);
    expect(made, isEmpty);
  });

  test('someone who leaves while their connection is being made leaves no tries waiting', () async {
    final call = Call(group: 'g', me: _ana)..bridgeForTests = _bridge;
    await inCallTime(() async {
      final making = Completer<RTCPeerConnection>();
      var asked = false;
      call.connectionsForTests = () {
        asked = true;
        return making.future;
      };
      // Ana's id is the smaller: she offers to Zoe, and leaves while that goes on.
      final entering = call.setParticipants([_ana, _zoe]);
      await until(() => asked, what: 'a connection asked for');
      await call.participantLeft(_zoe);
      making.complete(_Connection());
      await entering;
      expect(call.peers, isEmpty);
    }, stop: call.stop);
  });

  test(
    "signals that come before the room's call is made are handed to it",
    () async {
      final events = StreamController<UiEvent>();
      final state = fakeRoom(people: 1)
        ..callState.call = null
        ..listenTo(events.stream);
      state.soundServer = () async => true;
      // Ana is in the room with this device.
      final summary = UiRoomSummary(
        startedMs: 0,
        participants: [
          me,
          const UiPerson(
            id: _ana,
            name: 'Ana',
            short: 'AB',
            avatar: UiAvatar(preset: 1),
          ),
        ],
        joined: true,
      );
      state.contacts.groups = [
        UiGroup(
          id: 'g',
          name: 'Friday games',
          localName: '',
          icon: 0,
          members: 2,
          online: 1,
          manager: true,
          rank: 0,
          outranks: const [],
          maxMembers: 20,
          maxInRoom: 8,
          voiceRooms: [
            UiVoiceRoom(id: AppState.firstRoom, name: '', room: summary),
          ],
          room: summary,
          openInvites: 0,
          needsUpdate: false,
          mayMove: false,
          movesOver: false,
          raiseAnyway: false,
        ),
      ];
      events.add(
        UiEvent(
          kind: UiEventKind.signal,
          group: 'g',
          device: _ana,
          text: _offer(1),
          received: 0,
          total: 0,
        ),
      );
      await pumpEventQueue();
      expect(state.signalsKeptFor('g'), 1);
      // Handed to the call as it is made, while it still waits for its media bridge.
      core.bridge = Completer();
      final starting = state.startCallForTests('g');
      await pumpEventQueue();
      expect(state.signalsKeptFor('g'), 0);
      expect(state.call?.signalsWaiting, 1);
      core.bridge.completeError(StateError('the test ends here'));
      await starting;
      await state.endCallForTests();
      await events.close();
    },
  );

  group('leaving the room and entering it again', () {
    // As the lab's check (call_test.dart's rejoin step): the call is back within 6 s, the
    // normal 1-4 s with a margin.
    const within = Duration(seconds: 6);
    // The device that comes back takes this long to start its call (its media bridge and
    // microphone), about what a Mac takes; the one that stayed hears it is back, and its
    // room's refresh names the other, this long after it entered.
    const starting = Duration(seconds: 2);
    const heard = Duration(milliseconds: 300);
    late FakeNet net;

    /// [inCallTime] with every call of [net] stopped once the test ended ([FakeNet.stop]).
    Future<void> inNetTime(Future<void> Function() body) =>
        inCallTime(body, stop: net.stop);
    setUp(() => net = FakeNet()..install());
    tearDown(() => net.uninstall());

    /// [leaves] leaves the room [stays] stays in and enters it again: how long until the
    /// two are connected again, from the moment it entered.
    ///
    /// Unless [heardLeaving], the room never says it left: its leaving and entering again
    /// reach the one that stays as one list naming it throughout, and the connection with
    /// the call that ended still counts as up there.
    Future<Duration> rejoin(
      String stays,
      String leaves, {
      bool heardLeaving = true,
    }) async {
      final stayer = net.add(
        Call(group: 'g', me: stays)..bridgeForTests = _bridge,
      );
      final before = net.add(
        Call(group: 'g', me: leaves)..bridgeForTests = _bridge,
      );
      await Future.wait([
        stayer.setParticipants([stays, leaves]),
        before.setParticipants([stays, leaves]),
      ]);
      await until(
        () =>
            stayer.peers[leaves]?.connected == true &&
            before.peers[stays]?.connected == true,
        what: 'connected at first',
      );
      // It leaves: nothing reaches it until it is in the room again, and its call ends.
      net.calls.remove(leaves);
      await before.peers[stays]!.connection!.close();
      if (heardLeaving) await stayer.setParticipants([stays]);
      final entered = callClock();
      final back = net.add(Call(group: 'g', me: leaves));
      unawaited(
        Future<void>.delayed(heard, () async {
          await stayer.setParticipants([stays, leaves]);
        }),
      );
      // Its own room's refresh names the other while its call still starts.
      unawaited(
        Future<void>.delayed(heard, () async {
          await back.setParticipants([stays, leaves]);
        }),
      );
      unawaited(
        Future<void>.delayed(starting, () async {
          back.bridgeForTests = _bridge;
          await back.setParticipants([stays, leaves]);
        }),
      );
      await until(
        () =>
            stayer.peers[leaves]?.connected == true &&
            back.peers[stays]?.connected == true,
        what: 'connected again',
      );
      return callClock().difference(entered);
    }

    test(
      'the call is back soon when the one that stays offers',
      () => inNetTime(() async {
        // The smaller id offers: the one that stayed offers as it hears the other is back,
        // while the other's call is still starting.
        final took = await rejoin('1000000000000000', 'e000000000000000');
        expect(took, lessThan(within));
      }),
    );

    test(
      'the call is back soon when the one that comes back offers',
      () => inNetTime(() async {
        final took = await rejoin('e100000000000000', '1100000000000000');
        expect(took, lessThan(within));
      }),
    );

    test(
      'the room says nothing of the leave: the one that stays still reconnects '
      'within the first try, when it offers',
      () => inNetTime(() async {
        final took = await rejoin(
          '1200000000000000',
          'e200000000000000',
          heardLeaving: false,
        );
        expect(took, lessThan(within));
      }),
    );

    test(
      'the room says nothing of the leave: the one that stays still reconnects '
      'within the first try, when the other offers',
      () => inNetTime(() async {
        final took = await rejoin(
          'e300000000000000',
          '1300000000000000',
          heardLeaving: false,
        );
        expect(took, lessThan(within));
      }),
    );
  });

  group("another call of someone's device", () {
    late FakeNet net;
    setUp(() => net = FakeNet()..install());
    tearDown(() => net.uninstall());

    // This device has the smaller id: it offers to both.
    const me = '0400000000000000';
    const ana = 'a400000000000000';
    const bea = 'b400000000000000';

    test(
      'replaces only its connection, and what its ended call sends is dropped',
      () async {
        final call = net.add(
          Call(group: 'g', me: me)..bridgeForTests = _bridge,
        );
        await call.setParticipants([me, ana, bea]);
        // Both connections count as up, as a connection with a call that ended does until
        // WebRTC finds it dead.
        for (final id in [ana, bea]) {
          call.peers[id]!.connected = true;
        }
        final beas = call.peers[bea]!.connection;
        await call.handleSignal(ana, {'t': 'again', 'c': 'first'});
        final made = net.madeBy(me).length;
        // Asked by the call it is connected with: nothing to do.
        expect(made, 2);
        expect(call.peers[ana]!.theirCall, 'first');
        // Asked by another call of Ana's device: offered to at once.
        await call.handleSignal(ana, {'t': 'again', 'c': 'second'});
        expect(net.madeBy(me).length, made + 1);
        expect(call.peers[ana]!.theirCall, 'second');
        expect(call.peers[ana]!.connected, isFalse);
        // The ended call's answer, late: dropped.
        final connection = call.peers[ana]!.connection! as FakeConnection;
        await call.handleSignal(ana, {
          't': 'answer',
          'sdp': connection.local,
          'n': call.offerNumberTo(ana),
          'c': 'first',
        });
        expect(connection.remote, isNull);
        // Bea's connection is not touched.
        expect(call.peers[bea]!.connection, beas);
        expect(call.peers[bea]!.connected, isTrue);
      },
    );

    test('the room telling it left lets its connection go at once', () async {
      final call = net.add(Call(group: 'g', me: me)..bridgeForTests = _bridge);
      await call.setParticipants([me, ana, bea]);
      final events = StreamController<UiEvent>();
      AppState('/nonexistent/fogata-rejoin-test')
        ..callState.call = call
        ..listenTo(events.stream);
      events.add(
        const UiEvent(
          kind: UiEventKind.room,
          group: 'g',
          voice: AppState.firstRoom,
          room: UiRoomChange(
            kind: UiRoomChangeKind.left,
            device: ana,
            onPurpose: true,
            fileSize: 0,
            startedMs: 0,
          ),
          received: 0,
          total: 0,
        ),
      );
      await until(() => !call.peers.containsKey(ana), what: 'Ana let go');
      expect(call.peers.keys.toList(), [bea]);
      // The next list naming her makes her connection anew.
      await call.setParticipants([me, ana, bea]);
      expect(call.peers.keys.toSet(), {ana, bea});
      await events.close();
    });
  });
}
