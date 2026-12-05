// The late-voice drop (item 40): voice held up by the network is dropped by emptying the
// receiver's jitter buffer, with no renegotiation, so the other side's microphone keeps
// sending; only where WebRTC cannot flush does the call fall back to not taking the voice
// for a moment (an offer and answer each way).

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/rust/api/types.dart';

import 'call_net.dart';
import 'fake_time.dart';
import 'wait.dart';

const _bridge = UiMediaBridge(
  host: '127.0.0.1',
  port: 3478,
  username: 'u',
  password: 'p',
);

const _ana = 'ana-device-0000000000';
const _bea = 'bea-device-0000000000';

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  var textures = 0;
  late FakeNet net;
  setUp(() {
    net = FakeNet()..install();
    // The participants' pictures, made ready as they come.
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      (call) async {
        if (call.method != 'createVideoRenderer') return <String, dynamic>{};
        final events = EventChannel('FlutterWebRTC/Texture${++textures}');
        messenger.setMockStreamHandler(
          events,
          MockStreamHandler.inline(onListen: (_, _) {}),
        );
        addTearDown(() => messenger.setMockStreamHandler(events, null));
        return <String, dynamic>{'textureId': textures};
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

  /// Ana and Bea connected; Bea's flush as [flush] says, and each pause of a voice by
  /// agreement Bea starts noted in [paused].
  Future<(Call, Call)> connected(
    Future<bool> Function(RTCPeerConnection, String) flush,
    List<String> paused,
  ) async {
    final ana = net.add(Call(group: 'g', me: _ana)..bridgeForTests = _bridge);
    final bea = net.add(
      Call(group: 'g', me: _bea)
        ..bridgeForTests = _bridge
        ..flushVoiceInForTests = flush
        ..voicePausedForTests = (id, on) =>
            paused.add('${id.substring(0, 3)} ${on ? 'paused' : 'taken'}'),
    );
    await Future.wait([
      ana.setParticipants([_ana, _bea]),
      bea.setParticipants([_ana, _bea]),
    ]);
    await until(
      () =>
          ana.peers[_bea]?.connected == true &&
          bea.peers[_ana]?.connected == true,
      what: 'connected',
    );
    // What the start agreed settles first.
    await Future<void>.delayed(const Duration(seconds: 10));
    return (ana, bea);
  }

  /// The signals that renegotiate, sent from [mark] on.
  List<String> renegotiations(int mark) => [
    for (final s in net.sent.skip(mark))
      if (s.type == 'update' || s.type == 'offer' || s.type == 'answer')
        '${s.from.substring(0, 3)} ${s.type}',
  ];

  test(
    'a late voice is flushed on the receiver: nothing renegotiates',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final paused = <String>[];
        final (_, bea) = await connected((connection, mid) async {
          flushed.add(mid);
          return true;
        }, paused);
        final mark = net.sent.length;
        await bea.dropLateVoiceForTests(_ana);
        await Future<void>.delayed(const Duration(seconds: 6));
        expect(flushed, ['0'], reason: "Ana's voice (mid 0) flushed once");
        expect(paused, isEmpty, reason: 'no pause by agreement');
        expect(renegotiations(mark), isEmpty);
      }, stop: net.stop);
    },
  );

  test(
    'where WebRTC cannot flush, the voice is paused and taken again',
    () async {
      await inCallTime(() async {
        var asked = 0;
        final paused = <String>[];
        final (_, bea) = await connected((connection, mid) async {
          asked++;
          return false;
        }, paused);
        await bea.dropLateVoiceForTests(_ana);
        await Future<void>.delayed(const Duration(seconds: 6));
        expect(asked, 1);
        expect(paused, ['ana paused', 'ana taken']);
      }, stop: net.stop);
    },
  );
}
