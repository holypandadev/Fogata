#import <Foundation/Foundation.h>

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
// Each change names the call it is for (the application's call number, as FogataPlayout's
// newCall: and callEnded:): a call's start lets the sound through, its end too unless
// another call began meanwhile, and a change for a call that is not the current one (one
// still stopping while the next began) changes nothing. With no call told (0), a change for
// any call applies. Any thread.
@interface FogataMicSilence : NSObject

// Adds the processor to the module's capture post-processing, last, where it stays.
+ (void)install;

+ (void)newCall:(long)number;
+ (void)callEnded:(long)number;
+ (void)setSilent:(BOOL)silent forCall:(long)number;

// Whether it is silent now; the call told current (0: none).
+ (BOOL)silent;
+ (long)currentCall;

// What the processor does to one channel of 10 ms: zeroes it while silent. For tests.
+ (void)apply:(float*)samples frames:(size_t)frames;

@end

NS_ASSUME_NONNULL_END
