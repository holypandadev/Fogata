// A call whose set-up throws says so, rather than staying with no engine and nothing said.

import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/l10n.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  test('a step of the start that throws is said, not left unseen', () async {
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
    final problems = <String>[];
    final call = Call(group: 'g', me: 'me', mic: false)
      ..onProblem = problems.add;
    await call.start().timeout(const Duration(seconds: 5));
    expect(problems, [l10n.callSetupFailed]);
    await call.stop().timeout(const Duration(seconds: 5));
  });
}
