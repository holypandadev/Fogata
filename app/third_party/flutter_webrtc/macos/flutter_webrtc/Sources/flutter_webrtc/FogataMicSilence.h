#import <Foundation/Foundation.h>

NS_ASSUME_NONNULL_BEGIN

// A mute's hold on the microphone that waits for nothing of WebRTC's (macOS). A mute takes
// the microphone's track off every sender (rtpSenderReplaceTrack with none), a call that
// waits for WebRTC's signalling thread: while that thread is held (a close stalled in it),
// the senders went on sending the voice until it ended. Silent, every 10 ms of microphone
// sound the audio processing module hands to its capture post-processing (after echo
// cancelling and gain control, before encoding) is made zero on WebRTC's audio thread, so
// nothing of the voice goes out from the next 10 ms, whatever the senders wait for. The
// application's own screen sound has a processing module of its own and is not touched.
@interface FogataMicSilence : NSObject

// Silent or not; the first call adds the processor to the module's capture
// post-processing, where it stays. Any thread.
+ (void)setSilent:(BOOL)silent;

// Whether it is silent now. Any thread.
+ (BOOL)silent;

// What the processor does to one channel of 10 ms: zeroes it while silent. For tests.
+ (void)apply:(float*)samples frames:(size_t)frames;

@end

NS_ASSUME_NONNULL_END
