// The application starting itself again, up to the new process: the marker it leaves, what
// it starts and with which arguments, and what happens when that cannot be done (audit
// 22-Dec, BA202). The new copy itself is not run here.

import 'dart:convert';
import 'dart:io';

import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/restart.dart';
import 'package:fogata/src/window.dart';

import 'private_writer.dart';

void main() {
  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  const channel = MethodChannel('fogata/restart');
  setUpAll(writePrivatelyInTests);

  late Directory dir;
  late File marker;
  var quits = 0;
  setUp(() async {
    dir = await Directory.systemTemp.createTemp('fogata-restart-start');
    await Directory('${dir.path}/window').create();
    marker = File('${dir.path}/window/restart');
    quits = 0;
    quitApplication = () async => quits++;
    launchArguments = const ['--one', 'two words'];
  });
  tearDown(() async {
    restartedInTests = null;
    launchArguments = const [];
    messenger.setMockMethodCallHandler(channel, null);
    await dir.delete(recursive: true);
  });

  // First: what a copy has read of a marker stays for its whole run.
  test(
    'what cannot be started is said, leaves no marker and does not quit',
    () async {
      restartedInTests = '${dir.path}/not-there';
      final stopping = Stopping(dir.path);
      await stopping.restart(automatic: true);
      expect(stopping.failure, isNotNull);
      expect(stopping.starting, isFalse);
      expect(stopping.restarting, isFalse);
      expect(marker.existsSync(), isFalse);
      expect(quits, 0);
    },
  );

  test(
    'the program itself is started with the same arguments, then this copy quits',
    () async {
      final told = File('${dir.path}/told');
      final program = File('${dir.path}/program')
        ..writeAsStringSync(
          '#!/bin/sh\n'
          'for a in "\$@"; do echo "\$a"; done > "${told.path}.part"\n'
          'mv "${told.path}.part" "${told.path}"\n',
        );
      await Process.run('chmod', ['+x', program.path]);
      restartedInTests = program.path;
      final before = DateTime.now().millisecondsSinceEpoch;
      final stopping = Stopping(dir.path);
      // Pressed twice, it starts one.
      await Future.wait([
        stopping.restart(automatic: true),
        stopping.restart(),
      ]);
      expect(stopping.failure, isNull);
      expect(quits, 1);
      final until = DateTime.now().add(const Duration(seconds: 20));
      while (!told.existsSync() && DateTime.now().isBefore(until)) {
        await Future<void>.delayed(const Duration(milliseconds: 20));
      }
      expect(told.readAsLinesSync(), ['--one', 'two words']);

      // What it left tells the new copy when, and that nobody asked for it.
      final left = jsonDecode(marker.readAsStringSync()) as Map;
      expect(left['at'], greaterThanOrEqualTo(before));
      expect(left['automatic'], left['at']);
      expect(startedByRestart, isFalse);
      await readRestart(dir.path);
      expect(startedByRestart, isTrue);
      expect(startedByItself, isTrue);
      expect(marker.existsSync(), isFalse);
      // So that copy does not start itself again at once.
      expect(Stopping(dir.path).restartsByItself, isFalse);
    },
    skip: Platform.isWindows ? 'a shell script stands for the program' : false,
  );

  test(
    'on macOS the bundle is opened again, once the marker is there',
    () async {
      final asked = <MethodCall>[];
      messenger.setMockMethodCallHandler(channel, (call) async {
        expect(marker.existsSync(), isTrue);
        expect(quits, 0);
        asked.add(call);
        return null;
      });
      await Stopping(dir.path).restart();
      expect(asked.single.method, 'startAgain');
      final sent = asked.single.arguments as Map;
      expect(sent['arguments'], ['--one', 'two words']);
      expect(
        (sent['environment'] as Map).keys,
        everyElement(startsWith('FOGATA_')),
      );
      expect(quits, 1);
    },
    skip: Platform.isMacOS ? false : 'only macOS starts it this way',
  );
}
