// The flush at an unmute (item 45): a microphone off records nothing, so the muted side's
// RTP time hardly moves; the receiver's jitter buffer takes the first packets after the
// mute for as late as the mute was long and holds their voice that late. Their state
// turning the microphone on again empties it once.

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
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

bool _anaState(String from, String to, Map<String, dynamic> message) =>
    from == _ana && message['t'] == 'state';

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  var textures = 0;
  late FakeNet net;
  setUp(() {
    net = FakeNet()..install();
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

  /// Ana (her microphone as [anaMic] at the start) and Bea connected; each flush of a
  /// voice Bea makes noted in [flushed], each pause by agreement in [paused].
  Future<(Call, Call)> connected(
    List<String> flushed,
    List<String> paused, {
    bool anaMic = true,
  }) async {
    final ana = net.add(
      Call(group: 'g', me: _ana, mic: anaMic)..bridgeForTests = _bridge,
    );
    final bea = net.add(
      Call(group: 'g', me: _bea)
        ..bridgeForTests = _bridge
        ..flushVoiceInForTests = (connection, mid) async {
          flushed.add(mid);
          return true;
        }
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
    await Future<void>.delayed(const Duration(seconds: 10));
    return (ana, bea);
  }

  /// Ana's state as Bea takes it: her last one, [step] numbers later, her microphone as
  /// [mic] says. Bea's side alone is under test, so the states are handed to Bea in the
  /// order each case needs, as the signals may bring them.
  Map<String, dynamic> anaState(bool mic, int step) {
    final last = net.sent.lastWhere((s) => _anaState(s.from, s.to, s.message));
    final number = last.message['s'] as int;
    return {...last.message, 's': number + step, 'mic': mic};
  }

  Future<void> take(Call bea, Map<String, dynamic> state) async {
    await bea.handleSignal(_ana, state);
    await Future<void>.delayed(const Duration(milliseconds: 200));
  }

  test('her mute and unmute flush her voice once, at the unmute', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final paused = <String>[];
      final (_, bea) = await connected(flushed, paused);
      expect(bea.peers[_ana]!.mic, isTrue);
      expect(flushed, isEmpty, reason: 'the start is no unmute');
      await take(bea, anaState(false, 1));
      expect(bea.peers[_ana]!.mic, isFalse);
      expect(flushed, isEmpty, reason: 'a mute flushes nothing');
      await take(bea, anaState(true, 2));
      expect(bea.peers[_ana]!.mic, isTrue);
      expect(flushed, ['0'], reason: "Ana's voice (mid 0), once");
      expect(paused, isEmpty, reason: 'no pause by agreement');
    }, stop: net.stop);
  });

  test('each unmute flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      for (var i = 0; i < 3; i++) {
        await take(bea, anaState(false, 2 * i + 1));
        await take(bea, anaState(true, 2 * i + 2));
      }
      expect(flushed, ['0', '0', '0']);
    }, stop: net.stop);
  });

  test('a call that starts muted flushes at her first unmute', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, [], anaMic: false);
      expect(bea.peers[_ana]!.mic, isFalse);
      expect(flushed, isEmpty);
      await take(bea, anaState(true, 1));
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('no mute, no flush: her state told again changes nothing', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      for (var i = 1; i <= 3; i++) {
        await take(bea, {...anaState(true, i), 'cam': i.isOdd});
      }
      expect(bea.peers[_ana]!.mic, isTrue);
      expect(flushed, isEmpty);
    }, stop: net.stop);
  });

  test('her unmute arriving twice flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await take(bea, anaState(false, 1));
      final unmute = anaState(true, 2);
      await take(bea, unmute);
      await take(bea, unmute);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('her mute arriving after her unmute is dropped: no flush', () async {
    // The older state is dropped by its number, so Bea never took her for muted.
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      final mute = anaState(false, 1);
      final unmute = anaState(true, 2);
      await take(bea, unmute);
      await take(bea, mute);
      expect(bea.peers[_ana]!.mic, isTrue);
      expect(flushed, isEmpty);
    }, stop: net.stop);
  });

  test('a mute, then the unmute after a later state was lost', () async {
    // Mute (1) taken, unmute (2) lost, a later state (3) with her microphone on: that
    // one is the unmute here.
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await take(bea, anaState(false, 1));
      await take(bea, anaState(true, 3));
      await take(bea, anaState(true, 2)); // the lost one, late: dropped
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('where WebRTC cannot flush, nothing else is done', () async {
    await inCallTime(() async {
      var asked = 0;
      final paused = <String>[];
      final ana = net.add(Call(group: 'g', me: _ana)..bridgeForTests = _bridge);
      final bea = net.add(
        Call(group: 'g', me: _bea)
          ..bridgeForTests = _bridge
          ..flushVoiceInForTests = (connection, mid) async {
            asked++;
            return false;
          }
          ..voicePausedForTests = (id, on) => paused.add('$on'),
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
      await Future<void>.delayed(const Duration(seconds: 10));
      final mark = net.sent.length;
      await take(bea, anaState(false, 1));
      await take(bea, anaState(true, 2));
      expect(asked, 1);
      expect(paused, isEmpty);
      expect(
        [
          for (final s in net.sent.skip(mark))
            if (s.type == 'offer' || s.type == 'update') s.type,
        ],
        isEmpty,
        reason: 'no renegotiation',
      );
    }, stop: net.stop);
  });
}
