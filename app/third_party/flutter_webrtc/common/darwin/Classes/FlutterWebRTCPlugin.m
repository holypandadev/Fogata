#import "FlutterWebRTCPlugin.h"
#include <unistd.h>
#import "AudioUtils.h"
#import "CameraUtils.h"

#import "FlutterRTCDataChannel.h"
#import "FlutterRTCDesktopCapturer.h"
#import "FlutterRTCMediaStream.h"
#import "FlutterRTCPeerConnection.h"
#import "FlutterRTCVideoRenderer.h"
#if TARGET_OS_IPHONE
#import "FlutterRTCMediaRecorder.h"
#endif
#if TARGET_OS_IPHONE || TARGET_OS_OSX
#import "FlutterRTCVideoPlatformViewFactory.h"
#import "FlutterRTCVideoPlatformViewController.h"
#endif
#import "AudioManager.h"

#import <AVFoundation/AVFoundation.h>
#import <WebRTC/RTCFieldTrials.h>
#import <WebRTC/WebRTC.h>

#import <WebRTC/RTCLogging.h>
#import <WebRTC/RTCCallbackLogger.h>

#if TARGET_OS_OSX || TARGET_OS_MACCATALYST
#import <CoreGraphics/CoreGraphics.h>
#endif
#if TARGET_OS_OSX
#import "FogataDenoise.h"
#import "FogataPlayout.h"
#import "FogataScreenSound.h"
#endif

#import "LocalTrack.h"
#import "LocalAudioTrack.h"
#import "LocalVideoTrack.h"
#import "FogataAudioLanes.h"
#import "FogataMicSilence.h"


// Fogata: how FogataAudioLanes names a stream and a connection the release queue holds.
static NSString* FogataStreamName(NSString* streamId) {
  return [@"stream:" stringByAppendingString:streamId];
}
static NSString* FogataConnectionName(NSString* peerConnectionId) {
  return [@"connection:" stringByAppendingString:peerConnectionId];
}

// Fogata: what RTCVideoSource answers with Fogata's Apple patch 7 (see
// FlutterRTCDesktopCapturer.m), asked with instancesRespondToSelector:.
@protocol FogataSharedEncodeSource
- (void)enableFogataSharedEncode;
@end

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wprotocol"

@interface VideoEncoderFactory : RTCDefaultVideoEncoderFactory
@end

@interface VideoDecoderFactory : RTCDefaultVideoDecoderFactory
@end

@interface VideoEncoderFactorySimulcast : RTCVideoEncoderFactorySimulcast
@end

// Fogata: calls use VP8 only (docs/architecture.md, 4.3); every other codec would be one more
// decoder for what others send, and is neither offered nor taken.
NSArray<RTC_OBJC_TYPE(RTCVideoCodecInfo) *>* onlyVp8(
    NSArray<RTC_OBJC_TYPE(RTCVideoCodecInfo) *>* codecs) {
  NSMutableArray* vp8 = [[NSMutableArray alloc] init];
  for (RTC_OBJC_TYPE(RTCVideoCodecInfo)* info in codecs) {
    if ([info.name isEqualToString:kRTCVideoCodecVp8Name]) {
      [vp8 addObject:info];
    }
  }
  return vp8;
}

@implementation VideoEncoderFactory
- (NSArray<RTC_OBJC_TYPE(RTCVideoCodecInfo) *>*)supportedCodecs {
  return onlyVp8([super supportedCodecs]);
}
@end

@implementation VideoDecoderFactory
- (NSArray<RTC_OBJC_TYPE(RTCVideoCodecInfo) *>*)supportedCodecs {
  return onlyVp8([super supportedCodecs]);
}

- (id<RTC_OBJC_TYPE(RTCVideoDecoder)>)createDecoder:(RTC_OBJC_TYPE(RTCVideoCodecInfo) *)info {
  if (![info.name isEqualToString:kRTCVideoCodecVp8Name]) {
    return nil;
  }
  return [super createDecoder:info];
}
@end

@implementation VideoEncoderFactorySimulcast
- (NSArray<RTC_OBJC_TYPE(RTCVideoCodecInfo) *>*)supportedCodecs {
  return onlyVp8([super supportedCodecs]);
}
@end

void postEvent(FlutterEventSink _Nullable sink, id _Nullable event) {
    if (sink == nil) {
        NSLog(@"postEvent: sink is nil, skipping event dispatch");
        return;
    }
    dispatch_async(dispatch_get_main_queue(), ^{
      sink(event);
    });
}

@implementation FlutterWebRTCPlugin {
#pragma clang diagnostic pop
  FlutterMethodChannel* _methodChannel;
  FlutterEventSink _eventSink;
  FlutterEventChannel* _eventChannel;
  id _registry;
  id _messenger;
  id _textures;
  BOOL _speakerOn;
  BOOL _speakerOnButPreferBluetooth;
  AVAudioSessionPort _preferredInput;
  AudioManager* _audioManager;
#if TARGET_OS_IPHONE || TARGET_OS_OSX
  FlutterRTCVideoPlatformViewFactory *_platformViewFactory;
#endif
#if TARGET_OS_OSX
  FogataPlayout* _fogataPlayout;
  // Fogata: an idle connection of the plugin's own, made with the first connection and
  // kept until the plugin goes: see fogataAskKeeper.
  RTCPeerConnection* _voiceEngineKeeper;
  // Fogata: the keeper asked of the senders' queue (createPeerConnection), asked again
  // with the next connection when it could not be made.
  BOOL _fogataKeeperAsked;
#endif
  // Fogata: set once the engine let the plugin go (detachFromEngineForRegistrar:): a
  // connection made after that is closed and answers nobody (fogataMade:).
  BOOL _fogataDetached;
  // Fogata: the statistics asked and not read yet, by connection and track: each answer
  // waiting for that reading (getStats). Main thread only.
  NSMutableDictionary<NSString*, NSMutableArray<FlutterResult>*>* _fogataStatsAsked;
  // Fogata: the connections whose close has not ended yet (fogataClose:), by id, counted.
  // Main thread only.
  NSCountedSet<NSString*>* _fogataClosing;

  RTC_OBJC_TYPE(RTCCallbackLogger) * loggerCallback;
}

// Each Flutter engine registers its own plugin instance. The first one keeps
// this slot, and the instance that creates the peer connection factory takes
// it over, so native callers never end up on an instance without a factory.
// A detached instance hands it on to another live one.
// Guarded by @synchronized on the class.
static FlutterWebRTCPlugin *sharedSingleton;

// Weak on both sides so the map never keeps a messenger or an instance alive.
// Guarded by @synchronized on the class.
static NSMapTable<NSObject<FlutterBinaryMessenger>*, FlutterWebRTCPlugin*>* instancesByMessenger;

// Process-global so it can be set from native code (e.g. another plugin) before
// this plugin is even registered. Defaults to enabled. See
// +setAudioSessionManagementEnabled:.
static BOOL gAudioSessionManagementEnabled = YES;

// Process-global RTCAudioDeviceModuleDelegate, set by an embedding plugin
// (e.g. livekit_client) before the factory is created so it can own the audio
// device module's engine-lifecycle callbacks. Held weakly — the embedder
// retains it. See +setAudioDeviceModuleObserver:.
static __weak id<RTCAudioDeviceModuleDelegate> gAudioDeviceModuleObserver = nil;

// WARP (WebRTC Abridged Roundtrip Protocol, draft-uberti-tsvwg-warp) is opted
// into through the `enableWARP` initialize() option. The part of it that
// libwebrtc implements is `WebRTC-IceHandshakeDtls`, the DTLS handshake
// piggybacked on the ICE STUN binding exchange. The trials end up in the
// environment the peer connection factory is built with, so the base set is kept
// in one place and re-applied with the extra trial from -initialize:, which runs
// before the factory and any peer connection exist.
static BOOL gWarpEnabled = NO;

// `WebRTC-ForcePlayoutDelay` renders every frame as soon as it is decoded instead
// of holding it back for the jitter buffer target delay. Opted into through the
// `zeroPlayoutDelay` initialize() option, and read at the same moment as the
// trials above.
static NSString* const kFlutterWebRTCFieldTrialForcePlayoutDelay = @"WebRTC-ForcePlayoutDelay";
static NSString* const kFlutterWebRTCFieldTrialZeroPlayoutDelayValue = @"min_ms:0,max_ms:0";

static BOOL gZeroPlayoutDelayEnabled = NO;

// Fogata: WebRTC's newer loss-based bandwidth estimate holds the estimate where it is
// and stops probing while packets are lost at random (Wi-Fi, satellite links), so a
// shared screen or a camera stayed at a few hundred kbit/s on links with far more room.
// The older one, used instead, lowers it only past 10 % loss; the delay-based estimate
// still finds the real limit of a congested link.
// Each video encoder also runs on one thread only (`encoder_thread_limit:1`):
// libvpx gives a VP8 encoder past 640x480 three threads, which wait for each other
// by spinning. Every person watching has an encoder of their own, so a call of four
// with cameras at 540p ran nine encoder threads: on a 16-thread desktop they took
// 2.1 cores and sent 21 frames a second, against 0.63 cores and 30 frames on one
// thread each (measured with tools/call-lab).
// The DTLS handshake of every connection offers the hybrid post-quantum key exchange
// X25519MLKEM768 first and X25519 next (`WebRTC-EnableDtlsPqc`): two current copies agree
// on the hybrid one, an older copy that offers X25519 alone still connects with it
// (FOGATA.md, "Post-quantum key exchange in calls").
static NSString* const kFogataFieldTrials =
    @"WebRTC-Bwe-LossBasedBweV2/Enabled:false/"
    @"WebRTC-VideoEncoderSettings/encoder_thread_limit:1/"
    @"WebRTC-EnableDtlsPqc/Enabled/";

// Fogata: the connections that send a shared screen at one size share one encoder of
// it (FOGATA.md, "One encode of a shared screen"): one encode of each frame instead
// of one for each watcher; nothing on the wire changes. FOGATA_SHARED_SCREEN_ENCODE=off
// in the environment leaves it out, as on Linux and Windows (it only gives the saving
// up). A framework without Fogata's Apple patch 7 ignores the trial.
static NSString* const kFogataSharedScreenEncodeTrial = @"Fogata-SharedScreenEncode/Enabled/";

static BOOL FogataSharedScreenEncodeTrialOn(void) {
  const char* value = getenv("FOGATA_SHARED_SCREEN_ENCODE");
  return value == NULL || strcmp(value, "off") != 0;
}

static void FlutterWebRTCApplyFieldTrials(void) {
  // "Key/Value/" pairs. +configureFieldTrials: replaces the whole string and is
  // read when the factory creates its environment, so every trial has to be in
  // here, and this has to run before the factory is created.
  NSMutableString* fieldTrials = [NSMutableString
      stringWithFormat:@"%@/%@/", kRTCFieldTrialUseNWPathMonitor, kRTCFieldTrialEnabledValue];
  [fieldTrials appendString:kFogataFieldTrials];
  if (FogataSharedScreenEncodeTrialOn()) {
    [fieldTrials appendString:kFogataSharedScreenEncodeTrial];
  }
  if (gWarpEnabled) {
    [fieldTrials
        appendFormat:@"%@/%@/", kRTCFieldTrialIceHandshakeDtlsKey, kRTCFieldTrialEnabledValue];
  }
  if (gZeroPlayoutDelayEnabled) {
    [fieldTrials appendFormat:@"%@/%@/", kFlutterWebRTCFieldTrialForcePlayoutDelay,
                              kFlutterWebRTCFieldTrialZeroPlayoutDelayValue];
  }
  // Replaces the deprecated RTCInitFieldTrialDictionary(), which set a
  // process-global instead (bugs.webrtc.org/42220378).
  [RTCPeerConnectionFactory configureFieldTrials:fieldTrials];
}

+ (FlutterWebRTCPlugin *)sharedSingleton
{
  @synchronized(self)
  {
    return sharedSingleton;
  }
}

+ (FlutterWebRTCPlugin*)instanceForMessenger:(NSObject<FlutterBinaryMessenger>*)messenger {
  @synchronized([FlutterWebRTCPlugin class]) {
    return [instancesByMessenger objectForKey:messenger];
  }
}

+ (void)setAudioSessionManagementEnabled:(BOOL)enabled {
  gAudioSessionManagementEnabled = enabled;
}

+ (NSString*)stringForMuteMode:(RTCAudioEngineMuteMode)mode {
  switch (mode) {
    case RTCAudioEngineMuteModeVoiceProcessing:
      return @"voiceProcessing";
    case RTCAudioEngineMuteModeRestartEngine:
      return @"restartEngine";
    case RTCAudioEngineMuteModeInputMixer:
      return @"inputMixer";
    case RTCAudioEngineMuteModeUnknown:
      return @"unknown";
  }
}

+ (RTCAudioEngineMuteMode)muteModeForString:(NSString*)mode {
  if ([mode isEqualToString:@"voiceProcessing"]) {
    return RTCAudioEngineMuteModeVoiceProcessing;
  } else if ([mode isEqualToString:@"restartEngine"]) {
    return RTCAudioEngineMuteModeRestartEngine;
  } else if ([mode isEqualToString:@"inputMixer"]) {
    return RTCAudioEngineMuteModeInputMixer;
  }
  return RTCAudioEngineMuteModeUnknown;
}

+ (void)setAudioDeviceModuleObserver:(id<RTCAudioDeviceModuleDelegate>)observer {
  gAudioDeviceModuleObserver = observer;
}

- (BOOL)audioSessionManagementEnabled {
  return gAudioSessionManagementEnabled;
}

@synthesize messenger = _messenger;
@synthesize fogataLanes = _fogataLanes;
@synthesize eventSink = _eventSink;
@synthesize preferredInput = _preferredInput;
@synthesize audioManager = _audioManager;

+ (void)registerWithRegistrar:(NSObject<FlutterPluginRegistrar>*)registrar {
  FlutterMethodChannel* channel =
      [FlutterMethodChannel methodChannelWithName:@"FlutterWebRTC.Method"
                                  binaryMessenger:[registrar messenger]];
#if TARGET_OS_IPHONE
  UIViewController* viewController = (UIViewController*)registrar.messenger;
#endif
  FlutterWebRTCPlugin* instance =
      [[FlutterWebRTCPlugin alloc] initWithChannel:channel
                                         registrar:registrar
                                         messenger:[registrar messenger]
#if TARGET_OS_IPHONE
                                    viewController:viewController
#endif
                                      withTextures:[registrar textures]];
  [registrar addMethodCallDelegate:instance channel:channel];
  // The iOS engine only calls -detachFromEngineForRegistrar: on published instances.
  [registrar publish:instance];
}

- (instancetype)initWithChannel:(FlutterMethodChannel*)channel
                      registrar:(NSObject<FlutterPluginRegistrar>*)registrar
                      messenger:(NSObject<FlutterBinaryMessenger>*)messenger
#if TARGET_OS_IPHONE
                 viewController:(UIViewController*)viewController
#endif
                   withTextures:(NSObject<FlutterTextureRegistry>*)textures {

  self = [super init];
  @synchronized([FlutterWebRTCPlugin class]) {
    // First wins. See the sharedSingleton declaration.
    if (sharedSingleton == nil) {
      sharedSingleton = self;
    }
    if (instancesByMessenger == nil) {
      instancesByMessenger =
          [[NSMapTable alloc] initWithKeyOptions:NSPointerFunctionsWeakMemory |
                                                 NSPointerFunctionsObjectPointerPersonality
                                    valueOptions:NSPointerFunctionsWeakMemory
                                        capacity:0];
    }
    [instancesByMessenger setObject:self forKey:messenger];
  }

  FlutterEventChannel* eventChannel =
      [FlutterEventChannel eventChannelWithName:@"FlutterWebRTC.Event" binaryMessenger:messenger];
  [eventChannel setStreamHandler:self];

  if (self) {
    _methodChannel = channel;
    _registry = registrar;
    _textures = textures;
    _messenger = messenger;
    _speakerOn = NO;
    _speakerOnButPreferBluetooth = NO;
    _eventChannel = eventChannel;
    // Fogata: the field trials first: the audio processing the manager makes reads them
    // as it is made (Apple patch 11).
    FlutterWebRTCApplyFieldTrials();
    _audioManager = AudioManager.sharedInstance;

#if TARGET_OS_IPHONE
    _preferredInput = AVAudioSessionPortHeadphones;
    self.viewController = viewController;
#endif
#if TARGET_OS_IPHONE || TARGET_OS_OSX
    _platformViewFactory  = [[FlutterRTCVideoPlatformViewFactory alloc] initWithMessenger:messenger];
    [registrar registerViewFactory:_platformViewFactory withId:FlutterRTCVideoPlatformViewFactoryID];
#endif
  }

  FlutterWebRTCApplyFieldTrials();

  self.peerConnections = [NSMutableDictionary new];
  self.localStreams = [NSMutableDictionary new];
  self.localTracks = [NSMutableDictionary new];
  self.renders = [NSMutableDictionary new];
  self.videoCapturerStopHandlers = [NSMutableDictionary new];
  self.recorders = [NSMutableDictionary new];
  _fogataLanes = [FogataAudioLanes new];
  [FogataMicSilence install];
  self.fogataMicStreams = [NSMutableDictionary new];
  self.fogataAudioStreams = [NSMutableDictionary new];
#if TARGET_OS_IPHONE
  self.focusMode = @"locked";
  self.exposureMode = @"locked";
  AVAudioSession* session = [AVAudioSession sharedInstance];
  [[NSNotificationCenter defaultCenter] addObserver:self
                                           selector:@selector(didSessionRouteChange:)
                                               name:AVAudioSessionRouteChangeNotification
                                             object:session];
#endif

  // Observe audio device module events.
  _peerConnectionFactory.audioDeviceModule.observer = self;

  return self;
}

- (void)detachFromEngineForRegistrar:(NSObject<FlutterPluginRegistrar>*)registrar {
  _fogataDetached = YES;
  for (RTCPeerConnection* peerConnection in _peerConnections.allValues) {
    for (RTCDataChannel* dataChannel in peerConnection.dataChannels) {
      dataChannel.eventSink = nil;
    }
    peerConnection.eventSink = nil;
  }
  _eventSink = nil;

  @synchronized([FlutterWebRTCPlugin class]) {
    [instancesByMessenger removeObjectForKey:_messenger];
    if (sharedSingleton == self) {
      // Hand the slot on, preferring an instance that owns a factory.
      sharedSingleton = nil;
      for (id messenger in instancesByMessenger) {
        FlutterWebRTCPlugin* instance = [instancesByMessenger objectForKey:messenger];
        if (instance != nil && sharedSingleton.peerConnectionFactory == nil) {
          sharedSingleton = instance;
        }
      }
    }
  }
}

#pragma mark - FlutterStreamHandler methods

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (FlutterError* _Nullable)onCancelWithArguments:(id _Nullable)arguments {
  _eventSink = nil;
  return nil;
}

#pragma clang diagnostic ignored "-Wobjc-protocol-method-implementation"
- (FlutterError* _Nullable)onListenWithArguments:(id _Nullable)arguments
                                       eventSink:(nonnull FlutterEventSink)sink {
  _eventSink = sink;
  return nil;
}

- (void)didSessionRouteChange:(NSNotification*)notification {
#if TARGET_OS_IPHONE
  NSDictionary* interuptionDict = notification.userInfo;
  NSInteger routeChangeReason =
      [[interuptionDict valueForKey:AVAudioSessionRouteChangeReasonKey] integerValue];
  if (self.eventSink &&
      (routeChangeReason == AVAudioSessionRouteChangeReasonNewDeviceAvailable ||
       routeChangeReason == AVAudioSessionRouteChangeReasonOldDeviceUnavailable ||
       routeChangeReason == AVAudioSessionRouteChangeReasonCategoryChange ||
       routeChangeReason == AVAudioSessionRouteChangeReasonOverride)) {
    postEvent(self.eventSink, @{@"event" : @"onDeviceChange"});
  }
#endif
}

-(void) initLoggerCallback:(RTCLoggingSeverity)severity {
  // Fogata: the logger takes its severity as it starts, so it is told it before, and starts
  // again for another one. It was told after: every line down to information was handed over,
  // whatever was asked. Asked for none, it does not run.
  if (loggerCallback == nil) {
    loggerCallback = [RTC_OBJC_TYPE(RTCCallbackLogger) new];
  } else {
    [loggerCallback stop];
  }
  loggerCallback.severity = severity;
  if (severity == RTCLoggingSeverityNone) {
    return;
  }
  // Fogata: with FOGATA_WEBRTC_LOG set, libwebrtc's log also goes to standard error.
  const BOOL toStderr = getenv("FOGATA_WEBRTC_LOG") != NULL;
  // The logger is an ivar and keeps this block, so a strong self would be a
  // retain cycle that keeps the plugin alive after its engine is gone.
  __weak FlutterWebRTCPlugin* weakSelf = self;
  [loggerCallback start:^(NSString *logMessage) {
    if (toStderr) fprintf(stderr, "%s\n", logMessage.UTF8String);
    postEvent(weakSelf.eventSink, @{
      @"event" : @"onLogData",
      @"data" : logMessage
    });
  }];
}

-(RTCLoggingSeverity)str2LogSeverity:(NSString*)str {
  if ([@"verbose" isEqualToString:str]) {
    return RTCLoggingSeverityVerbose;
  } else if ([@"info" isEqualToString:str]) {
    return RTCLoggingSeverityInfo;
  } else if ([@"warning" isEqualToString:str]) {
    return RTCLoggingSeverityWarning;
  } else if ([@"error" isEqualToString:str]) {
    return RTCLoggingSeverityError;
  } else if ([@"none" isEqualToString:str]) {
    return RTCLoggingSeverityNone;
  }

  return RTCLoggingSeverityNone;
}

- (void)initialize:(NSArray*)networkIgnoreMask
    bypassVoiceProcessing:(BOOL)bypassVoiceProcessing
                 severity:(RTCLoggingSeverity)severity
              enableWARP:(BOOL)enableWARP
        zeroPlayoutDelay:(BOOL)zeroPlayoutDelay {
    // RTCSetMinDebugLogLevel(severity);
    // Fogata: FOGATA_WEBRTC_LOG=verbose, info, warning or error sends libwebrtc's own log
    // to standard error, as on Linux and Windows.
    const char* fogataLog = getenv("FOGATA_WEBRTC_LOG");
    if (fogataLog != NULL) severity = [self str2LogSeverity:@(fogataLog)];
    [self initLoggerCallback:severity];

    if (!_peerConnectionFactory) {
        // Field trials have to be in place before the factory builds its transports,
        // so a later initialize: call cannot change them any more.
        if (enableWARP != gWarpEnabled || zeroPlayoutDelay != gZeroPlayoutDelayEnabled) {
          gWarpEnabled = enableWARP;
          gZeroPlayoutDelayEnabled = zeroPlayoutDelay;
          FlutterWebRTCApplyFieldTrials();
        }

        VideoDecoderFactory* decoderFactory = [[VideoDecoderFactory alloc] init];
        VideoEncoderFactory* encoderFactory = [[VideoEncoderFactory alloc] init];

        VideoEncoderFactorySimulcast* simulcastFactory =
            [[VideoEncoderFactorySimulcast alloc] initWithPrimary:encoderFactory fallback:encoderFactory];
        // Fogata: with the shared encode of a screen on, VP8's own encoder and no simulcast
        // adapter over it. The shared encode asks an encoder, before it is initialized,
        // whether it encodes in software, and the adapter does not say until then (WebRTC's
        // default answer is "hardware"), so with it no screen was ever shared: measured on
        // a Mac sharing to two watchers, each had its encoder and the trial changed
        // nothing. Calls send one stream of VP8, which the adapter only passed on to that
        // same encoder. With the shared encode off, the adapter as before.
        id<RTC_OBJC_TYPE(RTCVideoEncoderFactory)> videoEncoderFactory =
            FogataSharedScreenEncodeTrialOn() ? encoderFactory : simulcastFactory;

        // Use the AVAudioEngine audio device module on iOS devices and macOS.
        //
        // macOS previously used the CoreAudio ADM (value 0) to avoid an
        // AVAudioIONodeImpl::SetOutputFormat sample-rate assertion when the
        // microphone toggled during screen share (#1986, #1990). That crash
        // predates the audio engine stability fixes shipped in WebRTC-SDK
        // 144.7559.04+ (webrtc-sdk/webrtc#228: guarded connect:to:format:,
        // state-based voice-processing checks, engine recreate ordering).
        // The AudioEngine ADM enables platform voice processing (Apple
        // AEC/NS/AGC) and the audio processing options API on macOS.
        // iOS devices also require the AudioEngine ADM because the CoreAudio ADM
        // crashes when NSMicrophoneUsageDescription is absent (#2007, #2009).
        RTCAudioDeviceModuleType audioDeviceModuleType = RTCAudioDeviceModuleTypeAudioEngine;
#if TARGET_OS_IOS && TARGET_OS_SIMULATOR
        // The AudioEngine ADM can expose a zero-rate input on the iOS Simulator.
        audioDeviceModuleType = RTCAudioDeviceModuleTypePlatformDefault;
#endif
        _peerConnectionFactory =
            [[RTCPeerConnectionFactory alloc] initWithAudioDeviceModuleType:audioDeviceModuleType
                                                      bypassVoiceProcessing:bypassVoiceProcessing
                                                             encoderFactory:videoEncoderFactory
                                                             decoderFactory:decoderFactory
                                                      audioProcessingModule:_audioManager.audioProcessingModule];

        // Take the sharedSingleton slot over from an instance that never
        // created a factory.
        @synchronized([FlutterWebRTCPlugin class]) {
          if (sharedSingleton.peerConnectionFactory == nil) {
            sharedSingleton = self;
          }
        }

        // Allow an embedding plugin (e.g. livekit_client) to own the audio
        // device module's engine-lifecycle delegate. Only override the observer
        // when one is registered, leaving default behavior unchanged otherwise.
        if (gAudioDeviceModuleObserver != nil) {
            _peerConnectionFactory.audioDeviceModule.observer = gAudioDeviceModuleObserver;
        }

#if TARGET_OS_OSX
        // While voice processing runs, macOS lowers every other sound the computer plays,
        // the application's own sounds (someone coming in, a message) too, for the whole
        // call. With advanced ducking, where this audio module offers it, other sounds are
        // lowered only while someone speaks.
        RTCAudioDeviceModule* ducking = _peerConnectionFactory.audioDeviceModule;
        NSString* duckingKey = nil;
        for (NSString* key in @[ @"advancedDuckingEnabled", @"isAdvancedDuckingEnabled" ]) {
          NSString* setter = [NSString
              stringWithFormat:@"set%@%@:", [[key substringToIndex:1] uppercaseString],
                               [key substringFromIndex:1]];
          if ([ducking respondsToSelector:NSSelectorFromString(setter)]) {
            [ducking setValue:@YES forKey:key];
            duckingKey = key;
            break;
          }
        }
        NSLog(@"Fogata: advanced ducking %@",
              duckingKey != nil ? @"on" : @"not offered by this audio module");
#endif

#if TARGET_OS_OSX
        // CoreAudio ADM requires explicit device initialization on macOS
        RTCAudioDeviceModule* audioDeviceModule = [_peerConnectionFactory audioDeviceModule];
        if (audioDeviceModule) {
            NSArray* inputDevices = [audioDeviceModule inputDevices];
            if (inputDevices.count > 0) {
                RTCIODevice* defaultInput = inputDevices[0];
                [audioDeviceModule setInputDevice:defaultInput];
                NSLog(@"CoreAudio ADM: Selected input device: %@", defaultInput.name);
            }
            NSArray* outputDevices = [audioDeviceModule outputDevices];
            if (outputDevices.count > 0) {
                RTCIODevice* defaultOutput = outputDevices[0];
                [audioDeviceModule setOutputDevice:defaultOutput];
                NSLog(@"CoreAudio ADM: Selected output device: %@", defaultOutput.name);
            }

            // The others' voices must play when the microphone cannot be opened (none,
            // not ready yet, permission refused): see FogataPlayout.h. It becomes the
            // module's observer unless an embedding plugin registered one.
            _fogataPlayout = [[FogataPlayout alloc] initWithModule:audioDeviceModule
                                                           observe:gAudioDeviceModuleObserver == nil];
        }
#endif

        RTCPeerConnectionFactoryOptions *options = [[RTCPeerConnectionFactoryOptions alloc] init];
        for (NSString* adapter in networkIgnoreMask)
        {
            if ([@"adapterTypeEthernet" isEqualToString:adapter]) {
                options.ignoreEthernetNetworkAdapter = YES;
            } else if ([@"adapterTypeWifi" isEqualToString:adapter]) {
                options.ignoreWiFiNetworkAdapter = YES;
            } else if ([@"adapterTypeCellular" isEqualToString:adapter]) {
                options.ignoreCellularNetworkAdapter = YES;
            } else if ([@"adapterTypeVpn" isEqualToString:adapter]) {
                options.ignoreVPNNetworkAdapter = YES;
            } else if ([@"adapterTypeLoopback" isEqualToString:adapter]) {
                options.ignoreLoopbackNetworkAdapter = YES;
            } else if ([@"adapterTypeAny" isEqualToString:adapter]) {
                options.ignoreEthernetNetworkAdapter = YES;
                options.ignoreWiFiNetworkAdapter = YES;
                options.ignoreCellularNetworkAdapter = YES;
                options.ignoreVPNNetworkAdapter = YES;
                options.ignoreLoopbackNetworkAdapter = YES;
            }
        }

        [_peerConnectionFactory setOptions: options];
    }
}

- (void)handleMethodCall:(FlutterMethodCall*)call result:(FlutterResult)result {
  // Fogata: a statistics reading of a connection being closed is answered at once
  // (fogataClose:): it waits neither for the close nor for a reading that may never end.
  if ([@"getStats" isEqualToString:call.method] &&
      [call.arguments isKindOfClass:[NSDictionary class]]) {
    id closingId = ((NSDictionary*)call.arguments)[@"peerConnectionId"];
    if ([closingId isKindOfClass:[NSString class]] &&
        [_fogataClosing containsObject:closingId]) {
      result([FlutterError errorWithCode:@"getStatsFailed"
                                 message:@"Error: the connection is being closed"
                                 details:nil]);
      return;
    }
  }
  // Fogata: a call naming a stream or a connection the release queue has waits until it
  // is given back, and so does every later call naming what a waiting call names
  // (FogataAudioLanes.h). A mute never waits, nor a statistics reading: answered at once
  // for a connection being closed (above), with at most four answers waiting for one
  // reading (below), whatever the queues hold.
  if (![@"mediaStreamTrackSetEnable" isEqualToString:call.method] &&
      ![@"getStats" isEqualToString:call.method] &&
      [_fogataLanes park:^{
        [self handleMethodCall:call result:result];
      }
                   names:[self fogataNamesOf:call]]) {
    return;
  }
  if ([@"initialize" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* options = argsMap[@"options"];
    BOOL enableBypassVoiceProcessing = NO;
    if(options[@"bypassVoiceProcessing"] != nil){
        enableBypassVoiceProcessing = ((NSNumber*)options[@"bypassVoiceProcessing"]).boolValue;
    }
    NSArray* networkIgnoreMask = [NSArray new];
    if (options[@"networkIgnoreMask"] != nil) {
      networkIgnoreMask = ((NSArray*)options[@"networkIgnoreMask"]);
    }
    RTCLoggingSeverity severity = RTCLoggingSeverityNone;
    if (options[@"logSeverity"] != nil) {
      NSString* severityStr = ((NSString*)options[@"logSeverity"]);
      severity = [self str2LogSeverity:severityStr];
    }

    // WARP (draft-uberti-tsvwg-warp): shortens the connection setup by running the
    // DTLS handshake inside the ICE STUN binding exchange. Has to be known here,
    // the field trial is read before any peer connection is built.
    BOOL enableWARP = NO;
    if (options[@"enableWARP"] != nil && [options[@"enableWARP"] isKindOfClass:[NSNumber class]]) {
      enableWARP = ((NSNumber*)options[@"enableWARP"]).boolValue;
    }

    // Render frames as soon as they are decoded, trading jitter buffer smoothing
    // for latency. Same timing constraint as WARP: it is a field trial.
    BOOL zeroPlayoutDelay = NO;
    if (options[@"zeroPlayoutDelay"] != nil &&
        [options[@"zeroPlayoutDelay"] isKindOfClass:[NSNumber class]]) {
      zeroPlayoutDelay = ((NSNumber*)options[@"zeroPlayoutDelay"]).boolValue;
    }

    [self initialize:networkIgnoreMask bypassVoiceProcessing:enableBypassVoiceProcessing
                     severity:severity
                     enableWARP:enableWARP
                     zeroPlayoutDelay:zeroPlayoutDelay];
    result(@"");
  } else if ([@"createPeerConnection" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* configuration = argsMap[@"configuration"];
    NSDictionary* constraints = argsMap[@"constraints"];

    RTCPeerConnectionFactory* factory = self.peerConnectionFactory;
    BOOL screenSound = NO;
#if TARGET_OS_OSX
    // Fogata: a connection that only sends a shared screen's sound, made by that
    // sound's own factory.
    screenSound = [configuration[@"fogataScreenSound"] boolValue];
    if (screenSound) {
      if (@available(macOS 13.0, *)) {
        factory = [FogataScreenSound shared].factory;
      } else {
        result([FlutterError errorWithCode:@"createPeerConnectionFailed"
                                   message:@"Error: no screen sound before macOS 13"
                                   details:nil]);
        return;
      }
    }
#endif

    // Fogata: made on the senders' queue (FogataAudioLanes.h), not on the main thread:
    // WebRTC's factory makes the connection on its signalling thread (a blocking call),
    // which another connection's close can hold, and every first offer or answer, a
    // voice connected anew and a call's start make one. The configuration and
    // constraints are read here; the connection is listed, its event channel made and
    // the answer given on the main thread. Nothing can name it before: its id is the
    // answer. The voice engine's keeper is made there too, once (fogataAskKeeper).
    RTCConfiguration* rtcConfiguration = [self RTCConfiguration:configuration];
    RTCMediaConstraints* rtcConstraints = [self parseMediaConstraints:constraints];
    BOOL keep = NO;
#if TARGET_OS_OSX
    keep = factory == self.peerConnectionFactory && [self fogataAskKeeper];
#endif
    [_fogataLanes senders:call.method
                      job:^{
                        RTCPeerConnection* made =
                            [factory peerConnectionWithConfiguration:rtcConfiguration
                                                         constraints:rtcConstraints
                                                            delegate:self];
                        RTCPeerConnection* keeper = nil;
#if TARGET_OS_OSX
                        if (keep) keeper = [self fogataMakeKeeper];
#endif
                        dispatch_async(dispatch_get_main_queue(), ^{
#if TARGET_OS_OSX
                          if (keep) [self fogataKeep:keeper];
#endif
                          [self fogataMade:made
                               screenSound:screenSound
                                    result:result];
                        });
                      }];
#if TARGET_OS_OSX
  } else if ([@"fogataNoiseSuppression" isEqualToString:call.method]) {
    // Fogata: the microphone's noise suppression on or off (`on`), with the table of
    // functions it runs (`api`, needed the first time); NO if it cannot run.
    NSDictionary* argsMap = call.arguments;
    const BOOL on = [argsMap[@"on"] boolValue];
    const int64_t api = [argsMap[@"api"] longLongValue];
    result(@([FogataDenoise suppress:on api:api]));
  } else if ([@"fogataAudioOutput" isEqualToString:call.method]) {
    // Fogata: the devices chosen, those the call's engine uses and whether it records,
    // facts only (FogataPlayout's state:); read-only.
    [FogataPlayout state:^(NSDictionary* state) {
      dispatch_async(dispatch_get_main_queue(), ^{
        result(state);
      });
    }];
  } else if ([@"fogataNewCall" isEqualToString:call.method]) {
    // Fogata: a call starts (FogataPlayout's newCall); a silence it asked before is
    // applied now (FogataMicSilence.h).
    [FogataMicSilence newCall:[((NSDictionary*)call.arguments)[@"call"] longValue]];
    [FogataPlayout newCall:[((NSDictionary*)call.arguments)[@"call"] integerValue]];
    result(nil);
  } else if ([@"fogataCallEnded" isEqualToString:call.method]) {
    // Fogata: the call is over (FogataPlayout's callEnded), if it is the current one.
    [FogataMicSilence callEnded:[((NSDictionary*)call.arguments)[@"call"] longValue]];
    [FogataPlayout callEnded:[((NSDictionary*)call.arguments)[@"call"] integerValue]];
    result(nil);
  } else if ([@"fogataMicSilence" isEqualToString:call.method]) {
    // Fogata: a mute's silence, where the application cannot reach FogataMicSilenceSet
    // (FogataMicSilence.h) directly; it then waits its turn on the main thread.
    NSDictionary* args = call.arguments;
    FogataMicSilenceSet([args[@"silent"] boolValue], [args[@"call"] longLongValue]);
    result(nil);
  } else if ([@"fogataMicSilenceHold" isEqualToString:call.method]) {
    // Fogata: FogataMicSilenceHold the same way.
    NSDictionary* args = call.arguments;
    FogataMicSilenceHold([args[@"held"] boolValue], [args[@"call"] longLongValue]);
    result(nil);
  } else if ([@"fogataTestRefuse" isEqualToString:call.method]) {
    // Fogata: for app/integration_test/call_test.dart only (FOGATA_TEST_REFUSE): see
    // FogataPlayout's testRefuse:. Nothing in the application calls it.
    NSDictionary* argsMap = call.arguments;
    [FogataPlayout testRefuse:[argsMap[@"mode"] intValue]];
    result(nil);
  } else if ([@"fogataSharedScreenEncode" isEqualToString:call.method]) {
    // Fogata: whether the connections that send a shared screen share one encoder of
    // it: the trial is on and the framework has Fogata's Apple patch 7.
    result(@(FogataSharedScreenEncodeTrialOn() &&
             [RTCVideoSource instancesRespondToSelector:@selector(enableFogataSharedEncode)]));
  } else if ([@"fogataScreenRefresh" isEqualToString:call.method]) {
    // Fogata: gives the encoders of a screen shared through ScreenCaptureKit its last
    // frame again (one that stays still gives no new one); NO for any other track.
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    result(@([trackId isKindOfClass:[NSString class]] && [self refreshScreenTrack:trackId]));
  } else if ([@"fogataScreenSound" isEqualToString:call.method]) {
    // Fogata: starts or stops taking the other applications' sound for a shared screen,
    // or only the shared window's application's; answers whether it is being taken.
    NSDictionary* argsMap = call.arguments;
    const BOOL on = [argsMap[@"on"] boolValue];
    // A shared window's number: only its application's sound.
    NSString* window =
        [argsMap[@"window"] isKindOfClass:[NSString class]] ? argsMap[@"window"] : nil;
    if (@available(macOS 13.0, *)) {
      if (on) {
        [[FogataScreenSound shared] startForWindow:window
                                        completion:^(BOOL started) {
                                          result(@(started));
                                        }];
      } else {
        [[FogataScreenSound shared] stop];
        result(@NO);
      }
    } else {
      result(@NO);
    }
#endif
  } else if ([@"getUserMedia" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* constraints = argsMap[@"constraints"];
    [self getUserMedia:constraints result:result];
  } else if ([@"getDisplayMedia" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* constraints = argsMap[@"constraints"];
    [self getDisplayMedia:constraints result:result];
  } else if ([@"requestCapturePermission" isEqualToString:call.method]) {
#if TARGET_OS_OSX || TARGET_OS_MACCATALYST
    if (@available(macOS 10.15, macCatalyst 13.1, *)) {
      dispatch_async(dispatch_get_main_queue(), ^{
        if (CGPreflightScreenCaptureAccess()) {
          result(@(YES));
          return;
        }
        BOOL granted = CGRequestScreenCaptureAccess();
        result(@(granted));
      });
    } else {
      result(@(YES));
    }
#else
    result([FlutterError errorWithCode:@"ERROR"
                               message:@"Not supported on iOS"
                               details:nil]);
#endif
  } else if ([@"createLocalMediaStream" isEqualToString:call.method]) {
    [self createLocalMediaStream:result];
  } else if ([@"getSources" isEqualToString:call.method]) {
    [self getSources:result];
  } else if ([@"selectAudioInput" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* deviceId = argsMap[@"deviceId"];
    // Fogata: on the queue that opens the microphone (FogataAudioLanes.h): the module's
    // device list and its choice wait for WebRTC's worker thread.
    // A choice asked in one call and reached once it is no longer the current one (an
    // open stalled before it, the call over or another begun) is that call's no more: not
    // carried out, answered as done.
    const long calls = [FogataMicSilence currentCall];
    [_fogataLanes open:@"selectAudioInput"
                   job:^{
                     if ([FogataMicSilence currentCall] != calls) {
                       dispatch_async(dispatch_get_main_queue(), ^{
                         result(nil);
                       });
                       return;
                     }
                     [self selectAudioInput:deviceId
                                     result:^(id answer) {
                                       dispatch_async(dispatch_get_main_queue(), ^{
                                         result(answer);
                                       });
                                     }];
                   }];
  } else if ([@"selectAudioOutput" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* deviceId = argsMap[@"deviceId"];
    [self selectAudioOutput:deviceId result:result];
  } else if ([@"mediaStreamGetTracks" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* streamId = argsMap[@"streamId"];
    [self mediaStreamGetTracks:streamId result:result];
  } else if ([@"createOffer" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* constraints = argsMap[@"constraints"];
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      // Fogata: on the senders' queue (fogataOnSenders:).
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          [self peerConnectionCreateOffer:constraints
                                           peerConnection:connection
                                                   result:answer];
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"createAnswer" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* constraints = argsMap[@"constraints"];
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      // Fogata: on the senders' queue (fogataOnSenders:).
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          [self peerConnectionCreateAnswer:constraints
                                            peerConnection:connection
                                                    result:answer];
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"addStream" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;

    NSString* streamId = ((NSString*)argsMap[@"streamId"]);
    RTCMediaStream* stream = self.localStreams[streamId];

    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];

    if (peerConnection && stream) {
      [peerConnection addStream:stream];
      result(@"");
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString
                            stringWithFormat:@"Error: peerConnection or mediaStream not found!"]
                details:nil]);
    }
  } else if ([@"removeStream" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;

    NSString* streamId = ((NSString*)argsMap[@"streamId"]);
    RTCMediaStream* stream = self.localStreams[streamId];

    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];

    if (peerConnection && stream) {
      [peerConnection removeStream:stream];
      result(nil);
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString
                            stringWithFormat:@"Error: peerConnection or mediaStream not found!"]
                details:nil]);
    }
  } else if ([@"captureFrame" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* path = argsMap[@"path"];
    NSString* trackId = argsMap[@"trackId"];
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];

    RTCMediaStreamTrack* track = [self trackForId:trackId peerConnectionId:peerConnectionId];
    if (track != nil && [track isKindOfClass:[RTCVideoTrack class]]) {
      RTCVideoTrack* videoTrack = (RTCVideoTrack*)track;
      [self mediaStreamTrackCaptureFrame:videoTrack toPath:path result:result];
    } else {
      if (track == nil) {
        result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
      } else {
        result([FlutterError errorWithCode:[@"Track is class of "
                                               stringByAppendingString:[[track class] description]]
                                   message:nil
                                   details:nil]);
      }
    }
  } else if ([@"setLocalDescription" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    NSDictionary* descriptionMap = argsMap[@"description"];
    NSString* sdp = descriptionMap[@"sdp"];
    RTCSdpType sdpType = [RTCSessionDescription typeForString:descriptionMap[@"type"]];
    RTCSessionDescription* description = [[RTCSessionDescription alloc] initWithType:sdpType
                                                                                 sdp:sdp];
    if (peerConnection) {
      // Fogata: on the senders' queue (fogataOnSenders:).
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          [self peerConnectionSetLocalDescription:description
                                                   peerConnection:connection
                                                           result:answer];
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"setRemoteDescription" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    NSDictionary* descriptionMap = argsMap[@"description"];
    NSString* sdp = descriptionMap[@"sdp"];
    RTCSdpType sdpType = [RTCSessionDescription typeForString:descriptionMap[@"type"]];
    RTCSessionDescription* description = [[RTCSessionDescription alloc] initWithType:sdpType
                                                                                 sdp:sdp];

    if (peerConnection) {
      // Fogata: on the senders' queue (fogataOnSenders:).
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          [self peerConnectionSetRemoteDescription:description
                                                    peerConnection:connection
                                                            result:answer];
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"sendDtmf" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* tone = argsMap[@"tone"];
    int duration = ((NSNumber*)argsMap[@"duration"]).intValue;
    int interToneGap = ((NSNumber*)argsMap[@"gap"]).intValue;

    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      RTCRtpSender* audioSender = nil;
      for (RTCRtpSender* rtpSender in peerConnection.senders) {
        if ([[[rtpSender track] kind] isEqualToString:@"audio"]) {
          audioSender = rtpSender;
        }
      }
      if (audioSender) {
        NSOperationQueue* queue = [[NSOperationQueue alloc] init];
        [queue addOperationWithBlock:^{
          double durationMs = duration / 1000.0;
          double interToneGapMs = interToneGap / 1000.0;
          [audioSender.dtmfSender insertDtmf:(NSString*)tone
                                    duration:(NSTimeInterval)durationMs
                                interToneGap:(NSTimeInterval)interToneGapMs];
          NSLog(@"DTMF Tone played ");
        }];
      }

      result(@{@"result" : @"success"});
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"addCandidate" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSDictionary* candMap = argsMap[@"candidate"];
    // Fogata: these come from another participant; a null reaches here as NSNull, which is
    // no string, and RTCIceCandidate would raise on it. No candidate is the end of them, as
    // the C++ plugin takes it.
    id sdpValue = candMap[@"candidate"];
    if (![sdpValue isKindOfClass:[NSString class]] || [sdpValue length] == 0) {
      result(nil);
      return;
    }
    NSString* sdp = sdpValue;
    id sdpMLineIndexValue = candMap[@"sdpMLineIndex"];
    int sdpMLineIndex = 0;
    if ([sdpMLineIndexValue isKindOfClass:[NSNumber class]]) {
      sdpMLineIndex = ((NSNumber*)sdpMLineIndexValue).intValue;
    }
    id sdpMidValue = candMap[@"sdpMid"];
    NSString* sdpMid = [sdpMidValue isKindOfClass:[NSString class]] ? sdpMidValue : @"";

    RTCIceCandidate* candidate = [[RTCIceCandidate alloc] initWithSdp:sdp
                                                        sdpMLineIndex:sdpMLineIndex
                                                               sdpMid:sdpMid];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];

    if (peerConnection) {
      // Fogata: on the senders' queue (fogataOnSenders:).
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          [self peerConnectionAddICECandidate:candidate
                                               peerConnection:connection
                                                       result:answer];
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"getStats" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    id trackId = argsMap[@"trackId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      // Fogata: asked off the main thread (FogataAudioLanes.h): the connection's senders,
      // receivers and statistics each wait for WebRTC's signalling thread, which a close
      // can hold, and the application reads statistics every 600 ms. Answered on the main
      // thread once read. A reading asked again while one of the same connection and track
      // waits is answered with it, so a stall piles up no readings.
      const BOOL forTrack = trackId != nil && trackId != [NSNull null];
      NSString* key = [NSString
          stringWithFormat:@"%@|%@", peerConnectionId, forTrack ? trackId : @""];
      if (_fogataStatsAsked == nil) _fogataStatsAsked = [NSMutableDictionary new];
      NSMutableArray<FlutterResult>* waiting = _fogataStatsAsked[key];
      if (waiting != nil) {
        // At most a few wait (a reading that never ends must not gather answers without
        // end): the others are told at once that it is still being read.
        if (waiting.count >= 4) {
          result([FlutterError errorWithCode:@"getStatsFailed"
                                     message:@"Error: the statistics are still being read"
                                     details:nil]);
          return;
        }
        [waiting addObject:result];
        return;
      }
      _fogataStatsAsked[key] = [NSMutableArray arrayWithObject:result];
      FlutterResult answer = ^(id value) {
        dispatch_async(dispatch_get_main_queue(), ^{
          NSArray<FlutterResult>* answers = self->_fogataStatsAsked[key];
          [self->_fogataStatsAsked removeObjectForKey:key];
          for (FlutterResult each in answers) each(value);
        });
      };
      [_fogataLanes stats:@"getStats"
                      job:^{
                        if (forTrack) {
                          [self peerConnectionGetStatsForTrackId:trackId
                                                  peerConnection:peerConnection
                                                          result:answer];
                        } else {
                          [self peerConnectionGetStats:peerConnection result:answer];
                        }
                      }];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"createDataChannel" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* label = argsMap[@"label"];
    NSDictionary* dataChannelDict = (NSDictionary*)argsMap[@"dataChannelDict"];
    [self createDataChannel:peerConnectionId
                      label:label
                     config:[self RTCDataChannelConfiguration:dataChannelDict]
                  messenger:_messenger
                     result:result];
  } else if ([@"dataChannelSend" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* dataChannelId = argsMap[@"dataChannelId"];
    NSString* type = argsMap[@"type"];
    id data = argsMap[@"data"];

    [self dataChannelSend:peerConnectionId dataChannelId:dataChannelId data:data type:type];
    result(nil);
  }  else if ([@"dataChannelGetBufferedAmount" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* dataChannelId = argsMap[@"dataChannelId"];

    [self dataChannelGetBufferedAmount:peerConnectionId dataChannelId:dataChannelId result:result];
  }
  else if ([@"dataChannelClose" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* dataChannelId = argsMap[@"dataChannelId"];
    [self dataChannelClose:peerConnectionId dataChannelId:dataChannelId];
    result(nil);
  } else if ([@"streamDispose" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* streamId = argsMap[@"streamId"];
    // Fogata: a stream a connection received goes with that connection; its id never
    // stands for this device's own stream of the same id.
    if ([self ownedByConnection:argsMap[@"ownerTag"]]) {
      result(nil);
      return;
    }
    // Fogata: a stream opened for the microphone alone is let go of on the release
    // queue (FogataAudioLanes.h).
    if (self.fogataMicStreams[streamId] != nil && self.localStreams[streamId] != nil) {
      [self fogataDisposeMicStream:streamId result:result];
      return;
    }
    RTCMediaStream* stream = self.localStreams[streamId];
    BOOL shouldCallResult = YES;
    if (stream) {
      for (RTCVideoTrack* track in stream.videoTracks) {
        // Fogata: a stream made to show a received track holds that track, whose id can
        // be one of this device's own: that one (its camera, its shared screen) is not
        // let go of with it.
        if (![self noOtherLocalTrack:track]) continue;
        [_localTracks removeObjectForKey:track.trackId];
        RTCVideoTrack* videoTrack = (RTCVideoTrack*)track;
        FlutterRTCVideoRenderer *renderer = [self findRendererByTrackId:videoTrack.trackId];
        if(renderer != nil) {
          renderer.videoTrack = nil;
        }
        CapturerStopHandler stopHandler = self.videoCapturerStopHandlers[videoTrack.trackId];
        if (stopHandler) {
          shouldCallResult = NO;
          stopHandler(^{
            NSLog(@"video capturer stopped, trackID = %@", videoTrack.trackId);
            result(nil);
          });
          [self.videoCapturerStopHandlers removeObjectForKey:videoTrack.trackId];
        }
      }
      for (RTCAudioTrack* track in stream.audioTracks) {
        if (![self noOtherLocalTrack:track]) continue;
        [_localTracks removeObjectForKey:track.trackId];
      }
      [self.localStreams removeObjectForKey:streamId];
      [self deactiveRtcAudioSession];
    }
    if (shouldCallResult) {
      // do not call if will be called in stopCapturer above.
      result(nil);
    }
  } else if ([@"mediaStreamTrackSetEnable" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    NSNumber* enabled = argsMap[@"enabled"];
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];

    RTCMediaStreamTrack* track = [self trackForId:trackId peerConnectionId:peerConnectionId];
    if (track != nil) {
      track.isEnabled = enabled.boolValue;
    }
    result(nil);
  } else if ([@"mediaStreamAddTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* streamId = argsMap[@"streamId"];
    NSString* trackId = argsMap[@"trackId"];

    RTCMediaStream* stream = self.localStreams[streamId];
    if (stream) {
      // Fogata: by its owner, so a local track never stands for a received one (a stream
      // made to show a participant's picture holds the track they send).
      RTCMediaStreamTrack* track = [self trackForId:trackId
                                   peerConnectionId:argsMap[@"peerConnectionId"]];
      if (track != nil) {
        if ([track isKindOfClass:[RTCAudioTrack class]]) {
          RTCAudioTrack* audioTrack = (RTCAudioTrack*)track;
          [stream addAudioTrack:audioTrack];
          [self fogataNoteAudioTrack:audioTrack.trackId inStream:streamId];
        } else if ([track isKindOfClass:[RTCVideoTrack class]]) {
          RTCVideoTrack* videoTrack = (RTCVideoTrack*)track;
          [stream addVideoTrack:videoTrack];
        }
      } else {
        // Fogata: answered once (the package then answered nil as well).
        result([FlutterError errorWithCode:@"mediaStreamAddTrack: Track is nil"
                                   message:nil
                                   details:nil]);
        return;
      }
    } else {
      result([FlutterError errorWithCode:@"mediaStreamAddTrack: Stream is nil"
                                 message:nil
                                 details:nil]);
      return;
    }
    result(nil);
  } else if ([@"mediaStreamRemoveTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* streamId = argsMap[@"streamId"];
    NSString* trackId = argsMap[@"trackId"];
    RTCMediaStream* stream = self.localStreams[streamId];
    if (stream) {
      // Fogata: by its owner, as for mediaStreamAddTrack (only local tracks were found,
      // so a received track added to a stream could never be removed from it).
      RTCMediaStreamTrack* track = [self trackForId:trackId
                                   peerConnectionId:argsMap[@"peerConnectionId"]];
      if (track != nil) {
        if ([track isKindOfClass:[RTCAudioTrack class]]) {
          [stream removeAudioTrack:(RTCAudioTrack*)track];
          [self.fogataAudioStreams[track.trackId] removeObject:streamId];
        } else if ([track isKindOfClass:[RTCVideoTrack class]]) {
          [stream removeVideoTrack:(RTCVideoTrack*)track];
        }
      } else {
        result([FlutterError errorWithCode:@"mediaStreamRemoveTrack: Track is nil"
                                   message:nil
                                   details:nil]);
        return;
      }
    } else {
      result([FlutterError errorWithCode:@"mediaStreamRemoveTrack: Stream is nil"
                                 message:nil
                                 details:nil]);
      return;
    }
    result(nil);
  } else if ([@"trackDispose" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    // Fogata: by its owner. A track a connection received goes with that connection, and
    // its id never stops this device's own track of the same id (a camera, a shared
    // screen); a sender's track, held with its connection's id, is this device's own and
    // is let go of as before.
    id owner = argsMap[@"peerConnectionId"];
    // Decided by where the id is found, not by comparing objects: a sender's track is a
    // new object on each call, never the one localTracks holds.
    if ([self ownedByConnection:owner] &&
        ([self receivedTrackForId:trackId peerConnectionId:owner] != nil ||
         [self sentTrackForId:trackId peerConnectionId:owner] == nil)) {
      result(nil);
      return;
    }
    // Fogata: an audio track of this device's own is let go of on the release queue
    // (FogataAudioLanes.h).
    if ([_localTracks[trackId] isKindOfClass:[LocalAudioTrack class]]) {
      [self fogataDisposeAudioTrack:trackId result:result];
      return;
    }
    BOOL audioTrack = NO;
    for (NSString* streamId in self.localStreams) {
      RTCMediaStream* stream = [self.localStreams objectForKey:streamId];
      for (RTCAudioTrack* track in stream.audioTracks) {
        if ([trackId isEqualToString:track.trackId]) {
          [stream removeAudioTrack:track];
          audioTrack = YES;
        }
      }
      for (RTCVideoTrack* track in stream.videoTracks) {
        if ([trackId isEqualToString:track.trackId]) {
          [stream removeVideoTrack:track];
          CapturerStopHandler stopHandler = self.videoCapturerStopHandlers[track.trackId];
          if (stopHandler) {
            stopHandler(^{
              NSLog(@"video capturer stopped, trackID = %@", track.trackId);
            });
            [self.videoCapturerStopHandlers removeObjectForKey:track.trackId];
          }
        }
      }
    }
    [_localTracks removeObjectForKey:trackId];
    if (audioTrack) {
      [self ensureAudioSession];
    }
    FlutterRTCVideoRenderer *renderer = [self findRendererByTrackId:trackId];
    if(renderer != nil) {
      renderer.videoTrack = nil;
    }
    result(nil);
  } else if ([@"restartIce" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (!peerConnection) {
      result([FlutterError errorWithCode:@"restartIce: peerConnection is nil"
                                 message:nil
                                 details:nil]);
    } else {
      [peerConnection restartIce];
      result(nil);
    }
  } else if ([@"peerConnectionClose" isEqualToString:call.method] ||
             [@"peerConnectionDispose" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    BOOL isDispose = [@"peerConnectionDispose" isEqualToString:call.method];
    // Fogata: closed on the release queue (FogataAudioLanes.h).
    [self fogataClose:peerConnectionId dispose:isDispose result:result];
  } else if ([@"createVideoRenderer" isEqualToString:call.method]) {
    FlutterRTCVideoRenderer* render = [self createWithTextureRegistry:_textures
                                                            messenger:_messenger];
    self.renders[@(render.textureId)] = render;
    result(@{@"textureId" : @(render.textureId)});
  } else if ([@"videoRendererDispose" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSNumber* textureId = argsMap[@"textureId"];
    FlutterRTCVideoRenderer* render = self.renders[textureId];
    if(render != nil) {
      render.videoTrack = nil;
      [render dispose];
      [self.renders removeObjectForKey:textureId];
    }
    result(nil);
  } else if ([@"videoRendererSetSrcObject" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSNumber* textureId = argsMap[@"textureId"];
    FlutterRTCVideoRenderer* render = self.renders[textureId];
    NSString* streamId = argsMap[@"streamId"];
    NSString* ownerTag = argsMap[@"ownerTag"];
    NSString* trackId = argsMap[@"trackId"];
    if (!render) {
      result([FlutterError errorWithCode:@"videoRendererSetSrcObject: render is nil"
                                 message:nil
                                 details:nil]);
      return;
    }
    RTCMediaStream* stream = nil;
    RTCVideoTrack* videoTrack = nil;
    if ([ownerTag isEqualToString:@"local"]) {
      stream = _localStreams[streamId];
    }
    if (!stream) {
      stream = [self streamForId:streamId peerConnectionId:ownerTag];
    }
    if (stream) {
      NSArray* videoTracks = stream ? stream.videoTracks : nil;
      videoTrack = videoTracks && videoTracks.count ? videoTracks[0] : nil;
      for (RTCVideoTrack* track in videoTracks) {
        if ([track.trackId isEqualToString:trackId]) {
          videoTrack = track;
        }
      }
      if (!videoTrack) {
        NSLog(@"Not found video track for RTCMediaStream: %@", streamId);
      }
    }
    [self rendererSetSrcObject:render stream:videoTrack];
    result(nil);
  }
#if TARGET_OS_IPHONE || TARGET_OS_OSX
  else if ([@"videoPlatformViewRendererSetSrcObject" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSNumber* viewId = argsMap[@"viewId"];
      FlutterRTCVideoPlatformViewController* render = _platformViewFactory.renders[viewId];
      NSString* streamId = argsMap[@"streamId"];
      NSString* ownerTag = argsMap[@"ownerTag"];
      NSString* trackId = argsMap[@"trackId"];
      if (!render) {
        result([FlutterError errorWithCode:@"videoRendererSetSrcObject: render is nil"
                                   message:nil
                                   details:nil]);
        return;
      }
      RTCMediaStream* stream = nil;
      RTCVideoTrack* videoTrack = nil;
      if ([ownerTag isEqualToString:@"local"]) {
        stream = _localStreams[streamId];
      }
      if (!stream) {
        stream = [self streamForId:streamId peerConnectionId:ownerTag];
      }
      if (stream) {
        NSArray* videoTracks = stream ? stream.videoTracks : nil;
        videoTrack = videoTracks && videoTracks.count ? videoTracks[0] : nil;
        for (RTCVideoTrack* track in videoTracks) {
          if ([track.trackId isEqualToString:trackId]) {
            videoTrack = track;
          }
        }
        if (!videoTrack) {
          NSLog(@"Not found video track for RTCMediaStream: %@", streamId);
        }
      }
      render.videoTrack = videoTrack;
      result(nil);
  } else if ([@"videoPlatformViewRendererDispose" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSNumber* viewId = argsMap[@"viewId"];
      FlutterRTCVideoPlatformViewController* render = _platformViewFactory.renders[viewId];
      if(render != nil) {
        [render dispose];
        [_platformViewFactory.renders removeObjectForKey:viewId];
      }
      result(nil);
    }
#endif
     else if ([@"mediaStreamTrackHasTorch" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    id<LocalTrack> track = self.localTracks[trackId];
    if (track != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
      RTCVideoTrack* videoTrack = ((LocalVideoTrack*)track).videoTrack;
      [self mediaStreamTrackHasTorch:videoTrack result:result];
    } else {
      if (track == nil) {
        result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
      } else {
        result([FlutterError errorWithCode:[@"Track is class of "
                                               stringByAppendingString:[[track class] description]]
                                   message:nil
                                   details:nil]);
      }
    }
  } else if ([@"mediaStreamTrackSetTorch" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    BOOL torch = [argsMap[@"torch"] boolValue];
    id<LocalTrack> track = self.localTracks[trackId];
    if (track != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
      RTCVideoTrack* videoTrack = ((LocalVideoTrack*)track).videoTrack;
      [self mediaStreamTrackSetTorch:videoTrack torch:torch result:result];
    } else {
      if (track == nil) {
        result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
      } else {
        result([FlutterError errorWithCode:[@"Track is class of "
                                               stringByAppendingString:[[track class] description]]
                                   message:nil
                                   details:nil]);
      }
    }
  } else if ([@"mediaStreamTrackSetZoom" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    double zoomLevel = [argsMap[@"zoomLevel"] doubleValue];
    id<LocalTrack> track = self.localTracks[trackId];
    if (track != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
      RTCVideoTrack* videoTrack = ((LocalVideoTrack*)track).videoTrack;
      [self mediaStreamTrackSetZoom:videoTrack zoomLevel:zoomLevel result:result];
    } else {
      if (track == nil) {
        result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
      } else {
        result([FlutterError errorWithCode:[@"Track is class of "
                                               stringByAppendingString:[[track class] description]]
                                   message:nil
                                   details:nil]);
      }
    }
  } else if ([@"mediaStreamTrackSetFocusMode" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSString* trackId = argsMap[@"trackId"];
      NSString* focusMode = argsMap[@"focusMode"];
      id<LocalTrack> track = self.localTracks[trackId];
      if (track != nil && focusMode != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
        RTCVideoTrack* videoTrack = (RTCVideoTrack*)track.track;
        [self mediaStreamTrackSetFocusMode:videoTrack focusMode:focusMode result:result];
      } else {
        if (track == nil) {
          result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
        } else {
          result([FlutterError errorWithCode:[@"Track is class of "
                                                 stringByAppendingString:[[track class] description]]
                                     message:nil
                                     details:nil]);
        }
      }
  } else if ([@"mediaStreamTrackSetFocusPoint" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSString* trackId = argsMap[@"trackId"];
      NSDictionary* focusPoint = argsMap[@"focusPoint"];
      id<LocalTrack> track = self.localTracks[trackId];
      if (track != nil && focusPoint != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
        RTCVideoTrack* videoTrack = (RTCVideoTrack*)track.track;
        [self mediaStreamTrackSetFocusPoint:videoTrack focusPoint:focusPoint result:result];
      } else {
        if (track == nil) {
          result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
        } else {
          result([FlutterError errorWithCode:[@"Track is class of "
                                                 stringByAppendingString:[[track class] description]]
                                     message:nil
                                     details:nil]);
        }
      }
  } else if ([@"mediaStreamTrackSetExposureMode" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSString* trackId = argsMap[@"trackId"];
      NSString* exposureMode = argsMap[@"exposureMode"];
      id<LocalTrack> track = self.localTracks[trackId];
      if (track != nil && exposureMode != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
        RTCVideoTrack* videoTrack = (RTCVideoTrack*)track.track;
        [self mediaStreamTrackSetExposureMode:videoTrack exposureMode:exposureMode result:result];
      } else {
        if (track == nil) {
          result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
        } else {
          result([FlutterError errorWithCode:[@"Track is class of "
                                                 stringByAppendingString:[[track class] description]]
                                     message:nil
                                     details:nil]);
        }
      }
  } else if ([@"mediaStreamTrackSetExposurePoint" isEqualToString:call.method]) {
      NSDictionary* argsMap = call.arguments;
      NSString* trackId = argsMap[@"trackId"];
      NSDictionary* exposurePoint = argsMap[@"exposurePoint"];
      id<LocalTrack> track = self.localTracks[trackId];
      if (track != nil && exposurePoint != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
        RTCVideoTrack* videoTrack = (RTCVideoTrack*)track.track;
        [self mediaStreamTrackSetExposurePoint:videoTrack exposurePoint:exposurePoint result:result];
      } else {
        if (track == nil) {
          result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
        } else {
          result([FlutterError errorWithCode:[@"Track is class of "
                                                 stringByAppendingString:[[track class] description]]
                                     message:nil
                                     details:nil]);
        }
      }
  } else if ([@"mediaStreamTrackSwitchCamera" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    id<LocalTrack> track = self.localTracks[trackId];
    if (track != nil && [track isKindOfClass:[LocalVideoTrack class]]) {
      RTCVideoTrack* videoTrack = (RTCVideoTrack*)track.track;
      [self mediaStreamTrackSwitchCamera:videoTrack result:result];
    } else {
      if (track == nil) {
        result([FlutterError errorWithCode:@"Track is nil" message:nil details:nil]);
      } else {
        result([FlutterError errorWithCode:[@"Track is class of "
                                               stringByAppendingString:[[track class] description]]
                                   message:nil
                                   details:nil]);
      }
    }
  } else if ([@"setVolume" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    NSNumber* volume = argsMap[@"volume"];
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];

    RTCMediaStreamTrack* track = [self trackForId:trackId peerConnectionId:peerConnectionId];
    if (track != nil && [track isKindOfClass:[RTCAudioTrack class]]) {
      RTCAudioTrack* audioTrack = (RTCAudioTrack*)track;
      RTCAudioSource* audioSource = audioTrack.source;
      audioSource.volume = [volume doubleValue];
    }
    result(nil);
  } else if ([@"setMicrophoneMute" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* trackId = argsMap[@"trackId"];
    NSNumber* mute = argsMap[@"mute"];
    id<LocalTrack> track = self.localTracks[trackId];
    if (track != nil && [track isKindOfClass:[LocalAudioTrack class]]) {
      RTCAudioTrack* audioTrack = ((LocalAudioTrack*)track).audioTrack;
      audioTrack.isEnabled = !mute.boolValue;
    }
    result(nil);
  }
#if TARGET_OS_IPHONE
  else if ([@"enableSpeakerphone" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSNumber* enable = argsMap[@"enable"];
    _speakerOn = enable.boolValue;
    _speakerOnButPreferBluetooth = NO;
    if (self.audioSessionManagementEnabled) {
      [AudioUtils setSpeakerphoneOn:_speakerOn];
      postEvent(self.eventSink, @{@"event" : @"onDeviceChange"});
    }
    result(nil);
  }
  else if ([@"ensureAudioSession" isEqualToString:call.method]) {
    [self ensureAudioSession];
    result(nil);
  }
  else if ([@"enableSpeakerphoneButPreferBluetooth" isEqualToString:call.method]) {
    _speakerOn = YES;
    _speakerOnButPreferBluetooth = YES;
    if (self.audioSessionManagementEnabled) {
      [AudioUtils setSpeakerphoneOnButPreferBluetooth];
    }
    result(nil);
  }
  else if([@"setAppleAudioConfiguration" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSDictionary* configuration = argsMap[@"configuration"];
    if (self.audioSessionManagementEnabled) {
      [AudioUtils setAppleAudioConfiguration:configuration];
    }
    result(nil);
  }
#endif
  else if ([@"getLocalDescription" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      // Fogata: read on the senders' queue (fogataOnSenders:): it waits for WebRTC's
      // signalling thread, and a renegotiation reads it after each offer or answer.
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          RTCSessionDescription* sdp = connection.localDescription;
                          if (nil == sdp) {
                            answer(nil);
                          } else {
                            NSString* type = [RTCSessionDescription stringForType:sdp.type];
                            answer(@{@"sdp" : sdp.sdp, @"type" : type});
                          }
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"getRemoteDescription" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      // Fogata: read on the senders' queue (fogataOnSenders:): it waits for WebRTC's
      // signalling thread, and a renegotiation reads it after each offer or answer.
      [self fogataOnSenders:call.method
               ofConnection:peerConnectionId
                        job:^(RTCPeerConnection* connection, FlutterResult answer) {
                          RTCSessionDescription* sdp = connection.remoteDescription;
                          if (nil == sdp) {
                            answer(nil);
                          } else {
                            NSString* type = [RTCSessionDescription stringForType:sdp.type];
                            answer(@{@"sdp" : sdp.sdp, @"type" : type});
                          }
                        }
                     result:result];
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"setConfiguration" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSDictionary* configuration = argsMap[@"configuration"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      [self peerConnectionSetConfiguration:[self RTCConfiguration:configuration]
                            peerConnection:peerConnection];
      result(nil);
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"addTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* trackId = argsMap[@"trackId"];
    NSArray* streamIds = argsMap[@"streamIds"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }

    RTCMediaStreamTrack* track = [self trackForId:trackId peerConnectionId:nil];
    if (track == nil) {
      result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                 message:[NSString stringWithFormat:@"Error: track not found!"]
                                 details:nil]);
      return;
    }
    RTCRtpSender* sender = [peerConnection addTrack:track streamIds:streamIds];
    if (sender == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection.addTrack failed!"]
                details:nil]);
      return;
    }

    result([self rtpSenderToMap:sender]);
  } else if ([@"removeTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* senderId = argsMap[@"senderId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    RTCRtpSender* sender = [self getRtpSenderById:peerConnection Id:senderId];
    if (sender == nil) {
      result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                 message:[NSString stringWithFormat:@"Error: sender not found!"]
                                 details:nil]);
      return;
    }
    result(@{@"result" : @([peerConnection removeTrack:sender])});
  } else if ([@"addTransceiver" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSDictionary* transceiverInit = argsMap[@"transceiverInit"];
    NSString* trackId = argsMap[@"trackId"];
    NSString* mediaType = argsMap[@"mediaType"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    if (trackId == nil && mediaType == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: Incomplete parameters!"]
                details:nil]);
      return;
    }
    // Fogata: added on the senders' queue (fogataOnSenders:): it waits for WebRTC's
    // signalling thread, which another connection's close can hold, and a call's first
    // offer (or a voice connected anew) adds its channels with it. The track is looked up
    // and the init read here, on the main thread.
    RTCMediaStreamTrack* track =
        trackId != nil ? [self trackForId:trackId peerConnectionId:nil] : nil;
    RTCRtpTransceiverInit* init =
        transceiverInit != nil ? [self mapToTransceiverInit:transceiverInit] : nil;
    const RTCRtpMediaType rtpMediaType =
        trackId == nil ? [self stringToRtpMediaType:mediaType] : RTCRtpMediaTypeAudio;
    NSString* method = call.method;
    [self fogataOnSenders:method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        RTCRtpTransceiver* transceiver = nil;
                        if (trackId != nil) {
                          transceiver = init != nil
                                            ? [connection addTransceiverWithTrack:track init:init]
                                            : [connection addTransceiverWithTrack:track];
                        } else {
                          transceiver =
                              init != nil
                                  ? [connection addTransceiverOfType:rtpMediaType init:init]
                                  : [connection addTransceiverOfType:rtpMediaType];
                        }
                        if (transceiver == nil) {
                          answer([FlutterError
                              errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                                    message:[NSString
                                                stringWithFormat:@"Error: can't addTransceiver!"]
                                    details:nil]);
                          return;
                        }
                        answer([self transceiverToMap:transceiver]);
                      }
                   result:result];
  } else if ([@"rtpTransceiverSetDirection" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* direction = argsMap[@"direction"];
    NSString* transceiverId = argsMap[@"transceiverId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    // Fogata: on the senders' queue (fogataOnSenders:): the transceiver found and its
    // direction set there, both calls that wait for WebRTC's signalling thread.
    NSString* method = call.method;
    [self fogataOnSenders:method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        RTCRtpTransceiver* transcevier = [self getRtpTransceiverById:connection
                                                                                  Id:transceiverId];
                        if (transcevier == nil) {
                          answer([FlutterError
                              errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                                    message:[NSString
                                                stringWithFormat:@"Error: transcevier not found!"]
                                    details:nil]);
                          return;
                        }
                        [transcevier setDirection:[self stringToTransceiverDirection:direction]
                                            error:nil];
                        answer(nil);
                      }
                   result:result];
  } else if ([@"rtpTransceiverGetCurrentDirection" isEqualToString:call.method] ||
             [@"rtpTransceiverGetDirection" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* transceiverId = argsMap[@"transceiverId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    // Fogata: read on the senders' queue (fogataOnSenders:): the transceiver found and its
    // direction read there, each waiting for WebRTC's signalling thread; a mute reads the
    // voice channel's current direction.
    NSString* method = call.method;
    [self fogataOnSenders:method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        RTCRtpTransceiver* transcevier = [self getRtpTransceiverById:connection
                                                                                  Id:transceiverId];
                        if (transcevier == nil) {
                          answer([FlutterError
                              errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                                    message:[NSString
                                                stringWithFormat:@"Error: transcevier not found!"]
                                    details:nil]);
                          return;
                        }
                        if ([@"rtpTransceiverGetDirection" isEqualToString:method]) {
                          answer(@{
                            @"result" : [self transceiverDirectionString:transcevier.direction]
                          });
                        } else {
                          RTCRtpTransceiverDirection directionOut = transcevier.direction;
                          if ([transcevier currentDirection:&directionOut]) {
                            answer(@{@"result" : [self transceiverDirectionString:directionOut]});
                          } else {
                            answer(nil);
                          }
                        }
                      }
                   result:result];
  } else if ([@"rtpTransceiverStop" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* transceiverId = argsMap[@"transceiverId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    RTCRtpTransceiver* transcevier = [self getRtpTransceiverById:peerConnection Id:transceiverId];
    if (transcevier == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: transcevier not found!"]
                details:nil]);
      return;
    }
    [transcevier stopInternal];
    result(nil);
  } else if ([@"rtpReceiverFlushJitterBuffer" isEqualToString:call.method]) {
    // Fogata: drops what the jitter buffer holds of an audio receiver's stream (voice held
    // up by the network), without a renegotiation (RTCRtpReceiver's flushJitterBuffer,
    // tools/webrtc/patches/apple/0013). On the senders' queue (fogataOnSenders:): the
    // receivers are read on WebRTC's signalling thread, the flush made on its worker thread.
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* receiverId = argsMap[@"rtpReceiverId"];
    if (self.peerConnections[peerConnectionId] == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    NSString* method = call.method;
    [self fogataOnSenders:method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        RTCRtpReceiver* receiver = [self getRtpReceiverById:connection
                                                                         Id:receiverId];
                        if (receiver == nil) {
                          answer([FlutterError
                              errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                                    message:[NSString
                                                stringWithFormat:@"Error: receiver not found!"]
                                    details:nil]);
                          return;
                        }
                        [receiver flushJitterBuffer];
                        answer(nil);
                      }
                   result:result];
  } else if ([@"rtpSenderSetParameters" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* senderId = argsMap[@"rtpSenderId"];
    NSDictionary* parameters = argsMap[@"parameters"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    // Fogata: on the senders' queue (fogataOnSenders:): the sender found, its parameters
    // read and set there, all calls that wait for WebRTC's signalling thread.
    NSString* method = call.method;
    [self fogataOnSenders:method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        RTCRtpSender* sender = [self getRtpSenderById:connection Id:senderId];
                        if (sender == nil) {
                          answer([FlutterError
                              errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                                    message:[NSString
                                                stringWithFormat:@"Error: sender not found!"]
                                    details:nil]);
                          return;
                        }
                        [sender setParameters:[self updateRtpParameters:sender.parameters
                                                                   with:parameters]];
                        answer(@{@"result" : @(YES)});
                      }
                   result:result];
  } else if ([@"rtpSenderReplaceTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* senderId = argsMap[@"rtpSenderId"];
    NSString* trackId = argsMap[@"trackId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    // Fogata: none, or a track of this device's own: changed off the main thread
    // (fogataSetTrack:).
    if ([trackId length] == 0 || _localTracks[trackId] != nil) {
      [self fogataSetTrack:[trackId length] > 0 ? [_localTracks[trackId] track] : nil
                  ofSender:senderId
              ofConnection:peerConnectionId
                    method:call.method
                    result:result];
      return;
    }
    RTCRtpSender* sender = [self getRtpSenderById:peerConnection Id:senderId];
    if (sender == nil) {
      result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                 message:[NSString stringWithFormat:@"Error: sender not found!"]
                                 details:nil]);
      return;
    }
    RTCMediaStreamTrack* track = nil;
    if ([trackId length] > 0) {
      track = [self trackForId:trackId peerConnectionId:nil];
      if (track == nil) {
        result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                   message:[NSString stringWithFormat:@"Error: track not found!"]
                                   details:nil]);
        return;
      }
    }
    [sender setTrack:track];
    result(nil);
  } else if ([@"rtpSenderSetTrack" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* senderId = argsMap[@"rtpSenderId"];
    NSString* trackId = argsMap[@"trackId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    // Fogata: none, or a track of this device's own: changed off the main thread
    // (fogataSetTrack:).
    if ([trackId length] == 0 || _localTracks[trackId] != nil) {
      [self fogataSetTrack:[trackId length] > 0 ? [_localTracks[trackId] track] : nil
                  ofSender:senderId
              ofConnection:peerConnectionId
                    method:call.method
                    result:result];
      return;
    }
    RTCRtpSender* sender = [self getRtpSenderById:peerConnection Id:senderId];
    if (sender == nil) {
      result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                 message:[NSString stringWithFormat:@"Error: sender not found!"]
                                 details:nil]);
      return;
    }
    RTCMediaStreamTrack* track = nil;
    if ([trackId length] > 0) {
      track = [self trackForId:trackId peerConnectionId:nil];
      if (track == nil) {
        result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                   message:[NSString stringWithFormat:@"Error: track not found!"]
                                   details:nil]);
        return;
      }
    }
    [sender setTrack:track];
    result(nil);
  } else if ([@"rtpSenderSetStreams" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    NSString* senderId = argsMap[@"rtpSenderId"];
    NSArray* streamIds = argsMap[@"streamIds"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }
    RTCRtpSender* sender = [self getRtpSenderById:peerConnection Id:senderId];
    if (sender == nil) {
      result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                                 message:[NSString stringWithFormat:@"Error: sender not found!"]
                                 details:nil]);
      return;
    }
    [sender setStreamIds:streamIds];
    result(nil);
  } else if ([@"getSenders" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }

    // Fogata: listed on the senders' queue (fogataOnSenders:): it waits for WebRTC's
    // signalling thread, and a mute lists the transceivers before each change.
    [self fogataOnSenders:call.method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        NSMutableArray* senders = [NSMutableArray array];
                        for (RTCRtpSender* sender in connection.senders) {
                          [senders addObject:[self rtpSenderToMap:sender]];
                        }
                        answer(@{@"senders" : senders});
                      }
                   result:result];
  } else if ([@"getReceivers" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }

    // Fogata: listed on the senders' queue (fogataOnSenders:): it waits for WebRTC's
    // signalling thread, and a mute lists the transceivers before each change.
    [self fogataOnSenders:call.method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        NSMutableArray* receivers = [NSMutableArray array];
                        for (RTCRtpReceiver* receiver in connection.receivers) {
                          [receivers addObject:[self receiverToMap:receiver]];
                        }
                        answer(@{@"receivers" : receivers});
                      }
                   result:result];
  } else if ([@"getTransceivers" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection == nil) {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
      return;
    }

    // Fogata: listed on the senders' queue (fogataOnSenders:): it waits for WebRTC's
    // signalling thread, and a mute lists the transceivers before each change.
    [self fogataOnSenders:call.method
             ofConnection:peerConnectionId
                      job:^(RTCPeerConnection* connection, FlutterResult answer) {
                        NSMutableArray* transceivers = [NSMutableArray array];
                        for (RTCRtpTransceiver* transceiver in connection.transceivers) {
                          [transceivers addObject:[self transceiverToMap:transceiver]];
                        }
                        answer(@{@"transceivers" : transceivers});
                      }
                   result:result];
  } else if ([@"fogataForgetSources" isEqualToString:call.method]) {
    // Fogata: the screens and windows listed for the picker, with their pictures.
    [self fogataForgetSources];
    result(nil);
  } else if ([@"getDesktopSources" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self getDesktopSources:argsMap result:result];
  } else if ([@"updateDesktopSources" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self updateDesktopSources:argsMap result:result];
  } else if ([@"getDesktopSourceThumbnail" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self getDesktopSourceThumbnail:argsMap result:result];
  } else if ([@"setCodecPreferences" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self transceiverSetCodecPreferences:argsMap result:result];
  } else if ([@"getRtpReceiverCapabilities" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self peerConnectionGetRtpReceiverCapabilities:argsMap result:result];
  } else if ([@"getRtpSenderCapabilities" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    [self peerConnectionGetRtpSenderCapabilities:argsMap result:result];
  } else if ([@"getSignalingState" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      result(@{@"state" : [self stringForSignalingState:peerConnection.signalingState]});
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"getIceGatheringState" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      result(@{@"state" : [self stringForICEGatheringState:peerConnection.iceGatheringState]});
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"getIceConnectionState" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      result(@{@"state" : [self stringForICEConnectionState:peerConnection.iceConnectionState]});
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"getConnectionState" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* peerConnectionId = argsMap[@"peerConnectionId"];
    RTCPeerConnection* peerConnection = self.peerConnections[peerConnectionId];
    if (peerConnection) {
      result(@{@"state" : [self stringForPeerConnectionState:peerConnection.connectionState]});
    } else {
      result([FlutterError
          errorWithCode:[NSString stringWithFormat:@"%@Failed", call.method]
                message:[NSString stringWithFormat:@"Error: peerConnection not found!"]
                details:nil]);
    }
  } else if ([@"setLogSeverity" isEqualToString:call.method]) {
    NSDictionary* argsMap = call.arguments;
    NSString* severityStr = argsMap[@"severity"];
    RTCLoggingSeverity severity = [self str2LogSeverity:severityStr];
    [self initLoggerCallback:severity];
    result(nil);
#if TARGET_OS_IOS
  } else if ([@"startRecordToFile" isEqualToString:call.method]){

            NSDictionary* argsMap = call.arguments;
            NSNumber* recorderId = argsMap[@"recorderId"];
            NSString* path = argsMap[@"path"];
            NSString* trackId = argsMap[@"videoTrackId"];
            NSString* peerConnectionId = argsMap[@"peerConnectionId"];
            NSString* audioTrackId = [self audioTrackIdForVideoTrackId:trackId];

            RTCMediaStreamTrack *track = [self trackForId:trackId peerConnectionId:peerConnectionId];
            RTCMediaStreamTrack *audioTrack = [self trackForId:audioTrackId peerConnectionId:peerConnectionId];
            if (track != nil && [track isKindOfClass:[RTCVideoTrack class]]) {
                NSURL* pathUrl = [NSURL fileURLWithPath:path];
                self.recorders[recorderId] = [[FlutterRTCMediaRecorder alloc]
                        initWithVideoTrack:(RTCVideoTrack *)track
                        audioTrack:(RTCAudioTrack *)audioTrack
                        outputFile:pathUrl
                ];
            }
            result(nil);
    } else if ([@"stopRecordToFile" isEqualToString:call.method]) {
                NSDictionary* argsMap = call.arguments;
                NSNumber* recorderId = argsMap[@"recorderId"];
                FlutterRTCMediaRecorder* recorder = self.recorders[recorderId];
                if (recorder != nil) {
                    [recorder stop:result];
                    [self.recorders removeObjectForKey:recorderId];
                } else {
                    result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@ failed",call.method]
                                              message:[NSString stringWithFormat:@"Error: recorder with id %@ not found!",recorderId]
                                                details:nil]);
                }
#endif
    } else if ([@"startLocalRecording" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      // Run on background queue
      dispatch_async(dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0), ^{
        NSInteger admResult = [adm initAndStartRecording];

        // Return to main queue
        dispatch_async(dispatch_get_main_queue(), ^{
          if (admResult == 0) {
            result(nil);
          } else {
            result([FlutterError
                errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                      message:[NSString stringWithFormat:@"Error: adm api failed with code: %ld",
                                                         (long)admResult]
                      details:nil]);
          }
        });
      });
    } else if ([@"stopLocalRecording" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      // Run on background queue
      dispatch_async(dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0), ^{
        NSInteger admResult = [adm stopRecording];

        // Return to main queue
        dispatch_async(dispatch_get_main_queue(), ^{
          if (admResult == 0) {
            result(nil);
          } else {
            result([FlutterError
                errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                      message:[NSString stringWithFormat:@"Error: adm api failed with code: %ld",
                                                         (long)admResult]
                      details:nil]);
          }
        });
      });
    } else if ([@"isVoiceProcessingEnabled" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      NSNumber* admResult = [NSNumber numberWithBool:adm.isPlatformVoiceProcessingAllowed];
      result(admResult);
    } else if ([@"isVoiceProcessingBypassed" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      NSNumber* admResult = [NSNumber numberWithBool:adm.isVoiceProcessingBypassed];
      result(admResult);
    } else if ([@"setIsVoiceProcessingBypassed" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      NSNumber* value = call.arguments[@"value"];
      adm.voiceProcessingBypassed = value.boolValue;
      result(nil);
    } else if ([@"getMicrophoneMuteMode" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      result([FlutterWebRTCPlugin stringForMuteMode:adm.muteMode]);
    } else if ([@"setMicrophoneMuteMode" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      NSString* modeString = call.arguments[@"mode"];
      RTCAudioEngineMuteMode mode = [FlutterWebRTCPlugin muteModeForString:modeString];
      if (mode == RTCAudioEngineMuteModeUnknown) {
        result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                                   message:[NSString stringWithFormat:@"Error: invalid mute mode: %@", modeString]
                                   details:nil]);
        return;
      }
      // With mode restartEngine a mute-state transition rebuilds the audio
      // engine, so keep this off the platform thread like the recording APIs.
      dispatch_async(dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0), ^{
        NSInteger admResult = [adm setMuteMode:mode];
        dispatch_async(dispatch_get_main_queue(), ^{
          if (admResult == 0) {
            result(nil);
          } else {
            result([FlutterError
                errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                      message:[NSString stringWithFormat:@"Error: adm api failed with code: %ld",
                                                         (long)admResult]
                      details:nil]);
          }
        });
      });
    } else if ([@"isMicrophoneMuted" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      result([NSNumber numberWithBool:adm.isMicrophoneMuted]);
    } else if ([@"setMicrophoneMuted" isEqualToString:call.method]) {
      RTCAudioDeviceModule* adm = _peerConnectionFactory.audioDeviceModule;
      NSNumber* muted = call.arguments[@"muted"];
      if (![muted isKindOfClass:[NSNumber class]]) {
        result([FlutterError errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                                   message:@"Error: muted is required"
                                   details:nil]);
        return;
      }
      // With mode restartEngine muting rebuilds the audio engine, so keep
      // this off the platform thread like the recording APIs.
      dispatch_async(dispatch_get_global_queue(DISPATCH_QUEUE_PRIORITY_HIGH, 0), ^{
        NSInteger admResult = [adm setMicrophoneMuted:muted.boolValue];
        dispatch_async(dispatch_get_main_queue(), ^{
          if (admResult == 0) {
            result(nil);
          } else {
            result([FlutterError
                errorWithCode:[NSString stringWithFormat:@"%@ failed", call.method]
                      message:[NSString stringWithFormat:@"Error: adm api failed with code: %ld",
                                                         (long)admResult]
                      details:nil]);
          }
        });
      });
    } else {
      result(FlutterMethodNotImplemented);
    }
}

// Fogata: a connection made on the senders' queue (createPeerConnection), listed on the
// main thread: its event channel, its id, and the answer.
- (void)fogataMade:(RTCPeerConnection*)peerConnection
       screenSound:(BOOL)screenSound
            result:(FlutterResult)result {
  if (_fogataDetached) {
    // Made while the engine let the plugin go: its messenger is gone, and nobody waits
    // for the answer. Closed on the release queue (a close waits for the signalling
    // thread), never listed.
    if (peerConnection != nil) {
      [_fogataLanes release:@"fogataDetached"
                        job:^{
                          [peerConnection close];
                        }];
    }
    return;
  }
  if (peerConnection == nil) {
    result([FlutterError errorWithCode:@"createPeerConnectionFailed"
                               message:@"Error: the connection could not be made"
                               details:nil]);
    return;
  }
#if TARGET_OS_OSX
  if (screenSound) {
    if (@available(macOS 13.0, *)) {
      // The screen sound's own factory, whose signalling thread no connection of the
      // call's factory holds.
      if ([[FogataScreenSound shared] sendOn:peerConnection] == nil) {
        [peerConnection close];
        result([FlutterError errorWithCode:@"createPeerConnectionFailed"
                                   message:@"Error: no screen sound"
                                   details:nil]);
        return;
      }
    }
  }
#endif

  peerConnection.remoteStreams = [NSMutableDictionary new];
  peerConnection.remoteTracks = [NSMutableDictionary new];
  peerConnection.dataChannels = [NSMutableDictionary new];

  NSString* peerConnectionId = [[NSUUID UUID] UUIDString];
  peerConnection.flutterId = peerConnectionId;

  /*Create Event Channel.*/
  peerConnection.eventChannel = [FlutterEventChannel
      eventChannelWithName:[NSString stringWithFormat:@"FlutterWebRTC/peerConnectionEvent%@",
                                                      peerConnectionId]
           binaryMessenger:_messenger];
  [peerConnection.eventChannel setStreamHandler:peerConnection];

  self.peerConnections[peerConnectionId] = peerConnection;
  result(@{@"peerConnectionId" : peerConnectionId});
}

#if TARGET_OS_OSX
// Fogata: keeps WebRTC's voice engine running from now until the plugin goes, with an
// idle connection of its own (no ICE servers and nothing added: it never gathers, sends or
// receives). The engine stops when the last connection is freed, and the audio module
// with it: its list of microphones and speakers then no longer follows a device plugged
// in or out, and the ones chosen are forgotten, until a connection starts it again.
// Recording and playing still stop with the last channel that sent or received sound.
// Made with the first connection (createPeerConnection), on the senders' queue.
// Main thread: whether the keeper is still to be made; asked once, and again after one that
// could not be made (fogataKeep:).
- (BOOL)fogataAskKeeper {
  if (_voiceEngineKeeper != nil || _fogataKeeperAsked || self.peerConnectionFactory == nil) {
    return NO;
  }
  _fogataKeeperAsked = YES;
  return YES;
}

// On the senders' queue: the keeper made (a blocking call on the signalling thread).
- (RTCPeerConnection*)fogataMakeKeeper {
  RTCMediaConstraints* none = [[RTCMediaConstraints alloc] initWithMandatoryConstraints:nil
                                                                 optionalConstraints:nil];
  return [self.peerConnectionFactory peerConnectionWithConfiguration:[[RTCConfiguration alloc] init]
                                                         constraints:none
                                                            delegate:nil];
}

// Main thread: the keeper kept until the plugin goes; none made is asked for again.
- (void)fogataKeep:(RTCPeerConnection*)keeper {
  _voiceEngineKeeper = keeper;
  if (keeper == nil) _fogataKeeperAsked = NO;
}
#endif


- (void)dealloc {
#if TARGET_OS_OSX
  [_fogataPlayout stop];
  _fogataPlayout = nil;
  [_voiceEngineKeeper close];
  _voiceEngineKeeper = nil;
#endif
  [_localTracks removeAllObjects];
  _localTracks = nil;
  [_localStreams removeAllObjects];
  _localStreams = nil;

  for (NSString* peerConnectionId in _peerConnections) {
    RTCPeerConnection* peerConnection = _peerConnections[peerConnectionId];
    peerConnection.delegate = nil;
    [peerConnection close];
  }
  [_peerConnections removeAllObjects];
  _peerConnectionFactory = nil;
}

- (BOOL)hasLocalAudioTrack {
  for (id key in _localTracks.allKeys) {
      id<LocalTrack> track = [_localTracks objectForKey:key];
      if (track != nil && [track isKindOfClass:[LocalAudioTrack class]]) {
      return YES;
    }
  }
  return NO;
}

- (void)ensureAudioSession {
#if TARGET_OS_IPHONE
  if (!self.audioSessionManagementEnabled) {
    return;
  }
  [AudioUtils ensureAudioSessionWithRecording:[self hasLocalAudioTrack]];
#endif
}

- (BOOL)hasOpenPeerConnection {
  // Closed connections stay registered until dispose but must not keep the
  // audio session alive. The flag avoids a blocking signalingState read per
  // connection on the platform thread.
  for (RTCPeerConnection* peerConnection in self.peerConnections.allValues) {
    if (!peerConnection.closedByPlugin) {
      return YES;
    }
  }
  return NO;
}

- (void)deactiveRtcAudioSession {
#if TARGET_OS_IPHONE
  if (!self.audioSessionManagementEnabled) {
    return;
  }
  if (![self hasLocalAudioTrack] && ![self hasOpenPeerConnection]) {
    [AudioUtils deactiveRtcAudioSession];
  }
#endif
}

- (void)mediaStreamGetTracks:(NSString*)streamId result:(FlutterResult)result {
  RTCMediaStream* stream = [self streamForId:streamId peerConnectionId:@""];
  if (stream) {
    NSMutableArray* audioTracks = [NSMutableArray array];
    NSMutableArray* videoTracks = [NSMutableArray array];

    for (RTCMediaStreamTrack* track in stream.audioTracks) {
      NSString* trackId = track.trackId;
        [self.localTracks setObject:[[LocalAudioTrack alloc] initWithTrack:(RTCAudioTrack *)track] forKey:trackId];
      [audioTracks addObject:@{
        @"enabled" : @(track.isEnabled),
        @"id" : trackId,
        @"kind" : track.kind,
        @"label" : trackId,
        @"readyState" : @"live",
        @"remote" : @(NO)
      }];
    }

    for (RTCMediaStreamTrack* track in stream.videoTracks) {
      NSString* trackId = track.trackId;
      [_localTracks setObject:[[LocalVideoTrack alloc] initWithTrack:(RTCVideoTrack *)track]
                       forKey:trackId];
      [videoTracks addObject:@{
        @"enabled" : @(track.isEnabled),
        @"id" : trackId,
        @"kind" : track.kind,
        @"label" : trackId,
        @"readyState" : @"live",
        @"remote" : @(NO)
      }];
    }

    result(@{@"audioTracks" : audioTracks, @"videoTracks" : videoTracks});
  } else {
    result(nil);
  }
}

- (RTCMediaStream*)streamForId:(NSString*)streamId peerConnectionId:(NSString*)peerConnectionId {
  RTCMediaStream* stream = nil;
  if (peerConnectionId.length > 0) {
    RTCPeerConnection* peerConnection = [_peerConnections objectForKey:peerConnectionId];
    stream = [peerConnection fogataRemoteStream:streamId];
  } else {
    for (RTCPeerConnection* peerConnection in _peerConnections.allValues) {
      stream = [peerConnection fogataRemoteStream:streamId];
      if (stream) {
        break;
      }
    }
  }
  // Fogata: a stream a connection received, never this device's own of the same id (see
  // trackForId:peerConnectionId:).
  if (!stream && ![self ownedByConnection:peerConnectionId]) {
    stream = _localStreams[streamId];
  }
  return stream;
}

- (RTCMediaStreamTrack* _Nullable)remoteTrackForId:(NSString* _Nonnull)trackId {
    RTCMediaStreamTrack *mediaStreamTrack = nil;
      for (NSString* currentId in _peerConnections.allKeys) {
        RTCPeerConnection* peerConnection = _peerConnections[currentId];
        mediaStreamTrack = [peerConnection fogataRemoteTrack:trackId];
        if (!mediaStreamTrack) {
          for (RTCRtpTransceiver* transceiver in peerConnection.transceivers) {
            if (transceiver.receiver.track != nil &&
                [transceiver.receiver.track.trackId isEqual:trackId]) {
                mediaStreamTrack = transceiver.receiver.track;
              break;
            }
          }
        }
        if (mediaStreamTrack) {
          break;
        }
      }

    return mediaStreamTrack;
}

- (NSString *)audioTrackIdForVideoTrackId:(NSString *)videoTrackId {
    NSString *audioTrackId = nil;

    // Iterate through all peerConnections
    for (NSString *peerConnectionId in self.peerConnections) {
        RTCPeerConnection *peerConnection = self.peerConnections[peerConnectionId];

        // Iterate through the receivers to find the video track
        for (RTCRtpReceiver *receiver in peerConnection.receivers) {
            RTCMediaStreamTrack *track = [receiver valueForKey:@"track"];
            if ([track.kind isEqualToString:@"video"] && [track.trackId isEqualToString:videoTrackId]) {
                // Found the video track, now look for the audio track in the same peerConnection
                for (RTCRtpReceiver *audioReceiver in peerConnection.receivers) {
                    RTCMediaStreamTrack *audioTrack = [audioReceiver valueForKey:@"track"];
                    if ([audioTrack.kind isEqualToString:@"audio"]) {
                        audioTrackId = audioTrack.trackId;
                        break;
                    }
                }
                break;
            }
        }

        // If the audioTrackId is found, break out of the loop
        if (audioTrackId != nil) {
            break;
        }
    }

    return audioTrackId;
}

// Fogata: whether `owner` is a connection's id (a peerConnectionId), not this device's own
// ("local") nor left out.
- (BOOL)ownedByConnection:(id)owner {
  return [owner isKindOfClass:[NSString class]] && [(NSString*)owner length] > 0 &&
         ![owner isEqualToString:@"local"];
}

// Fogata: whether no other track than `track` holds its id among this device's own, so
// letting go of a stream that holds it may let go of what the id names locally (its
// capturer, its renderer). A stream made to show a received track holds that track,
// whose id can be one of this device's own. Compared by object, which holds here (unlike
// on Linux and Windows): a local stream is made in Objective-C, and its videoTracks and
// audioTracks are the very objects added to it (RTCMediaStream's addVideoTrack: keeps
// them), which are those localTracks holds (FlutterRTCMediaStream.m adds and keeps the
// same object; mediaStreamGetTracks keeps the stream's own). A shared screen's tracks
// are not in localTracks at all, so they go as before.
- (BOOL)noOtherLocalTrack:(RTCMediaStreamTrack*)track {
  id<LocalTrack> local = _localTracks[track.trackId];
  return local == nil || [local track] == track;
}

// Fogata: the track `trackId` the connection `peerConnectionId` receives, or nil. A
// receiver's or a sender's track is a new Objective-C object on each call (WebRTC's
// mediaTrackForNativeTrack:), so a track found here is told apart by where it was found
// or by its id, never by comparing objects.
- (RTCMediaStreamTrack*)receivedTrackForId:(NSString*)trackId
                          peerConnectionId:(NSString*)peerConnectionId {
  RTCPeerConnection* peerConnection = _peerConnections[peerConnectionId];
  if (peerConnection == nil) return nil;
  RTCMediaStreamTrack* received = [peerConnection fogataRemoteTrack:trackId];
  if (received) return received;
  for (RTCRtpTransceiver* transceiver in peerConnection.transceivers) {
    RTCMediaStreamTrack* track = transceiver.receiver.track;
    if (track != nil && [track.trackId isEqual:trackId]) return track;
  }
  return nil;
}

// Fogata: the track `trackId` the connection `peerConnectionId` sends, or nil.
- (RTCMediaStreamTrack*)sentTrackForId:(NSString*)trackId
                      peerConnectionId:(NSString*)peerConnectionId {
  RTCPeerConnection* peerConnection = _peerConnections[peerConnectionId];
  for (RTCRtpSender* sender in peerConnection.senders) {
    RTCMediaStreamTrack* track = sender.track;
    if (track != nil && [track.trackId isEqual:trackId]) return track;
  }
  return nil;
}

- (RTCMediaStreamTrack*)trackForId:(NSString*)trackId peerConnectionId:(NSString*)peerConnectionId {
  // Fogata: for a connection (the track's own peerConnectionId), a track it receives, or
  // else one it sends (a sender's track is held with its connection's id), and nothing
  // else: not this device's own track of that id, nor another connection's, also once
  // that connection is gone. A connection receiving a track that another connection of
  // this application sends (mic_test.dart's LevelLoop, reading the microphone's level
  // while alone in a call) gets it under the same id, named after the sender's msid: local
  // tracks first gave the microphone for it, and muting the loop's playback disabled the
  // microphone in every call until it was opened again. "local", or no owner, looks as the
  // package always did. The same rule as fogata_track_owner.h on Linux and Windows.
  // An owner sent as null comes as NSNull: no owner.
  if (![peerConnectionId isKindOfClass:[NSString class]]) peerConnectionId = nil;
  if ([self ownedByConnection:peerConnectionId]) {
    RTCMediaStreamTrack* received = [self receivedTrackForId:trackId
                                            peerConnectionId:peerConnectionId];
    if (received) return received;
    return [self sentTrackForId:trackId peerConnectionId:peerConnectionId];
  }
  id<LocalTrack> track = _localTracks[trackId];
  RTCMediaStreamTrack *mediaStreamTrack = nil;
  if (!track) {
    for (NSString* currentId in _peerConnections.allKeys) {
      if (peerConnectionId && [currentId isEqualToString:peerConnectionId] == false) {
        continue;
      }
      RTCPeerConnection* peerConnection = _peerConnections[currentId];
      mediaStreamTrack = [peerConnection fogataRemoteTrack:trackId];
      if (!mediaStreamTrack) {
        for (RTCRtpTransceiver* transceiver in peerConnection.transceivers) {
          if (transceiver.receiver.track != nil &&
              [transceiver.receiver.track.trackId isEqual:trackId]) {
              mediaStreamTrack = transceiver.receiver.track;
            break;
          }
        }
      }
      if (mediaStreamTrack) {
        break;
      }
    }
  } else {
      mediaStreamTrack = [track track];
  }
  return mediaStreamTrack;
}

- (RTCIceServer*)RTCIceServer:(id)json {
  if (!json) {
    NSLog(@"a valid iceServer value");
    return nil;
  }

  if (![json isKindOfClass:[NSDictionary class]]) {
    NSLog(@"must be an object");
    return nil;
  }

  NSArray<NSString*>* urls;
  if ([json[@"url"] isKindOfClass:[NSString class]]) {
    // TODO: 'url' is non-standard
    urls = @[ json[@"url"] ];
  } else if ([json[@"urls"] isKindOfClass:[NSString class]]) {
    urls = @[ json[@"urls"] ];
  } else {
    urls = (NSArray*)json[@"urls"];
  }

  if (json[@"username"] != nil || json[@"credential"] != nil) {
    return [[RTCIceServer alloc] initWithURLStrings:urls
                                           username:json[@"username"]
                                         credential:json[@"credential"]];
  }

  return [[RTCIceServer alloc] initWithURLStrings:urls];
}

- (nonnull RTCConfiguration*)RTCConfiguration:(id)json {
  RTCConfiguration* config = [[RTCConfiguration alloc] init];

  // Enable SNAP (SCTP INIT in SDP), part of WARP.
  // see https://www.ietf.org/archive/id/draft-hancke-tsvwg-snap-00.html
  if (gWarpEnabled) {
    config.enableSctpSnap = YES;
  }

  if (!json) {
    return config;
  }

  if (![json isKindOfClass:[NSDictionary class]]) {
    NSLog(@"must be an object");
    return config;
  }

  if (json[@"audioJitterBufferMaxPackets"] != nil &&
      [json[@"audioJitterBufferMaxPackets"] isKindOfClass:[NSNumber class]]) {
    config.audioJitterBufferMaxPackets = [json[@"audioJitterBufferMaxPackets"] intValue];
  }

  if (json[@"enableSctpSnap"] != nil &&
      [json[@"enableSctpSnap"] isKindOfClass:[NSNumber class]]) {
    config.enableSctpSnap = [json[@"enableSctpSnap"] boolValue];
  }

  if (json[@"bundlePolicy"] != nil && [json[@"bundlePolicy"] isKindOfClass:[NSString class]]) {
    NSString* bundlePolicy = json[@"bundlePolicy"];
    if ([bundlePolicy isEqualToString:@"balanced"]) {
      config.bundlePolicy = RTCBundlePolicyBalanced;
    } else if ([bundlePolicy isEqualToString:@"max-compat"]) {
      config.bundlePolicy = RTCBundlePolicyMaxCompat;
    } else if ([bundlePolicy isEqualToString:@"max-bundle"]) {
      config.bundlePolicy = RTCBundlePolicyMaxBundle;
    }
  }

  if (json[@"iceBackupCandidatePairPingInterval"] != nil &&
      [json[@"iceBackupCandidatePairPingInterval"] isKindOfClass:[NSNumber class]]) {
    config.iceBackupCandidatePairPingInterval =
        [json[@"iceBackupCandidatePairPingInterval"] intValue];
  }

  if (json[@"iceConnectionReceivingTimeout"] != nil &&
      [json[@"iceConnectionReceivingTimeout"] isKindOfClass:[NSNumber class]]) {
    config.iceConnectionReceivingTimeout = [json[@"iceConnectionReceivingTimeout"] intValue];
  }

  if (json[@"iceServers"] != nil && [json[@"iceServers"] isKindOfClass:[NSArray class]]) {
    NSMutableArray<RTCIceServer*>* iceServers = [NSMutableArray new];
    for (id server in json[@"iceServers"]) {
      RTCIceServer* convert = [self RTCIceServer:server];
      if (convert != nil) {
        [iceServers addObject:convert];
      }
    }
    config.iceServers = iceServers;
  }

  if (json[@"iceTransportPolicy"] != nil &&
      [json[@"iceTransportPolicy"] isKindOfClass:[NSString class]]) {
    NSString* iceTransportPolicy = json[@"iceTransportPolicy"];
    if ([iceTransportPolicy isEqualToString:@"all"]) {
      config.iceTransportPolicy = RTCIceTransportPolicyAll;
    } else if ([iceTransportPolicy isEqualToString:@"none"]) {
      config.iceTransportPolicy = RTCIceTransportPolicyNone;
    } else if ([iceTransportPolicy isEqualToString:@"nohost"]) {
      config.iceTransportPolicy = RTCIceTransportPolicyNoHost;
    } else if ([iceTransportPolicy isEqualToString:@"relay"]) {
      config.iceTransportPolicy = RTCIceTransportPolicyRelay;
    }
  }

  if (json[@"enableDscp"] != nil && [json[@"enableDscp"] isKindOfClass:[NSNumber class]]) {
    NSNumber* enableDscp = json[@"enableDscp"];
    config.enableDscp = [enableDscp boolValue];
  }

  if (json[@"rtcpMuxPolicy"] != nil && [json[@"rtcpMuxPolicy"] isKindOfClass:[NSString class]]) {
    NSString* rtcpMuxPolicy = json[@"rtcpMuxPolicy"];
    if ([rtcpMuxPolicy isEqualToString:@"negotiate"]) {
      config.rtcpMuxPolicy = RTCRtcpMuxPolicyNegotiate;
    } else if ([rtcpMuxPolicy isEqualToString:@"require"]) {
      config.rtcpMuxPolicy = RTCRtcpMuxPolicyRequire;
    }
  }

  if (json[@"sdpSemantics"] != nil && [json[@"sdpSemantics"] isKindOfClass:[NSString class]]) {
    NSString* sdpSemantics = json[@"sdpSemantics"];
    if ([sdpSemantics isEqualToString:@"plan-b"]) {
      config.sdpSemantics = RTCSdpSemanticsPlanB;
    } else if ([sdpSemantics isEqualToString:@"unified-plan"]) {
      config.sdpSemantics = RTCSdpSemanticsUnifiedPlan;
    }
  }

  if (json[@"maxIPv6Networks"] != nil && [json[@"maxIPv6Networks"] isKindOfClass:[NSNumber class]]) {
    NSNumber* maxIPv6Networks = json[@"maxIPv6Networks"];
     config.maxIPv6Networks = [maxIPv6Networks intValue];
  }

  // === below is private api in webrtc ===
  if (json[@"tcpCandidatePolicy"] != nil &&
      [json[@"tcpCandidatePolicy"] isKindOfClass:[NSString class]]) {
    NSString* tcpCandidatePolicy = json[@"tcpCandidatePolicy"];
    if ([tcpCandidatePolicy isEqualToString:@"enabled"]) {
      config.tcpCandidatePolicy = RTCTcpCandidatePolicyEnabled;
    } else if ([tcpCandidatePolicy isEqualToString:@"disabled"]) {
      config.tcpCandidatePolicy = RTCTcpCandidatePolicyDisabled;
    }
  }

  // candidateNetworkPolicy (private api)
  if (json[@"candidateNetworkPolicy"] != nil &&
      [json[@"candidateNetworkPolicy"] isKindOfClass:[NSString class]]) {
    NSString* candidateNetworkPolicy = json[@"candidateNetworkPolicy"];
    if ([candidateNetworkPolicy isEqualToString:@"all"]) {
      config.candidateNetworkPolicy = RTCCandidateNetworkPolicyAll;
    } else if ([candidateNetworkPolicy isEqualToString:@"low_cost"]) {
      config.candidateNetworkPolicy = RTCCandidateNetworkPolicyLowCost;
    }
  }

  // KeyType (private api)
  if (json[@"keyType"] != nil && [json[@"keyType"] isKindOfClass:[NSString class]]) {
    NSString* keyType = json[@"keyType"];
    if ([keyType isEqualToString:@"RSA"]) {
      config.keyType = RTCEncryptionKeyTypeRSA;
    } else if ([keyType isEqualToString:@"ECDSA"]) {
      config.keyType = RTCEncryptionKeyTypeECDSA;
    }
  }

  // continualGatheringPolicy (private api)
  if (json[@"continualGatheringPolicy"] != nil &&
      [json[@"continualGatheringPolicy"] isKindOfClass:[NSString class]]) {
    NSString* continualGatheringPolicy = json[@"continualGatheringPolicy"];
    if ([continualGatheringPolicy isEqualToString:@"gather_once"]) {
      config.continualGatheringPolicy = RTCContinualGatheringPolicyGatherOnce;
    } else if ([continualGatheringPolicy isEqualToString:@"gather_continually"]) {
      config.continualGatheringPolicy = RTCContinualGatheringPolicyGatherContinually;
    }
  }

  // audioJitterBufferMaxPackets (private api)
  if (json[@"audioJitterBufferMaxPackets"] != nil &&
      [json[@"audioJitterBufferMaxPackets"] isKindOfClass:[NSNumber class]]) {
    NSNumber* audioJitterBufferMaxPackets = json[@"audioJitterBufferMaxPackets"];
    config.audioJitterBufferMaxPackets = [audioJitterBufferMaxPackets intValue];
  }

  // iceConnectionReceivingTimeout (private api)
  if (json[@"iceConnectionReceivingTimeout"] != nil &&
      [json[@"iceConnectionReceivingTimeout"] isKindOfClass:[NSNumber class]]) {
    NSNumber* iceConnectionReceivingTimeout = json[@"iceConnectionReceivingTimeout"];
    config.iceConnectionReceivingTimeout = [iceConnectionReceivingTimeout intValue];
  }

  // iceBackupCandidatePairPingInterval (private api)
  if (json[@"iceBackupCandidatePairPingInterval"] != nil &&
      [json[@"iceBackupCandidatePairPingInterval"] isKindOfClass:[NSNumber class]]) {
    NSNumber* iceBackupCandidatePairPingInterval = json[@"iceConnectionReceivingTimeout"];
    config.iceBackupCandidatePairPingInterval = [iceBackupCandidatePairPingInterval intValue];
  }

  // audioJitterBufferFastAccelerate (private api)
  if (json[@"audioJitterBufferFastAccelerate"] != nil &&
      [json[@"audioJitterBufferFastAccelerate"] isKindOfClass:[NSNumber class]]) {
    NSNumber* audioJitterBufferFastAccelerate = json[@"audioJitterBufferFastAccelerate"];
    config.audioJitterBufferFastAccelerate = [audioJitterBufferFastAccelerate boolValue];
  }

  // pruneTurnPorts (private api)
  if (json[@"pruneTurnPorts"] != nil && [json[@"pruneTurnPorts"] isKindOfClass:[NSNumber class]]) {
    NSNumber* pruneTurnPorts = json[@"pruneTurnPorts"];
    config.shouldPruneTurnPorts = [pruneTurnPorts boolValue];
  }

  // presumeWritableWhenFullyRelayed (private api)
  if (json[@"presumeWritableWhenFullyRelayed"] != nil &&
      [json[@"presumeWritableWhenFullyRelayed"] isKindOfClass:[NSNumber class]]) {
    NSNumber* presumeWritableWhenFullyRelayed = json[@"presumeWritableWhenFullyRelayed"];
    config.shouldPresumeWritableWhenFullyRelayed = [presumeWritableWhenFullyRelayed boolValue];
  }

  // cryptoOptions (private api)
  if (json[@"cryptoOptions"] != nil &&
      [json[@"cryptoOptions"] isKindOfClass:[NSDictionary class]]) {
    id options = json[@"cryptoOptions"];
    BOOL srtpEnableGcmCryptoSuites = NO;
    BOOL sframeRequireFrameEncryption = NO;
    BOOL srtpEnableEncryptedRtpHeaderExtensions = NO;
    BOOL srtpEnableAes128Sha1_32CryptoCipher = NO;
    // Defaults from webrtc::CryptoOptions::Srtp: GCM is offered last unless
    // preferred, and AES128_CM_SHA1_80 (the mandatory-to-implement cipher) is on.
    BOOL srtpPreferGcmCryptoSuites = NO;
    BOOL srtpEnableAes128Sha1_80CryptoCipher = YES;

    if (options[@"enableGcmCryptoSuites"] != nil &&
        [options[@"enableGcmCryptoSuites"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"enableGcmCryptoSuites"];
      srtpEnableGcmCryptoSuites = [value boolValue];
    }

    if (options[@"requireFrameEncryption"] != nil &&
        [options[@"requireFrameEncryption"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"requireFrameEncryption"];
      sframeRequireFrameEncryption = [value boolValue];
    }

    if (options[@"enableEncryptedRtpHeaderExtensions"] != nil &&
        [options[@"enableEncryptedRtpHeaderExtensions"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"enableEncryptedRtpHeaderExtensions"];
      srtpEnableEncryptedRtpHeaderExtensions = [value boolValue];
    }

    if (options[@"enableAes128Sha1_32CryptoCipher"] != nil &&
        [options[@"enableAes128Sha1_32CryptoCipher"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"enableAes128Sha1_32CryptoCipher"];
      srtpEnableAes128Sha1_32CryptoCipher = [value boolValue];
    }

    if (options[@"preferGcmCryptoSuites"] != nil &&
        [options[@"preferGcmCryptoSuites"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"preferGcmCryptoSuites"];
      srtpPreferGcmCryptoSuites = [value boolValue];
    }

    if (options[@"enableAes128Sha1_80CryptoCipher"] != nil &&
        [options[@"enableAes128Sha1_80CryptoCipher"] isKindOfClass:[NSNumber class]]) {
      NSNumber* value = options[@"enableAes128Sha1_80CryptoCipher"];
      srtpEnableAes128Sha1_80CryptoCipher = [value boolValue];
    }

    config.cryptoOptions = [[RTCCryptoOptions alloc]
             initWithSrtpEnableGcmCryptoSuites:srtpEnableGcmCryptoSuites
                     srtpPreferGcmCryptoSuites:srtpPreferGcmCryptoSuites
           srtpEnableAes128Sha1_32CryptoCipher:srtpEnableAes128Sha1_32CryptoCipher
           srtpEnableAes128Sha1_80CryptoCipher:srtpEnableAes128Sha1_80CryptoCipher
        srtpEnableEncryptedRtpHeaderExtensions:srtpEnableEncryptedRtpHeaderExtensions
                  sframeRequireFrameEncryption:sframeRequireFrameEncryption];
  }

  return config;
}

- (RTCDataChannelConfiguration*)RTCDataChannelConfiguration:(id)json {
  if (!json) {
    return nil;
  }
  if ([json isKindOfClass:[NSDictionary class]]) {
    RTCDataChannelConfiguration* init = [RTCDataChannelConfiguration new];

    if (json[@"id"]) {
      [init setChannelId:(int)[json[@"id"] integerValue]];
    }
    if (json[@"ordered"]) {
      init.isOrdered = [json[@"ordered"] boolValue];
    }
    if (json[@"maxRetransmits"]) {
      init.maxRetransmits = [json[@"maxRetransmits"] intValue];
    }
    if (json[@"negotiated"]) {
      init.isNegotiated = [json[@"negotiated"] boolValue];
    }
    if (json[@"protocol"]) {
      init.protocol = json[@"protocol"];
    }
    return init;
  }
  return nil;
}

- (CGRect)parseRect:(NSDictionary*)rect {
  return CGRectMake(
      [[rect valueForKey:@"left"] doubleValue], [[rect valueForKey:@"top"] doubleValue],
      [[rect valueForKey:@"width"] doubleValue], [[rect valueForKey:@"height"] doubleValue]);
}

- (NSDictionary*)dtmfSenderToMap:(id<RTCDtmfSender>)dtmf Id:(NSString*)Id {
  return @{
    @"dtmfSenderId" : Id,
    @"interToneGap" : @(dtmf.interToneGap / 1000.0),
    @"duration" : @(dtmf.duration / 1000.0),
  };
}

- (NSDictionary*)rtpParametersToMap:(RTCRtpParameters*)parameters {
  NSDictionary* rtcp = @{
    @"cname" : parameters.rtcp.cname,
    @"reducedSize" : @(parameters.rtcp.isReducedSize),
  };

  NSMutableArray* headerExtensions = [NSMutableArray array];
  for (RTCRtpHeaderExtension* headerExtension in parameters.headerExtensions) {
    [headerExtensions addObject:@{
      @"uri" : headerExtension.uri,
      @"encrypted" : @(headerExtension.encrypted),
      @"id" : @(headerExtension.id),
    }];
  }

  NSMutableArray* encodings = [NSMutableArray array];
  for (RTCRtpEncodingParameters* encoding in parameters.encodings) {
    // non-nil values
    NSMutableDictionary* obj = [@{@"active" : @(encoding.isActive)} mutableCopy];
    // optional values
    if (encoding.rid != nil)
      [obj setObject:encoding.rid forKey:@"rid"];
    if (encoding.minBitrateBps != nil)
      [obj setObject:encoding.minBitrateBps forKey:@"minBitrate"];
    if (encoding.maxBitrateBps != nil)
      [obj setObject:encoding.maxBitrateBps forKey:@"maxBitrate"];
    if (encoding.maxFramerate != nil)
      [obj setObject:encoding.maxFramerate forKey:@"maxFramerate"];
    if (encoding.numTemporalLayers != nil)
      [obj setObject:encoding.numTemporalLayers forKey:@"numTemporalLayers"];
    if (encoding.scaleResolutionDownBy != nil)
      [obj setObject:encoding.scaleResolutionDownBy forKey:@"scaleResolutionDownBy"];
    if (encoding.ssrc != nil)
      [obj setObject:encoding.ssrc forKey:@"ssrc"];
    if (encoding.scalabilityMode != nil)
      [obj setObject:encoding.scalabilityMode forKey:@"scalabilityMode"];
    [obj setObject:[self bitratePriorityToString:encoding.bitratePriority] forKey:@"priority"];
    [obj setObject:[self rtcPriorityToString:encoding.networkPriority] forKey:@"networkPriority"];

    [encodings addObject:obj];
  }

  NSMutableArray* codecs = [NSMutableArray array];
  for (RTCRtpCodecParameters* codec in parameters.codecs) {
    [codecs addObject:@{
      @"name" : codec.name,
      @"payloadType" : @(codec.payloadType),
      @"clockRate" : codec.clockRate,
      @"numChannels" : codec.numChannels ? codec.numChannels : @(1),
      @"parameters" : codec.parameters,
      @"kind" : codec.kind
    }];
  }

  NSString *degradationPreference = @"balanced";
  if(parameters.degradationPreference != nil) {
    if ([parameters.degradationPreference intValue] == RTCDegradationPreferenceMaintainFramerate ) {
       degradationPreference = @"maintain-framerate";
    } else if ([parameters.degradationPreference intValue] == RTCDegradationPreferenceMaintainResolution) {
       degradationPreference = @"maintain-resolution";
    } else if ([parameters.degradationPreference intValue] == RTCDegradationPreferenceBalanced) {
       degradationPreference = @"balanced";
    } else if ([parameters.degradationPreference intValue] == RTCDegradationPreferenceMaintainFramerateAndResolution) {
       degradationPreference = @"maintain-framerate-and-resolution";
    }
  }

  return @{
    @"transactionId" : parameters.transactionId,
    @"rtcp" : rtcp,
    @"headerExtensions" : headerExtensions,
    @"encodings" : encodings,
    @"codecs" : codecs,
    @"degradationPreference" : degradationPreference,
  };
}

- (NSString*)streamTrackStateToString:(RTCMediaStreamTrackState)state {
  switch (state) {
    case RTCMediaStreamTrackStateLive:
      return @"live";
    case RTCMediaStreamTrackStateEnded:
      return @"ended";
    default:
      break;
  }
  return @"";
}

- (NSDictionary*)mediaStreamToMap:(RTCMediaStream*)stream ownerTag:(NSString*)ownerTag {
  NSMutableArray* audioTracks = [NSMutableArray array];
  NSMutableArray* videoTracks = [NSMutableArray array];

  for (RTCMediaStreamTrack* track in stream.audioTracks) {
    [audioTracks addObject:[self mediaTrackToMap:track]];
  }

  for (RTCMediaStreamTrack* track in stream.videoTracks) {
    [videoTracks addObject:[self mediaTrackToMap:track]];
  }

  return @{
    @"streamId" : stream.streamId,
    @"ownerTag" : ownerTag,
    @"audioTracks" : audioTracks,
    @"videoTracks" : videoTracks,

  };
}

- (NSDictionary*)mediaTrackToMap:(RTCMediaStreamTrack*)track {
  if (track == nil)
    return @{};
  NSDictionary* params = @{
    @"enabled" : @(track.isEnabled),
    @"id" : track.trackId,
    @"kind" : track.kind,
    @"label" : track.trackId,
    @"readyState" : [self streamTrackStateToString:track.readyState],
    @"remote" : @(YES)
  };
  return params;
}

- (NSDictionary*)rtpSenderToMap:(RTCRtpSender*)sender {
  NSDictionary* params = @{
    @"senderId" : sender.senderId,
    @"ownsTrack" : @(YES),
    @"rtpParameters" : [self rtpParametersToMap:sender.parameters],
    @"track" : [self mediaTrackToMap:sender.track],
    @"dtmfSender" : [self dtmfSenderToMap:sender.dtmfSender Id:sender.senderId]
  };
  return params;
}

- (NSDictionary*)receiverToMap:(RTCRtpReceiver*)receiver {
  NSDictionary* params = @{
    @"receiverId" : receiver.receiverId,
    @"rtpParameters" : [self rtpParametersToMap:receiver.parameters],
    @"track" : [self mediaTrackToMap:receiver.track],
  };
  return params;
}

- (RTCRtpTransceiver*)getRtpTransceiverById:(RTCPeerConnection*)peerConnection Id:(NSString*)Id {
  for (RTCRtpTransceiver* transceiver in peerConnection.transceivers) {
      NSString *mid = transceiver.mid ? transceiver.mid : @"";
    if ([mid isEqualToString:Id]) {
      return transceiver;
    }
  }
  return nil;
}

- (RTCRtpSender*)getRtpSenderById:(RTCPeerConnection*)peerConnection Id:(NSString*)Id {
  for (RTCRtpSender* sender in peerConnection.senders) {
    if ([sender.senderId isEqualToString:Id]) {
      return sender;
    }
  }
  return nil;
}

- (RTCRtpReceiver*)getRtpReceiverById:(RTCPeerConnection*)peerConnection Id:(NSString*)Id {
  for (RTCRtpReceiver* receiver in peerConnection.receivers) {
    if ([receiver.receiverId isEqualToString:Id]) {
      return receiver;
    }
  }
  return nil;
}

- (RTCRtpEncodingParameters*)mapToEncoding:(NSDictionary*)map {
  RTCRtpEncodingParameters* encoding = [[RTCRtpEncodingParameters alloc] init];
  encoding.isActive = YES;
  encoding.scaleResolutionDownBy = [NSNumber numberWithDouble:1.0];
  encoding.numTemporalLayers = [NSNumber numberWithInt:1];
  encoding.networkPriority = RTCPriorityLow;
  encoding.bitratePriority = 1.0;
  [encoding setRid:map[@"rid"]];

  if (map[@"active"] != nil) {
    [encoding setIsActive:((NSNumber*)map[@"active"]).boolValue];
  }

  if (map[@"minBitrate"] != nil) {
    [encoding setMinBitrateBps:(NSNumber*)map[@"minBitrate"]];
  }

  if (map[@"maxBitrate"] != nil) {
    [encoding setMaxBitrateBps:(NSNumber*)map[@"maxBitrate"]];
  }

  if (map[@"maxFramerate"] != nil) {
    [encoding setMaxFramerate:(NSNumber*)map[@"maxFramerate"]];
  }

  if (map[@"numTemporalLayers"] != nil) {
    [encoding setNumTemporalLayers:(NSNumber*)map[@"numTemporalLayers"]];
  }

  if (map[@"scaleResolutionDownBy"] != nil) {
    [encoding setScaleResolutionDownBy:(NSNumber*)map[@"scaleResolutionDownBy"]];
  }

  if (map[@"scalabilityMode"] != nil) {
    [encoding setScalabilityMode:(NSString*)map[@"scalabilityMode"]];
  }

  if (map[@"priority"] != nil) {
    encoding.bitratePriority = [self stringToBitratePriority:(NSString*)map[@"priority"]];
  }
  if (map[@"networkPriority"] != nil) {
    encoding.networkPriority = [self stringToRTCPriority:(NSString*)map[@"networkPriority"]];
  }

  return encoding;
}

- (RTCRtpTransceiverInit*)mapToTransceiverInit:(NSDictionary*)map {
  NSArray<NSString*>* streamIds = map[@"streamIds"];
  NSArray<NSDictionary*>* encodingsParams = map[@"sendEncodings"];
  NSString* direction = map[@"direction"];

  RTCRtpTransceiverInit* init = [RTCRtpTransceiverInit alloc];

  if (direction != nil) {
    init.direction = [self stringToTransceiverDirection:direction];
  }

  if (streamIds != nil) {
    init.streamIds = streamIds;
  }

  if (encodingsParams != nil) {
    NSMutableArray<RTCRtpEncodingParameters*>* sendEncodings = [[NSMutableArray alloc] init];
    for (NSDictionary* map in encodingsParams) {
      [sendEncodings addObject:[self mapToEncoding:map]];
    }
    [init setSendEncodings:sendEncodings];
  }
  return init;
}

- (RTCRtpMediaType)stringToRtpMediaType:(NSString*)type {
  if ([type isEqualToString:@"audio"]) {
    return RTCRtpMediaTypeAudio;
  } else if ([type isEqualToString:@"video"]) {
    return RTCRtpMediaTypeVideo;
  } else if ([type isEqualToString:@"data"]) {
    return RTCRtpMediaTypeData;
  }
  return RTCRtpMediaTypeAudio;
}

- (RTCRtpTransceiverDirection)stringToTransceiverDirection:(NSString*)type {
  if ([type isEqualToString:@"sendrecv"]) {
    return RTCRtpTransceiverDirectionSendRecv;
  } else if ([type isEqualToString:@"sendonly"]) {
    return RTCRtpTransceiverDirectionSendOnly;
  } else if ([type isEqualToString:@"recvonly"]) {
    return RTCRtpTransceiverDirectionRecvOnly;
  } else if ([type isEqualToString:@"inactive"]) {
    return RTCRtpTransceiverDirectionInactive;
  }
  return RTCRtpTransceiverDirectionInactive;
}

- (RTCPriority)stringToRTCPriority:(NSString*)priority {
  if ([priority isEqualToString:@"very-low"]) {
    return RTCPriorityVeryLow;
  } else if ([priority isEqualToString:@"low"]) {
    return RTCPriorityLow;
  } else if ([priority isEqualToString:@"medium"]) {
    return RTCPriorityMedium;
  } else if ([priority isEqualToString:@"high"]) {
    return RTCPriorityHigh;
  }
  return RTCPriorityLow;
}

- (NSString*)rtcPriorityToString:(RTCPriority)priority {
  switch (priority) {
    case RTCPriorityVeryLow:
      return @"very-low";
    case RTCPriorityLow:
      return @"low";
    case RTCPriorityMedium:
      return @"medium";
    case RTCPriorityHigh:
      return @"high";
  }
  return @"low";
}

- (double)stringToBitratePriority:(NSString*)priority {
  if ([priority isEqualToString:@"very-low"]) {
    return 0.5;
  } else if ([priority isEqualToString:@"low"]) {
    return 1.0;
  } else if ([priority isEqualToString:@"medium"]) {
    return 2.0;
  } else if ([priority isEqualToString:@"high"]) {
    return 4.0;
  }
  return 1.0;
}

- (NSString*)bitratePriorityToString:(double)bitratePriority {
  if (bitratePriority <= 0.5) {
    return @"very-low";
  } else if (bitratePriority <= 1.0) {
    return @"low";
  } else if (bitratePriority <= 2.0) {
    return @"medium";
  }
  return @"high";
}

- (RTCRtpParameters*)updateRtpParameters:(RTCRtpParameters*)parameters
                                    with:(NSDictionary*)newParameters {
  // current encodings
  NSArray<RTCRtpEncodingParameters*>* currentEncodings = parameters.encodings;
  // new encodings
  NSArray* newEncodings = [newParameters objectForKey:@"encodings"];

  NSString *degradationPreference = [newParameters objectForKey:@"degradationPreference"];

  if( degradationPreference != nil) {
      if( [degradationPreference isEqualToString:@"maintain-framerate"]) {
          parameters.degradationPreference = [NSNumber numberWithInt:RTCDegradationPreferenceMaintainFramerate];
      } else if ([degradationPreference isEqualToString:@"maintain-resolution"]) {
          parameters.degradationPreference = [NSNumber numberWithInt:RTCDegradationPreferenceMaintainResolution];
      } else if ([degradationPreference isEqualToString:@"balanced"]) {
          parameters.degradationPreference = [NSNumber numberWithInt:RTCDegradationPreferenceBalanced];
      } else if ([degradationPreference isEqualToString:@"maintain-framerate-and-resolution"]) {
          parameters.degradationPreference = [NSNumber numberWithInt:RTCDegradationPreferenceMaintainFramerateAndResolution];
      }
  }

  for (int i = 0; i < [newEncodings count]; i++) {
    RTCRtpEncodingParameters* currentParams = nil;
    NSDictionary* newParams = [newEncodings objectAtIndex:i];
    NSString* rid = [newParams objectForKey:@"rid"];

    // update by matching RID
    if ([rid isKindOfClass:[NSString class]] && [rid length] != 0) {
      // try to find current encoding with same rid
      NSUInteger result =
          [currentEncodings indexOfObjectPassingTest:^BOOL(RTCRtpEncodingParameters* _Nonnull obj,
                                                           NSUInteger idx, BOOL* _Nonnull stop) {
            // stop if found object with matching rid
            return (*stop = ([rid isEqualToString:obj.rid]));
          }];

      if (result != NSNotFound) {
        currentParams = [currentEncodings objectAtIndex:result];
      }
    }

    // fall back to update by index
    if (currentParams == nil && i < [currentEncodings count]) {
      currentParams = [currentEncodings objectAtIndex:i];
    }

    if (currentParams != nil) {
      // update values
      NSNumber* active = [newParams objectForKey:@"active"];
      if (active != nil)
        currentParams.isActive = [active boolValue];
      NSNumber* maxBitrate = [newParams objectForKey:@"maxBitrate"];
      if (maxBitrate != nil)
        currentParams.maxBitrateBps = maxBitrate;
      NSNumber* minBitrate = [newParams objectForKey:@"minBitrate"];
      if (minBitrate != nil)
        currentParams.minBitrateBps = minBitrate;
      NSNumber* maxFramerate = [newParams objectForKey:@"maxFramerate"];
      if (maxFramerate != nil)
        currentParams.maxFramerate = maxFramerate;
      NSNumber* numTemporalLayers = [newParams objectForKey:@"numTemporalLayers"];
      if (numTemporalLayers != nil)
        currentParams.numTemporalLayers = numTemporalLayers;
      NSNumber* scaleResolutionDownBy = [newParams objectForKey:@"scaleResolutionDownBy"];
      if (scaleResolutionDownBy != nil)
        currentParams.scaleResolutionDownBy = scaleResolutionDownBy;
      NSString* scalabilityMode = [newParams objectForKey:@"scalabilityMode"];
      if (scalabilityMode != nil)
        [currentParams setScalabilityMode:scalabilityMode];
      NSString* priority = [newParams objectForKey:@"priority"];
      if (priority != nil)
        currentParams.bitratePriority = [self stringToBitratePriority:priority];
      NSString* networkPriority = [newParams objectForKey:@"networkPriority"];
      if (networkPriority != nil)
        currentParams.networkPriority = [self stringToRTCPriority:networkPriority];
    }
  }

  return parameters;
}

- (NSString*)transceiverDirectionString:(RTCRtpTransceiverDirection)direction {
  switch (direction) {
    case RTCRtpTransceiverDirectionSendRecv:
      return @"sendrecv";
    case RTCRtpTransceiverDirectionSendOnly:
      return @"sendonly";
    case RTCRtpTransceiverDirectionRecvOnly:
      return @"recvonly";
    case RTCRtpTransceiverDirectionInactive:
      return @"inactive";
    case RTCRtpTransceiverDirectionStopped:
      return @"stopped";
      break;
  }
  return nil;
}

- (NSDictionary*)transceiverToMap:(RTCRtpTransceiver*)transceiver {
  NSString* mid = transceiver.mid ? transceiver.mid : @"";
  NSDictionary* params = @{
    @"transceiverId" : mid,
    @"mid" : mid,
    @"direction" : [self transceiverDirectionString:transceiver.direction],
    @"sender" : [self rtpSenderToMap:transceiver.sender],
    @"receiver" : [self receiverToMap:transceiver.receiver]
  };
  return params;
}

- (FlutterRTCVideoRenderer *)findRendererByTrackId:(NSString *)trackId {
    for (FlutterRTCVideoRenderer *renderer in self.renders.allValues) {
        if (renderer.videoTrack != nil && [renderer.videoTrack.trackId isEqualToString:trackId]) {
            return renderer;
        }
    }
    return nil;
}

#pragma mark - Fogata: the microphone's releases off the main thread

// The streams and connections a method call names, as FogataAudioLanes holds them.
- (NSArray<NSString*>*)fogataNamesOf:(FlutterMethodCall*)call {
  NSMutableArray<NSString*>* names = [NSMutableArray new];
  if (![call.arguments isKindOfClass:[NSDictionary class]]) return names;
  NSDictionary* args = call.arguments;
  id streamId = args[@"streamId"];
  if ([streamId isKindOfClass:[NSString class]]) [names addObject:FogataStreamName(streamId)];
  id streamIds = args[@"streamIds"];
  if ([streamIds isKindOfClass:[NSArray class]]) {
    for (id each in streamIds) {
      if ([each isKindOfClass:[NSString class]]) [names addObject:FogataStreamName(each)];
    }
  }
  id peerConnectionId = args[@"peerConnectionId"];
  // "local" names this device's own tracks, never a connection (ownedByConnection:).
  if ([self ownedByConnection:peerConnectionId]) {
    [names addObject:FogataConnectionName(peerConnectionId)];
  }
  return names;
}

// The statistics still being read of a connection being closed or let go of
// (fogataClose:dispose:result:): their answers waiting are told it is gone, as a reading of
// it may never end now.
- (void)fogataStatsGone:(NSString*)peerConnectionId {
  NSString* prefix = [peerConnectionId stringByAppendingString:@"|"];
  for (NSString* key in [_fogataStatsAsked.allKeys copy]) {
    if (![key hasPrefix:prefix]) continue;
    NSArray<FlutterResult>* answers = _fogataStatsAsked[key];
    [_fogataStatsAsked removeObjectForKey:key];
    for (FlutterResult each in answers) {
      each([FlutterError errorWithCode:@"getStatsFailed"
                               message:@"Error: peerConnection not found!"
                               details:nil]);
    }
  }
}

// Notes that the audio track `trackId` was added to the local stream `streamId`
// (fogataAudioStreams), so that its dispose takes it out of that stream alone.
- (void)fogataNoteAudioTrack:(NSString*)trackId inStream:(NSString*)streamId {
  NSMutableSet<NSString*>* streams = _fogataAudioStreams[trackId];
  if (streams == nil) {
    streams = [NSMutableSet new];
    _fogataAudioStreams[trackId] = streams;
  }
  [streams addObject:streamId];
}

// rtpSenderReplaceTrack and rtpSenderSetTrack with no track (a mute) or a track of this
// device's own: the sender found and its track changed on the senders' queue
// (FogataAudioLanes.h), both calls that wait for WebRTC's signalling thread, so a mute
// never freezes the window and waits behind no open and no release of the plugin's;
// answered once done. The connection is the queue's until then: a later call naming it
// waits, so its calls keep their order. The voice stops at once all the same:
// FogataMicSilenceSet, which the application calls first, directly, waits for nothing.
- (void)fogataSetTrack:(RTCMediaStreamTrack*)track
              ofSender:(NSString*)senderId
          ofConnection:(NSString*)peerConnectionId
                method:(NSString*)method
                result:(FlutterResult)result {
  FogataAudioLanes* lanes = _fogataLanes;
  NSMutableArray* kept = [NSMutableArray arrayWithObject:self.peerConnections[peerConnectionId]];
  if (track != nil) [kept addObject:track];
  NSArray<NSString*>* names = @[ FogataConnectionName(peerConnectionId) ];
  [lanes hold:names];
  [lanes senders:method
             job:^{
               BOOL found = NO;
               @autoreleasepool {
                 RTCPeerConnection* connection = kept[0];
                 RTCMediaStreamTrack* newTrack = kept.count > 1 ? kept[1] : nil;
                 RTCRtpSender* sender = [self getRtpSenderById:connection Id:senderId];
                 if (sender != nil) {
                   [sender setTrack:newTrack];
                   found = YES;
                 }
               }
               dispatch_async(dispatch_get_main_queue(), ^{
                 if (found) {
                   result(nil);
                 } else {
                   result([FlutterError
                       errorWithCode:[NSString stringWithFormat:@"%@Failed", method]
                             message:[NSString stringWithFormat:@"Error: sender not found!"]
                             details:nil]);
                 }
                 [lanes giveBack:names];
                 [lanes letGoOf:kept];
               });
             }];
}

// A connection's call that waits for WebRTC's signalling thread, made on the senders' queue
// as fogataSetTrack: makes a sender's track change: the rest of a mute (a sender's
// parameters, a channel's direction) and the agreement after it (an offer or answer made,
// a description set, a candidate added), so none freezes the window while another
// connection's close holds that thread. The connection is the queue's while `job` runs: a
// later call naming it waits, so its calls keep their order. An answer told while `job`
// runs is given on the main thread as the connection is given back, before the calls that
// waited; one WebRTC tells later, from its signalling thread (an offer, a description
// set), goes on its own, as the package always gave it.
- (void)fogataOnSenders:(NSString*)method
           ofConnection:(NSString*)peerConnectionId
                    job:(void (^)(RTCPeerConnection* connection, FlutterResult answer))job
                 result:(FlutterResult)result {
  FogataAudioLanes* lanes = _fogataLanes;
  NSMutableArray* kept = [NSMutableArray arrayWithObject:self.peerConnections[peerConnectionId]];
  NSArray<NSString*>* names = @[ FogataConnectionName(peerConnectionId) ];
  [lanes hold:names];
  [lanes senders:method
             job:^{
               NSObject* lock = [NSObject new];
               __block BOOL inJob = YES;
               __block BOOL told = NO;
               __block id outcome = nil;
               FlutterResult answer = ^(id value) {
                 @synchronized(lock) {
                   if (inJob) {
                     told = YES;
                     outcome = value;
                     return;
                   }
                 }
                 result(value);
               };
               @autoreleasepool {
                 job(kept[0], answer);
               }
               BOOL answered;
               id value;
               @synchronized(lock) {
                 inJob = NO;
                 answered = told;
                 value = outcome;
                 outcome = nil;
               }
               dispatch_async(dispatch_get_main_queue(), ^{
                 if (answered) result(value);
                 [lanes giveBack:names];
                 [lanes letGoOf:kept];
               });
             }];
}

// An audio track of this device's own, let go of on the release queue: taken out there of
// every local stream that holds it (each a call that waits for WebRTC's signalling
// thread). Then, on the main thread, it leaves localTracks (if still the one asked about:
// an id listed again meanwhile stays) and the answer goes; its last hold goes on the
// release queue. The microphone streams holding it are the queue's until then.
- (void)fogataDisposeAudioTrack:(NSString*)trackId result:(FlutterResult)result {
  FogataAudioLanes* lanes = _fogataLanes;
  // What the queue borrows, let go of there: the track's entry first.
  NSMutableArray* kept = [NSMutableArray arrayWithObject:_localTracks[trackId]];
  // Only the local streams it was added to (fogataAudioStreams): those are the queue's.
  NSMutableArray<RTCMediaStream*>* streams = [NSMutableArray new];
  NSMutableArray<NSString*>* names = [NSMutableArray new];
  for (NSString* streamId in _fogataAudioStreams[trackId]) {
    RTCMediaStream* stream = _localStreams[streamId];
    if (stream == nil) continue;
    [streams addObject:stream];
    [names addObject:FogataStreamName(streamId)];
  }
  [lanes hold:names];
  [lanes release:@"trackDispose"
             job:^{
               @autoreleasepool {
                 for (RTCMediaStream* stream in streams) {
                   for (RTCAudioTrack* track in stream.audioTracks) {
                     if ([trackId isEqualToString:track.trackId]) {
                       [stream removeAudioTrack:track];
                       [kept addObject:track];
                     }
                   }
                 }
               }
               dispatch_async(dispatch_get_main_queue(), ^{
                 @autoreleasepool {
                   if (self->_localTracks[trackId] == kept[0]) {
                     [self->_localTracks removeObjectForKey:trackId];
                     [self->_fogataAudioStreams removeObjectForKey:trackId];
                   }
                   [self ensureAudioSession];
                   result(nil);
                   [lanes giveBack:names];
                 }
                 [lanes letGoOf:kept];
               });
             }];
}

// A stream opened for the microphone alone, let go of on the release queue: its tracks are
// read there; then, on the main thread, those of its tracks localTracks holds as they are
// leave it, the stream leaves localStreams (if still the one asked about) and the answer
// goes; the last holds go on the release queue. Until then the stream is the queue's.
- (void)fogataDisposeMicStream:(NSString*)streamId result:(FlutterResult)result {
  FogataAudioLanes* lanes = _fogataLanes;
  // The stream, then (on the queue) its audio tracks and its video tracks.
  NSMutableArray* kept = [NSMutableArray arrayWithObject:_localStreams[streamId]];
  NSArray<NSString*>* names = @[ FogataStreamName(streamId) ];
  [lanes hold:names];
  [lanes release:@"streamDispose"
             job:^{
               @autoreleasepool {
                 RTCMediaStream* stream = kept[0];
                 [kept addObject:stream.audioTracks];
                 [kept addObject:stream.videoTracks];
               }
               dispatch_async(dispatch_get_main_queue(), ^{
                 @autoreleasepool {
                   RTCMediaStream* stream = kept[0];
                   for (RTCAudioTrack* track in (NSArray*)kept[1]) {
                     id<LocalTrack> local = self->_localTracks[track.trackId];
                     if (local != nil && [local track] == track) {
                       [kept addObject:local];
                       [self->_localTracks removeObjectForKey:track.trackId];
                     }
                   }
                   // None that Fogata opens; let go of as streamDispose does.
                   for (RTCVideoTrack* track in (NSArray*)kept[2]) {
                     if (![self noOtherLocalTrack:track]) continue;
                     [self->_localTracks removeObjectForKey:track.trackId];
                     FlutterRTCVideoRenderer* renderer = [self findRendererByTrackId:track.trackId];
                     if (renderer != nil) renderer.videoTrack = nil;
                     CapturerStopHandler stopHandler =
                         self.videoCapturerStopHandlers[track.trackId];
                     if (stopHandler) {
                       stopHandler(^{
                       });
                       [self.videoCapturerStopHandlers removeObjectForKey:track.trackId];
                     }
                   }
                   if (self->_localStreams[streamId] == stream) {
                     [self->_localStreams removeObjectForKey:streamId];
                   }
                   if (self->_localStreams[streamId] == nil) {
                     [self->_fogataMicStreams removeObjectForKey:streamId];
                     for (NSString* trackId in self->_fogataAudioStreams) {
                       [self->_fogataAudioStreams[trackId] removeObject:streamId];
                     }
                   }
                   [self deactiveRtcAudioSession];
                   result(nil);
                   [lanes giveBack:names];
                 }
                 [lanes letGoOf:kept];
               });
             }];
}

// Fogata, for tests only: FOGATA_TEST_HOLD_SIGNALLING=<file> makes a connection's close
// (fogataClose's, on the release queue) first hold WebRTC's own signalling thread until
// <file> exists: an offer of that connection is asked, and its answer, which WebRTC gives
// on its signalling thread, waits there. Every call that waits on that thread waits with
// it (a connection made, a channel added, a sender's parameters), as when a close stalls
// in WebRTC, which FOGATA_TEST_STALL (the plugin's own jobs only) does not show. The close
// goes on once the hold has begun (5 s at most), and itself waits for it to end. An answer
// given at once on the asking thread holds nothing. As common/cpp's HoldSignalling
// (flutter_peerconnection.cc). Not built into the release build (FOGATA_NO_TEST_HOOKS,
// set by flutter_webrtc.podspec).
static void FogataHoldSignalling(RTCPeerConnection* connection) {
#ifdef FOGATA_NO_TEST_HOOKS
  (void)connection;
#else
  const char* path = getenv("FOGATA_TEST_HOLD_SIGNALLING");
  if (path == NULL || path[0] == 0 || access(path, F_OK) == 0) return;
  NSString* release = [NSString stringWithUTF8String:path];
  dispatch_semaphore_t begun = dispatch_semaphore_create(0);
  NSThread* asking = [NSThread currentThread];
  RTCMediaConstraints* none = [[RTCMediaConstraints alloc] initWithMandatoryConstraints:@{}
                                                                 optionalConstraints:@{}];
  [connection offerForConstraints:none
                completionHandler:^(RTCSessionDescription* sdp, NSError* error) {
                  dispatch_semaphore_signal(begun);
                  if ([NSThread currentThread] == asking) return;
                  NSLog(@"Fogata: WebRTC's signalling thread held until %@ exists", release);
                  while (access(release.UTF8String, F_OK) != 0) usleep(20 * 1000);
                }];
  dispatch_semaphore_wait(begun, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
#endif
}

// peerConnectionClose and peerConnectionDispose: the connection is closed (unless closed
// already) and let go of what it received on the release queue; then, on the main thread,
// it is marked closed, its data channels' events stop and, for a dispose, it leaves
// peerConnections (if still the one asked about), and the answer goes; its last hold goes
// on the release queue. Until then the connection is the queue's: a call naming it waits.
// Closing twice is harmless, the native peer connection ignores the second call.
- (void)fogataClose:(NSString*)peerConnectionId
            dispose:(BOOL)isDispose
             result:(FlutterResult)result {
  RTCPeerConnection* peerConnection =
      [peerConnectionId isKindOfClass:[NSString class]] ? self.peerConnections[peerConnectionId]
                                                         : nil;
  if (peerConnection == nil || (peerConnection.closedByPlugin && !isDispose)) {
    [self deactiveRtcAudioSession];
    result(nil);
    return;
  }
  FogataAudioLanes* lanes = _fogataLanes;
  const BOOL closed = peerConnection.closedByPlugin;
  NSMutableArray* kept = [NSMutableArray arrayWithObject:peerConnection];
  peerConnection = nil;
  NSArray<NSString*>* names = @[ FogataConnectionName(peerConnectionId) ];
  [lanes hold:names];
  // Until the close ends, no statistics reading of the connection waits (a close may
  // stall in WebRTC without end): those waiting now are told it is gone, and those asked
  // meanwhile are answered at once (handleMethodCall:result:).
  if (_fogataClosing == nil) _fogataClosing = [NSCountedSet new];
  [_fogataClosing addObject:peerConnectionId];
  [self fogataStatsGone:peerConnectionId];
  [lanes release:@"peerConnectionClose"
             job:^{
               @autoreleasepool {
                 RTCPeerConnection* connection = kept[0];
                 if (!closed) {
                   FogataHoldSignalling(connection);
                   [connection close];
                 }
                 // Clean up the connection's streams and tracks.
                 [connection fogataForgetRemote];
               }
               dispatch_async(dispatch_get_main_queue(), ^{
                 @autoreleasepool {
                   RTCPeerConnection* connection = kept[0];
                   connection.closedByPlugin = YES;
                   // Stop delivering data channel events. There is no need to close the
                   // RTCDataChannel because it is owned by the RTCPeerConnection and the
                   // latter will close the former.
                   NSMutableDictionary<NSString*, RTCDataChannel*>* dataChannels =
                       connection.dataChannels;
                   for (NSString* dataChannelId in dataChannels) {
                     dataChannels[dataChannelId].delegate = nil;
                   }
                   if (isDispose) {
                     // Dart cancels its event subscriptions before it calls dispose, so
                     // this is the first point where the stream handlers can go without
                     // leaving a pending cancel unanswered. Releasing them on close would
                     // do exactly that.
                     for (NSString* dataChannelId in dataChannels) {
                       [dataChannels[dataChannelId].eventChannel setStreamHandler:nil];
                       dataChannels[dataChannelId].eventChannel = nil;
                     }
                     [dataChannels removeAllObjects];
                     [connection.eventChannel setStreamHandler:nil];
                     connection.eventChannel = nil;
                     if (self.peerConnections[peerConnectionId] == connection) {
                       [self.peerConnections removeObjectForKey:peerConnectionId];
                     }
                     [self fogataStatsGone:peerConnectionId];
                   }
                   [self->_fogataClosing removeObject:peerConnectionId];
                   [self deactiveRtcAudioSession];
                   result(nil);
                   [lanes giveBack:names];
                 }
                 [lanes letGoOf:kept];
               });
             }];
}

#pragma mark - RTCAudioDeviceModuleDelegate methods

- (void)audioDeviceModuleDidUpdateDevices:(RTCAudioDeviceModule *)audioDeviceModule {
    NSLog(@"audioDeviceModule did update devices");
    if (self.eventSink) {
      postEvent( self.eventSink, @{@"event" : @"onDeviceChange"});
    }
}

@end
