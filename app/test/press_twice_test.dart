// Enter or a button pressed again before a frame shows the first press at work does the
// thing once, and a window that works is not dismissed under it (audit 21-Dec, UI202 and
// UI204; audit 22-Dec, D4). UI203 is in recovery_test.dart, with the core it needs.

import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/rust/api/account_move.dart';
import 'package:fogata/src/rust/api/types.dart';
import 'package:fogata/src/rust/frb_generated.dart';
import 'package:fogata/src/screens/continue_group.dart';
import 'package:fogata/src/screens/friends.dart';
import 'package:fogata/src/screens/move_account.dart';
import 'package:fogata/src/theme.dart';
import 'package:fogata/src/widgets.dart';

import 'fake_room.dart';

class _Core implements RustLibApi {
  final added = <String>[];
  final sent = <String>[];
  final made = <(String, List<String>)>[];

  /// What adding a friend and making a group wait for: made in the test's own time.
  Completer<void> answer = Completer();

  @override
  Future<UiInvitation> crateApiAppFriendCode() async => UiInvitation(
    text: '1234-5678',
    expiresMs: DateTime.now().millisecondsSinceEpoch + 600000,
  );

  @override
  Future<void> crateApiAppAddFriend({required String text}) {
    added.add(text);
    return answer.future;
  }

  @override
  Future<String> crateApiAppContinueGroup({
    required String groupId,
    required String name,
    required List<String> without,
  }) async {
    made.add((name, without));
    await answer.future;
    return 'new';
  }

  @override
  UiCodeProblem? crateApiAccountMoveMoveCodeProblem({required String code}) =>
      null;

  @override
  Stream<UiMoveEvent> crateApiAccountMoveMoveSend({
    required String dataDir,
    required String code,
    required String computer,
  }) {
    sent.add(code);
    return const Stream.empty();
  }

  @override
  dynamic noSuchMethod(Invocation invocation) =>
      throw UnimplementedError('${invocation.memberName}');
}

void main() {
  final core = _Core();
  setUpAll(() => RustLib.initMock(api: core));
  setUp(() {
    core.added.clear();
    core.sent.clear();
    core.made.clear();
  });

  Future<void> show(WidgetTester tester, AppState state, Widget child) async {
    core.answer = Completer();
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      const MethodChannel('window_manager'),
      (call) async => false,
    );
    tester.view.physicalSize = const Size(1440, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    await tester.pumpWidget(
      AppScope(
        state: state,
        child: MaterialApp(
          theme: Fg.darkTokens.themeData,
          home: Scaffold(body: child),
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

  Future<void> end(WidgetTester tester, AppState state) async {
    state.toasts.dispose();
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 2));
  }

  testWidgets('Enter twice finishes a move once (UI202)', (tester) async {
    final state = fakeRoom(people: 1)
      ..moveState = const UiMoveState(
        kind: 'moving',
        name: 'Marta',
        computer: 'Leo’s desktop',
        atMs: 0,
      );
    await show(
      tester,
      state,
      const SizedBox(width: 1000, height: 800, child: MovedScreen()),
    );
    final field = find.descendant(
      of: find.byKey(const ValueKey('move-finish-field')),
      matching: find.byType(TextField),
    );
    await tester.enterText(field, 'K7QM2-XR9PD');
    final enter = tester.widget<TextField>(field).onSubmitted!;
    enter('K7QM2-XR9PD');
    enter('K7QM2-XR9PD');
    await some(tester);
    expect(core.sent, ['K7QM2-XR9PD']);
    await end(tester, state);
  });

  testWidgets('Enter twice adds a friend once (UI204)', (tester) async {
    final state = AppState('/nonexistent/fogata-press-twice-test');
    await show(tester, state, const Friends());
    final field = find.byWidgetPredicate(
      (w) =>
          w is TextField &&
          w.decoration?.hintText == l10n.friendsPastePlaceholder,
    );
    await tester.enterText(field, 'FGT-7Q4MK');
    await tester.pump();
    final enter = tester.widget<TextField>(field).onSubmitted!;
    enter('FGT-7Q4MK');
    enter('FGT-7Q4MK');
    await some(tester);
    expect(core.added, ['FGT-7Q4MK']);
    core.answer.complete();
    await some(tester);
    await end(tester, state);
  });

  /// The window that goes on from "Friday games" without the first other member, ready.
  Future<AppState> continuing(WidgetTester tester) async {
    final state = fakeRoom(people: 2);
    state.contacts.members['g'] = [
      for (final (i, p) in [other(0), me].indexed)
        UiMember(
          away: false,
          person: p,
          rank: i,
          manager: i == 0,
          me: p == me,
          waitingForKey: false,
          fingerprint: '7Q4M K2XR 9PLD 3VHC',
        ),
    ];
    await show(
      tester,
      state,
      Builder(
        builder: (context) => TextButton(
          onPressed: () =>
              showContinueGroup(context, state.contacts.groups.single),
          child: const Text('open'),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    await some(tester);
    await tester.tap(find.byKey(ValueKey('without-${other(0).id}')));
    await some(tester);
    return state;
  }

  final make = find.byKey(const ValueKey('continue-make'));
  List<String> said(AppState state) => [
    for (final t in state.toasts.list) t.text,
  ];

  testWidgets('pressed twice, one group is made, and the window stays until it '
      'is (D4)', (tester) async {
    final state = await continuing(tester);
    final press = tester.widget<FgButton>(make).onTap!;
    press();
    press();
    await some(tester);
    expect(core.made, hasLength(1));
    // Neither Escape, a click outside nor Cancel closes it meanwhile.
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await some(tester);
    expect(make, findsOneWidget);
    await tester.tapAt(const Offset(5, 5));
    await some(tester);
    expect(make, findsOneWidget);
    await tester.tap(find.text(l10n.commonCancel), warnIfMissed: false);
    await some(tester);
    expect(make, findsOneWidget);
    core.answer.complete();
    await some(tester);
    expect(make, findsNothing);
    expect(
      said(state),
      contains(l10n.groupSettingsContinueMade('Friday games (new)')),
    );
    await end(tester, state);
  });

  testWidgets('a group that could not be made is said, and the window can be '
      'closed again (D4)', (tester) async {
    final state = await continuing(tester);
    await tester.tap(make);
    await some(tester);
    core.answer.completeError(AnyhowException('the disk is full'));
    await some(tester);
    expect(make, findsOneWidget);
    expect(said(state), hasLength(1));
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await some(tester);
    expect(make, findsNothing);
    await end(tester, state);
  });
}
