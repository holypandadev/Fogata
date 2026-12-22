// Share pressed again while the first press is still at work: one picker, one of the
// system's dialogs, and the button says it is busy (audit 22-Dec, D3).

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/call.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/screens/shell.dart';
import 'package:fogata/src/theme.dart';
import 'package:fogata/src/widgets.dart';

import 'fake_room.dart';

void main() {
  setUpAll(loadFonts);

  final messenger =
      TestWidgetsFlutterBinding.ensureInitialized().defaultBinaryMessenger;
  const video = MethodChannel('FlutterWebRTC.Method');
  final calls = <String>[];
  late bool portal;
  // What the list of screens, and the capture, wait for.
  late Completer<void> listed;
  late Completer<void> captured;

  setUp(() {
    forgetWaylandAnswer();
    calls.clear();
    portal = false;
    messenger.setMockMethodCallHandler(
      const MethodChannel('window_manager'),
      (call) async => false,
    );
    messenger.setMockMethodCallHandler(video, (call) async {
      calls.add(call.method);
      switch (call.method) {
        case 'fogataWaylandSession':
          return portal;
        case 'createVideoRenderer':
          return {'textureId': 1};
        case 'getDesktopSources':
          await listed.future;
          return <String, Object?>{
            'sources': [
              for (final n in ['1', '2'])
                {
                  'id': n,
                  'name': 'Screen $n',
                  'type': 'screen',
                  'thumbnailSize': {'width': 0, 'height': 0},
                },
            ],
          };
        case 'getDisplayMedia':
          await captured.future;
          throw PlatformException(
            code: 'getDisplayMedia',
            message: 'cancelled',
          );
      }
      return null;
    });
  });
  tearDown(() {
    forgetWaylandAnswer();
    messenger.setMockMethodCallHandler(video, null);
  });

  int asked(String method) => calls.where((c) => c == method).length;

  final share = find.ancestor(
    of: find.byTooltip(l10n.roomShareScreen),
    matching: find.byType(Springy),
  );
  final busy = find.descendant(of: share, matching: find.byType(Spinner));

  Future<void> show(WidgetTester tester) async {
    // Made in the test's own time, for its pumps to carry their answers.
    listed = Completer();
    captured = Completer();
    tester.view.physicalSize = const Size(1920, 1080);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final state = fakeRoom(people: 3);
    await tester.runAsync(state.callState.call!.localScreen.initialize);
    await tester.pumpWidget(
      AppScope(
        state: state,
        child: MaterialApp(
          theme: Fg.darkTokens.themeData,
          home: const Material(child: Shell()),
        ),
      ),
    );
    await tester.pump(const Duration(milliseconds: 500));
  }

  Future<void> some(WidgetTester tester) async {
    for (var i = 0; i < 4; i++) {
      await tester.pump(const Duration(milliseconds: 200));
    }
  }

  Future<void> end(WidgetTester tester) async {
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(minutes: 2));
  }

  testWidgets('pressed twice while the screens are listed opens one picker', (
    tester,
  ) async {
    await show(tester);
    // Both before a frame shows the first at work, and one more after.
    final press = tester.widget<Springy>(share).onTap!;
    press();
    press();
    await some(tester);
    expect(busy, findsOneWidget);
    await tester.tap(share, warnIfMissed: false);
    await some(tester);
    expect(asked('getDesktopSources'), 1);
    listed.complete();
    await some(tester);
    expect(find.text(l10n.roomWhatToShare), findsOneWidget);
    expect(busy, findsNothing);
    await tester.tap(find.text(l10n.commonCancel));
    await some(tester);
    expect(find.text(l10n.roomWhatToShare), findsNothing);
    // It can be pressed again.
    await tester.tap(share);
    await some(tester);
    expect(find.text(l10n.roomWhatToShare), findsOneWidget);
    await end(tester);
  });

  testWidgets("pressed again under the system's dialog opens no other", (
    tester,
  ) async {
    portal = true;
    await show(tester);
    await tester.tap(share);
    await some(tester);
    expect(asked('getDisplayMedia'), 1);
    expect(busy, findsOneWidget);
    await tester.tap(share, warnIfMissed: false);
    await some(tester);
    expect(asked('getDisplayMedia'), 1);
    // The dialog closed with nothing chosen: the button is as before.
    captured.complete();
    await some(tester);
    expect(busy, findsNothing);
    await tester.tap(share);
    await some(tester);
    expect(asked('getDisplayMedia'), 2);
    await end(tester);
  });

  testWidgets('a list that never comes does not keep Share busy for ever', (
    tester,
  ) async {
    await show(tester);
    await tester.tap(share);
    await some(tester);
    expect(busy, findsOneWidget);
    await tester.pump(shareStartLimit);
    await some(tester);
    expect(busy, findsNothing);
    await tester.tap(share);
    await some(tester);
    expect(asked('getDesktopSources'), 2);
    // Both answer at last: the picker of the second press only.
    listed.complete();
    await some(tester);
    expect(find.text(l10n.roomWhatToShare), findsOneWidget);
    await end(tester);
  });
}
