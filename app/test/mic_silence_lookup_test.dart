// The application's own lookup of the mute's silence (micSilence, micSilentNow: dart:ffi,
// DynamicLibrary.process()) against the plugin's C functions
// (third_party/flutter_webrtc/common/cpp/src/fogata_mic_silence.cc), built here into a
// library with hidden symbols as the plugin's is. macOS only, where a library dart:ffi
// opens is reachable from the process lookup (on Linux, common/cpp/test/run_tests.sh
// looks them up in a program linked to such a library, mic_silence_export_test.cc).

import 'dart:ffi';
import 'dart:io';

import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';

void main() {
  final skip = !Platform.isMacOS
      ? 'macOS only'
      : Process.runSync('which', ['clang++']).exitCode != 0
      ? 'no clang++'
      : false;

  test(
    'the silence is set and read through the C functions found in the process',
    () async {
      final dir = await Directory.systemTemp.createTemp('fogata_silence');
      addTearDown(() => dir.delete(recursive: true));
      final library = '${dir.path}/libfogata_silence.dylib';
      final built = await Process.run('clang++', [
        '-std=c++17',
        '-O1',
        '-shared',
        '-fPIC',
        '-fvisibility=hidden',
        '-fvisibility-inlines-hidden',
        '-Ithird_party/flutter_webrtc/common/cpp/include',
        'third_party/flutter_webrtc/common/cpp/src/fogata_mic_silence.cc',
        '-o',
        library,
      ]);
      expect(built.exitCode, 0, reason: '${built.stderr}');

      expect(micSilenceDirect, isNull, reason: 'not looked for yet');
      expect(micSilentNow(), isNull, reason: 'not in the process yet');
      DynamicLibrary.open(library);

      expect(micSilentNow(), isFalse);
      micSilence(true, 1);
      expect(micSilenceDirect, isTrue, reason: 'found in the process');
      expect(micSilentNow(), isTrue, reason: 'silent at once, on this thread');
      micSilenceHold(true, 1);
      micSilence(false, 2);
      expect(micSilentNow(), isTrue, reason: 'held by the call that stops');
      micSilenceHold(false, 1);
      expect(micSilentNow(), isFalse);
    },
    skip: skip,
  );
}
