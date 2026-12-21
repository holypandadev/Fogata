// A version this one must update to that is not ready yet is said in the title bar, with a
// way to ask for it again after a failure; an install whose quit stalls frees its button.

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/rust/api/update.dart' as api;
import 'package:fogata/src/rust/frb_generated.dart';
import 'package:fogata/src/theme.dart';
import 'package:fogata/src/update.dart';
import 'package:fogata/src/window.dart' show quitApplication;

/// The core's updater: what it says, and the asks it was given.
class _Core implements RustLibApi {
  api.UiUpdate? now;
  int checks = 0;
  int installs = 0;

  @override
  Future<void> crateApiUpdateCheckForUpdate() async => checks++;

  @override
  Future<api.UiUpdate?> crateApiUpdateUpdateStatus() async => now;

  @override
  Future<void> crateApiUpdateInstallUpdate() async => installs++;

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

final core = _Core();

api.UiUpdate _status(
  api.UiUpdateState state, {
  bool required = true,
  api.UiUpdateFailure? failure,
}) => api.UiUpdate(
  thisBuild: 5,
  thisVersion: '0.1.0-beta.5',
  state: state,
  done: 0,
  total: 0,
  failureKind: failure,
  releaseBuild: 6,
  releaseVersion: '0.1.0-beta.6',
  required_: required,
);

Future<void> _show(WidgetTester tester, Updates updates) => tester.pumpWidget(
  MaterialApp(
    theme: Fg.darkTokens.themeData,
    home: Material(
      child: Center(
        child: UpdatePill(updates: updates, say: (_, {error = false}) {}),
      ),
    ),
  ),
);

Finder get _again => find.byKey(const ValueKey('update-try-again'));
Finder get _required => find.byKey(const ValueKey('update-pill-required'));

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  setUpAll(() => RustLib.initMock(api: core));

  testWidgets(
    'a failed update this version must have says so, and is asked again',
    (tester) async {
      final updates = Updates()
        ..take(
          _status(api.UiUpdateState.failed, failure: api.UiUpdateFailure.disk),
        );
      await _show(tester, updates);
      expect(_required, findsOneWidget);
      expect(find.text(l10n.updateRequired('0.1.0-beta.6')), findsOneWidget);
      expect(
        find.byTooltip(l10n.updateRequiredFailedTip('disk')),
        findsOneWidget,
      );
      core.now = _status(api.UiUpdateState.downloading);
      await tester.tap(_again);
      await tester.pump();
      expect(core.checks, 1);
      // On its way again: said, with nothing to press.
      expect(updates.status?.state, api.UiUpdateState.downloading);
      expect(find.byTooltip(l10n.updateRequiredComingTip), findsOneWidget);
      expect(_again, findsNothing);
    },
  );

  testWidgets('a copy that cannot install itself is not offered to try again', (
    tester,
  ) async {
    final updates = Updates()
      ..take(
        _status(
          api.UiUpdateState.failed,
          failure: api.UiUpdateFailure.cannotInstall,
        ),
      );
    await _show(tester, updates);
    expect(_required, findsOneWidget);
    expect(_again, findsNothing);
  });

  testWidgets('a version that did not take can be installed again', (
    tester,
  ) async {
    for (final required in [true, false]) {
      final updates = Updates()
        ..take(
          _status(
            api.UiUpdateState.failed,
            required: required,
            failure: api.UiUpdateFailure.didNotTake,
          ),
        );
      final before = core.installs;
      final quit = quitApplication;
      quitApplication = () async {};
      addTearDown(() => quitApplication = quit);
      await _show(tester, updates);
      expect(updates.ready, isFalse, reason: 'the splash leaves it alone');
      await tester.tap(find.byKey(const ValueKey('update-restart')));
      await tester.pump();
      expect(core.installs, before + 1);
      await tester.pumpWidget(const SizedBox());
      await tester.pump(const Duration(minutes: 6));
    }
  });

  testWidgets('an update that is not required and failed shows nothing', (
    tester,
  ) async {
    final updates = Updates()
      ..take(_status(api.UiUpdateState.failed, required: false));
    await _show(tester, updates);
    expect(_required, findsNothing);
    expect(find.byKey(const ValueKey('update-pill')), findsNothing);
  });

  test('an install whose quit does not come frees its button', () async {
    final before = Updates.quitWait;
    Updates.quitWait = const Duration(milliseconds: 50);
    final quit = quitApplication;
    var quits = 0;
    // The quit is asked for, and never comes.
    quitApplication = () async => quits++;
    addTearDown(() {
      Updates.quitWait = before;
      quitApplication = quit;
    });
    final updates = Updates()..take(_status(api.UiUpdateState.ready));
    expect(await updates.install(), isNull);
    expect(updates.installing, isTrue);
    expect(quits, 1);
    // The core says it installs; once it waited as long, it says the install failed,
    // with no event: the pill is free again (audit 21-Dec UI102).
    updates.take(_status(api.UiUpdateState.installing));
    core.now = _status(
      api.UiUpdateState.failed,
      failure: api.UiUpdateFailure.cannotInstall,
    );
    await Future<void>.delayed(const Duration(milliseconds: 100));
    expect(updates.installing, isFalse);
    expect(updates.underWay, isFalse);
  });

  testWidgets('a required update being installed keeps its restart pill '
      '(audit 19-Dec BA8)', (tester) async {
    final updates = Updates()..take(_status(api.UiUpdateState.ready));
    await _show(tester, updates);
    final restart = find.byKey(const ValueKey('update-restart'));
    expect(restart, findsOneWidget);
    // Restart was pressed: the core installs, and the quit has not come yet.
    updates.installing = true;
    updates.take(_status(api.UiUpdateState.installing));
    await tester.pump();
    expect(_required, findsNothing);
    expect(restart, findsOneWidget);
    expect(find.text(l10n.updateRequired('0.1.0-beta.6')), findsOneWidget);
    // The core installing it, with no restart pressed here, is not "on its way" either.
    await _show(tester, Updates()..take(_status(api.UiUpdateState.installing)));
    expect(_required, findsNothing);
    expect(restart, findsOneWidget);
  });
}
