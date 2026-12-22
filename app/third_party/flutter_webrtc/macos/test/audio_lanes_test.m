// The macOS plugin's microphone releases off the main thread (FogataAudioLanes.h), with
// the whole plugin and WebRTC's framework, no Flutter engine and no window:
// - WebRTC's signalling thread really stalled (an offer's answer that does not return):
//   an audio track's dispose, a microphone stream's dispose and a connection's close each
//   return at once on the main thread, answered only once the stall ends, and then gone;
// - a mute with that thread stalled: another connection's statistics asked meanwhile
//   return at once, the microphone is held silent within 50 ms through FogataMicSilenceSet
//   (looked up in the process by name, as the application's dart:ffi does, called off the
//   main thread), the track taken off the sender
//   (rtpSenderReplaceTrack) returns at once and is answered once the stall ends, a later
//   call naming that connection after it, its statistics never waiting for it;
// - the rest of a mute with that thread stalled (the transceivers, the directions and the
//   descriptions read, a channel added, a sender's parameters, a direction, an offer)
//   returns at once, answered in order once the stall ends;
// - the silence in the audio processing module's real capture post-processing chain: last,
//   after a processor added later, the buffer made zero; a change for an earlier call, a
//   late end of an earlier call and a call's start or end lift nothing, a change asked
//   before its call's start waits for that start; the engine's background task queue is
//   never asked for (macOS's engine has none: asking crashed the application);
// - the test gate (FOGATA_TEST_STALL) holding the releases: the microphone opened again
//   through getUserMedia (the permission answered here, granted) and another connection's
//   mute are answered meanwhile, and so is a call naming a stream the dispose does not
//   hold; calls naming a connection being closed
//   wait, and run in order after it, as a stream's dispose waits for its track's; an id
//   listed again meanwhile stays;
// - the permission refused: getUserMedia answers NotAllowedError and lists nothing;
// - statistics readings bounded: past four waiting answered at once during a stall; one
//   of a connection whose close hangs told it is gone as the close starts, and those asked
//   during the close answered at once;
// - the picker's lists of screens and windows forgotten at once, though their end waits;
// - an input chosen in one call and reached after the next began is not carried out.
// Built with ThreadSanitizer by run_tests.sh, which fails on any data race it reports.
#import <AVFoundation/AVFoundation.h>
#import <Foundation/Foundation.h>
#import <WebRTC/WebRTC.h>
#import <objc/runtime.h>

#include <dlfcn.h>
#include <stdatomic.h>
#include <unistd.h>

#import "AudioManager.h"
#import "AudioProcessingAdapter.h"
#import "FlutterRTCMediaStream.h"
#import "FlutterWebRTCPlugin.h"
#import "LocalAudioTrack.h"

@interface FlutterWebRTCPlugin (Test)
- (instancetype)initWithChannel:(FlutterMethodChannel*)channel
                      registrar:(NSObject<FlutterPluginRegistrar>*)registrar
                      messenger:(NSObject<FlutterBinaryMessenger>*)messenger
                   withTextures:(NSObject<FlutterTextureRegistry>*)textures;
- (void)fogataOpenMic:(NSDictionary*)constraints result:(FlutterResult)result;
@end

// Whether the plugin asked for a background task queue: macOS's engine does not have
// them (its messenger answers respondsToSelector: and then fails), so it must not.
static atomic_int askedTaskQueue = 0;

@interface Messenger : NSObject <FlutterBinaryMessenger>
@end
@implementation Messenger
- (NSObject<FlutterTaskQueue>*)makeBackgroundTaskQueue {
  atomic_store(&askedTaskQueue, 1);
  return nil;
}
- (void)sendOnChannel:(NSString*)channel message:(NSData*)message {
}
- (void)sendOnChannel:(NSString*)channel
              message:(NSData*)message
          binaryReply:(FlutterBinaryReply)callback {
}
- (FlutterBinaryMessengerConnection)setMessageHandlerOnChannel:(NSString*)channel
                                          binaryMessageHandler:
                                              (FlutterBinaryMessageHandler)handler {
  return 1;
}
- (void)cleanUpConnection:(FlutterBinaryMessengerConnection)connection {
}
@end

#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wprotocol"
@interface Registrar : NSObject <FlutterPluginRegistrar, FlutterTextureRegistry>
@end
@implementation Registrar
- (id<FlutterBinaryMessenger>)messenger {
  return nil;
}
- (id<FlutterTextureRegistry>)textures {
  return self;
}
- (void)registerViewFactory:(NSObject<FlutterPlatformViewFactory>*)factory
                     withId:(NSString*)factoryId {
}
- (int64_t)registerTexture:(NSObject<FlutterTexture>*)texture {
  return 1;
}
- (void)textureFrameAvailable:(int64_t)textureId {
}
- (void)unregisterTexture:(int64_t)textureId {
}
@end
#pragma clang diagnostic pop

// A connection's delegate that does nothing.
@interface Quiet : NSObject <RTCPeerConnectionDelegate>
@end
@implementation Quiet
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didChangeSignalingState:(RTCSignalingState)stateChanged {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection didAddStream:(RTCMediaStream*)stream {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
       didRemoveStream:(RTCMediaStream*)stream {
}
- (void)peerConnectionShouldNegotiate:(RTCPeerConnection*)peerConnection {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didChangeIceConnectionState:(RTCIceConnectionState)newState {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didChangeIceGatheringState:(RTCIceGatheringState)newState {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didGenerateIceCandidate:(RTCIceCandidate*)candidate {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didRemoveIceCandidates:(NSArray<RTCIceCandidate*>*)candidates {
}
- (void)peerConnection:(RTCPeerConnection*)peerConnection
    didOpenDataChannel:(RTCDataChannel*)dataChannel {
}
@end

static int failed = 0;
static void check(BOOL ok, const char* what) {
  printf("%s: %s\n", ok ? "ok" : "FAIL", what);
  if (!ok) failed = 1;
}

static FlutterWebRTCPlugin* plugin;
static RTCPeerConnection* staller;
static Quiet* quiet;
static NSString* gateFile;

// Runs the main queue until `done` says so or `seconds` pass; whether it did.
static BOOL RunUntil(double seconds, BOOL (^done)(void)) {
  NSDate* end = [NSDate dateWithTimeIntervalSinceNow:seconds];
  while (!done()) {
    if ([end timeIntervalSinceNow] < 0) return NO;
    CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.005, true);
  }
  return YES;
}

static void Spin(double seconds) {
  RunUntil(seconds, ^{
    return NO;
  });
}

// A method call's answers, counted, the last one kept.
@interface Answer : NSObject
@property(atomic) int count;
@property(atomic, strong) id value;
@property(atomic) int order;
@end
@implementation Answer
@end

static atomic_int answered = 0;

static Answer* Call(NSString* method, id arguments) {
  Answer* answer = [Answer new];
  [plugin handleMethodCall:[FlutterMethodCall methodCallWithMethodName:method arguments:arguments]
                    result:^(id value) {
                      answer.value = value;
                      answer.order = atomic_fetch_add(&answered, 1) + 1;
                      answer.count++;
                    }];
  return answer;
}

static BOOL Answered(Answer* answer, double seconds) {
  return RunUntil(seconds, ^{
    return (BOOL)(answer.count > 0);
  });
}

// WebRTC's signalling thread held: an offer's answer, which runs there, waits until
// Unstall. Returns once it waits.
static dispatch_semaphore_t stallEnds;
static atomic_int stalled = 0;
static void Stall(void) {
  stallEnds = dispatch_semaphore_create(0);
  dispatch_semaphore_t inside = dispatch_semaphore_create(0);
  dispatch_semaphore_t ends = stallEnds;
  RTCMediaConstraints* none = [[RTCMediaConstraints alloc] initWithMandatoryConstraints:@{}
                                                                 optionalConstraints:@{}];
  [staller offerForConstraints:none
             completionHandler:^(RTCSessionDescription* sdp, NSError* error) {
               atomic_store(&stalled, 1);
               dispatch_semaphore_signal(inside);
               dispatch_semaphore_wait(ends, DISPATCH_TIME_FOREVER);
               atomic_store(&stalled, 0);
             }];
  dispatch_semaphore_wait(inside, DISPATCH_TIME_FOREVER);
}
static void Unstall(void) {
  if (atomic_load(&stalled)) dispatch_semaphore_signal(stallEnds);
}

// Runs `call` on the main thread with WebRTC's signalling thread stalled; whether it
// returned within 0.5 s. One that does not is let through after 2 s (the stall ended),
// so the test goes on.
static BOOL ReturnsAtOnce(void (^call)(void)) {
  __block atomic_int back = 0;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    usleep(2000 * 1000);
    if (!atomic_load(&back)) Unstall();
  });
  NSDate* start = [NSDate date];
  call();
  atomic_store(&back, 1);
  return -[start timeIntervalSinceNow] < 0.5;
}

// A microphone stream as getUserMedia leaves it (FlutterRTCMediaStream.m's fogataOpenMic),
// made here without asking for the permission.
static void MicStream(NSString* streamId, NSString* trackId) {
  RTCPeerConnectionFactory* factory = plugin.peerConnectionFactory;
  RTCMediaStream* stream = [factory mediaStreamWithStreamId:streamId];
  RTCAudioTrack* track = [factory audioTrackWithSource:[factory audioSourceWithConstraints:nil]
                                               trackId:trackId];
  [stream addAudioTrack:track];
  plugin.localTracks[trackId] = [[LocalAudioTrack alloc] initWithTrack:track];
  plugin.localStreams[streamId] = stream;
  // As the plugin knows the streams it opened for the microphone (none before it did).
  if ([plugin respondsToSelector:NSSelectorFromString(@"fogataMicStreams")]) {
    NSMutableDictionary* mic = [plugin valueForKey:@"fogataMicStreams"];
    mic[streamId] = trackId;
  }
  if ([plugin respondsToSelector:NSSelectorFromString(@"fogataAudioStreams")]) {
    NSMutableDictionary* streams = [plugin valueForKey:@"fogataAudioStreams"];
    streams[trackId] = [NSMutableSet setWithObject:streamId];
  }
}

static NSString* Connection(void) {
  Answer* made = Call(@"createPeerConnection", @{@"configuration" : @{}, @"constraints" : @{}});
  Answered(made, 5);
  return [made.value isKindOfClass:[NSDictionary class]] ? made.value[@"peerConnectionId"] : nil;
}

static void OpenGate(void) {
  [[NSFileManager defaultManager] createFileAtPath:gateFile contents:nil attributes:nil];
}
static void CloseGate(void) {
  [[NSFileManager defaultManager] removeItemAtPath:gateFile error:nil];
}

// The microphone's permission, answered here as the system would (none is asked).
static BOOL grantMic = YES;
@implementation AVCaptureDevice (Test)
+ (void)testRequestAccessForMediaType:(AVMediaType)mediaType
                    completionHandler:(void (^)(BOOL granted))handler {
  const BOOL granted = grantMic;
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    handler(granted);
  });
}
@end

// FogataMicSilence, asked by name: there is none in the code before it.
static Class Silence(void) {
  return NSClassFromString(@"FogataMicSilence");
}
static BOOL Silent(void) {
  Class silence = Silence();
  if (silence == nil) return NO;
  BOOL (*silent)(id, SEL) = (BOOL (*)(id, SEL))[silence methodForSelector:@selector(silent)];
  return silent(silence, @selector(silent));
}

// 10 ms of sound as WebRTC's audio processing module hands it to its capture
// post-processing: what the processors there read and write of it.
@interface Buffer : NSObject
@property(nonatomic) size_t frames;
@property(nonatomic) size_t channels;
@end
@implementation Buffer {
  float _samples[2][480];
}
- (instancetype)initWith:(float)value {
  self = [super init];
  _frames = 480;
  _channels = 2;
  for (int c = 0; c < 2; c++)
    for (int i = 0; i < 480; i++) _samples[c][i] = value;
  return self;
}
- (float*)rawBufferForChannel:(size_t)channel {
  return _samples[channel];
}
- (BOOL)all:(float)value {
  for (int c = 0; c < 2; c++)
    for (int i = 0; i < 480; i++)
      if (_samples[c][i] != value) return NO;
  return YES;
}
@end

// A processor added after the silence (as the noise suppression is, at a call's start):
// it writes 0.25 everywhere.
@interface Writer : NSObject <ExternalAudioProcessingDelegate>
@end
@implementation Writer
- (void)audioProcessingInitializeWithSampleRate:(size_t)sampleRateHz channels:(size_t)channels {
}
- (void)audioProcessingProcess:(RTCAudioBuffer*)audioBuffer {
  Buffer* buffer = (Buffer*)audioBuffer;
  for (size_t c = 0; c < buffer.channels; c++)
    for (size_t i = 0; i < buffer.frames; i++) [buffer rawBufferForChannel:c][i] = 0.25f;
}
- (void)audioProcessingRelease {
}
@end

static Writer* writer;

// Whether 10 ms of microphone sound comes out of the module's capture post-processing,
// the adapter the module calls, all zero (a voice of 0.5, a processor after writing 0.25).
static BOOL ZeroedNow(void) {
  AudioProcessingAdapter* adapter = AudioManager.sharedInstance.capturePostProcessingAdapter;
  if (writer == nil) {
    writer = [Writer new];
    [adapter addProcessing:writer];
  }
  Buffer* buffer = [[Buffer alloc] initWith:0.5f];
  [adapter audioProcessingProcess:(RTCAudioBuffer*)buffer];
  return [buffer all:0];
}

// The silence asked as the application asks it: FogataMicSilenceSet, looked up by name in
// the process (dart:ffi's DynamicLibrary.process()), called from another thread; whether
// it was found and returned within a second.
static BOOL SendSilence(BOOL silent, long call) {
  void (*set)(bool, int64_t) = (void (*)(bool, int64_t))dlsym(RTLD_DEFAULT, "FogataMicSilenceSet");
  if (set == NULL) return NO;
  dispatch_semaphore_t done = dispatch_semaphore_create(0);
  dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
    set(silent, call);
    dispatch_semaphore_signal(done);
  });
  return dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_SEC)) == 0;
}

// FogataMicSilenceHold, the same way.
static BOOL SendHold(BOOL held, long call) {
  void (*hold)(bool, int64_t) = (void (*)(bool, int64_t))dlsym(RTLD_DEFAULT, "FogataMicSilenceHold");
  if (hold == NULL) return NO;
  hold(held, call);
  return YES;
}

static RTCRtpSender* SenderOf(NSString* connection, NSString* senderId) {
  for (RTCRtpSender* sender in plugin.peerConnections[connection].senders) {
    if ([sender.senderId isEqualToString:senderId]) return sender;
  }
  return nil;
}

// A connection whose sender sends `trackId` of `streamId`; the sender's id.
static NSString* Sending(NSString* connection, NSString* trackId, NSString* streamId) {
  Answer* added = Call(@"addTrack", @{
    @"peerConnectionId" : connection,
    @"trackId" : trackId,
    @"streamIds" : @[ streamId ]
  });
  Answered(added, 5);
  return [added.value isKindOfClass:[NSDictionary class]] ? added.value[@"senderId"] : nil;
}

static void Free(NSString* connection) {
  Answer* close = Call(@"peerConnectionClose", @{@"peerConnectionId" : connection});
  Answer* gone = Call(@"peerConnectionDispose", @{@"peerConnectionId" : connection});
  Answered(close, 5);
  Answered(gone, 5);
}

static void MuteStalled(void) {
  OpenGate();
  MicStream(@"s3", @"t3");
  NSString* connection = Connection();
  NSString* senderId = Sending(connection, @"t3", @"s3");
  check(senderId != nil && SenderOf(connection, senderId).track != nil,
        "a connection sends the microphone");
  NSString* busy = Connection();
  Stall();
  // The application reads every connection's statistics every 600 ms.
  __block Answer* stats0 = nil;
  check(ReturnsAtOnce(^{
          stats0 = Call(@"getStats", @{@"peerConnectionId" : busy});
        }),
        "stalled signalling: another connection's statistics asked return at once");
  NSDate* muted = [NSDate date];
  const BOOL sent = SendSilence(YES, 0);
  check(sent && Silent() && -[muted timeIntervalSinceNow] < 0.05,
        "stalled signalling: the mute's silence applies within 50 ms");
  check(ZeroedNow(),
        "stalled signalling: the microphone's sound comes out of the module zero");
  __block Answer* mute = nil;
  check(ReturnsAtOnce(^{
          mute = Call(@"rtpSenderReplaceTrack",
                      @{@"peerConnectionId" : connection, @"rtpSenderId" : senderId, @"trackId" : @""});
        }),
        "stalled signalling: the mute's track taken off the sender returns at once");
  Answer* senders = Call(@"getSenders", @{@"peerConnectionId" : connection});
  // Statistics readings of the connection the queue has never wait for it: past four
  // waiting for one reading, answered at once.
  NSMutableArray<Answer*>* readings = [NSMutableArray new];
  for (int i = 0; i < 6; i++) {
    [readings addObject:Call(@"getStats", @{@"peerConnectionId" : connection})];
  }
  Spin(0.3);
  check(mute.count == 0 && senders.count == 0,
        "stalled signalling: the mute answers only after, a call naming its connection waits");
  check(readings[4].count == 1 && readings[5].count == 1 &&
            [readings[5].value isKindOfClass:[FlutterError class]] && readings[0].count == 0,
        "stalled signalling: the readings of the queue's connection wait for no call, past "
        "four answered at once");
  Unstall();
  check(Answered(mute, 5) && mute.value == nil, "the mute answers once the stall ends");
  check(SenderOf(connection, senderId).track == nil, "the sender has no track any more");
  check(Answered(senders, 5) && senders.order > mute.order, "the call that waited runs after it");
  check(Answered(readings[0], 5), "the readings that waited answer after the stall");
  check(Answered(stats0, 5), "the statistics asked during the stall answer after it");
  SendSilence(NO, 0);
  check(!Silent() && !ZeroedNow(), "the unmute lets the microphone's sound through again");
  Free(busy);
  Free(connection);
  Answered(Call(@"trackDispose", @{@"trackId" : @"t3", @"peerConnectionId" : @"local"}), 5);
  Answered(Call(@"streamDispose", @{@"streamId" : @"s3", @"ownerTag" : @"local"}), 5);
}

// The rest of a mute and the agreement after it, with WebRTC's signalling thread stalled:
// a sender's parameters, a channel's direction and an offer return at once on the main
// thread, are answered once the stall ends, in the order asked, the offer's answer told
// late from the signalling thread, and a call naming the connection asked after them
// waits for them.
static void MuteStepsStalled(void) {
  OpenGate();
  MicStream(@"s5", @"t5");
  NSString* connection = Connection();
  NSString* senderId = Sending(connection, @"t5", @"s5");
  Answer* channels = Call(@"getTransceivers", @{@"peerConnectionId" : connection});
  Answered(channels, 5);
  NSArray* transceivers = [channels.value isKindOfClass:[NSDictionary class]]
                              ? channels.value[@"transceivers"]
                              : nil;
  check(senderId != nil && transceivers.count == 1, "a connection with one channel");
  NSString* transceiverId = transceivers.count > 0 ? transceivers[0][@"transceiverId"] : @"";
  Stall();
  // What a mute reads first (the transceivers, the voice channel's current direction) and
  // what a renegotiation reads after each offer or answer (the descriptions), with every
  // other read of a connection's senders, receivers or a channel's direction: none waits on
  // the main thread.
  NSDictionary* names = @{
    @"getTransceivers" : @{@"peerConnectionId" : connection},
    @"rtpTransceiverGetCurrentDirection" :
        @{@"peerConnectionId" : connection, @"transceiverId" : transceiverId},
    @"rtpTransceiverGetDirection" :
        @{@"peerConnectionId" : connection, @"transceiverId" : transceiverId},
    @"getLocalDescription" : @{@"peerConnectionId" : connection},
    @"getRemoteDescription" : @{@"peerConnectionId" : connection},
    @"getSenders" : @{@"peerConnectionId" : connection},
    @"getReceivers" : @{@"peerConnectionId" : connection},
  };
  NSMutableDictionary<NSString*, Answer*>* reads = [NSMutableDictionary new];
  for (NSString* method in names) {
    const BOOL quick = ReturnsAtOnce(^{
      reads[method] = Call(method, names[method]);
    });
    check(quick, [[NSString stringWithFormat:@"stalled signalling: %@ returns at once", method]
                     UTF8String]);
  }
  // A channel added, as a first offer adds them (after the reads above, so they list one).
  __block Answer* added = nil;
  check(ReturnsAtOnce(^{
          added = Call(@"addTransceiver",
                       @{@"peerConnectionId" : connection, @"mediaType" : @"video"});
        }),
        "stalled signalling: addTransceiver returns at once");
  __block Answer* encoding = nil;
  __block Answer* direction = nil;
  __block Answer* offer = nil;
  check(ReturnsAtOnce(^{
          encoding = Call(@"rtpSenderSetParameters", @{
            @"peerConnectionId" : connection,
            @"rtpSenderId" : senderId,
            @"parameters" : @{@"encodings" : @[]}
          });
          direction = Call(@"rtpTransceiverSetDirection", @{
            @"peerConnectionId" : connection,
            @"transceiverId" : transceiverId,
            @"direction" : @"recvonly"
          });
          offer = Call(@"createOffer", @{@"peerConnectionId" : connection, @"constraints" : @{}});
        }),
        "stalled signalling: a sender's parameters, a direction and an offer return at once");
  Answer* senders = Call(@"getSenders", @{@"peerConnectionId" : connection});
  Spin(0.3);
  check(encoding.count == 0 && direction.count == 0 && offer.count == 0 && senders.count == 0,
        "stalled signalling: they answer only after, and a call naming the connection waits");
  Unstall();
  check(Answered(encoding, 5) && [encoding.value isKindOfClass:[NSDictionary class]] &&
            [encoding.value[@"result"] boolValue],
        "the sender's parameters are set once the stall ends");
  check(Answered(direction, 5) && direction.order > encoding.order,
        "the direction answers after the parameters asked before it");
  check(Answered(offer, 5) && [offer.value isKindOfClass:[NSDictionary class]] &&
            [offer.value[@"sdp"] length] > 0,
        "the offer is answered, from the signalling thread");
  check(Answered(senders, 5) && senders.order > direction.order,
        "the call that waited runs after them");
  check(Answered(added, 5) && [added.value isKindOfClass:[NSDictionary class]] &&
            [added.value[@"transceiverId"] isKindOfClass:[NSString class]],
        "the channel added during the stall is answered after it");
  BOOL allRead = YES;
  for (NSString* method in reads) allRead = allRead && Answered(reads[method], 5);
  check(allRead, "the reads asked during the stall answer after it");
  check([reads[@"getTransceivers"].value isKindOfClass:[NSDictionary class]] &&
            ((NSArray*)reads[@"getTransceivers"].value[@"transceivers"]).count == 1,
        "the transceivers read during the stall are listed");
  if ([offer.value isKindOfClass:[NSDictionary class]]) {
    Answer* set = Call(@"setLocalDescription",
                       @{@"peerConnectionId" : connection, @"description" : offer.value});
    check(Answered(set, 5) && set.value == nil, "the offer is set as the local description");
  }
  Free(connection);
  Answered(Call(@"trackDispose", @{@"trackId" : @"t5", @"peerConnectionId" : @"local"}), 5);
  Answered(Call(@"streamDispose", @{@"streamId" : @"s5", @"ownerTag" : @"local"}), 5);
}

static void SignallingStalled(void) {
  OpenGate();
  // An audio track's dispose.
  MicStream(@"s1", @"t1");
  RTCMediaStream* s1 = plugin.localStreams[@"s1"];
  Stall();
  __block Answer* dispose = nil;
  check(ReturnsAtOnce(^{
          dispose = Call(@"trackDispose", @{@"trackId" : @"t1", @"peerConnectionId" : @"local"});
        }),
        "stalled signalling: an audio track's dispose returns at once");
  Spin(0.3);
  check(dispose.count == 0, "stalled signalling: the track's dispose answers only after");
  check(plugin.localTracks[@"t1"] != nil, "stalled signalling: the track stays listed until then");
  Unstall();
  check(Answered(dispose, 5), "stalled signalling: the track's dispose answers once it ends");
  check(plugin.localTracks[@"t1"] == nil, "the disposed track is no longer listed");
  check(s1.audioTracks.count == 0, "the disposed track is out of its stream: nothing sends it");

  // A microphone stream's dispose.
  Stall();
  __block Answer* streamGone = nil;
  check(ReturnsAtOnce(^{
          streamGone = Call(@"streamDispose", @{@"streamId" : @"s1", @"ownerTag" : @"local"});
        }),
        "stalled signalling: a microphone stream's dispose returns at once");
  Spin(0.3);
  check(streamGone.count == 0, "stalled signalling: the stream's dispose answers only after");
  Unstall();
  check(Answered(streamGone, 5), "stalled signalling: the stream's dispose answers once it ends");
  check(plugin.localStreams[@"s1"] == nil, "the disposed stream is no longer listed");
  s1 = nil;

  // A connection's close, then its dispose.
  NSString* connection = Connection();
  check(connection != nil, "a connection is made");
  Stall();
  __block Answer* close = nil;
  check(ReturnsAtOnce(^{
          close = Call(@"peerConnectionClose", @{@"peerConnectionId" : connection});
        }),
        "stalled signalling: a connection's close returns at once");
  Spin(0.3);
  check(close.count == 0, "stalled signalling: the close answers only after");
  Unstall();
  check(Answered(close, 5), "stalled signalling: the close answers once it ends");
  Answer* gone = Call(@"peerConnectionDispose", @{@"peerConnectionId" : connection});
  check(Answered(gone, 5), "the closed connection's dispose answers");
  check(plugin.peerConnections[connection] == nil, "the disposed connection is no longer listed");
}

// The plugin's own test hold of WebRTC's signalling thread (FOGATA_TEST_HOLD_SIGNALLING):
// a connection's close holds it, as a close that stalls in WebRTC, and meanwhile a new
// connection (every first offer or answer, a voice connected anew, a call's start), and a
// mute's or renegotiation's calls on another connection, return at once on the main
// thread and answer once the hold ends. Should one wait, the hold is let go after 3 s so
// the test goes on.
static void HeldSignalling(void) {
  OpenGate();
  NSString* holdFile = [gateFile stringByAppendingString:@"-signalling"];
  [[NSFileManager defaultManager] removeItemAtPath:holdFile error:nil];
  MicStream(@"s6", @"t6");
  NSString* other = Connection();
  NSString* senderId = Sending(other, @"t6", @"s6");
  NSString* closing = Connection();
  check(other != nil && senderId != nil && closing != nil, "two connections, one sending");
  setenv("FOGATA_TEST_HOLD_SIGNALLING", holdFile.UTF8String, 1);
  __block atomic_int done = 0;
  dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 3 * NSEC_PER_SEC),
                 dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
                   if (!atomic_load(&done)) {
                     [[NSFileManager defaultManager] createFileAtPath:holdFile
                                                             contents:nil
                                                           attributes:nil];
                   }
                 });
  Answer* close = Call(@"peerConnectionClose", @{@"peerConnectionId" : closing});
  // The close's job has asked its offer, whose answer now holds the signalling thread.
  Spin(0.5);
  __block Answer* made = nil;
  check(ReturnsAtOnce(^{
          made = Call(@"createPeerConnection", @{@"configuration" : @{}, @"constraints" : @{}});
        }),
        "held signalling: createPeerConnection returns at once");
  __block Answer* channels = nil;
  __block Answer* added = nil;
  __block Answer* encoding = nil;
  check(ReturnsAtOnce(^{
          channels = Call(@"getTransceivers", @{@"peerConnectionId" : other});
          added = Call(@"addTransceiver", @{@"peerConnectionId" : other, @"mediaType" : @"video"});
          encoding = Call(@"rtpSenderSetParameters", @{
            @"peerConnectionId" : other,
            @"rtpSenderId" : senderId,
            @"parameters" : @{@"encodings" : @[]}
          });
        }),
        "held signalling: a mute's and a renegotiation's calls on another connection return "
        "at once");
  Spin(0.3);
  check(close.count == 0 && made.count == 0 && encoding.count == 0 && channels.count == 0 &&
            added.count == 0,
        "held signalling: the close, the new connection, the transceivers, the channel added "
        "and the parameters answer only after");
  atomic_store(&done, 1);
  [[NSFileManager defaultManager] createFileAtPath:holdFile contents:nil attributes:nil];
  check(Answered(close, 5), "held signalling: the close answers once the hold ends");
  check(Answered(made, 5) && [made.value isKindOfClass:[NSDictionary class]] &&
            [made.value[@"peerConnectionId"] isKindOfClass:[NSString class]],
        "held signalling: the new connection is made and listed once the hold ends");
  check(Answered(channels, 5) && Answered(added, 5) && Answered(encoding, 5) &&
            [encoding.value isKindOfClass:[NSDictionary class]] &&
            [encoding.value[@"result"] boolValue],
        "held signalling: the other connection's calls answer once the hold ends");
  unsetenv("FOGATA_TEST_HOLD_SIGNALLING");
  [[NSFileManager defaultManager] removeItemAtPath:holdFile error:nil];
  Answered(Call(@"peerConnectionDispose", @{@"peerConnectionId" : closing}), 5);
  if ([made.value isKindOfClass:[NSDictionary class]]) Free(made.value[@"peerConnectionId"]);
  Free(other);
  Answered(Call(@"trackDispose", @{@"trackId" : @"t6", @"peerConnectionId" : @"local"}), 5);
  Answered(Call(@"streamDispose", @{@"streamId" : @"s6", @"ownerTag" : @"local"}), 5);
}

static void Gated(void) {
  CloseGate();
  // Releases held: the track's dispose, then its stream's.
  MicStream(@"s2", @"t2");
  Answer* dispose = Call(@"trackDispose", @{@"trackId" : @"t2", @"peerConnectionId" : @"local"});
  Answer* streamGone = Call(@"streamDispose", @{@"streamId" : @"s2", @"ownerTag" : @"local"});
  // The microphone opened again and an input chosen meanwhile: answered.
  Answer* reopened =
      Call(@"getUserMedia", @{@"constraints" : @{@"audio" : @{}, @"video" : @NO}});
  check(Answered(reopened, 5),
        "releases held: the microphone opened again (getUserMedia) answers meanwhile");
  NSString* newStream = [reopened.value isKindOfClass:[NSDictionary class]]
                            ? reopened.value[@"streamId"]
                            : nil;
  NSArray* newTracks = [reopened.value isKindOfClass:[NSDictionary class]]
                           ? reopened.value[@"audioTracks"]
                           : nil;
  check(newStream != nil && plugin.localStreams[newStream] != nil && newTracks.count == 1 &&
            plugin.localTracks[newTracks[0][@"id"]] != nil,
        "the microphone opened again is listed, with its track");
  // A stream the track's dispose does not hold: a call naming it answers meanwhile.
  if (newStream != nil) {
    check(Answered(Call(@"mediaStreamGetTracks", @{@"streamId" : newStream}), 5),
          "releases held: a call naming a stream the dispose does not hold answers");
  }
  Spin(0.3);
  check(dispose.count == 0 && streamGone.count == 0, "releases held: the releases wait");
  // An id listed again meanwhile stays.
  LocalAudioTrack* again = [[LocalAudioTrack alloc] initWithTrack:(RTCAudioTrack*)[plugin.localTracks[@"t2"] track]];
  plugin.localTracks[@"t2"] = again;

  // A connection's close held: calls naming it wait, a mute does not, nor another
  // connection's mute.
  NSString* other = Connection();
  NSString* otherSender =
      newStream != nil ? Sending(other, newTracks[0][@"id"], newStream) : nil;
  NSString* connection = Connection();
  Answer* close = Call(@"peerConnectionClose", @{@"peerConnectionId" : connection});
  Answer* stats = Call(@"getStats", @{@"peerConnectionId" : connection});
  Answer* gone = Call(@"peerConnectionDispose", @{@"peerConnectionId" : connection});
  Answer* mute = Call(@"mediaStreamTrackSetEnable",
                      @{@"trackId" : @"none", @"enabled" : @NO, @"peerConnectionId" : connection});
  check(Answered(mute, 1), "releases held: a mute answers at once");
  Answer* otherMute =
      Call(@"rtpSenderReplaceTrack",
           @{@"peerConnectionId" : other, @"rtpSenderId" : otherSender ?: @"", @"trackId" : @""});
  check(otherSender != nil && Answered(otherMute, 5) && otherMute.value == nil &&
            SenderOf(other, otherSender).track == nil,
        "releases held: another connection's mute takes the track off its sender meanwhile");
  Spin(0.3);
  check(close.count == 0 && gone.count == 0,
        "releases held: the close and the calls naming its connection wait");
  check(stats.count == 1 && [stats.value isKindOfClass:[FlutterError class]],
        "releases held: a statistics reading of the connection being closed answers at once");
  check(plugin.peerConnections[connection] != nil, "the connection stays listed until closed");

  OpenGate();
  check(Answered(gone, 5), "the gate open: everything held answers");
  // The stream's dispose names the stream the track's dispose holds: it waits for it on
  // the main thread, and goes to the release queue after it (behind the close, asked
  // meanwhile).
  check(dispose.order < streamGone.order && close.order < gone.order,
        "the releases and the calls that waited answer in the order asked");
  check(plugin.localTracks[@"t2"] == again, "an id listed again meanwhile stays");
  check(plugin.localStreams[@"s2"] == nil, "the released stream is no longer listed");
  check(plugin.peerConnections[connection] == nil, "the disposed connection is no longer listed");
  [plugin.localTracks removeObjectForKey:@"t2"];
  Free(other);
  if (newStream != nil) {
    Answer* t = Call(@"trackDispose",
                     @{@"trackId" : newTracks[0][@"id"], @"peerConnectionId" : @"local"});
    Answer* s = Call(@"streamDispose", @{@"streamId" : newStream, @"ownerTag" : @"local"});
    check(Answered(t, 5) && Answered(s, 5) && plugin.localStreams[newStream] == nil &&
              plugin.localTracks[newTracks[0][@"id"]] == nil,
          "the microphone opened again is let go of");
  }
}

static void Refused(void) {
  OpenGate();
  grantMic = NO;
  const NSUInteger streams = plugin.localStreams.count;
  const NSUInteger tracks = plugin.localTracks.count;
  Answer* refused =
      Call(@"getUserMedia", @{@"constraints" : @{@"audio" : @{}, @"video" : @NO}});
  check(Answered(refused, 5) && [refused.value isKindOfClass:[FlutterError class]] &&
            [((FlutterError*)refused.value).code isEqualToString:@"Error DOMException"] &&
            [((FlutterError*)refused.value).message isEqualToString:@"NotAllowedError"],
        "the permission refused: getUserMedia answers NotAllowedError");
  check(plugin.localStreams.count == streams && plugin.localTracks.count == tracks,
        "the permission refused: nothing is listed");
  grantMic = YES;
}

static void Calls(void) {
  OpenGate();
  Answered(Call(@"fogataNewCall", @{@"call" : @5}), 5);
  SendSilence(YES, 5);
  check(Silent(), "call 5 muted: silent");
  Answered(Call(@"fogataCallEnded", @{@"call" : @4}), 5);
  check(Silent(), "a late end of call 4 leaves call 5's silence");
  SendSilence(NO, 4);
  check(Silent(), "a change for call 4 leaves call 5's silence");
  CloseGate();
  Answer* choice = Call(@"selectAudioInput", @{@"deviceId" : @"no such input"});
  Answered(Call(@"fogataCallEnded", @{@"call" : @4}), 5);
  OpenGate();
  check(Answered(choice, 5) && [choice.value isKindOfClass:[FlutterError class]],
        "a late end of call 4 leaves call 5's input choice carried out");
  // Call 6 mutes before its start is told, while call 5 still is the current one.
  SendSilence(NO, 5);
  SendSilence(YES, 6);
  check(!Silent(), "a mute for call 6 before its start waits for it");
  Answered(Call(@"fogataCallEnded", @{@"call" : @5}), 5);
  check(!Silent(), "call 5's end lifts nothing and sets nothing");
  Answered(Call(@"fogataNewCall", @{@"call" : @6}), 5);
  check(Silent(), "call 6's start applies the mute asked before it");
  Answered(Call(@"fogataCallEnded", @{@"call" : @6}), 5);
  check(Silent(), "call 6's end leaves its silence (lifted by the application)");
  SendSilence(NO, 6);
  check(!Silent(), "with no call told, the change applies");
  check(atomic_load(&askedTaskQueue) == 0, "the engine's background task queue is never asked");
  // Call 10 muted ends with a close hung: it holds the silence; call 11 starts unmuted
  // meanwhile and stays silent until call 10's close is done.
  Answered(Call(@"fogataNewCall", @{@"call" : @10}), 5);
  SendSilence(YES, 10);
  check(SendHold(YES, 10), "a call that stops holds the silence");
  SendSilence(NO, 10);
  Answered(Call(@"fogataCallEnded", @{@"call" : @10}), 5);
  Answered(Call(@"fogataNewCall", @{@"call" : @11}), 5);
  SendSilence(NO, 11);
  check(Silent(), "a later call unmuted stays silent while an earlier one's close hangs");
  SendHold(NO, 10);
  check(!Silent(), "once that close is done, the later call's own wish applies");
  Answered(Call(@"fogataCallEnded", @{@"call" : @11}), 5);
  SendSilence(YES, 3);
  check(!Silent(), "with no call told, a change for a call older than the latest is ignored");
}

// Readings of one connection's statistics while WebRTC's signalling thread is stalled: a
// few wait for the one being read, the others are answered at once; all once it ends.
static void StatsBounded(void) {
  OpenGate();
  NSString* connection = Connection();
  Stall();
  NSMutableArray<Answer*>* readings = [NSMutableArray new];
  for (int i = 0; i < 7; i++) {
    [readings addObject:Call(@"getStats", @{@"peerConnectionId" : connection})];
  }
  Spin(0.3);
  int now = 0;
  for (Answer* a in readings) now += a.count;
  check(now == 3, "stalled signalling: readings past the four that wait are answered at once");
  Unstall();
  BOOL all = YES;
  for (Answer* a in readings) all = all && Answered(a, 5);
  check(all, "every reading is answered once the stall ends");
  Free(connection);
}

// A reading of a connection whose close hangs (stalled in WebRTC) is told it is gone as
// the close starts, and one asked during the close, however late, is answered at once,
// the close still waiting.
static void StatsOfHungClose(void) {
  OpenGate();
  NSString* connection = Connection();
  Stall();
  Answer* reading = Call(@"getStats", @{@"peerConnectionId" : connection});
  Spin(0.3);
  check(reading.count == 0, "a reading waits while stalled");
  Answer* close = Call(@"peerConnectionClose", @{@"peerConnectionId" : connection});
  check(Answered(reading, 1) && [reading.value isKindOfClass:[FlutterError class]] &&
            close.count == 0,
        "the reading of a connection whose close hangs is told it is gone as the close starts");
  Spin(1);
  Answer* late = Call(@"getStats", @{@"peerConnectionId" : connection});
  check(Answered(late, 1) && [late.value isKindOfClass:[FlutterError class]] &&
            close.count == 0,
        "a reading asked during a close that hangs is answered at once");
  Unstall();
  check(Answered(close, 5), "the close answers once the stall ends");
  Answered(Call(@"peerConnectionDispose", @{@"peerConnectionId" : connection}), 5);
}

static void Stale(void) {
  OpenGate();
  Answer* now = Call(@"selectAudioInput", @{@"deviceId" : @"no such input"});
  check(Answered(now, 5) && [now.value isKindOfClass:[FlutterError class]],
        "an input not found is answered so");
  CloseGate();
  Answer* late = Call(@"selectAudioInput", @{@"deviceId" : @"no such input"});
  Answered(Call(@"fogataNewCall", @{@"call" : @9001}), 5);
  OpenGate();
  check(Answered(late, 5) && late.value == nil,
        "an input chosen in one call and reached in the next is not carried out");
  Answered(Call(@"fogataCallEnded", @{@"call" : @9001}), 5);
  // "local" names no connection: nothing is ever held under it.
  if ([plugin respondsToSelector:NSSelectorFromString(@"fogataNamesOf:")]) {
    NSArray* (*names)(id, SEL, FlutterMethodCall*) = (NSArray * (*)(id, SEL, FlutterMethodCall*))
        [plugin methodForSelector:NSSelectorFromString(@"fogataNamesOf:")];
    NSArray* named = names(plugin, NSSelectorFromString(@"fogataNamesOf:"),
                           [FlutterMethodCall methodCallWithMethodName:@"trackDispose"
                                                             arguments:@{
                                                               @"trackId" : @"x",
                                                               @"peerConnectionId" : @"local"
                                                             }]);
    check(named.count == 0, "\"local\" names no connection");
  }
}

// The picker's lists (FlutterRTCDesktopCapturer.m), each the only holder of one here.
extern RTCDesktopMediaList* _window;
extern RTCDesktopMediaList* _screen;
static atomic_int endedOff = 0, endedOn = 0;

// In place of a list whose thread is busy: its end takes a second.
@interface SlowList : NSObject
@end
@implementation SlowList
- (void)dealloc {
  sleep(1);
  atomic_fetch_add([NSThread isMainThread] ? &endedOn : &endedOff, 1);
}
@end

static void ListsForgotten(void) {
  @autoreleasepool {
    _window = (RTCDesktopMediaList*)[SlowList new];
    _screen = (RTCDesktopMediaList*)[SlowList new];
  }
  check(ReturnsAtOnce(^{
          Call(@"fogataForgetSources", nil);
        }),
        "the picker's lists forgotten do not hold the main thread");
  check(_window == nil && _screen == nil, "the picker's lists are gone at once");
  check(RunUntil(10, ^{
          return (BOOL)(atomic_load(&endedOff) == 2);
        }) && atomic_load(&endedOn) == 0,
        "the picker's lists end off the main thread");
}

int main(void) {
  @autoreleasepool {
    gateFile = [NSTemporaryDirectory()
        stringByAppendingPathComponent:[NSString stringWithFormat:@"fogata-gate-%d", getpid()]];
    setenv("FOGATA_TEST_STALL", "trackDispose,streamDispose,peerConnectionClose,selectAudioInput",
           1);
    method_exchangeImplementations(
        class_getClassMethod([AVCaptureDevice class],
                             @selector(requestAccessForMediaType:completionHandler:)),
        class_getClassMethod([AVCaptureDevice class],
                             @selector(testRequestAccessForMediaType:completionHandler:)));
    setenv("FOGATA_TEST_STALL_RELEASE", gateFile.UTF8String, 1);
    OpenGate();
    Messenger* messenger = [Messenger new];
    Registrar* registrar = [Registrar new];
    FlutterMethodChannel* channel = [FlutterMethodChannel methodChannelWithName:@"test"
                                                                binaryMessenger:messenger];
    plugin = [[FlutterWebRTCPlugin alloc] initWithChannel:channel
                                                registrar:registrar
                                                messenger:messenger
                                             withTextures:registrar];
    check(Answered(Call(@"initialize", @{@"options" : @{}}), 10), "the plugin starts");
    quiet = [Quiet new];
    RTCConfiguration* configuration = [RTCConfiguration new];
    configuration.sdpSemantics = RTCSdpSemanticsUnifiedPlan;
    RTCMediaConstraints* none = [[RTCMediaConstraints alloc] initWithMandatoryConstraints:@{}
                                                                   optionalConstraints:@{}];
    staller = [plugin.peerConnectionFactory peerConnectionWithConfiguration:configuration
                                                                constraints:none
                                                                   delegate:quiet];
    SignallingStalled();
    MuteStalled();
    MuteStepsStalled();
    HeldSignalling();
    Gated();
    Refused();
    Calls();
    StatsBounded();
    StatsOfHungClose();
    Stale();
    ListsForgotten();
    [staller close];
    OpenGate();
    [[NSFileManager defaultManager] removeItemAtPath:gateFile error:nil];
  }
  printf(failed ? "audio_lanes_test: FAILED\n" : "audio_lanes_test: all passed\n");
  fflush(stdout);
  _exit(failed);
}
