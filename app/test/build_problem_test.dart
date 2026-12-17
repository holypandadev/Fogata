// A part of the window that fails to build shows a quiet line in a release build, not a
// grey box, and the error is still reported.

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/widgets.dart';

class _Broken extends StatelessWidget {
  const _Broken();

  @override
  Widget build(BuildContext context) => throw StateError('a broken part');
}

void main() {
  testWidgets('a part that fails to build says something went wrong', (
    tester,
  ) async {
    final before = ErrorWidget.builder;
    useBuildProblem();
    await tester.pumpWidget(
      const MaterialApp(
        home: Scaffold(
          body: Column(
            children: [
              Text('kept'),
              Expanded(child: _Broken()),
            ],
          ),
        ),
      ),
    );
    expect(tester.takeException(), isStateError);
    expect(find.text('kept'), findsOneWidget);
    expect(find.byKey(const ValueKey('build-problem')), findsOneWidget);
    expect(find.text(l10n.errSomething), findsOneWidget);
    // Put back within the test: the binding checks it before tear-downs run.
    ErrorWidget.builder = before;
  });
}
