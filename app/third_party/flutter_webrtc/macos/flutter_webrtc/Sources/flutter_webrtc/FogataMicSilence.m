#import "FogataMicSilence.h"

#import <stdatomic.h>
#include <string.h>

#import "AudioManager.h"
#import "AudioProcessingAdapter.h"

static atomic_bool gFogataMicSilent;
static atomic_long gFogataMicCall;

@interface FogataMicSilenceProcessor : NSObject <ExternalAudioProcessingDelegate>
@end

@implementation FogataMicSilenceProcessor

- (void)audioProcessingInitializeWithSampleRate:(size_t)sampleRateHz channels:(size_t)channels {
}

- (void)audioProcessingProcess:(RTC_OBJC_TYPE(RTCAudioBuffer) *)audioBuffer {
  if (!atomic_load_explicit(&gFogataMicSilent, memory_order_relaxed)) return;
  const size_t frames = audioBuffer.frames;
  for (size_t i = 0; i < audioBuffer.channels; i++) {
    [FogataMicSilence apply:[audioBuffer rawBufferForChannel:i] frames:frames];
  }
}

- (void)audioProcessingRelease {
}

@end

@implementation FogataMicSilence

+ (void)install {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    [AudioManager.sharedInstance.capturePostProcessingAdapter
        setLastProcessing:[FogataMicSilenceProcessor new]];
  });
}

// The changes one at a time (the call they are for read with the change), from any thread.
+ (void)newCall:(long)number {
  [self install];
  @synchronized(self) {
    atomic_store(&gFogataMicCall, number);
    atomic_store(&gFogataMicSilent, false);
  }
}

+ (void)callEnded:(long)number {
  @synchronized(self) {
    // Only the current call's end: a late end of one that stopped while the next began
    // leaves the next one's silence and choices as they are.
    if (atomic_load(&gFogataMicCall) != number) return;
    atomic_store(&gFogataMicCall, 0);
    atomic_store(&gFogataMicSilent, false);
  }
}

+ (void)setSilent:(BOOL)silent forCall:(long)number {
  [self install];
  @synchronized(self) {
    const long current = atomic_load(&gFogataMicCall);
    if (current != 0 && current != number) return;
    atomic_store(&gFogataMicSilent, silent);
  }
}

+ (BOOL)silent {
  return atomic_load(&gFogataMicSilent);
}

+ (long)currentCall {
  return atomic_load(&gFogataMicCall);
}

+ (void)apply:(float*)samples frames:(size_t)frames {
  if (samples == NULL || !atomic_load_explicit(&gFogataMicSilent, memory_order_relaxed)) return;
  memset(samples, 0, frames * sizeof(float));
}

@end
