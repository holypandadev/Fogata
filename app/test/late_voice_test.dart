import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';

typedef _Reading = ({num packets, num delay, num target, num emitted});

/// Readings 2 s apart: `packets` received so far, and voice emitted over the 2 s that
/// waited `lateMs` longer than WebRTC aimed for (none emitted when no packet came).
List<_Reading> _readings(List<(int packets, int lateMs)> steps) {
  final out = <_Reading>[];
  num delay = 0, target = 0, emitted = 0;
  int? last;
  for (final (packets, lateMs) in steps) {
    if (last != null && packets != last) {
      const n = 96000; // 2 s at 48 kHz
      emitted += n;
      target += n * 0.06;
      delay += n * (0.06 + lateMs / 1000);
    }
    last = packets;
    out.add((packets: packets, delay: delay, target: target, emitted: emitted));
  }
  return out;
}

/// Runs [lateVoiceStep] over the readings, the microphone as `mic` gives it at each;
/// the indexes of the readings that drop what waits.
List<int> _drops(List<_Reading> readings, List<bool> mic) {
  var gap = 0;
  var flowing = false;
  final drops = <int>[];
  for (var i = 1; i < readings.length; i++) {
    final step = lateVoiceStep(
      before: readings[i - 1],
      now: readings[i],
      gap: gap,
      flowing: flowing,
      mic: mic[i],
    );
    gap = step.gap;
    flowing = step.flowing;
    if (step.drop) drops.add(i);
  }
  return drops;
}

void main() {
  test('an unmute is no stall: the voice that follows is not dropped', () {
    // Item 40 (unmute:headset loop, run 47570549010 job 20): the microphone off sends
    // nothing; on, the first reading still had nothing, and 10 s later their voice
    // waited 472 ms: it was dropped, and the other side heard 1.3 s of silence.
    final readings = _readings([
      (1192, 0), (1192, 0), (1192, 0), // microphone off
      (1192, 0), // just turned on: nothing yet
      (1290, 120), (1360, 200), (1451, 300), (1542, 350), (1618, 472),
    ]);
    final mic = [false, false, false, true, true, true, true, true, true];
    expect(_drops(readings, mic), isEmpty);
  });

  test('a stall of the network while their voice arrives is dropped', () {
    final readings = _readings([
      (1000, 0), (1100, 0), (1200, 0),
      (1200, 0), // nothing came: a stall
      (1350, 900), // what waited, all at once
    ]);
    expect(_drops(readings, List.filled(readings.length, true)), [4]);
  });

  test('a stall looks for late voice over the next five readings only', () {
    final readings = _readings([
      (1000, 0), (1100, 0), (1100, 0),
      (1200, 50), (1300, 50), (1400, 50), (1500, 50), (1600, 50),
      (1700, 900), // the sixth: no longer taken for the stall's backlog
    ]);
    expect(_drops(readings, List.filled(readings.length, true)), isEmpty);
  });

  test('a stall over several readings is one stall', () {
    final readings = _readings([
      (1000, 0),
      (1100, 0),
      (1100, 0),
      (1100, 0),
      (1100, 0),
      (1300, 50),
      (1400, 600),
    ]);
    expect(_drops(readings, List.filled(readings.length, true)), [6]);
  });

  test('nothing from a microphone off arms nothing', () {
    final readings = _readings([(1000, 0), (1100, 0), (1100, 0), (1200, 900)]);
    expect(_drops(readings, [true, true, false, true]), isEmpty);
  });
}
