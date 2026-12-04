#import <Foundation/Foundation.h>
#include <stdbool.h>
#include <stdint.h>

NS_ASSUME_NONNULL_BEGIN

// A mute's hold on the microphone that waits for nothing of WebRTC's (macOS). A mute takes
// the microphone's track off every sender (rtpSenderReplaceTrack with none), a call that
// waits for WebRTC's signalling thread: while that thread is held (a close stalled in it),
// the senders went on sending the voice until it ended. Silent, every 10 ms of microphone
// sound the audio processing module hands to its capture post-processing (after echo
// cancelling and gain control, before encoding) is made zero on WebRTC's audio thread,
// after every other processor there (AudioProcessingAdapter's last processing), so nothing
// of the voice goes out from the next 10 ms, whatever the senders wait for. The
// application's own screen sound has a processing module of its own and is not touched.
//
// The application asks it through FogataMicSilenceSet below, a C function it calls
// directly (dart:ffi), on its own thread: no platform channel, so it waits for no call the
// main thread is busy with (macOS's engine has no channel off the main thread).
//
// Each change names the call it is for (the application's call number, as FogataPlayout's
// newCall: and callEnded:). A change for the current call, or for the latest call seen
// with none told, applies at once; one for a later call (asked before that call's start
// was told) waits for that start (newCall:); one for a call older than the latest seen
// changes nothing. A call's start or end lifts nothing by itself: the application lets the
// sound through when it unmutes, and at a call's end once nothing it sent can still send.
// A call that ended with steps still hung (a close stalled in WebRTC) holds the silence
// (hold:forCall:) until they are done: meanwhile no later call lifts it, as that call's
// connections may still send whatever the microphone records. Any thread.
@interface FogataMicSilence : NSObject

// Adds the processor to the module's capture post-processing, last, where it stays.
+ (void)install;

+ (void)newCall:(long)number;
+ (void)callEnded:(long)number;
+ (void)setSilent:(BOOL)silent forCall:(long)number;
+ (void)hold:(BOOL)held forCall:(long)number;

// Whether it is silent now; the call told current (0: none).
+ (BOOL)silent;
+ (long)currentCall;

// What the processor does to one channel of 10 ms: zeroes it while silent. For tests.
+ (void)apply:(float*)samples frames:(size_t)frames;

@end

NS_ASSUME_NONNULL_END

#ifdef __cplusplus
extern "C" {
#endif
// +setSilent:forCall:, for the application's dart:ffi (looked up by name in the process).
__attribute__((visibility("default"), used)) void FogataMicSilenceSet(bool silent,
                                                                       int64_t call);
// +hold:forCall:, the same way.
__attribute__((visibility("default"), used)) void FogataMicSilenceHold(bool held,
                                                                        int64_t call);
// +silent, the same way (the application's own checks).
__attribute__((visibility("default"), used)) bool FogataMicSilenceIsSilent(void);
#ifdef __cplusplus
}
#endif
