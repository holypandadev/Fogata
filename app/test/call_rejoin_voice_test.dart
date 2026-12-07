// Coming back into a room: the one that stayed hears the one that came back, without
// anything done by hand (item 52: a deafen turned on and off brought the voice back).

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';

import 'call_net.dart';
import 'fake_time.dart';
import 'wait.dart';

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  var textures = 0;
  var mics = 0;
  late FakeNet net;

  setUp(() {
    net = FakeNet(media: true)..install();
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      (call) async {
        switch (call.method) {
          case 'createVideoRenderer':
            final events = EventChannel('FlutterWebRTC/Texture${++textures}');
            messenger.setMockStreamHandler(
              events,
              MockStreamHandler.inline(onListen: (_, _) {}),
            );
            addTearDown(() => messenger.setMockStreamHandler(events, null));
            return <String, dynamic>{'textureId': textures};
          case 'getUserMedia':
            final id = 'mic-${++mics}';
            return <String, dynamic>{
              'streamId': id,
              'audioTracks': [
                {'id': id, 'label': id, 'kind': 'audio', 'enabled': true},
              ],
              'videoTracks': <Object>[],
            };
          case 'setVolume':
            net.setVolume(call.arguments as Map<Object?, Object?>);
            return null;
        }
        return <String, dynamic>{};
      },
    );
  });

  tearDown(() {
    net.uninstall();
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      null,
    );
  });

  /// A call of [me] in [net], with its microphone open.
  Future<Call> joined(String me) async {
    final call = net.add(
      Call(group: 'g', me: me)
        ..bridgeForTests = fakeBridge
        ..flushVoiceInForTests = (_, _) async => true,
    );
    await call.openMicForTests();
    return call;
  }

  Future<void> connected(String a, String b, String what) => until(
    () =>
        net.calls[a]?.peers[b]?.connected == true &&
        net.calls[b]?.peers[a]?.connected == true,
    what: what,
  );

  test('two in a call hear each other', () async {
    await inCallTime(() async {
      const a = '1000000000000000';
      const b = 'e000000000000000';
      final ca = await joined(a);
      final cb = await joined(b);
      await Future.wait([
        ca.setParticipants([a, b]),
        cb.setParticipants([a, b]),
      ]);
      await connected(a, b, 'connected');
      await Future<void>.delayed(const Duration(seconds: 5));
      expect(net.hears(a, b), isTrue, reason: 'a hears b');
      expect(net.hears(b, a), isTrue, reason: 'b hears a');
    }, stop: net.stop);
  });

  /// [leaves] leaves the room [stays] stays in, and enters it again; then whether each
  /// hears the other, once the call settled.
  Future<void> rejoin(
    String stays,
    String leaves, {
    bool heardLeaving = true,
  }) async {
    final stayer = await joined(stays);
    final before = await joined(leaves);
    await Future.wait([
      stayer.setParticipants([stays, leaves]),
      before.setParticipants([stays, leaves]),
    ]);
    await connected(stays, leaves, 'connected at first');
    await Future<void>.delayed(const Duration(seconds: 5));
    expect(net.hears(stays, leaves), isTrue, reason: 'heard at first');
    // It leaves: nothing reaches it until it is in the room again, and its call ends.
    net.calls.remove(leaves);
    await before.stop();
    if (heardLeaving) await stayer.setParticipants([stays]);
    await Future<void>.delayed(const Duration(seconds: 1));
    final back = await joined(leaves);
    unawaited(stayer.setParticipants([stays, leaves]));
    await back.setParticipants([stays, leaves]);
    await connected(stays, leaves, 'connected again');
    await Future<void>.delayed(const Duration(seconds: 10));
    expect(
      net.hears(stays, leaves),
      isTrue,
      reason: 'the one that stayed hears the one that came back',
    );
    expect(
      net.hears(leaves, stays),
      isTrue,
      reason: 'the one that came back hears the one that stayed',
    );
  }

  test(
    'the one that stays hears the one that comes back (it offers)',
    () => inCallTime(
      () => rejoin('1000000000000000', 'e000000000000000'),
      stop: net.stop,
    ),
  );

  test(
    'the one that stays hears the one that comes back (the other offers)',
    () => inCallTime(
      () => rejoin('e100000000000000', '1100000000000000'),
      stop: net.stop,
    ),
  );

  test(
    'the room says nothing of the leave: the one that stays still hears it '
    '(it offers)',
    () => inCallTime(
      () => rejoin('1200000000000000', 'e200000000000000', heardLeaving: false),
      stop: net.stop,
    ),
  );

  test(
    'the room says nothing of the leave: the one that stays still hears it '
    '(the other offers)',
    () => inCallTime(
      () => rejoin('e300000000000000', '1300000000000000', heardLeaving: false),
      stop: net.stop,
    ),
  );
}
