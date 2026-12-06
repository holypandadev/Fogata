// The flush after an unmute whose jump of WebRTC's target shows (item 45): a microphone
// off records nothing, so the muted side's RTP time hardly moves; after a mute under 2 s
// the receiver's NetEq takes the first packets after it for as late as the mute was long
// and raises its target to match. Only then is their jitter buffer emptied, once.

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

/// Ana's voice at Bea as the statistics sum it so far.
var _sums = (
  packets: 1000,
  emitted: 0 as num,
  delay: 0 as num,
  target: 0 as num,
  minimum: 0 as num,
);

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
    _sums = (packets: 1000, emitted: 0, delay: 0, target: 0, minimum: 0);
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

  /// One reading of Ana's voice at Bea, 2 s after the one before: none of it when
  /// [voice] is false (muted), else 2 s of it emitted with WebRTC aiming for [target] ms
  /// (and [minimum] ms, the target where not given), the delay [late] ms past the target.
  Future<void> reading(
    Call bea, {
    bool voice = true,
    int target = 60,
    int? minimum,
    int late = 0,
  }) async {
    if (voice) {
      const n = 96000;
      final s = _sums;
      _sums = (
        packets: s.packets + 100,
        emitted: s.emitted + n,
        delay: s.delay + n * (target + late) / 1000,
        target: s.target + n * target / 1000,
        minimum: s.minimum + n * (minimum ?? target) / 1000,
      );
    }
    final s = _sums;
    bea.voiceReadingForTests(_ana, [
      StatsReport('IT01A1', 'inbound-rtp', 0, {
        'mid': '0',
        'packetsReceived': s.packets,
        'jitterBufferEmittedCount': s.emitted,
        'jitterBufferDelay': s.delay,
        'jitterBufferTargetDelay': s.target,
        'jitterBufferMinimumDelay': s.minimum,
        'concealedSamples': 0,
        'totalSamplesReceived': s.emitted,
        'totalSamplesDuration': s.emitted / 48000,
      }),
    ]);
    await Future<void>.delayed(const Duration(milliseconds: 100));
  }

  /// Ana talking (three readings at a 60 ms target), then muted for a while (her state,
  /// and [muted] readings with nothing of her voice), then her unmute's state.
  Future<void> talkMuteUnmute(Call bea, {int muted = 1}) async {
    for (var i = 0; i < 3; i++) {
      await reading(bea);
    }
    await take(bea, anaState(false, 1));
    for (var i = 0; i < muted; i++) {
      await reading(bea, voice: false);
    }
    await Future<void>.delayed(const Duration(seconds: 3));
    await take(bea, anaState(true, 2));
  }

  test('a jump of the target after her unmute flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final paused = <String>[];
      final (_, bea) = await connected(flushed, paused);
      await talkMuteUnmute(bea);
      expect(flushed, isEmpty, reason: 'neither her mute nor her unmute');
      await reading(bea, target: 1346, late: -1200);
      expect(flushed, ['0'], reason: "Ana's voice (mid 0)");
      await reading(bea, target: 1900, late: -1500);
      await reading(bea, target: 1900, late: -1300);
      expect(flushed, ['0'], reason: 'once');
      expect(paused, isEmpty);
    }, stop: net.stop);
  });

  test('the jump seen only in the minimum flushes too', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await talkMuteUnmute(bea);
      expect(flushed, isEmpty, reason: 'nothing at her mute or unmute');
      await reading(bea, target: 300, minimum: 1840, late: -100);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test(
    'a rise of the target under 400 ms after her unmute flushes nothing',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        await talkMuteUnmute(bea);
        await reading(bea, target: 400);
        await reading(bea, target: 450);
        await reading(bea, target: 300);
        await Future<void>.delayed(const Duration(seconds: 3));
        expect(flushed, isEmpty);
      }, stop: net.stop);
    },
  );

  test('a jump seen only in the second reading still flushes', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await talkMuteUnmute(bea);
      await reading(bea, target: 80, late: 10);
      expect(flushed, isEmpty);
      await reading(bea, target: 1900, late: -1400);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test(
    'a jump after the first three readings is left to the late-voice checks',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        await talkMuteUnmute(bea);
        await reading(bea);
        await reading(bea);
        await reading(bea);
        await reading(bea, target: 1900, late: -1400);
        expect(flushed, isEmpty);
      }, stop: net.stop);
    },
  );

  test(
    'a reading with nothing of her voice does not count as one watched',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        await talkMuteUnmute(bea);
        expect(flushed, isEmpty, reason: 'nothing at her mute or unmute');
        await reading(bea, voice: false);
        await reading(bea);
        await reading(bea);
        await reading(bea, target: 1900, late: -1400);
        expect(flushed, ['0']);
      }, stop: net.stop);
    },
  );

  test('no flush without a mute before: a call that starts muted', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, [], anaMic: false);
      await reading(bea, voice: false);
      await take(bea, anaState(true, 1));
      await reading(bea, target: 1900, late: -1400);
      await Future<void>.delayed(const Duration(seconds: 3));
      expect(flushed, isEmpty, reason: 'her first state is no mute');
    }, stop: net.stop);
  });

  test(
    'a jump during her speech, no mute, is left to the other checks',
    () async {
      await inCallTime(() async {
        final flushed = <String>[];
        final (_, bea) = await connected(flushed, []);
        for (var i = 0; i < 3; i++) {
          await reading(bea);
        }
        await take(bea, {...anaState(true, 1), 'cam': true}); // her state again
        await reading(bea, target: 1900, late: -1400);
        await reading(bea, target: 1900, late: -1300);
        expect(flushed, isEmpty);
      }, stop: net.stop);
    },
  );

  test('no repeated flush: an unmute told twice, a jump that stays', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await talkMuteUnmute(bea);
      expect(flushed, isEmpty, reason: 'nothing at her mute or unmute');
      await reading(bea, target: 1900, late: -1400);
      await take(bea, anaState(true, 2)); // the unmute again
      await take(bea, anaState(true, 3)); // and a later state, still on
      await reading(bea, target: 1900, late: -1300);
      await reading(bea, target: 1900, late: -1100);
      expect(flushed, ['0']);
    }, stop: net.stop);
  });

  test('each mute whose unmute jumps flushes once', () async {
    await inCallTime(() async {
      final flushed = <String>[];
      final (_, bea) = await connected(flushed, []);
      await talkMuteUnmute(bea);
      expect(flushed, isEmpty, reason: 'nothing at her mute or unmute');
      await reading(bea, target: 1900, late: -1400);
      // After the flush WebRTC aims low again.
      for (var i = 0; i < 3; i++) {
        await reading(bea);
      }
      await take(bea, anaState(false, 3));
      await reading(bea, voice: false);
      await take(bea, anaState(true, 4));
      await reading(bea, target: 1860, late: -1400);
      expect(flushed, ['0', '0']);
    }, stop: net.stop);
  });

  test('where WebRTC cannot flush, nothing else is done', () async {
    await inCallTime(() async {
      var asked = 0;
      final paused = <String>[];
      final (_, bea) = await connected([], paused);
      bea.flushVoiceInForTests = (connection, mid) async {
        asked++;
        return false;
      };
      final mark = net.sent.length;
      await talkMuteUnmute(bea);
      expect(asked, 0, reason: 'nothing at her mute or unmute');
      await reading(bea, target: 1900, late: -1400);
      await Future<void>.delayed(const Duration(seconds: 3));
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
