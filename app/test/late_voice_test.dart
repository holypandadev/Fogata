import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/call.dart';

/// One reading, 2 s after the one before: `packets` received so far, and the voice
/// emitted over the 2 s (none when no packet came) waited `late` ms past WebRTC's target
/// of `target` ms, of which `minimum` ms is what WebRTC estimates the network needs (the
/// whole target where not given), with `concealed` ms of it concealed.
class _Step {
  const _Step(
    this.packets, {
    this.late = 0,
    this.target = 60,
    this.minimum,
    this.concealed = 0,
  });
  final int packets;
  final int late;
  final int target;
  final int? minimum;
  final int concealed;
}

List<VoiceReading> _readings(List<_Step> steps) {
  final out = <VoiceReading>[];
  num delay = 0, target = 0, minimum = 0, emitted = 0, concealed = 0;
  int? last;
  for (final s in steps) {
    if (last != null && s.packets != last) {
      const n = 96000; // 2 s at 48 kHz
      emitted += n;
      target += n * s.target / 1000;
      minimum += n * (s.minimum ?? s.target) / 1000;
      delay += n * (s.target + s.late) / 1000;
    }
    concealed += s.concealed / 1000;
    last = s.packets;
    out.add((
      packets: s.packets,
      delay: delay,
      target: target,
      minimum: minimum,
      emitted: emitted,
      concealed: concealed,
    ));
  }
  return out;
}

/// Runs [lateVoiceStep] over the readings, their microphone as `mic` gives it at each
/// (on at every one where not given); the indexes of the readings that drop what waits.
///
/// Their state turning their microphone off or on just before a reading (`micChanged`,
/// indexes) is taken as [Call] takes it ([lateVoiceMicChanged]).
List<int> _drops(
  List<_Step> steps, [
  List<bool>? mic,
  Set<int> micChanged = const {},
]) {
  final readings = _readings(steps);
  var watch = lateVoiceStart;
  final drops = <int>[];
  for (var i = 1; i < readings.length; i++) {
    if (micChanged.contains(i)) watch = lateVoiceMicChanged(watch);
    final step = lateVoiceStep(
      before: readings[i - 1],
      now: readings[i],
      watch: watch,
      mic: mic?[i] ?? true,
    );
    watch = step.watch;
    if (step.drop) drops.add(i);
  }
  return drops;
}

List<_Step> _plain(List<(int packets, int late)> steps) => [
  for (final (packets, late) in steps) _Step(packets, late: late),
];

void main() {
  test('an unmute is no stall: the voice that follows is not dropped', () {
    // Item 40 (unmute:headset loop, run 47570549010 job 20): the microphone off sends
    // nothing; on, the first reading still had nothing, and 10 s later their voice
    // waited 472 ms: it was dropped, and the other side heard 1.3 s of silence.
    final steps = _plain([
      (1192, 0), (1192, 0), (1192, 0), // microphone off
      (1192, 0), // just turned on: nothing yet
      (1290, 120), (1360, 200), (1451, 300), (1542, 350), (1618, 472),
    ]);
    final mic = [false, false, false, true, true, true, true, true, true];
    expect(_drops(steps, mic), isEmpty);
  });

  test('the silence before an unmute\'s first packet is no stall', () {
    // The reading the voice starts in conceals what came before its first packet.
    final steps = [
      const _Step(1192), const _Step(1192), // microphone off
      const _Step(1250, concealed: 1400, late: 100),
      const _Step(1350, late: 600),
      const _Step(1450, late: 350),
    ];
    expect(_drops(steps, [false, false, true, true, true]), isEmpty);
  });

  test('a stall of the network while their voice arrives is dropped', () {
    final steps = _plain([
      (1000, 0), (1100, 0), (1200, 0),
      (1200, 0), // nothing came: a stall
      (1350, 900), // what waited, all at once
    ]);
    expect(_drops(steps), [4]);
  });

  test('a stall looks for late voice over the next five readings only', () {
    final steps = _plain([
      (1000, 0), (1100, 0), (1100, 0),
      (1200, 50), (1300, 50), (1400, 50), (1500, 50), (1600, 50),
      (1700, 900), // the sixth: no longer taken for the stall's backlog
    ]);
    expect(_drops(steps), isEmpty);
  });

  test('a stall over several readings is one stall', () {
    final steps = _plain([
      (1000, 0),
      (1100, 0),
      (1100, 0),
      (1100, 0),
      (1100, 0),
      (1300, 50),
      (1400, 600),
    ]);
    expect(_drops(steps), [6]);
  });

  test('nothing from a microphone off arms nothing', () {
    final steps = _plain([(1000, 0), (1100, 0), (1100, 0), (1200, 900)]);
    expect(_drops(steps, [true, true, false, true]), isEmpty);
  });

  test('a microphone turned off ends the look for late voice', () {
    // A stall, then they mute: the voice after their unmute waits as it starts.
    final steps = [
      const _Step(1000), const _Step(1100),
      const _Step(1100), // a stall
      const _Step(1100), const _Step(1100), // muted
      const _Step(1200, late: 500, concealed: 1000),
    ];
    expect(_drops(steps, [true, true, true, false, true, true]), isEmpty);
  });

  group('a stall shorter than a reading, then a burst (item 45)', () {
    // Run 47617858649, unmute-headset-7 run 4: their packets came up to 718 ms late, then
    // all at once, inside one reading that concealed 0.78 s; the delay then held at
    // 0.85 s for the rest of the unmute, over 10 s.
    test('is dropped when the clump raised the target with the delay', () {
      final steps = [
        const _Step(1000),
        const _Step(1100),
        const _Step(1200),
        const _Step(1300),
        const _Step(1400, concealed: 780, target: 400, late: 150),
        const _Step(1500, target: 850),
        const _Step(1600, target: 850),
      ];
      expect(_drops(steps), [5]);
    });

    test('is dropped when the target stayed where it was', () {
      final steps = [
        const _Step(900),
        const _Step(1000),
        const _Step(1100),
        const _Step(1200),
        const _Step(1300, concealed: 700, late: 200),
        const _Step(1400, late: 790),
      ];
      expect(_drops(steps), [5]);
    });

    test('the lip sync WebRTC adds on purpose is no backlog', () {
      // The target rose and the minimum (what the network needs) did not.
      final steps = [
        const _Step(1000),
        const _Step(1100),
        const _Step(1200),
        const _Step(1300, concealed: 300, target: 300, minimum: 60),
        const _Step(1400, target: 700, minimum: 70),
        const _Step(1500, target: 700, minimum: 70),
      ];
      expect(_drops(steps), isEmpty);
    });
  });

  group(
    'an unmute\'s start spilling into the next reading (loop 47648433673)',
    () {
      // 555 unmutes: over 100 ms concealed in the reading with the unmute in 453, and in
      // the next one (+1.8 to 2.8 s) in 94 more, the start spilling over. A mute under 2 s
      // (7 of 185) also made WebRTC's target and minimum jump from 40-134 ms to 1.8-2 s
      // (their RTP time frozen while muted), the delay climbing below it: no stall's
      // backlog, and the unmute's own flush is what fixes it.
      const speech = [_Step(1000), _Step(1100), _Step(1200), _Step(1300)];

      test('after a mute over a whole reading, nothing is armed', () {
        final steps = [
          ...speech,
          const _Step(1300), const _Step(1300), // muted
          const _Step(1350, concealed: 1400, late: -40), // the unmute
          const _Step(1450, concealed: 300, target: 1346, late: -1100),
          const _Step(1550, target: 1900, late: -1500),
          const _Step(1650, target: 1900, late: -1300),
          const _Step(1750, target: 1900, late: -1100),
        ];
        final mic = [for (var i = 0; i < steps.length; i++) i < 4 || i > 5];
        expect(_drops(steps, mic, {4, 6}), isEmpty);
      });

      test('after a mute shorter than a reading, nothing is armed', () {
        // Packets in every reading: only their state tells of the mute.
        final steps = [
          ...speech,
          const _Step(1350, concealed: 1300, late: -40), // muted and back
          const _Step(1450, concealed: 250, target: 1900, late: -1500),
          const _Step(1550, target: 1900, late: -1400),
          const _Step(1650, target: 1900, late: -1200),
        ];
        expect(_drops(steps, null, {4}), isEmpty);
      });

      test('concealment early in an unmute with nothing late behind it', () {
        // j1: 0.50 s concealed at +3.3 s; j37: 0.13 s at +5.2 s.
        final steps = [
          ...speech,
          const _Step(1300), // muted
          const _Step(1350, concealed: 1400),
          const _Step(1450, concealed: 500, late: 80),
          const _Step(1550, concealed: 130, late: 30),
          const _Step(1650, late: 20),
          const _Step(1750),
        ];
        final mic = [for (var i = 0; i < steps.length; i++) i != 4];
        expect(_drops(steps, mic, {4, 5}), isEmpty);
      });

      test('a stall once their voice has settled is still dropped', () {
        final steps = [
          ...speech,
          const _Step(1300), // muted
          const _Step(1350, concealed: 1400),
          const _Step(1450, concealed: 300),
          const _Step(1550),
          const _Step(1650),
          const _Step(1750, concealed: 700, late: 200),
          const _Step(1850, late: 790),
        ];
        final mic = [for (var i = 0; i < steps.length; i++) i != 4];
        expect(_drops(steps, mic, {4, 5}), [10]);
      });
    },
  );

  test('a look a mute ended leaves a later stall to be dropped', () {
    // A stall arms the look; their mute ends it (their state, [lateVoiceMicChanged]);
    // after their unmute and three readings of their voice, a stall is dropped again.
    final steps = [
      const _Step(1000),
      const _Step(1100),
      const _Step(1200),
      const _Step(1300),
      const _Step(1300), // a stall: the look armed
      const _Step(1300), const _Step(1300), // muted
      const _Step(
        1400,
        concealed: 1400,
        late: 700,
      ), // the unmute: not the stall's
      const _Step(1500, concealed: 300), const _Step(1600), const _Step(1700),
      const _Step(1800, concealed: 700, late: 200), // a stall, settled
      const _Step(1900, late: 790),
    ];
    final mic = [for (var i = 0; i < steps.length; i++) i != 5 && i != 6];
    expect(_drops(steps, mic, {5, 7}), [12]);
  });

  test('normal speech with steady arrival never drops', () {
    // Jitter moving WebRTC's target up and down with the delay a little either side,
    // a few losses concealed, one of them over 100 ms, and the target rising with the
    // network's jitter, the delay following it.
    final steps = <_Step>[];
    var packets = 1000;
    const targets = [60, 80, 120, 90, 60, 150, 250, 200, 140, 100];
    const lates = [10, -20, 40, 25, -30, 60, 0, 35, -10, 20];
    const concealed = [0, 20, 0, 60, 0, 150, 0, 0, 40, 0];
    for (var round = 0; round < 3; round++) {
      for (var i = 0; i < targets.length; i++) {
        packets += 100;
        steps.add(
          _Step(
            packets,
            target: targets[i],
            late: lates[i],
            concealed: concealed[i],
          ),
        );
      }
    }
    // The jitter growing conceals a little at first, which is taken for a stall: the
    // delay follows the target, and the rise stays under 400 ms.
    const ramp = [120, 200, 300, 380, 380, 300, 200];
    const rampConcealed = [120, 120, 0, 0, 0, 0, 0];
    for (var i = 0; i < ramp.length; i++) {
      packets += 100;
      steps.add(
        _Step(packets, target: ramp[i], late: 30, concealed: rampConcealed[i]),
      );
    }
    expect(_drops(steps), isEmpty);
  });

  test('the target jumping with the jitter is no backlog', () {
    // A burst of jitter: WebRTC's target goes from 60 to 480 ms within a reading and the
    // delay with it, nothing concealed: no stall, nothing dropped.
    final steps = [
      for (var p = 1000; p <= 1500; p += 100) _Step(p),
      const _Step(1600, target: 480, late: 20),
      const _Step(1700, target: 480, late: 10),
      const _Step(1800, target: 460),
      const _Step(1900, target: 400),
    ];
    expect(_drops(steps), isEmpty);
  });

  test('a drop is not repeated in a loop', () {
    // After the drop the jitter buffer is empty: WebRTC conceals while it fills again,
    // and its target, raised by the clump, comes down only slowly.
    final steps = [
      const _Step(900), const _Step(1000), const _Step(1100), const _Step(1200),
      const _Step(1300, concealed: 780, target: 400, late: 150),
      const _Step(1400, target: 850), // dropped
      const _Step(1500, concealed: 250, target: 850, late: -300),
      const _Step(1600, concealed: 150, target: 800),
      const _Step(1700, concealed: 120, target: 750, late: 50),
      for (var p = 1800; p <= 2600; p += 100) _Step(p, target: 700),
      const _Step(2700, concealed: 200, target: 700),
      const _Step(2800, target: 700),
    ];
    expect(_drops(steps), [5]);
  });

  test('a muted participant never sets off a drop', () {
    // Their microphone off, as this device last heard: even a reading with concealment
    // or a delay past the target, and one with nothing, arm nothing.
    final steps = [
      const _Step(1000),
      const _Step(1100),
      const _Step(1200),
      const _Step(1300, concealed: 780, target: 400, late: 150),
      const _Step(1400, target: 850),
      const _Step(1400),
      const _Step(1500, late: 900),
      const _Step(1600, late: 900),
      const _Step(1700, late: 900),
      const _Step(1800, late: 900),
    ];
    expect(_drops(steps, List.filled(steps.length, false)), isEmpty);
  });
}
