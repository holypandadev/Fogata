// The macOS plugin's microphone releases off the main thread (FogataAudioLanes.h), with
// the whole plugin and WebRTC's framework, no Flutter engine and no window:
// - WebRTC's signalling thread really stalled (an offer's answer that does not return):
//   an audio track's dispose, a microphone stream's dispose and a connection's close each
//   return at once on the main thread, answered only once the stall ends, and then gone;
// - the test gate (FOGATA_TEST_STALL) holding the releases: the microphone opened again
//   and an input chosen are answered meanwhile; calls naming a connection being closed
//   wait, and run in order after it, as a stream's dispose waits for its track's; an id
//   listed again meanwhile stays.
// Built with ThreadSanitizer by run_tests.sh, which fails on any data race it reports.
#import <Foundation/Foundation.h>
#import <WebRTC/WebRTC.h>

#include <stdatomic.h>
#include <unistd.h>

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

@interface Messenger : NSObject <FlutterBinaryMessenger>
@end
@implementation Messenger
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

static void Gated(void) {
  CloseGate();
  // Releases held: the track's dispose, then its stream's.
  MicStream(@"s2", @"t2");
  Answer* dispose = Call(@"trackDispose", @{@"trackId" : @"t2", @"peerConnectionId" : @"local"});
  Answer* streamGone = Call(@"streamDispose", @{@"streamId" : @"s2", @"ownerTag" : @"local"});
  // The microphone opened again and an input chosen meanwhile: answered.
  Answer* reopened = [Answer new];
  if ([plugin respondsToSelector:@selector(fogataOpenMic:result:)]) {
    [plugin fogataOpenMic:@{@"audio" : @{}}
                   result:^(id value) {
                     reopened.value = value;
                     reopened.count++;
                   }];
  }
  check(Answered(reopened, 5),
        "releases held: the microphone opened again answers meanwhile");
  NSString* newStream = [reopened.value isKindOfClass:[NSDictionary class]]
                            ? reopened.value[@"streamId"]
                            : nil;
  NSArray* newTracks = [reopened.value isKindOfClass:[NSDictionary class]]
                           ? reopened.value[@"audioTracks"]
                           : nil;
  check(newStream != nil && plugin.localStreams[newStream] != nil && newTracks.count == 1 &&
            plugin.localTracks[newTracks[0][@"id"]] != nil,
        "the microphone opened again is listed, with its track");
  Answer* input = Call(@"selectAudioInput", @{@"deviceId" : @"no such input"});
  check(Answered(input, 5), "releases held: an input chosen answers meanwhile");
  Spin(0.3);
  check(dispose.count == 0 && streamGone.count == 0, "releases held: the releases wait");
  // An id listed again meanwhile stays.
  LocalAudioTrack* again = [[LocalAudioTrack alloc] initWithTrack:(RTCAudioTrack*)[plugin.localTracks[@"t2"] track]];
  plugin.localTracks[@"t2"] = again;

  // A connection's close held: calls naming it wait, a mute does not.
  NSString* connection = Connection();
  Answer* close = Call(@"peerConnectionClose", @{@"peerConnectionId" : connection});
  Answer* stats = Call(@"getStats", @{@"peerConnectionId" : connection});
  Answer* gone = Call(@"peerConnectionDispose", @{@"peerConnectionId" : connection});
  Answer* mute = Call(@"mediaStreamTrackSetEnable",
                      @{@"trackId" : @"none", @"enabled" : @NO, @"peerConnectionId" : connection});
  check(Answered(mute, 1), "releases held: a mute answers at once");
  Spin(0.3);
  check(close.count == 0 && stats.count == 0 && gone.count == 0,
        "releases held: the close and the calls naming its connection wait");
  check(plugin.peerConnections[connection] != nil, "the connection stays listed until closed");

  OpenGate();
  check(Answered(gone, 5) && Answered(stats, 5), "the gate open: everything held answers");
  // The stream's dispose names the stream the track's dispose holds: it waits for it on
  // the main thread, and goes to the release queue after it (behind the close, asked
  // meanwhile).
  check(dispose.order < streamGone.order && close.order < stats.order &&
            close.order < gone.order,
        "the releases and the calls that waited answer in the order asked");
  check(plugin.localTracks[@"t2"] == again, "an id listed again meanwhile stays");
  check(plugin.localStreams[@"s2"] == nil, "the released stream is no longer listed");
  check(plugin.peerConnections[connection] == nil, "the disposed connection is no longer listed");
  [plugin.localTracks removeObjectForKey:@"t2"];
  if (newStream != nil) {
    Answer* t = Call(@"trackDispose",
                     @{@"trackId" : newTracks[0][@"id"], @"peerConnectionId" : @"local"});
    Answer* s = Call(@"streamDispose", @{@"streamId" : newStream, @"ownerTag" : @"local"});
    check(Answered(t, 5) && Answered(s, 5) && plugin.localStreams[newStream] == nil &&
              plugin.localTracks[newTracks[0][@"id"]] == nil,
          "the microphone opened again is let go of");
  }
}

int main(void) {
  @autoreleasepool {
    gateFile = [NSTemporaryDirectory()
        stringByAppendingPathComponent:[NSString stringWithFormat:@"fogata-gate-%d", getpid()]];
    setenv("FOGATA_TEST_STALL", "trackDispose,streamDispose,peerConnectionClose", 1);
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
    Gated();
    [staller close];
    OpenGate();
    [[NSFileManager defaultManager] removeItemAtPath:gateFile error:nil];
  }
  printf(failed ? "audio_lanes_test: FAILED\n" : "audio_lanes_test: all passed\n");
  fflush(stdout);
  _exit(failed);
}
