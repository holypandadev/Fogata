import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/rust/api/update.dart';
import 'package:fogata/src/rust/frb_generated.dart';
import 'package:fogata/src/splash.dart';
import 'package:fogata/src/update.dart';
import 'package:fogata/src/window.dart';

import 'fake_time.dart';

/// A core whose updater goes through [script]: the state it says at each moment since the
/// splash asked it to check.
class _Core implements RustLibApi {
  UiUpdateState Function(Duration since) script = (_) => UiUpdateState.upToDate;
  DateTime? asked;
  int installs = 0;

  @override
  Future<void> crateApiUpdateCheckForUpdate() async {
    asked = splashClock();
  }

  @override
  Future<UiUpdate?> crateApiUpdateUpdateStatus() async {
    final since = splashClock().difference(asked ?? splashClock());
    final state = script(since);
    final coming =
        state != UiUpdateState.upToDate && state != UiUpdateState.checking;
    return UiUpdate(
      thisBuild: 5,
      thisVersion: '0.1.0-beta.5',
      state: state,
      // A download moving: a little more each moment.
      done: state == UiUpdateState.downloading ? since.inMilliseconds : 0,
      total: state == UiUpdateState.downloading ? 1000000 : 0,
      releaseBuild: coming ? 6 : null,
      releaseVersion: coming ? '0.1.0-beta.6' : null,
      required_: false,
    );
  }

  @override
  Future<void> crateApiUpdateInstallUpdate() async {
    installs++;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  final realSplashClock = splashClock;
  tearDown(() => splashClock = realSplashClock);

  /// Runs [body] in fake time, the splash's clock with it.
  Future<void> inSplashTime(Future<void> Function() body) => inFakeTime((time) {
    final start = DateTime(2026, 11, 19, 9);
    splashClock = () => start.add(time.elapsed);
    return body();
  });

  final core = _Core();
  setUpAll(() => RustLib.initMock(api: core));
  var quits = 0;
  setUp(() {
    core
      ..asked = null
      ..installs = 0;
    quits = 0;
    quitApplication = () async => quits++;
    for (final channel in ['fogata/desktop', 'window_manager']) {
      TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
          .setMockMethodCallHandler(
            MethodChannel(channel),
            (call) async => null,
          );
    }
  });

  /// Runs the splash's end as Fogata does after starting; true when it opened this version.
  Future<bool> splash({bool askFriends = true, Updates? updates}) =>
      finishSplash(
        splash: Splash(),
        updates: updates ?? Updates(),
        started: true,
        askFriends: askFriends,
        shownAt: splashClock(),
        say: (_, {error = false}) {},
        nameOf: (_) => null,
      );

  UiUpdateState at(Duration since, List<(int ms, UiUpdateState state)> steps) {
    var state = steps.first.$2;
    for (final (ms, s) in steps) {
      if (since.inMilliseconds >= ms) state = s;
    }
    return state;
  }

  // The releases page answers after a few seconds, a newer version comes down and is
  // checked: the splash installs it and Fogata restarts into it.
  test(
    'a newer version found while checking is installed by the splash',
    () => inSplashTime(() async {
      core.script = (since) => at(since, [
        (0, UiUpdateState.checking),
        (2500, UiUpdateState.downloading),
        (3500, UiUpdateState.ready),
      ]);
      final wait = Updates.quitWait;
      Updates.quitWait = const Duration(seconds: 2);
      addTearDown(() => Updates.quitWait = wait);
      final updates = Updates();
      expect(await splash(updates: updates), isFalse);
      expect(core.installs, 1);
      await Future<void>.delayed(const Duration(milliseconds: 700));
      expect(quits, 1);
      // A quit that never comes frees the install for the window (audit 21-Dec, BA203).
      expect(updates.installing, isTrue);
      await Future<void>.delayed(Updates.quitWait);
      expect(updates.installing, isFalse);
    }),
  );

  // A newer version downloaded before (while Fogata ran) is found once what is kept on
  // disk is read: installed too.
  test('a newer version already here is installed by the splash', () async {
    core.script = (since) =>
        at(since, [(0, UiUpdateState.checking), (400, UiUpdateState.ready)]);
    expect(await splash(), isFalse);
    expect(core.installs, 1);
  });

  // Nothing newer anywhere: the splash opens this version as soon as the check ends.
  test('with nothing newer the splash opens this version', () async {
    core.script = (since) => at(since, [
      (0, UiUpdateState.checking),
      (1200, UiUpdateState.upToDate),
    ]);
    final start = DateTime.now();
    expect(await splash(), isTrue);
    expect(core.installs, 0);
    expect(
      DateTime.now().difference(start),
      lessThan(const Duration(seconds: 3)),
    );
  });

  // A download that stops moving is left to go on behind the main window.
  test(
    'a download that stalls is not waited for',
    () => inSplashTime(() async {
      core.script = (since) => at(since, [
        (0, UiUpdateState.checking),
        (500, UiUpdateState.verifying),
      ]);
      final start = splashClock();
      expect(await splash(), isTrue);
      expect(core.installs, 0);
      expect(
        splashClock().difference(start),
        lessThan(const Duration(seconds: 20)),
      );
    }),
  );
}
