# Fogata's own build of WebRTC

The Linux and Windows app links `libwebrtc`: WebRTC with webrtc-sdk's C++ wrapper
(github.com/webrtc-sdk/libwebrtc), the API the plugin in `app/third_party/flutter_webrtc` is
written against. These scripts build it from source, at the commits `pins.sh` names, with
the patches in `patches/`:

- **WebRTC branch-head 8195**, the branch of Chrome 160. webrtc-sdk's prebuilt releases
  were eight milestones behind (m150), without the security fixes Chrome made since.
- **Only the codecs calls use**: VP8 (with its retransmission codec) and Opus. No H.264,
  H.265, VP9, AV1 (encoder or decoder), G.722, PCM or L16 is built in, so none can be
  negotiated and no decoder of one is there for what others send. The app's SDP filters
  (`onlyCallCodecs`, `callCodecs` in `app/lib/src/call.dart`) keep only those two anyway.
- **VP8 pictures larger than 8K are refused before they are decoded** (no side over 8192
  pixels, at most 7680 by 4320 of them). libvpx makes room for a keyframe's size before
  anything else sees it: a peer sending 16383 by 16383 keyframes made each copy take about a
  gigabyte. The size is read from the keyframe's header; the decoder hands on a black 2 by 2
  picture that tells the size instead, and the plugin's renderer tells the app
  (`fogataFrameTooLarge`), which keeps the sender out of the call. Interframes after a
  refused keyframe are refused too until the next keyframe let through.
- **Only the wrapper's API is exported** from the Linux library, as in webrtc-sdk's
  builds (WebRTC has parts in Rust since M158, whose bridge would otherwise be exported).
- **Cameras through the Camera portal and PipeWire on Linux**, when asked (the plugin asks
  in a Flatpak): the wrapper opened cameras through V4L2 alone (`/dev/video*`), which a
  Flatpak has only with every device of the computer. It asks xdg-desktop-portal's Camera
  interface once, lists and opens the cameras of the PipeWire connection it gives as they
  come and go, tells whether they were granted, refused or cannot be reached, and keeps the
  id V4L2 gives a camera.
- **A sound server that restarts is connected to again** (Linux): PulseAudio's device kept
  a dead connection after PipeWire's PulseAudio service or PulseAudio restarted (as after
  a system update), listing only the default and playing and recording nothing until the
  application restarted. It now tries again (0.5 s after, then after 1, 2 and 4 s, then
  every 5 s), lists no device meanwhile, takes the chosen devices again by name and starts
  again what was running, and tells the wrapper's `OnDeviceChange` both ways. Connecting and
  every question to the server are given up after 5 s (the first connection waited for
  ever on a server that never answered), and the voice engine stays up without a device
  instead of ending the process.
- **The microphone is processed as the application asks, all through a call**: WebRTC
  took its audio processing's output for unused (and passed the microphone through with
  no echo cancelling, noise suppression or gain control) whenever the last channel
  touched had no sender with a track, which happened at every entry into a room; the
  application's settings for the microphone never reached the processing; and a shared
  screen's sound starting to go out in stereo made WebRTC process the microphone in two
  channels, starting its echo canceller and gain control over. The processing now counts
  every channel's senders, takes a microphone source's options, and processes the
  microphone in one channel always. The echo canceller starts each call anew: kept from
  the last call, it sent the other side's first second or two of speech back to them.
- **A statistics read keeps nothing once answered** (Linux, Windows): every `getStats`
  kept about 2 KB for good, more with more people in a call. The wrapper's callback took
  one reference more than WebRTC gives back, keeping its closures (and the plugin's answer
  to Dart in them), and `portable::vector`, the arrays handed across the library's border
  (a report's statistics and their members, and lists of devices, senders, receivers,
  codecs...), destroyed its elements but never freed its array. A vector's array is now
  made and freed by the library alone (on Windows the library and the plugin each have a
  heap of their own), its elements constructed in it and destroyed by whoever holds it.
- **A shared screen is encoded once for all who watch it** at one size, with the field
  trial `Fogata-SharedScreenEncode/Enabled/` (the plugin sets it): every connection
  that sends a screen made its own VP8 encoder (memory, a thread and a whole encode
  each). A source marked as a shared screen tags its frames; the connections sending
  them at the same settings share one encoder, each given every image from a key frame
  on with its own RTP timestamps. Key frames asked for are shared (at most one a
  second), the bitrate is the lowest watcher's, and a watcher far slower than the
  others or losing key frames again and again gets an encoder of its own. Each
  connection still packetizes, encrypts, paces and estimates on its own: nothing on
  the wire changes, and watchers of any version see no difference.
- **A shared screen or window is captured at the rate asked** (Linux X11, Windows and macOS): the
  wrapper waited the whole interval after each capture ended, so a capture taking 20 ms made
  30 frames a second into 19, and it compared every frame with the last for a changed region
  nobody reads. With `FOGATA_WEBRTC_LOG=info` it says every 10 s how many captures it made
  and what one cost.

## Building on Linux (x64)

A work folder outside the repository holds everything; the Linux build takes about 16 GB
for the sources and toolchains and 5 GB for the build, and on 8 cores about 40 minutes the
first time.

    tools/webrtc/fetch.sh ~/webrtc-work linux
    JOBS=8 tools/webrtc/build-linux.sh ~/webrtc-work

`fetch.sh` downloads depot_tools, WebRTC and its dependencies (gclient, with the clang,
Rust and sysroot its hooks fetch) and the wrapper, each at its pinned commit.
`build-linux.sh` resets the tree (`prepare.sh`), applies the patches, builds, runs the
wrapper's tests of the size check, of the microphone's channels, of the voice engine's
muted state, of the echo controller made anew, of the arrays it hands across, of the
shared screen encoder, of the lists of screens and windows and of a connection closed while
another thread calls it, and writes into `<work>/dist`:

    fogata-libwebrtc.m160.8195.5/libwebrtc-linux-x64-release.zip   (+ .sha256)

laid out like webrtc-sdk's archives (`linux-x64-release/{lib,include,LICENSE,NOTICE.md}`),
with `PATCHES.txt` beside them (below).
`NOTICE.md` holds the licence of WebRTC and of every library built into it, as WebRTC's
own `tools_webrtc/libs/generate_licenses.py` lists them for the target. The same sources
give the same archive, byte for byte (see "Checking an archive").

The plugin's CMake takes the archive named in
`app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini` (`binary_version` and
`sha256_<os>-<arch>`). Every build script copies what it built into this computer's store,
`~/fogata-libwebrtc/<version>/` (`FOGATA_LIBWEBRTC_DIR` names another folder; on Windows
the store is `%USERPROFILE%\fogata-libwebrtc`), and the app's build takes it from there;
`FOGATA_LIBWEBRTC_ARCHIVE` names one archive instead. A computer without it downloads the
published one: each archive is an asset of a release of
[holypandadev/fogata-libwebrtc](https://github.com/holypandadev/fogata-libwebrtc) whose tag
is the version, at `<download_url>/<version>/<archive name>` (the ini's `download_url`). A
new version is published there, with both archives, before the ini names it.

Whatever the place, the archive must have the SHA-256 the ini names.

## A branch's patches and its library

Each archive carries `PATCHES.txt` (the macOS one in `WebRTC.xcframework/`): the patches it
was built with, one line each, `<sha256>  <set>/<file>`, the SHA-256 taken from the patch's
first `diff --git` line on, so a patch's header can be reworded without a new library
(`check-own-library.py manifest` prints it for the tree; `package.py` and `build-macos.sh` put
it in). CI and the Call checks start with `check-own-library.py`: it downloads the Linux and
Windows archives the ini names and the macOS one the podspec names (each checked against its
SHA-256), reads each list and fails unless `patches/webrtc` and `patches/wrapper` are exactly
those patches on every system, and `patches/apple` too for macOS, and unless the macOS podspec
takes the same version (the workflows keep the archives between runs with `--cache`, under their
SHA-256). A branch that adds or changes a patch fails there until a library
built with it is published and named. The list is written from the checkout that packs, which
is the one whose patches were applied unless a build ran again with `--no-prepare` after a
patch changed (never for a published library). The libraries published before the list
(8127.3 to 8127.5) are known by a table in the script. `test-check-own-library.py` tests it.

From 8154.5 on, the list also records the `pins.sh` the archive was built from, as lines
`# pins.sh: <NAME>=<value>` (`LIBWEBRTC_VERSION`, `WEBRTC_BRANCH`, `WEBRTC_COMMIT`,
`WRAPPER_COMMIT`, `SDK_COMMIT`; `check-own-library.py pins` prints them). The check fails
unless the ini's `binary_version` is `pins.sh`'s `LIBWEBRTC_VERSION`, on `pins.sh`'s
branch-head, and unless every archive that records the pins records this tree's: a branch
that moves `WEBRTC_COMMIT` (as a new Chrome Stable asks, `check_stable.py`) fails until a
library built from it is published and named. Libraries published before the record (8154.4
and older) are checked by their name only, and the check says so; 8154.4 still builds to the
bytes published, since its list gets no pins lines.

## Checking an archive

Anyone can check that an archive comes from these sources and patches: build it again
and compare SHA-256s. The compilers, the sysroot and every library come from the commits
`pins.sh` and WebRTC's `DEPS` name, and the archive's files have fixed dates and order, so
the same commit of this repository gives the same archive, byte for byte, in any folder
(and, nothing coming from the computer itself, on any other), with one condition: the
work folder's layout. The library keeps the
names of its source files as the build folder sees them (in its log and its failed
checks), and GN resolves links, so the build folder must see the sources as
`../../webrtc/src`, as `fetch.sh` lays them out: `<work>/webrtc/src` and
`<work>/out/<system>`, real folders, not links. The build scripts stop otherwise. For the
Linux archive:

    git checkout <commit>                    # the one whose libwebrtc_version.ini to check
    tools/webrtc/fetch.sh ~/webrtc-check linux
    FOGATA_LIBWEBRTC_DIR=~/webrtc-check/store tools/webrtc/build-linux.sh ~/webrtc-check
    cat ~/webrtc-check/dist/*/libwebrtc-linux-x64-release.zip.sha256
    grep sha256_linux-x64 app/third_party/flutter_webrtc/third_party/libwebrtc_version.ini

(`FOGATA_LIBWEBRTC_DIR` keeps the copy out of this computer's store.) `check-archive.sh`
does all of it for one system and fails unless the bytes are the same:

    tools/webrtc/check-archive.sh linux ~/webrtc-check     # or macos on a Mac
    tools/webrtc/check-archive.sh windows ~/webrtc-check-win <folder with the toolchain zip>

A check is worth most on another computer than the one that built the archive. The Windows archive
is checked the same way with `build-windows.sh` (the toolchain folder is checked before anything is
fetched; the sources are fetched for Linux, and `build-windows.sh` adds Windows' with that
toolchain, which gclient would otherwise ask Google's storage for); it also depends on the Visual Studio
toolchain packed for it (`WINDOWS.md`), which must be the same Visual Studio and Windows
SDK. The macOS framework is built with the Mac's own Xcode and SDK, which `pins.sh` does
not pin: it is the same, in any folder, only from the same Xcode version (`xcodebuild
-version`).

The published Windows and macOS archives are built on GitHub's runners (`libwebrtc.yml`),
with the runner's own Visual Studio, Windows SDK and Xcode, not with a packed toolchain.
What built each is written beside it, `toolchain-win-x64.txt` and `toolchain-macos.txt` in
the run's artifacts (runner image, Visual Studio and MSVC tools version, Windows SDKs; macOS,
Xcode, SDK and clang), and in the run's summary; the release notes name them. To check one
of those archives, build it with the same: `build-windows-native.sh` on a Windows computer
with that Visual Studio and SDK, or `check-archive.sh macos` with that Xcode selected. The
workflow also compares each archive with the one the repository names for its version
(the ini for Linux and Windows, `app/macos/WebRTC-SDK.podspec` for macOS) and fails when
they differ.

## Building for Windows (x64)

Cross-compiled on Linux with a Visual Studio toolchain packed once on Windows:
`WINDOWS.md`, `package-win-toolchain.ps1`, `build-windows.sh`.

## Building for macOS

On a Mac, with the Objective-C SDK of webrtc-sdk moved to M160 (`patches/apple`):
`MACOS.md`, `build-macos.sh`, and `app/macos/WebRTC-SDK.podspec` for CocoaPods.

## Changing what is built

- Which milestone a branch-head is: in the fetched tree, `git -C <work>/webrtc/src log -1`
  shows the pinned commit, a merge into that branch titled `[M160] ...` and ending in
  `Cr-Commit-Position: refs/branch-heads/8195@{#n}` and `Cr-Branched-From:` (the commit of
  main the branch started from). Which milestone Chrome's stable channel
  is on is in Chrome's release notes.
- A new WebRTC branch: change `WEBRTC_BRANCH`/`WEBRTC_COMMIT` in `pins.sh`, run `fetch.sh`,
  and port the patches (`prepare.sh` says which one does not apply). Raise
  `LIBWEBRTC_VERSION`, build, and put the new SHA-256 in `libwebrtc_version.ini`.
- A patch: make the change in `<work>/webrtc/src` (or its `libwebrtc/`), build with
  `build-linux.sh <work> --no-prepare`, and save it with `git diff` as the next patch in
  `patches/webrtc` (or, made in the wrapper's own checkout, in `patches/wrapper`).

## The patches

`patches/webrtc` (to WebRTC, every system):

1. `0001-libwebrtc-target`: the wrapper in the default build; the Wayland capture built
   with an older libstdc++ (webrtc-sdk/libwebrtc's own patches).
2. `0002-custom-audio-transport`: the factory takes the `AudioTransport` the wrapper uses
   for custom audio sources (webrtc-sdk/libwebrtc `custom_audio_source_m150.patch`,
   moved to M158 and then M159).
3. `0003-audio-device-observer`: from webrtc-sdk/webrtc, the audio device module tells
   an observer when devices come and go (the wrapper's `OnDeviceChange`, used on
   Windows), and PulseAudio and ALSA start and stop recording more safely.
4. `0004-windows-shared-mode-rates`: Windows audio devices at 176.4 and 192 kHz
   (webrtc-sdk/libwebrtc's patch for its Windows builds).
5. `0005-pipewire-cameras-coming-and-going`: PipeWire's cameras (the Camera portal's
   path, Linux only) with the V4L2 bus of those PipeWire reaches through V4L2. Since M160
   WebRTC itself locks the list while PipeWire's thread adds and removes cameras, lists a
   camera once its formats are known and stops without PipeWire's library, which this
   patch did before.
6. `0006-pulseaudio-connect-again-to-a-sound-server-that-went-away` (Linux only): the
   PulseAudio device connects again, from the thread it was made on (WebRTC's worker
   thread before M158, the audio device's own thread since wrapper patch 32, see "On the
   network thread" below), to a sound server that
   went away (0.5 s after, then after 1, 2 and 4 s, then every 5 s; a server that does not
   answer within 5 s is tried again), lists no device at all meanwhile, takes the chosen
   output and input again by the server's names for them where they are still listed (else
   the default, moving to them once the server adds them), starts playout and recording
   again as they were, and tells its observer both ways;
   connecting and every question to the server (the mixer's too) are given up after 5 s,
   as a stream starting already was after 9 s.
7. `0007-keep-the-voice-engine-up-without-its-audio-device` (every system):
   `adm_helpers::Init` logs a device that does not initialize instead of ending the
   process.
8. `0008-tell-the-audio-processing-its-output-is-unused-only-when-no-channel-sends`: the
   voice engine keeps the send streams that send sound, of every channel, and tells the
   audio processing its output will be muted only while there is none (each channel told
   it from its own streams, so the one touched last decided for all). WebRTC gathers the
   channels' mute state itself since M159, by a rule that tells nothing when a channel's
   last stream goes; Fogata's count replaces it. On macOS
   `patches/apple/0001` keeps webrtc-sdk's own rule in `MuteStream`, which never takes a
   sender with no track for muted.
9. `0009-make-the-echo-controller-anew-when-recording-starts-for-a-call`: when the audio
   device starts recording again for a call (the first stream that sends sound of a call
   after the last one's went; 0010 restarts it instead for the microphone on again in the
   same call), the audio processing makes its echo controller anew
   (`AudioProcessing::RestartEchoController`) and leaves the rest of the processing as it
   was. AEC3 kept the last call's alignment of what was played with what is recorded,
   and let the other side's first second or two of speech go back to them, until it
   noticed (once a second) the played blocks piled up. `patches/apple/0001` keeps this in
   its own `AudioState::AddSendingStream`.

10. `0010-align-the-echo-canceller-anew-when-recording-starts`: a microphone turned on
   again in a call (the call's streams received and played all along since recording
   stopped) no longer makes AEC3 anew (0009): the audio processing asks it to restart for
   recording (`AudioProcessing::RestartEchoControllerForRecording`,
   `EchoControl::RestartForRecording`): it drops the played sound queued while nothing
   was recorded and, at its next recorded block, resets its render buffer and delay
   estimator as a new AEC3 does and its echo remover as at a delay change, but keeps its
   transparent mode (whether there is an echo path at all). A new AEC3 with a headset held
   the microphone down while the other side talked, until its transparent mode had seen
   6 s of their sound without echo: after every unmute the first words went out weaker
   and the room's noise came back as a step. A call's start still makes it anew, as 0009
   (between calls the room and the devices may have changed), and so does another echo
   controller. Restarted, AEC3 processes nothing before fresh played sound arrives (as a
   new one). The patch's header gives what was tried and left out: forcing an echo path
   change at the first delay found, the configured headroom after a reset, and a
   transparent mode's sane filter counted from that headroom, each worse at a call's start.
   As the microphone turns off, recording stops before the audio transport is told that
   nothing sends, and with nothing sending the transport keeps the last streams' format
   (it took 8000 Hz in one channel): a block recorded meanwhile made the audio processing
   initialize itself again, with another echo controller that knew nothing of the room
   (2 unmutes in 12 on GitHub's runners). The audio processing says in the log when an
   initialization again makes another echo controller ("echo controller made again"),
   which `tools/call-lab/unmute_check.py` fails on between a mute and the next unmute.
11. `0011-make-the-echo-controller-anew-after-a-change-of-audio-devices`: whatever learns
   of a change of audio devices marks it (`MarkAudioDevicesChanged`, a count for the
   library), and a microphone turned on again after one makes the echo controller anew
   instead of restarting it: a headset taken off for speakers while the microphone was off
   no longer keeps "no echo". PulseAudio marks a sink or source added or removed, a change
   of the default output or input, of a device's active port (an analog jack) and a stream
   of its own moved; Windows Core Audio an endpoint added, removed or changing state and a
   change of the default device. The wrapper (`patches/wrapper/0021`) and the macOS engine
   device (`patches/apple/0008`) mark the devices chosen. Known and not tried: a Bluetooth
   headset on Linux switching profile as recording stops and starts removes and adds its
   devices, so its unmutes most likely still get a new echo controller (as before 0010);
   a change PulseAudio tells of is marked one round trip to the server later. Patch 0016
   replaces the new echo controller at that unmute with a restart that forgets only the
   "no echo".
12. `0012-start-the-playout-and-recording-asked-for-while-no-sound-server-answered`: with
   no PulseAudio server, `InitPlayout` and `InitRecording` report success, so that the
   voice engine goes on to start them, which patch 0006 keeps for the server's return: a
   microphone turned on while the server was away recorded nothing once it was back
   (`tools/call-lab/mic.sh restart:down20` with `RESTART_MUTED=1`).
13. `0013-keep-webrtc-s-own-echo-canceller-on-windows` (Windows only): the Windows audio
   device no longer offers Windows' Voice Capture DMO as a built-in echo canceller, so the
   voice engine keeps AEC3 (and patches 0009 to 0011 and wrapper patch 0019 run on
   Windows too) and the microphone is recorded through WASAPI in the device's own format
   instead of the DMO's 16 kHz in one channel. With the DMO, a loop of virtual devices
   sent the other side's words back to them at full level (+10.7 dB against their
   microphone); with AEC3, at the floor of what the copy sends with the loop cut (-62 to
   -70 dB) from a call's first phrase on, and what the copy sends reaches 12 kHz instead
   of 8. AEC3 removes only what the application plays: other applications' sound on the
   speakers is no longer taken out of the microphone, as on Linux and macOS. In the
   PC-Windows call check, with a pure tone as the Windows copy's microphone the far side's
   echo canceller holds its own voice down at times: 12 of 17 calls passed, 1 of 3 with the
   same 440 Hz tone on both sides; with a recorded voice 31 of 31, and 62 of 62 with the
   patches as released. The plain capture thread no longer reads the keyboard (a typing
   flag that reaches only the debug recordings) and waits through a stall of capture
   events instead of ending the recording; a device that fails ends it, as with the DMO. A
   capture device that takes none of the formats the plain path tries (the DMO converted
   any) is recorded at 48 kHz with Windows' conversion
   (`AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM`), which the log says with the device's mix
   format; wrapper patch 0024 tests that path.
14. `0014-align-the-echo-controller-again-when-the-audio-device-restarts-recording`: an
   audio device module that starts recording again by itself in a call (another device
   chosen, the default device changed, a sound server back) marks it
   (`MarkAudioDeviceRestarted`, a count for the library), and the audio processing aligns
   the echo controller again at the next recorded block, as for a microphone turned on
   again (patch 0010), also after a change of devices; a start of recording asked for by
   the audio state takes the count as seen. On a Mac, AEC3's estimate went from 12-13
   blocks to 7-11 at each such restart of the engine and it found the new delay only 2 to
   5 s later: the other side's speech came back in bursts of 0.4 to 1.2 s. On Linux, an
   output chosen in a call let it back in 22 of 24 changes (0.25 to 0.45 s at the median),
   and in none for 0.2 s or more with the patch (50 to 200 ms right at the change); making
   the echo controller anew instead let it back in every change for over 2 s. In double
   talk a word started within the first second after the change loses about 4 dB more.
   Marked by the macOS engine device (`patches/apple/0010`), by the wrapper's restarts of
   the output or the input for a device chosen while recording runs
   (`patches/wrapper/0026`), and by PulseAudio's own restarts (patch 0015).
15. `0015-align-the-echo-controller-again-when-pulseaudio-starts-or-moves-a-stream-by-itself`
   (Linux): PulseAudio's module marks the restarts it makes by itself in a call (the
   sound server back, the chosen device back, patch 0006) and a stream the server moves
   to another device, for patch 0014. In the call lab each server's return and each
   move was marked once; the other side's speech that came back for 0.5 to 1.2 s at
   each (at -16 to -20 dBFS) came back for 50 to 100 ms; a recording moved with no
   change of path, which let little through before, gets the realign's own 50 to 150 ms.
   FollowChosen's move back to the chosen output, listed again after 6 s: 0.38 s at -29
   dBFS before, 50 ms at -68 dBFS after. Windows' Core Audio module
   starts nothing again by itself while recording runs: a change of the default device
   leaves its streams where they were opened.

16. `0016-align-the-echo-controller-again-at-an-unmute-after-a-change-of-devices`: at the
   first unmute after a change of audio devices that no restart while recording handled,
   the echo controller is aligned again forgetting only AEC3's transparent mode
   (`EchoControl::RestartForOtherDevices`), in place of 0011's new controller; a change
   while recording runs is handled once, by 0014's realign at the device's restart, which
   keeps it (`AudioDevicesHandledCount`). In the call lab a controller made anew at the
   unmute let the other side's speech back for 1.6 to 1.9 s with speakers and held a
   headset's words down by 7.7 dB after speakers; with this patch 0.2 to 0.4 s and 1.9 dB,
   and in 0011's own case (a headset used for half a minute, the output taken away while
   muted) 50 to 100 ms at -25 dBFS at the loudest, against 0.05 to 0.15 s at -12 to -20
   dBFS with a new controller. Forgetting the transparent mode at the device's restart
   while recording as well let more bursts through and held a headset's first words down,
   and is kept out; a headset taken off for speakers while unmuted keeps the transparent
   mode through that restart, and let the other side back for 0.1 s at -59 dBFS at the
   loudest (0.35 s at -18 dBFS without these patches).
17. `0017-tell-why-a-camera-reached-through-pipewire-did-not-start` (Linux): PipeWire's
   capture module (the Camera portal's path) keeps the first error its stream is told
   after StartCapture and its last state, and `VideoCaptureModule::CaptureFailed` tells
   them (the other modules answer false: they fail as StartCapture returns). A V4L2
   camera another application streams fails only as PipeWire links it, and WirePlumber
   0.5 sends the stream the link's error ("error set output format: -16 (Device or
   resource busy)"), which reached only WebRTC's log while the application showed a
   black picture. Wrapper patch 0028 waits for a camera's start with it.
18. `0018-let-go-of-the-microphone-at-a-mute`: recording pauses as soon as no stream
   sends sound (every sender's track disabled or taken away, as a mute does: the voice engine
   tells the audio state, `AudioState::SetRecordingPaused`), so the device stops at the
   mute itself rather than once the app has stopped each connection's stream (28 to 209
   ms after the mute in the Linux call lab, up to about 1 s under load). The streams stay;
   one sending sound again starts recording again, and the unmute restarts the echo
   controller for recording as before (0010; 0016 after a change of devices). From the
   mute to the device stopped: 8 to 33 ms on Linux, 33 to 43 ms on macOS, 30 to 63 ms on
   Windows. Keeping AEC3's filters, delay and ERLE through the mute instead measured worse
   than the restart (more echo in double talk and before the first word) and is kept out.
   A pause also drops a start the device keeps for later (no sound server answered, 0012),
   so the server's return starts no recording while muted.
19. `0019-let-the-echo-filters-learn-from-music-that-excites-them-poorly-next-to-a-reference-that-does-not`
   (A2): while the render is poorly excited (music with a few strong tones), AEC3's
   filters keep learning beside a reference echo removal, and the better of the two is
   chosen per band.
20. `0020-leave-the-higher-bands-to-the-reference`: the higher bands, which have no linear
   filter, take the reference's removal.
21. `0021-use-the-improved-echo-filters-only-for-music-at-a-call-s-start`: 0019's improved
   filters are used only for music at a call's start, where they measured better; elsewhere
   AEC3 runs as without them.
22. `0022-tell-the-echo-remover-which-delay-change-is-the-first-found-after-recording-starts-again`:
   the first delay the estimator finds after recording started again is marked as such for the
   echo remover (used by 0025); AEC3's processing does not change with it alone. Until Dec 4
   it also made the fresh filters usable at their first block of convergence (A6), taken out:
   no measured gain on its target and more echo after restarts of the output.
24. `0024-count-a-stream-s-end-as-stopped-in-the-call-only-if-recording-ran`: the last
   sending stream's end marks the microphone as stopped in the call (patch 0010) only if the
   device was recording, so after a start kept for later and a mute the next start makes the
   echo controller anew, as after a mute (patch 0018).
25. `0025-keep-the-echo-controller-s-alignment-when-pulseaudio-moves-the-recording-stream`
   (A7): when PulseAudio moves the recording stream by itself, AEC3 reads past the capture
   lost (to the sample) and keeps its alignment and delay, instead of aligning anew; the
   filters kept are tried on the first blocks of echo: where they fit, the echo remover
   starts afresh on the alignment kept (as at a restart, without the delay search), and a
   move to another path is aligned anew as before.
26. `0026-start-the-echo-controller-without-an-echo-path-when-the-output-is-headphones`
   (A4): the system's report of whether the output is headphones
   (`webrtc::SetPlayoutIsHeadphones`: PulseAudio/PipeWire from the playout sink's port or
   `device.form_factor`, Windows from the endpoint's form factor, Bluetooth headsets not
   known) reaches AEC3 through the audio processing; told headphones, AEC3 lets the delay
   estimator look for an echo over 0.5 s of render it can learn from, then assumes no echo
   path (the transparent mode, for the echo estimated without a usable linear filter)
   until the first evidence (a delay found, 10 blocks of a converged linear filter); a
   restart of recording looks again. A headset's first words are no longer held down for
   the 6 s AEC3 took to find no echo; speakers wrongly reported are found first.
27. `0027-keep-the-echo-filters-through-a-restart-and-put-them-back-where-they-fit`
   (item 13): at a restart of recording, the echo filters (the last two sets) are kept
   with the delay they were aligned on and their ERLE estimates; at the first delay found
   after the restart everything is reset as before, and the sets kept are tried on the
   capture, moved by the delay change and as they were: where one estimates the echo in
   the capture within about 2 dB (patch 0025's fit, between 0.5 and 1.5) and takes it down
   by at least what the largest ERLE claims (6 dB), before the restart and now, and at
   least half as much in dB as before, the one that fits with the least error left is put
   back (adapting on as after the reset), with its ERLE no higher, per bin, than what it took down on the blocks
   tried, and the linear estimate is usable at once, instead of 0.2 s later with the ERLE
   at its minimum for 2 s; a delay found again while they are tried has them tried at it;
   the filters put back follow the delays found after it the same way. Elsewhere nothing
   changes.
28. `0028-fall-back-to-the-realign-where-a-recording-moved-cannot-be-kept-safely`
   (patch 0025's review notes): a recording moved less than 0.5 s after the echo filters
   were reset (a delay change, a restart, a buffer flush), or with fewer than 16 capture
   frames since the last restart or move (the usual lead of the render over the capture
   not known well yet), is a restart for recording, the realign of before 0025, at once
   instead of after the probe; each device restart is marked with its kind in one atomic
   step (`AudioDeviceRestartKinds`), so a restart marked by another thread between a
   move's two marks is no longer taken for the move. Also two `-Wshadow` warnings (patches
   0016 and 0027).
29. `0029-tell-what-turns-aec3-s-transparent-mode-on-and-off` (item 24, log only): each
   change of AEC3's (legacy) transparent mode is logged with what decided it, and so are
   the events that can turn it off (a filter converged, a consistent filter with a short
   delay seen again, its counts reset), so that a headset call whose room noise is held
   down for seconds after an unmute tells why.
30. `0030-flush-an-audio-receiver-s-jitter-buffer-without-a-renegotiation` (item 40): an
   audio receiver drops what its jitter buffer holds on demand
   (`RtpReceiverInterface::FlushJitterBuffer`, on the network thread: NetEq's buffers and the NACK list flushed
   through the stream and its channel, the stream's playout and the audio device's left
   running), with nothing signalled, so the other side keeps recording and sending; the
   call drops a voice held up by the network that way instead of pausing it by an offer
   and answer each way.
31. `0031-move-the-rtp-timestamp-on-by-the-time-a-mute-stopped-the-recording` (item 45):
   after a gap of at least 200 ms in the recorded frames (a mute, patch 0018, stops
   recording while sending goes on), the send stream's RTP timestamp moves on by the time
   the gap took, in whole frames, so the other side's jitter buffer sees a pause, not 1-2
   s of network delay; while frames flow, nothing changes.
32. `0032-start-aec3-s-injected-comfort-noise-at-the-room-s-noise-within-seconds` (item
   24b): the comfort noise AEC3 puts into the bins its suppressor holds down comes from a
   second estimate of the background that climbs 2 dB a second for its first 10 s (then as
   before), so a call's floor no longer dips 2-3 dB at the first unmute and climbs back at
   0.2 dB a second; the suppressor's masker keeps WebRTC's estimate.
33. `0033-let-the-gain-control-hear-aec3-s-comfort-noise-as-before-its-fast-start` (item
   24b): the gain control's level analysis (the analog controller's and the legacy digital
   one's) runs on AEC3's output with the comfort noise as it was before 0032, so its gain
   follows the call as before; its gains still apply to the output with 0032's noise.
34. `0034-make-an-rtp-stream-s-rtx-default-constructible-for-microsoft-s-optional`
   (Windows, M159): `RtpStreamConfig::Rtx` gets a constructor defined in the source
   file. With Microsoft's C++ library (the Windows build, `use_custom_libcxx = false`)
   `std::optional<Rtx>` inside the struct judged `Rtx` not default-constructible while its
   default member initializers were not yet parsed, and `emplace()` did not compile.
35. `0035-restart-the-echo-controller-once-the-audio-device-s-start-of-recording-has-run`
   (audit 19-Dec MC2 and MC3): with the audio device module on a thread of its own
   (wrapper patch 32, apple patch 14) a start of recording is told done at once and
   `Recording()` tells what was asked until it has run. The audio device module has two
   optional methods, `RecordingRuns()` (whether recording runs as the device last said)
   and `StartRecordingThen()` (a start that tells its result once it has run), whose
   defaults keep every other module as before. The audio state makes or restarts the
   echo controller (0009, 0010, 0011, 0016) only once the device's start has run, back on
   its own thread, never for a start that failed, and not for one overtaken by a later
   stop or start; a microphone turned off counts as stopped in the call (0018, 0024) only
   if a recording ran. Before, a microphone turned on and off while a sound server was
   slow to start a stream kept the echo controller's state at the next unmute, and the
   restart came before the device had stopped the old recording and started the new one.
   Since 8154.7 (second audit of 19-Dec) a recording counts as stopped in the call only
   once its start's outcome was taken by the audio state, not merely run on the device: a
   mute that came between the two kept a state from before the call at the next unmute;
   and an outcome told on another thread with no task queue to take it is dropped, not
   taken there.
36. `0036-keep-a-start-the-sound-server-s-end-undid-and-call-windows-listeners-under-a-lock`
   (second audit of 21-Dec, WP205 and WP208): a start of playout or recording that fails
   because the PulseAudio server has just gone stays wanted and is done at its return, as
   one asked for a moment later (0012); a device the server does not name in time is the
   default one, not whatever the name's buffer held; and Windows' device listener calls
   its observer under the lock it is taken away with.
37. `0037-build-the-echo-canceller-s-tests-with-m160-s-log-sink`: the tests of 0026 and
   0027 take the log lines M160 gives. `build-linux.sh` builds and runs them now.
38. `0038-keep-a-start-that-timed-out-on-a-sound-server-that-does-not-answer` (Linux,
   audit 22-Dec, the part of WP208 that 0036 left): a start of playout or recording that
   runs out of time is kept too, and told done, if the server does not answer a question
   within a second; it is done when the server answers again. With a server that answers,
   the device does not start and the start fails, as before.
39. `0039-go-back-to-the-chosen-device-whose-name-came-late` (Linux, audit 22-Dec): a
   start on the default device because the server did not name the chosen one in time
   (0036) says so in the log, and what plays or records moves to the chosen one once the
   server names it. It stayed on the default for good. No test here drives a PulseAudio
   server for 38 and 39: the call lab does, freezing its process.
40. `0040-try-a-start-again-one-at-a-time-and-not-at-each-answer-of-the-sound-server` (Linux,
   audit 23-Dec, M5): with the chosen headset not listed and no microphone at all, 0038 and
   0039 tried a start again at each answer of the server, with no pause and leaving a
   delayed try each time. One try is due at a time, after the delay it always had. And a
   chosen device not named in time (0039) is asked for by its place in the list only while
   no device came or went since. A start that ran out of time is kept (0038) also when the
   server answers its question late: it hung until then.

`patches/apple` (macOS only, after `patches/webrtc`): see `MACOS.md`.

`patches/wrapper` (to webrtc-sdk/libwebrtc):

1. builds against M159 (moved headers and targets, header extension ids, a data
   channel's buffer made from a span; since M159 the tests are an `rtc_cc_test` in an
   `rtc_test_suite`, and the custom audio transport passes the older
   `RecordedDataIsAvailable` on with no capture time);
2. VP8 and Opus only;
3. the VP8 size check, with its tests (`test/vp8_size_gate.test.cc`), and
   `RTCVideoFrame::TooLarge`;
4. the Linux library's exports;
5. its tests built only where WebRTC builds its own;
6. no frame or data packet cryptor (webrtc-sdk's); M158 links WebRTC's own SFrame
   (`modules/sframe` and Cisco's `third_party/sframe`, in NOTICE.md), unused and never
   offered: nothing asks for an SFrame encryptor (`CreateSframeEncryptorOrError`) and no
   configuration requires SFrame;
7. the desktop media list and the desktop capturer start, list and capture only with a
   capturer WebRTC made: it makes none where it cannot capture that kind of source (on
   Linux, windows in a Wayland session or anything when the X display does not open),
   and both used the missing one, which ended the program;
8. the desktop capturer captures at the rate asked: the next capture is due one interval
   after the last one began (it waited the whole interval after the last one ended, so a
   capture taking 20 ms made 30 frames a second into 19), screens are not compared frame by
   frame for an updated region nobody reads, and every 10 s WebRTC's log says at the info
   level what a capture cost (`FOGATA_WEBRTC_LOG=info`);
9. the video device lists and opens cameras through the Camera portal and PipeWire on
   Linux when asked (`SetCameraPortal`, `RequestCameraAccess`, `GetCameraAccess`), V4L2
   standing in only while the portal is unavailable; a camera keeps the id V4L2 gives it
   (its bus), PipeWire is asked for one of the formats the camera offers (the nearest to
   the size and rate wanted), and a device gone since it was counted has no name.
   Elsewhere, and on Linux by default, nothing changes.
10. the audio device's lists are counted on the worker thread, as every other call of the
    audio device module, its device change listener is set and called under a lock (a
    null one stops it), and it is taken off the module as it goes;
11. the microphone is processed in one channel whatever the other channels of sound send
    (`CustomAudioTransportImpl::UpdateAudioSenders`), with its test
    (`test/custom_audio_transport.test.cc`);
13. a microphone source's options (echo cancelling, gain control, noise suppression,
    high-pass filter) set the voice engine's audio processing, as WebRTC's own factory
    does through `CreateAudioSource`; a custom source's never do;
14. the test of WebRTC's patch 0008 (`test/voice_engine_muted.test.cc`), with the media
    engine, its fakes and mocks built in;
15. the audio processing is made with the factory's environment, so its field trials
    reach it;
16. a statistics read lets go of its callback once the report is delivered, and
    `portable::vector` makes and frees its arrays in the library (`allocate_array`,
    `free_array`), copies, assigns and moves without losing an array or an element, and
    copies an array it is given instead of taking it; `portable::map` builds on it, and a
    string assigned itself keeps its text; with tests (`test/portable_vector.test.cc`,
    `test/stats_callback.test.cc`);
17. a shared screen is encoded once for every connection that sends it at one size
    (`src/internal/shared_encoder.{h,cc}`, `RTCVideoSource::EnableSharedEncode`), with
    the field trial `Fogata-SharedScreenEncode/Enabled/`; with its tests
    (`test/shared_encoder.test.cc`). Untagged sources (cameras), black frames of a
    disabled track, other codecs, simulcast and hardware encoders are encoded by each
    connection as before (its encoder made and initialized in `InitEncode`, as without
    the trial). A joiner gets a key frame at once; one owed on a still screen is made of
    the last frame again; one failed encode is a dropped frame, three in a row give every
    connection an encoder of its own;
18. the test of WebRTC's patches 0009 and 0010 (`test/echo_restart.test.cc`), with the
    audio state, a mock audio device and a mock audio processing built in: the echo
    controller is made anew (`RestartEchoController`) at each call's start and restarted
    for recording (`RestartEchoControllerForRecording`) for the microphone on again in the
    same call, and at no other time;
19. the echo canceller (AEC3) has room for an echo that comes earlier than the one it
    found: 512 samples of delay headroom (8 blocks, 32 ms; WebRTC's default is 32, 2 ms),
    in its mono and multichannel configurations. The linear filters keep WebRTC's
    lengths (13 blocks, 12 in the initial state): made 8 blocks longer, as this patch
    first did, they converged more slowly and a call's start with speakers sent the other
    side's voice back for seconds (2.7 s at the median against 0 s). After a reset AEC3
    still aligns from the audio device's delay with 2 blocks of headroom until it finds
    the delay (keeping the configured headroom there made a call's start worse: WebRTC
    patch 0010's header).
    A sound server that misses its deadlines (PipeWire on a busy computer) leaves out a
    cycle or more (10 to 21 ms each) of what was played or recorded, and the echo then
    comes earlier; one only a few milliseconds earlier was out of the filter's reach until
    the delay estimator found it again, a second or more later, and a turn of the other
    person's voice went back to them. 16, 32 and 48 ms were measured in the call lab
    (`mic.sh echo` with `ECHO_STALL`): the patch's header and
    `app/third_party/flutter_webrtc/FOGATA.md` give the figures;
20. the tests of WebRTC's patch 0010 (`test/echo_room.test.cc`): an echo
    controller that can restart for recording is kept and one that cannot is made anew,
    and AEC3 with a headset (7 s of the other side's sound, no echo) lets the first 0.5 s
    after a restart through untouched, where a new AEC3 holds them down;
21. a change of audio devices marked (WebRTC patch 0011) when an output or input other
    than the last one is chosen, and when the device module tells of devices that came or
    went; and the tests of WebRTC's patches 0010 and 0011 with the audio state
    (`test/echo_call.test.cc`): a call's start makes the echo controller anew, a
    microphone turned on again in the call restarts it, a change of devices meanwhile makes
    it anew once, so do a stream heard coming or going and playout or recording turned off
    meanwhile, and a start of recording that fails touches nothing; a block recorded as
    the microphone turns off, and one after it, change neither the format the audio
    processing is given nor its echo controller; the same device chosen again marks
    nothing.
22. the audio device module is made, asked and driven on the network thread, which is
    WebRTC's worker thread since M158 (the factory made a worker thread of its own and
    handed it to WebRTC), and cameras start and stop on a thread of their own
    (`capture_thread`). Patch 32 moves the audio device module to a thread of its own.
23. a connection's calls from more than one thread (the plugin adds transceivers and
    tracks on threads of its own on Windows): `Close()` takes WebRTC's connection out
    under a lock before it lets it go, and every call holds it to its end or finds it
    closed and answers with nothing or its failure. Letting it go waits for the signaling
    thread to destroy it, and until then the member still pointed at it: an
    `AddTransceiver` made meanwhile was queued behind the destruction and made a video
    channel on the destroyed `PeerConnection` with its `Call` freed (an access violation
    in `WebRtcVideoSendChannel`'s constructor at a hang-up on Windows). A close waits for
    WebRTC's own close (`PeerConnectionInterface::Close()`, outside the lock): the
    connection reports itself closed (ICE connection, connection and signaling states)
    and no callback comes after it returns, also when another call still holds it. With
    its tests (`test/closed_connection.test.cc`, in processes of their own);
24. the test of WebRTC's patch 0013's fallback (`test/capture_conversion.test.cc`,
    Windows only): the first capture device recorded with Windows' conversion at 48 kHz.
25. the test of WebRTC's patch 0014 with the audio state (`test/echo_call.test.cc`): a
    restart of recording marked while it runs aligns the echo controller again at the
    next recorded block, once for each restart, also after a change of devices.
26. the wrapper marks its own restarts of the streams for WebRTC's patch 0014: the output
    started again on another device while recording runs, and recording started again on
    another input (`MarkAudioDeviceRestarted`), with a test in `test/echo_call.test.cc`.
27. the tests of WebRTC's patch 0016 (`test/echo_call.test.cc`): a change of devices
    while the microphone is off, while recording runs, before a failed start or as the
    sound server goes restarts the echo controller at the next start in the call as a
    restart for other devices; a device's restart after a change is a plain restart and
    the change is not taken again at the next unmute; a change and a restart marked while
    recording is stopped, with a block recorded before the unmute's start returns, still
    give the restart for other devices.
28. `RTCVideoCapturer::WaitForStart`: after StartCapture, a camera reached through the
    Camera portal is waited for, up to the time given, until its first picture or until
    PipeWire's stream says it failed (WebRTC's patch 0017), looking every 50 ms; a stream
    that runs with its first picture late counts as started. Cameras opened directly
    answer at once. The plugin waits up to 1 s (`kPortalCameraStartMs`: the wait holds the
    platform thread, and a stream with no picture by then is kept) and answers
    fogataCameraBusy for PipeWire's EBUSY (`fogata_portal_camera.h`).
29. the audio state's echo test (`test/echo_restart.test.cc`) counts a restart for other
    devices as a restart, now that WebRTC's patch 0018 mocks
    `RestartEchoControllerForOtherDevices`, as the mock's default did.
30. `RTCRtpReceiver::FlushJitterBuffer`, through WebRTC's patch 0030 (item 40).
31. a microphone's source leaves the transport before it takes its sinks' lock
    (`~LocalAudioSource`), the order the audio thread takes them in as it delivers a
    block (item 42): taken the other way round, the source's last hold going on the
    signalling thread right after a mute's `StopRecording`, with a block still on its
    way, held that thread and the audio thread for good, and every statistics read and
    the unmute's `getUserMedia` after them. With its test in
    `test/custom_audio_transport.test.cc`.
32. the audio device module runs on a thread of its own, `audio_device_thread`
    (`ThreadedAudioDeviceModule`, audit item V7(a)), which the network thread never waits
    for in a call: see "On the network thread" below. It tells WebRTC's patch 0035
    whether recording runs as the device last said and when a start has run there, with
    its result. With its tests in `test/audio_device_thread.test.cc`.
33. builds against M160: `setMinDebugLogLevel` sets the debug output's severity in
    WebRTC's one logging configuration (M160 removed `LogMessage::LogToDebug`) when it is
    the first of the wrapper's logging calls; the plugin never calls it.
34. the shared screen's encoder (patch 17) gives the slower of two watchers an encoder of
    its own, as it did the slowest of three or more, and stops giving images to a watcher
    that asks for none after 100 ms rather than 250; what it is not given is kept, and it
    gets it all when it asks again before the pause, with no key frame. With its tests in
    `test/shared_encoder.test.cc`.
35. a list of screens or windows ends once its last holder lets go of it, with its thread
    and its capturer; the desktop device kept every one it made. Its sources and capturers
    may outlive it. With its tests in `test/desktop_media_list.test.cc`.
36. the shared screen's encoder takes a watcher with an encoder of its own back once its
    bitrate has been for 10 s at least the group's, as before, or three quarters
    (`rejoin_ratio`) of the median of the group's members: the slower of two could only
    come back by overtaking the other. What isolates one is under half of that median for
    3 s, so that none comes and goes at the edge.
37. a watcher that asks for no frame (34) is given what it is held once the screen has
    stayed still for 250 ms, unless it was paused meanwhile: it kept the picture from before
    the last change until the next one. One whose screen was taken away just before it went
    still gets, once, up to 250 ms of it from after that. With its tests, and those of 36, in
    `test/shared_encoder.test.cc`.

webrtc-sdk/webrtc's m150 branch carries much more (Apple audio engine, Android, H.265,
per-track audio processing options, the frame cryptor for end-to-end encryption of
frames); what the C++ wrapper does not need is left out of Linux and Windows, and what
calls never use is left out everywhere.

## On the network thread

Since M158 WebRTC has no worker thread apart from the network thread: the voice engine
runs where ICE, DTLS and RTP do, and anything that waits there holds them all (wrapper
patch 22). Since `fogata-libwebrtc.m159.8154.2` the audio device module runs on a thread
of its own, `audio_device_thread` (wrapper patch 32, `ThreadedAudioDeviceModule`; on
macOS since `fogata-libwebrtc.m159.8154.4`, and its voice processing path and mute
since 8154.5, apple patch 14, MACOS.md): it is
made, initialized, driven, connected again to a sound server and let go of there only,
and what the voice engine asks of it in a call does not wait for it:

- starting, stopping and initializing playout and recording (a call's start and end, the
  microphone on or off) and the device's own echo canceller, gain control and noise
  suppression are posted there and told done at once; whether it plays and records is
  told as asked until it is done, then as the module says (read again after each thing
  done, after a change of devices or a restart the module marks, and every 5 s); the
  audio state reads whether a recording ran as the module last said, and makes or
  restarts the echo controller once the device's start has run there (WebRTC patch
  0035, since 8154.6);
- the playout delay, the underrun count and the statistics are read there every 100 ms
  and told from that copy; a transport WebRTC gives or takes away reaches the module's
  audio threads through a lock of the wrapper's, not through the module.

What still waits for the audio device thread, and therefore for a sound server that does
not answer (on the plugin's platform thread, never on the network thread):

- the audio device's lists, names and volumes, asked from the plugin's platform thread by
  a blocking call: milliseconds, up to 5 s for each question to a PulseAudio server that
  does not answer, and as long as whatever the audio device thread is doing (a stream that
  does not start, up to 12 s; PulseAudio connecting again, which may add up to more than
  30 s). Each device's name is one more question: a list of N devices is N+1 questions;
- the wrapper's `SetPlayoutDevice` and `SetRecordingDevice` are posted there (they stop,
  choose, initialize and start again in one task) and do not wait.

What the audio device thread itself waits for, holding only the audio device, its lists
and whatever is posted after: starting and stopping playout and recording, on Windows up
to 1 s to start and 2 s to stop each (WASAPI's own limits), on Linux up to 12 s for a
PulseAudio stream that does not start; PulseAudio connecting again (patch 0006), whose
listing of devices and restart of playout and recording may add up to more than 30 s with
a server that answers its connection and then nothing else; on Linux without PulseAudio,
ALSA's playout and recording trying a busy device again every second, five times. None of
these holds ICE (whose consent to send lasts 30 s), DTLS or RTP any more. The voice engine
still asks the module for its lists, stereo and the like on the network thread once, as
the factory is made, before any call.

With a sound server that answers and devices that start, each takes milliseconds.

Measured on Linux in the call lab, 8127 against 8078.9, the runs of each interleaved: the
14 microphone checks pass with both; a call's start with speakers and a voice let −56 dBFS
and 0 s of it be heard with 8127, −48 dBFS and 1.2 s with 8078.9 (8 runs each, p 0.105 and
0.054); an unmute took 0.4 s with both; stalls of the sound server let through 11 turns in
147 against 7 in 155 with PipeWire's quantum free, 8 in 157 against 11 in 144 at 480. With
a made-up camera on and the received RTP read every 100 ms: restarting the sound server
(PulseAudio, all of it, down for 20 s, gone), switching devices and unplugging one
stopped the video for 0.3 s at most with both versions, ICE unchanged; a sound server
frozen for 15 s with the microphone open stopped the copy's video for 11 s with both, ICE
unchanged; a sound server frozen for 15 s while the copy turns its microphone on stalled
the copy for 14 s with both, and with 8127 only the other side's ICE went to disconnected
for about 6.5 s (3 runs of 3) and came back when the server did. The call survived every
time. A wait of more than about 30 s was not measured: with 8127 it would probably end
the connection (ICE's consent to send runs out), where 8078 keeps it. The media stall is
the same with both because in M156 the worker thread, where the audio device module
waited, carried the call's RTP too. These measures are from before wrapper patch 32,
which gives the audio device module a thread of its own; it was not measured in the call
lab yet.

What the application does meanwhile (`app/lib/src/call.dart`): the other side sees the
connection disconnected after a few seconds. Its `onConnectionState` makes
`peer.connected` false: the person's tile says they are connecting and shows their
avatar instead of their camera, their shared screen is not offered, and if they watched
this device's screen the others' share of the upload is computed again. Disconnected is
not failed, so nothing is tried again; when the connection is up again their voice
channel is set as the microphone asks and the call goes on as before. A new connection
that is not up within `connectWithin` (15 s), as one whose start of recording or playing
blocks the network thread for about that long, is tried again as one that failed
(`_retry`).
