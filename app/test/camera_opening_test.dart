// The camera opened one at a time: turned off and on, or changed for another, while the
// system still answers, it ends as one camera open, the one chosen (audit 21-Dec, NA214).

import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  const channel = MethodChannel('FlutterWebRTC.Method');
  final messenger =
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;

  // The camera asked for each time, and the answers a test holds.
  final asked = <String?>[];
  final held = <Completer<void>>[];
  final disposed = <String>[];

  setUp(() {
    asked.clear();
    held.clear();
    disposed.clear();
    messenger.setMockMethodCallHandler(channel, (call) async {
      final args = call.arguments as Map<Object?, Object?>?;
      switch (call.method) {
        case 'createVideoRenderer':
          return {'textureId': 1};
        case 'streamDispose':
          disposed.add(args!['streamId']! as String);
          return null;
        case 'getUserMedia':
          final constraints = args!['constraints']! as Map<Object?, Object?>;
          final video = constraints['video']! as Map<Object?, Object?>;
          final optional = video['optional'] as List<Object?>?;
          asked.add((optional?.first as Map?)?['sourceId'] as String?);
          final n = asked.length;
          final answer = Completer<void>();
          held.add(answer);
          await answer.future;
          return {
            'streamId': 's$n',
            'audioTracks': <Object?>[],
            'videoTracks': [
              {
                'id': 't$n',
                'label': 'camera',
                'kind': 'video',
                'enabled': true,
              },
            ],
          };
      }
      return null;
    });
  });
  tearDown(() => messenger.setMockMethodCallHandler(channel, null));

  Future<Call> begin() async {
    final call = Call(group: 'g', me: 'me', mic: false);
    await call.localCamera.initialize();
    return call;
  }

  test('off and on while the camera opens is one opening, kept', () async {
    final call = await begin();
    final first = call.setCamera(true);
    await pumpEventQueue();
    expect(asked, hasLength(1));
    await call.setCamera(false);
    final second = call.setCamera(true);
    await pumpEventQueue();
    expect(asked, hasLength(1));
    held.single.complete();
    await Future.wait([first, second]);
    expect(call.localCamera.srcObject?.id, 's1');
    expect(disposed, isEmpty);
  });

  test('another camera chosen while one opens is the one kept', () async {
    final call = await begin();
    final first = call.setCamera(true);
    await pumpEventQueue();
    final change = call.useCamera('other');
    await pumpEventQueue();
    held.first.complete();
    await pumpEventQueue();
    expect(asked, [null, 'other']);
    held.last.complete();
    await Future.wait([first, change]);
    expect(call.localCamera.srcObject?.id, 's2');
    expect(disposed, ['s1']);
  });

  test('a camera that never opens does not hold every later try', () async {
    final real = callClock;
    addTearDown(() => callClock = real);
    var now = DateTime(2026, 12, 22, 9);
    callClock = () => now;
    final call = await begin();
    unawaited(call.setCamera(true));
    await pumpEventQueue();
    expect(asked, hasLength(1));
    // Off and on soon after is the same opening still.
    now = now.add(cameraOpenLimit - const Duration(seconds: 1));
    await call.setCamera(false);
    unawaited(call.setCamera(true));
    await pumpEventQueue();
    expect(asked, hasLength(1));
    // Past the limit it is another.
    now = now.add(const Duration(seconds: 1));
    await call.setCamera(false);
    final later = call.setCamera(true);
    await pumpEventQueue();
    expect(asked, hasLength(2));
    held.last.complete();
    await later;
    expect(call.localCamera.srcObject?.id, 's2');
    // The first answers after all: let go of, and the camera on stays.
    held.first.complete();
    await pumpEventQueue();
    expect(disposed, ['s1']);
    expect(call.localCamera.srcObject?.id, 's2');
    expect(call.camera, isTrue);
  });

  test(
    'a try given up on that fails late leaves the later one alone',
    () async {
      final real = callClock;
      addTearDown(() => callClock = real);
      var now = DateTime(2026, 12, 22, 9);
      callClock = () => now;
      final call = await begin();
      final problems = <String>[];
      call.onProblem = problems.add;
      unawaited(call.setCamera(true));
      await pumpEventQueue();
      now = now.add(cameraOpenLimit);
      await call.setCamera(false);
      final later = call.setCamera(true);
      await pumpEventQueue();
      held.first.completeError(PlatformException(code: 'getUserMedia'));
      await pumpEventQueue();
      expect(problems, isEmpty);
      expect(call.camera, isTrue);
      // Still the one opening of the later try.
      unawaited(call.setCamera(true));
      await pumpEventQueue();
      expect(asked, hasLength(2));
      held.last.complete();
      await later;
      expect(call.localCamera.srcObject?.id, 's2');
    },
  );
}
