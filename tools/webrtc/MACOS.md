# WebRTC for macOS

The macOS plugin is written against webrtc-sdk's Objective-C SDK (the AVAudioEngine audio
device module, desktop capture, audio processing...), not the C++ wrapper.
`patches/apple` carries it to WebRTC M160:

1. `0001-webrtc-sdk-objc-sdk`: webrtc-sdk/webrtc's m150_release (2a0b277) moved to
   branch-head 8195 (on top of `patches/webrtc`, which the Mac's build applies first: its
   voice engine keeps webrtc-sdk's own rule for a muted sender, beside `patches/webrtc/0008`), without Android and the tvOS/visionOS build fork, and without what
   Fogata never uses: the frame and data packet cryptor, H.265, its changes to the
   VideoToolbox H.264 encoder and decoder, and its OpenGL view. WebRTC's own SFrame
   (M158) is built in, unused and never offered, as on Linux and Windows (`README.md`,
   wrapper patch 6). On M160 it keeps `RTCCallbackLogger` (the plugin's log callback),
   which M160 removed, on `LogMessage::AddLogToStream`; it drops `RTCSetMinDebugLogLevel`
   (M160 removed `LogToDebug`; the plugin does not call it), and an audio sender sends a
   change of its source's options again from M160's send task.
2. `0002-vp8-size-gate`: every VP8 decoder of the SDK refuses keyframes larger than 8K before
   decoding them (the wrapper's `vp8_size_gate`, copied in as `//libwebrtc` by
   `prepare.sh`), and `RTCI420Buffer.refusedSize` tells the size a stand-in stands for, which
   the plugin's renderer reads.
3. `0003-m156-build-fixes`: what 0001 needed to build on a Mac: M156's media targets, no
   `HAVE_NO_MEDIA`, and the network thread in place of webrtc-sdk's separate worker thread,
   which M158 no longer has. The audio device module (`RTCAudioDeviceModule`, the audio
   engine's) was made and driven there too, until 0014.
4. `0004-opus-and-vp8-only`: the codecs calls use and nothing else, as in the Linux and
   Windows library. The audio codec factories make Opus alone (no G.711, G.722, iLBC, L16
   or multichannel Opus); the default video codec factories, which the plugin's own
   (`FlutterWebRTCPlugin.m`, see the plugin's FOGATA.md) build on, VP8 alone; the
   framework holds no VideoToolbox H.264 encoder or decoder, and VP9, AV1 and H.265 are
   not built (`args/common.gn`). `RTCPeerConnectionFactory`'s plain `init` and the default
   builder get no video codec factory: a factory for video is given VP8's, as the plugin
   does.
5. `0005-desktop-capture-only-with-a-capturer`: the desktop media list and capturer
   start, list and capture only with a capturer WebRTC made, as the C++ wrapper's do
   (`patches/wrapper/0007`): WebRTC makes none where it cannot capture that kind of source,
   and both used the missing one, which ended the program. `RTCDesktopCapturer`'s
   `startCapture` and `startCaptureWithFPS:` answer whether the capture started, and its
   delegate hears that it did only once it has.
6. `0006-capture-desktop-frames-at-the-rate-asked`: the desktop capturer captures at the
   rate asked, as the C++ wrapper's does (`patches/wrapper/0008`): the next capture is due
   one interval after the last one began, not after it ended, screens are not compared
   frame by frame for an updated region nobody reads, and WebRTC's log says every 10 s what
   a capture cost.
7. `0007-encode-a-shared-screen-once`: one encoder for every connection that sends a shared
   screen at one size, as the C++ wrapper's (`patches/wrapper/0017`, built in from
   `//libwebrtc` as `fogata_shared_encoder`, like the size check): the encoder factory given
   to `RTCPeerConnectionFactory` (`initWithAudioDeviceModuleType:...`, which the plugin
   uses, and `initWithEncoderFactory:decoderFactory:audioDevice:`) is wrapped in
   `SharedEncoderFactory`, `ObjCVideoTrackSource` tags the frames of a source marked with
   `RTCVideoSource`'s `enableFogataSharedEncode` (the plugin marks its ScreenCaptureKit
   source), and the field trial `Fogata-SharedScreenEncode/Enabled/` turns it on (see
   "Checking patch 7" below for what it took to share on a Mac).
8. `0008-mark-changes-of-audio-devices`: WebRTC-SDK's `AudioEngineDevice` marks a change of
   audio devices (`MarkAudioDevicesChanged`, `patches/webrtc/0011`) when the system's list
   of devices or its default output or input changes, and when another output or input is
   chosen, so that the next microphone turned on again makes the echo controller anew. Not
   seen: an output switching its data source on the same device (a headphone jack shown
   with the internal speakers as one device), and the engine's configuration changes,
   which it may also post as it reconfigures itself.
9. `0009-keep-the-format-the-microphone-was-processed-in-after-the-last-stream-goes`:
   WebRTC-SDK's audio transport processes what is recorded while nothing sends in the
   device's own format; once streams have sent, it keeps theirs (`patches/webrtc/0010`
   gives the last one), so that a block recorded as the microphone turns off does not
   make the audio processing initialize itself again, with another echo controller.
10. `0010-mark-the-engine-starting-recording-again`: WebRTC-SDK's `AudioEngineDevice` marks
   (`MarkAudioDeviceRestarted`, `patches/webrtc/0014`) each start of an engine that
   records while recording was asked for before and after it (another output or input
   chosen, also by the plugin's `FogataPlayout`, a change of the default device, playout
   starting or stopping, the end of an interruption, the engine started again around a
   change of its configuration), so that the echo controller aligns again with the new
   engine's delay.
11. `0011-build-the-default-audio-processing-with-the-configured-field-trials`:
   `RTCDefaultAudioProcessingModule` builds its audio processing with the environment the
   factory takes, made from the field trials given to `configureFieldTrials:`, not one with
   none; so Fogata's trials (the echo canceller's transparent mode) reach it. The plugin
   gives them before it makes its `AudioManager`.
12. `0012-tell-whether-the-output-is-headphones`: `AudioEngineDevice` reports whether the
   output it plays to is headphones (`webrtc::SetPlayoutIsHeadphones`, WebRTC patch 0026)
   at each configuration of its output, and follows that device's data source: the
   built-in output's 'hdpn' (headphones) or 'ispk' (speakers); HDMI, DisplayPort and
   AirPlay are not headphones; USB and Bluetooth outputs are not known (CoreAudio does not
   tell their form factor).
13. `0013-rtp-receiver-flushes-its-jitter-buffer` (item 40): `RTCRtpReceiver`'s
   `flushJitterBuffer` reaches `RtpReceiverInterface::FlushJitterBuffer` (WebRTC patch
   0030), so the plugin's `rtpReceiverFlushJitterBuffer` drops a voice held up by the
   network on macOS too, with nothing signalled, as the wrapper does on Linux and Windows.
14. `0014-drive-the-audio-device-on-a-thread-of-its-own` (V7(a)): the audio device module
   the factory makes (the audio engine's or the platform's) runs on a thread of its own,
   `audio_device_thread`, inside `ThreadedAudioDeviceModule`, the macOS framework's copy
   of wrapper patch 32's (README.md, "On the network thread"): a start or stop of the
   audio engine or of Core Audio that hangs no longer holds ICE, DTLS and RTP.
   `RTCAudioDeviceModule` asks the module on that thread, the audio engine's own methods
   of the module itself, after which its state is read again at once; the audio engine
   module's own questions the voice engine asks on the network thread at each mute,
   unmute and negotiation (its platform voice processing path, whether recording stops on
   mute) are answered from what was read there, and the path turned on or off and the
   microphone muted there, told done at once (since 8154.5). As the wrapper's, it tells
   WebRTC's patch 0035 whether recording runs as the device last said and when a start
   has run there, so that the audio state restarts the echo controller only then (since
   8154.6). A module the application gives the factory stays on the network thread. Tested by
   `fogata_audio_device_thread_unittests`, which `build-macos.sh` builds and runs.
15. `0015-end-what-lists-and-captures-the-screen-and-listens-to-coreaudio-safely` (second
   audit of 21-Dec): the lists of screens and windows and their capturers end with what
   owns them (each held the other for ever), with their sources and thumbnails held or
   let go of as they do; pictures are copied by each buffer's own row length; frames'
   times keep their precision; CoreAudio's and the audio engine's listeners no longer use
   a module that ended, `Terminate` stops the engine whatever fails before, and the
   microphone's block never writes past its buffer; and a device's name that was cut
   within a character no longer ends the application.
16. `0016-build-the-voice-engine-s-tests`: the voice engine's tests build with M160 as
   patched here. `build-macos.sh` builds them, and runs those 0018 says.
17. `0017-record-a-block-larger-than-the-buffer-in-pieces` (audit 22-Dec): a block of the
   microphone of more than 3072 frames is converted and delivered in pieces. Since 0015 it
   was refused, and a device that gives such blocks was silent for the whole call. Blocks
   that fit go as before. Tested by `fogata_audio_device_thread_unittests`.
18. `0018-run-the-voice-engine-s-other-tests` (audit 22-Dec): the voice engine's tests
   expect what 0001 changed of the gain control and of a mute, and `build-macos.sh` runs
   all of them but five, which it names: those check that the audio processing is told of
   a mute only as the last channel that sends stops, which 0001's own rule does not do. None
   needs an audio device.
   Two more are left out by name: they turn adaptive packet lengths on, whose
   configuration WebRTC makes only when built with protobuf, which `args/common.gn`
   leaves out.

The macOS framework is all these patches are for: the iOS framework and WebRTC's own
Objective-C tests, which still name the VideoToolbox codecs, are not built from them.

## Build (on a Mac, about 30 GB free, Xcode with the macOS SDK)

    git -C ~/Projects/Fogata-test log -1                # a checkout with tools/webrtc
    tools/webrtc/fetch.sh ~/webrtc-work mac             # about 20 GB
    JOBS=8 tools/webrtc/build-macos.sh ~/webrtc-work    # arm64, then x64

It applies `patches/webrtc` and `patches/apple`, builds `mac_framework_bundle` for arm64 and
x64 (`args/common.gn`, `args/mac.gn`, macOS 12 and later), joins them with `lipo`, checks
that the framework exports no class of a codec other than Opus and VP8 and names no source
file of one (nor of the frame cryptor), makes
`WebRTC.xcframework` with WebRTC's `LICENSE` and the licences of everything built in
(`NOTICE.md`), and writes `~/webrtc-work/dist/fogata-libwebrtc.m160.8195.5/WebRTC.xcframework.zip`
with its SHA-256.

To change the port, fix it in `~/webrtc-work/webrtc/src`, build again with `--no-prepare`,
and save the fix as a patch of `patches/apple` (`git -C ~/webrtc-work/webrtc/src diff` against
the tree `prepare.sh` made).

## Checking patch 7

Patch 7 was written on Linux against the tree the other patches make. It builds on a Mac
(the framework of version 8078.6 has it), and was run there on 2026-11-14, in a call of
three copies of a profile build on one Mac (Apple silicon, macOS 27), one sharing its
screen at 1080p to the other two for 40 s (`app/integration_test/call_test.dart` with
`FOGATA_TEST_MEASURE=40`, `FOGATA_TEST_SCREEN=1` on the sharer):

- With the trial on and the plugin's simulcast factory, nothing was shared: each
  connection's `outbound-rtp` named its encoder `libvpx`, two encoder queues encoded, and
  the sharer took 87 % of one core, as with the trial off (87 %). The shared encode asks
  an encoder before it is initialized whether it is software, and WebRTC's
  `SimulcastEncoderAdapter` does not say until then (the default answer is "hardware").
- With the plugin giving its VP8 factory itself (what it does now while the shared encode
  is on): both connections name `libvpx (shared)`, one `SharedScreenEnc` thread runs, the
  sharer takes 60 % of one core, and both watchers get 1080p at 29 frames a second with no
  freeze, as before.
- Without the saving (`FOGATA_SHARED_SCREEN_ENCODE=off`) each connection has its encoder
  again, through the adapter as before.

With the variable left out (what the application does by itself) the same run names
`libvpx (shared)` again, with one `SharedScreenEnc` thread and 60 % of one core, and the
whole call test passes with one copy native and one under Rosetta. So it is on by default
on macOS, as on Linux and Windows. A test build shares the screen
only once macOS lets it record: signed with the certificate the installed application
has, it has the application's own permission (System Settings, Privacy & Security, Screen
& System Audio Recording); an ad-hoc build is another program to macOS and is refused.
Still to check there: that a camera is never shared (its connections keep encoders of
their own), which the frames' mark decides as on the other systems.

## The app on it

The app takes it already: the Podfile names `app/macos/WebRTC-SDK.podspec` in place of
webrtc-sdk's pod, and the plugin's podspec asks for its version. After a new build:

1. `app/macos/WebRTC-SDK.podspec`: its `version` and the archive's SHA-256 (`sha256`).
2. `app/third_party/flutter_webrtc/macos/flutter_webrtc.podspec`: the same version in
   `s.dependency 'WebRTC-SDK', ...`.
3. In `app/macos`: `pod update WebRTC-SDK flutter_webrtc --no-repo-update`. The podspec
   takes the archive from the store `build-macos.sh` copied it into,
   `~/fogata-libwebrtc/<version>/` (`FOGATA_WEBRTC_XCFRAMEWORK` names another one); every Mac
   that builds the app needs it there. The Podfile's own check stops the install once and
   prints the line for `app/macos/WebRTC-SDK.sha256` (the installed files' tree digest):
   record it in place of the old one.
4. Build and test: `mac-build.sh` / `mac-call.sh` of the rigs; a call with Linux (picture
   both ways, sound, screen and its sound), the noise suppression switch, advanced ducking
   in the log, and the giant picture test (`FOGATA_TEST_HOSTILE=giant` with copy b on Linux
   sending 8192 by 8192): the Mac keeps b out at its first such picture, with
   `Dropping video frames of 8192x8192` in its log and no jump in memory.
