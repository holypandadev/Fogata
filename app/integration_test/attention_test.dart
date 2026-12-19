// The window asking for attention on KDE Plasma Wayland, as tools/smoke-wayland/attention.sh
// checks it: the copy says it is up ($FOGATA_TEST_OUT/attention-ready), waits for the
// conductor to minimize its window through KWin (attention-go), asks the runner for
// attention as askAttention does (the fogata/desktop channel's "attention"), says so
// (attention-asked), and waits for attention-end. KWin itself says what it made of it.
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:integration_test/integration_test.dart';

final _env = Platform.environment;

void main() {
  IntegrationTestWidgetsFlutterBinding.ensureInitialized();

  testWidgets('the window asks for attention', (tester) async {
    final out = _env['FOGATA_TEST_OUT'] ?? Directory.systemTemp.path;
    await tester.pumpWidget(
      const MaterialApp(
        title: 'Fogata attention',
        home: Scaffold(body: Center(child: Text('attention'))),
      ),
    );
    await tester.pump();
    File('$out/attention-ready').writeAsStringSync('');
    await _until(tester, File('$out/attention-go'));
    await const MethodChannel('fogata/desktop')
        .invokeMethod<void>('attention', true);
    File('$out/attention-asked').writeAsStringSync('');
    await _until(tester, File('$out/attention-end'));
  });
}

Future<void> _until(WidgetTester tester, File file) async {
  for (var i = 0; i < 1200 && !file.existsSync(); i++) {
    await Future<void>.delayed(const Duration(milliseconds: 100));
    await tester.pump();
  }
  if (!file.existsSync()) throw StateError('no ${file.path} in 120 s');
}
