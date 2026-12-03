import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_webrtc/flutter_webrtc.dart';
import 'package:fogata/src/app_state.dart';
import 'package:fogata/src/screens/shell.dart';
import 'package:fogata/src/theme.dart';

import 'fake_room.dart';

void main() {
  setUpAll(loadFonts);

  setUp(() {
    // The window's buttons ask the window manager, which tests do not have.
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger
        .setMockMethodCallHandler(
          const MethodChannel('window_manager'),
          (call) async => false,
        );
  });

  testWidgets(
    'a screen shared without PipeWire says why it goes without sound',
    (tester) async {
      tester.view.physicalSize = const Size(1920, 1080);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final state = fakeRoom(people: 3);
      final call = state.callState.call!;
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
      const why =
          'Sound can’t be shared from this computer: it needs PipeWire, which isn’t '
          'running here. Only the picture is shared.';
      expect(find.byTooltip(why), findsNothing);
      call
        ..sharing = true
        ..soundNeedsPipeWire = true;
      state.callState.notifyListeners();
      await tester.pump(const Duration(milliseconds: 500));
      expect(find.byTooltip(why), findsOneWidget);
      // Not the button that shares the sound.
      expect(find.byTooltip('Share the sound too'), findsNothing);
      call
        ..sharing = false
        ..soundNeedsPipeWire = false;
      await tester.pumpWidget(const SizedBox());
      await tester.pump(const Duration(minutes: 2));
    },
  );

  for (final size in const [Size(960, 640), Size(1920, 1080)]) {
    testWidgets(
      'files are shared from the chat, not the controls, ${size.width}',
      (tester) async {
        tester.view.physicalSize = size;
        tester.view.devicePixelRatio = 1;
        addTearDown(tester.view.reset);
        final state = fakeRoom(people: 3);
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
        for (final chat in [true, false]) {
          // Not awaited: saving the choice is real file work, which fake time never ends.
          unawaited(state.setRoomChat(chat));
          await tester.pump(const Duration(milliseconds: 1500));
          expect(
            find.byTooltip(chat ? 'Hide the chat' : 'Show the chat'),
            findsOneWidget,
          );
          // The pill of controls around Leave has no button for files.
          final bar = find
              .ancestor(
                of: find.byKey(const ValueKey('leave')),
                matching: find.byType(FittedBox),
              )
              .first;
          expect(
            find.byTooltip('Hide the chat'),
            chat ? findsOneWidget : findsNothing,
          );
          expect(
            find.descendant(of: bar, matching: find.byTooltip('Share files')),
            findsNothing,
          );
          expect(
            find.descendant(
              of: bar,
              matching: find.byTooltip('Turn the camera on'),
            ),
            findsOneWidget,
          );
          // The arrows beside the microphone, deafen, the camera and the screen are wide
          // enough to hit (before the pill is scaled down to fit, as all its buttons are).
          for (final tip in [
            'Microphone options',
            'Speaker options',
            'Camera options',
            'Stream quality',
          ]) {
            expect(
              tester.getSize(find.byTooltip(tip).last).width,
              greaterThanOrEqualTo(24),
              reason: tip,
            );
          }
          // The chat's own clip is there while the chat shows.
          if (chat) {
            expect(
              find.byTooltip('Share files', skipOffstage: false),
              findsOneWidget,
            );
          }
        }
        await tester.pumpWidget(const SizedBox());
        await tester.pump(const Duration(seconds: 1));
      },
    );
  }

  // The system is slow to close the microphone a mute turned off: the button says so
  // while it closes, muted and unmuted again (another microphone opened meanwhile), and
  // no longer once it is closed.
  testWidgets('the microphone button says while the microphone still closes', (
    tester,
  ) async {
    tester.view.physicalSize = const Size(1920, 1080);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final state = fakeRoom(people: 3);
    final call = state.callState.call!;
    final hold = Completer<void>();
    call.holdForTests(streams: [_HeldMic(hold)]);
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
    expect(find.byTooltip('Mute microphone'), findsOneWidget);
    await call.setMic(false);
    await tester.pump(const Duration(milliseconds: 500));
    expect(call.micClosing, isTrue);
    expect(
      find.byTooltip(
        'Unmute microphone (the one from before is still closing)',
      ),
      findsOneWidget,
    );
    expect(find.byTooltip('Unmute microphone'), findsNothing);
    // Another opens at once, while the first still closes.
    final plugin =
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
    const webrtc = MethodChannel('FlutterWebRTC.Method');
    plugin.setMockMethodCallHandler(webrtc, (asked) async {
      if (asked.method != 'getUserMedia') return null;
      return {
        'streamId': 'second',
        'audioTracks': [
          {
            'id': 'second-mic',
            'label': 'mic',
            'kind': 'audio',
            'enabled': true,
            'remote': false,
            'readyState': 'live',
          },
        ],
        'videoTracks': <Object>[],
      };
    });
    addTearDown(() => plugin.setMockMethodCallHandler(webrtc, null));
    await call.setMic(true);
    await tester.pump(const Duration(milliseconds: 500));
    expect(call.mic, isTrue);
    expect(
      find.byTooltip('Mute microphone (the one from before is still closing)'),
      findsOneWidget,
    );
    hold.complete();
    await tester.pump(const Duration(milliseconds: 500));
    expect(call.micClosing, isFalse);
    expect(find.byTooltip('Mute microphone'), findsOneWidget);
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(minutes: 2));
  });
}

/// A microphone whose track the plugin does not stop until [hold] completes.
class _HeldMic implements MediaStream {
  _HeldMic(Completer<void> hold) : track = _HeldTrack(hold);
  final _HeldTrack track;

  @override
  String get id => 'held';

  @override
  List<MediaStreamTrack> getTracks() => [track];

  @override
  List<MediaStreamTrack> getAudioTracks() => [track];

  @override
  List<MediaStreamTrack> getVideoTracks() => [];

  @override
  Future<void> dispose() async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _HeldTrack implements MediaStreamTrack {
  _HeldTrack(this.hold);
  final Completer<void> hold;

  @override
  bool enabled = true;

  @override
  String get id => 'held-mic';

  @override
  String get kind => 'audio';

  @override
  Future<void> stop() => hold.future;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
