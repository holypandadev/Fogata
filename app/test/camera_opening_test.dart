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
}
