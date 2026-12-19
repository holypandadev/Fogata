// A call whose set-up throws says so, rather than staying with no engine and nothing said,
// and ends: what the start had opened already is let go of.

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/l10n.dart';

class _Track implements MediaStreamTrack {
  bool stopped = false;

  @override
  Future<void> stop() async => stopped = true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _Stream implements MediaStream {
  _Stream(this.track);
  final _Track track;
  bool disposed = false;

  @override
  List<MediaStreamTrack> getTracks() => [track];

  @override
  Future<void> dispose() async => disposed = true;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  setUp(() {
    // The video library's renderers cannot be made: its channel fails.
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('FlutterWebRTC.Method'),
          (call) async => throw PlatformException(code: 'broken'),
        );
    addTearDown(
      () => TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            const MethodChannel('FlutterWebRTC.Method'),
            null,
          ),
    );
    final print = debugPrint;
    debugPrint = (message, {wrapWidth}) {};
    addTearDown(() => debugPrint = print);
  });

  test('a step of the start that throws is said, not left unseen', () async {
    final problems = <String>[];
    final call = Call(group: 'g', me: 'me', mic: false)
      ..onProblem = problems.add;
    await call.start().timeout(const Duration(seconds: 5));
    expect(problems, [l10n.callSetupFailed]);
    await call.stop().timeout(const Duration(seconds: 5));
  });

  test('a start that throws lets go of what it had opened', () async {
    // The microphone opened before a later step of the start threw.
    final track = _Track();
    final mic = _Stream(track);
    final problems = <String>[];
    final call = Call(group: 'g', me: 'me')
      ..onProblem = problems.add
      ..holdForTests(streams: [mic]);
    await call.start().timeout(const Duration(seconds: 5));
    expect(problems, [l10n.callSetupFailed]);
    // The call ended by itself, nothing asked it to: the microphone is closed, nothing
    // of it can be sent.
    await pumpEventQueue();
    expect(track.stopped, isTrue);
    expect(mic.disposed, isTrue);
    await call.stop().timeout(const Duration(seconds: 5));
  });
}
