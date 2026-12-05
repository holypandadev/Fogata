#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

// The microphone's calls off the main thread (macOS), as AudioWorker does on Linux and
// Windows (common/cpp/include/fogata_audio_worker.h). WebRTC's Objective-C objects wait in
// each of these calls for its signalling thread, which waits for its worker thread, where
// the audio device is driven: opening the microphone (the stream, the source, the track,
// the input chosen), letting go of an audio track or stream (taking the track out of its
// streams, the last hold of either) and closing a connection. One of them stalled froze
// the window, every later call waiting behind it.
//
// Two serial queues (a third for a sender's track and a fourth for statistics, below), each running its jobs one after the other in the order asked: one
// opens (getUserMedia's microphone, selectAudioInput), one lets go (an audio track's or a
// microphone stream's dispose, a connection's close), so a close that stalls holds up no
// microphone opened after it, while the releases keep their order among themselves.
// A job changes no map of the plugin's: it posts what it made to the main thread, which
// changes the maps there, answers, and gives back what it borrowed with -letGoOf:, so
// the last hold of a track, stream or connection is let go of on the release queue.
//
// While the release queue has a stream or a connection (-hold:), a method call naming it
// waits on the main thread (-park:names:), and so does every later call naming what a
// waiting call names; each runs again, in the order asked, once everything it names is
// given back (-giveBack:).
//
// For tests only, FOGATA_TEST_STALL=<method>[,<method>...] holds the named jobs before
// their call until the file FOGATA_TEST_STALL_RELEASE names exists (looked for every
// 20 ms, with no deadline): a stalled call as WebRTC gives one, with every later job of
// the same queue waiting behind it. Not built into the release build (FOGATA_NO_TEST_HOOKS,
// set by flutter_webrtc.podspec).
@interface FogataAudioLanes : NSObject

// The test gate is read from the environment here.
- (instancetype)init;

// Runs `job` on the queue that opens, after every job asked of it before. `name` is the
// plugin call's, for the test gate. Any thread.
- (void)open:(NSString*)name job:(dispatch_block_t)job;

// Runs `job` on the queue that lets go, as -open:job:.
- (void)release:(NSString*)name job:(dispatch_block_t)job;

// Runs `job` on a third queue, for a sender's track changed (a mute: the track taken off
// every sender), as -open:job:: such a change waits behind no open and no release.
- (void)senders:(NSString*)name job:(dispatch_block_t)job;

// Runs `job` on a fourth queue, for a connection's statistics read, as -open:job:.
- (void)stats:(NSString*)name job:(dispatch_block_t)job;

// Empties `kept` on the queue that lets go, after every job asked of it before: what it
// held goes there unless something else still holds it. The caller keeps no other hold
// of what it held (none in an autorelease pool either).
- (void)letGoOf:(NSMutableArray*)kept;

// Main thread only: `names` (streams, connections) are the release queue's until given
// back. A name can be held more than once; it is free once each hold is given back.
- (void)hold:(NSArray<NSString*>*)names;
- (void)giveBack:(NSArray<NSString*>*)names;

// Main thread only: whether a call naming `names` must wait, as it names something held
// or named by a call still waiting; then `run` is kept, and run on the main thread once
// it need not wait (it asks again then).
- (BOOL)park:(dispatch_block_t)run names:(NSArray<NSString*>*)names;

// Main thread only, for tests: how many calls wait.
@property(nonatomic, readonly) NSUInteger parked;

@end

NS_ASSUME_NONNULL_END
