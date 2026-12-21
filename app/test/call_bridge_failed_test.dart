// A call the core gives no media bridge for is a call that could not start: start() says
// false, so the room lets go of it and tells the others there is no call, rather than
// keeping a half call nobody connects to (audit 21-Dec, BA104).

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';

class NoBridge implements RustLibApi {
  @override
  Future<UiMediaBridge> crateApiAppMediaBridge() async =>
      throw StateError('no media bridge');

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: NoBridge()));

  test('a call with no media bridge did not start', () async {
    final messenger =
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
    // The video library's renderers are made; its texture events say nothing.
    var texture = 0;
    messenger.setMockMethodCallHandler(
      const MethodChannel('FlutterWebRTC.Method'),
      (call) async => switch (call.method) {
        'createVideoRenderer' => {'textureId': ++texture},
        _ => null,
      },
    );
    addTearDown(
      () => messenger.setMockMethodCallHandler(
        const MethodChannel('FlutterWebRTC.Method'),
        null,
      ),
    );
    final print = debugPrint;
    debugPrint = (message, {wrapWidth}) {};
    addTearDown(() => debugPrint = print);
    final problems = <String>[];
    final call = Call(group: 'g', me: 'me', mic: false)
      ..onProblem = problems.add;
    expect(await call.start().timeout(const Duration(seconds: 5)), isFalse);
    expect(problems, [l10n.callSetupFailed]);
    await call.stop().timeout(const Duration(seconds: 5));
  });
}
