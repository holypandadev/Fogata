// The flush at a mute (item 45): a microphone off records nothing, so the muted side's
// RTP time hardly moves; the receiver's jitter buffer takes the first packets after the
// mute for as late as the mute was long and holds their voice that late. Once what it
// held has played out after their state turned the microphone off, it is emptied, which
// starts its arrival history again before their next packet.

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

bool _anaState(String from, String to, Map<String, dynamic> message) =>
    from == _ana && message['t'] == 'state';

/// A reading of Ana's voice at Bea: [packets] so far, and 2 s of it emitted per 1000
/// packets, having waited [delayMs] in the jitter buffer.
List<StatsReport> _reading(int packets, {int delayMs = 300}) {
  final emitted = packets * 96;
  return [
    StatsReport('IT01A1', 'inbound-rtp', 0, {
      'mid': '0',
      'packetsReceived': packets,
      'jitterBufferEmittedCount': emitted,
      'jitterBufferDelay': emitted * delayMs / 1000,
      'jitterBufferTargetDelay': emitted * 0.06,
      'jitterBufferMinimumDelay': emitted * 0.06,
      'concealedSamples': 0,
      'totalSamplesReceived': emitted,
      'totalSamplesDuration': emitted / 48000,
    }),
  ];
}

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
  /// Ana's packets as Bea's connection counts them ([Call.voicePacketsInForTests]).
  var packets = 1000;

  Future<(Call, Call)> connected(
    List<String> flushed,
    List<String> paused, {
    bool anaMic = true,
  }) async {
    packets = 1000;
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
        ..voicePacketsInForTests = ((_) async => packets)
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

  /// Two readings of her voice, its jitter buffer delay [delayMs], as Bea takes them.
  void readings(Call bea, {int delayMs = 300}) {
    bea.voiceReadingForTests(_ana, _reading(packets, delayMs: delayMs));
    packets += 100;
    bea.voiceReadingForTests(_ana, _reading(packets, delayMs: delayMs));
  }

  Future<void> wait(int ms) => Future<void>.delayed(Duration(milliseconds: ms));

  test(
    'her mute flushes her voice once, after what was held played out',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final paused = <String>[];
        final (_, bea) = await connected(flushed, paused);
        readings(bea, delayMs: 300);
        expect(flushed, isEmpty, reason: 'the start is no mute');
        await take(bea, anaState(false, 1)); // 200 ms in take
        await wait(200);
        expect(
          flushed,
          isEmpty,
          reason: '0.4 s: 0.3 s held and 0.2 s more not past',
        );
        await wait(300);
        expect(flushed, ['0'], reason: "0.7 s: Ana's voice (mid 0), once");
        await wait(3000);
        expect(flushed, ['0']);
        await take(bea, anaState(true, 2));
        await wait(1000);
        expect(flushed, ['0'], reason: 'the unmute flushes nothing more');
        expect(paused, isEmpty, reason: 'no pause by agreement');
      }, stop: net.stop);
    },
  );

  test('nothing is flushed while her held voice may still play', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      readings(bea, delayMs: 1500);
      packets += 3;
      await take(bea, anaState(false, 1));
      await wait(1300);
      expect(flushed, isEmpty, reason: '1.5 s held, 1.5 s since her mute');
      await wait(400);
      expect(flushed, ['0'], reason: '1.9 s: 1.5 s and 0.2 s more past');
    }, stop: net.stop);
  });

  test('the wait is at most 2 s, and 2 s before a reading', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await take(bea, anaState(false, 1));
      await wait(1900);
      expect(flushed, isEmpty);
      await wait(200);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('a reading with nothing of her voice flushes at once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      readings(bea, delayMs: 1500);
      await take(bea, anaState(false, 1));
      packets += 4; // the last packets before her mute
      bea.voiceReadingForTests(_ana, _reading(packets, delayMs: 1500));
      await wait(100);
      expect(flushed, isEmpty, reason: 'a reading with packets');
      bea.voiceReadingForTests(_ana, _reading(packets, delayMs: 1500));
      await wait(100);
      expect(flushed, ['0']);
      await wait(2500);
      expect(flushed, ['0'], reason: 'the wait is over');
    }, stop: net.stop);
  });

  test('each mute flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      readings(bea, delayMs: 100);
      for (var i = 0; i < 3; i++) {
        await take(bea, anaState(false, 2 * i + 1));
        await wait(1000);
        await take(bea, anaState(true, 2 * i + 2));
        packets += 100;
        await wait(1000);
      }
      expect(flushed, ['0', '0', '0']);
    }, stop: net.stop);
  });

  test(
    'her unmute before the flush, after her voice came, cancels it',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        readings(bea, delayMs: 300);
        await take(bea, anaState(false, 1));
        packets += 5; // her first words came before her state
        await take(bea, anaState(true, 2));
        await wait(3000);
        expect(flushed, isEmpty);
      }, stop: net.stop);
    },
  );

  test(
    'her unmute before the flush, nothing of her voice since, flushes',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        readings(bea, delayMs: 300);
        await take(bea, anaState(false, 1));
        await take(bea, anaState(true, 2));
        expect(flushed, ['0']);
        await wait(3000);
        expect(flushed, ['0'], reason: 'once');
      }, stop: net.stop);
    },
  );

  test(
    'her unmute before the flush with her packets not counted: none',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        bea.voicePacketsInForTests = (_) async => null;
        readings(bea, delayMs: 300);
        await take(bea, anaState(false, 1));
        await take(bea, anaState(true, 2));
        await wait(3000);
        expect(flushed, isEmpty);
      }, stop: net.stop);
    },
  );

  test('a call that starts muted flushes nothing until a mute', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, [], anaMic: false);
      expect(bea.peers[_ana]!.mic, isFalse);
      await wait(3000);
      await take(bea, anaState(true, 1));
      await wait(3000);
      expect(flushed, isEmpty, reason: 'her first state is no mute');
      await take(bea, anaState(false, 2));
      await wait(3000);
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
      await wait(3000);
      expect(flushed, isEmpty);
    }, stop: net.stop);
  });

  test('her mute arriving twice flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      final mute = anaState(false, 1);
      await take(bea, mute);
      await take(bea, mute);
      await wait(3000);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('her mute arriving after her unmute is dropped: no flush', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      final mute = anaState(false, 1);
      final unmute = anaState(true, 2);
      await take(bea, unmute);
      await take(bea, mute);
      await wait(3000);
      expect(bea.peers[_ana]!.mic, isTrue);
      expect(flushed, isEmpty);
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
      await wait(3000);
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
