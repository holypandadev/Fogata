import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:fogata/src/l10n.dart';
import 'package:fogata/src/screens/settings.dart' show VersionPill;
import 'package:fogata/src/theme.dart';
import 'package:fogata/src/version.dart';

void main() {
  test('the version the window shows is THIS_VERSION of the Rust side', () {
    final source = File('../crates/fogata-update/src/lib.rs')
        .readAsStringSync();
    final match = RegExp(r'pub const THIS_VERSION: &str = "([^"]+)";')
        .firstMatch(source);
    expect(match, isNotNull);
    expect(appVersion, match!.group(1));
  });

  test('pubspec.yaml names the same version without its pre-release part', () {
    final line = File('pubspec.yaml')
        .readAsLinesSync()
        .firstWhere((l) => l.startsWith('version:'));
    expect(
      line.substring(8).trim().split('+').first,
      appVersion.split('-').first,
    );
  });

  test('a version with a pre-release part is a pre-release', () {
    expect(isPreRelease('0.1.0-beta.14'), isTrue);
    expect(isPreRelease('1.2.0-rc.1+5'), isTrue);
    expect(isPreRelease('0.1.0'), isFalse);
    expect(isPreRelease('1.0.0+build-7'), isFalse);
  });

  testWidgets('Settings says pre-release only for one', (tester) async {
    Future<void> show(String version) => tester.pumpWidget(
      MaterialApp(
        theme: Fg.darkTokens.themeData,
        home: Material(
          child: Center(child: VersionPill(version: version)),
        ),
      ),
    );
    await show('0.1.0-beta.14');
    expect(find.text('Fogata 0.1.0-beta.14'), findsOneWidget);
    expect(find.byKey(const ValueKey('pre-release')), findsOneWidget);
    expect(find.byTooltip(l10n.settingsPreRelease), findsOneWidget);
    await show('0.1.0');
    expect(find.text('Fogata 0.1.0'), findsOneWidget);
    expect(find.byKey(const ValueKey('pre-release')), findsNothing);
    expect(find.byTooltip(l10n.settingsPreRelease), findsNothing);
  });
}
