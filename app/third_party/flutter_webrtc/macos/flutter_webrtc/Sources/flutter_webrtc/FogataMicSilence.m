#import "FogataMicSilence.h"

#import <stdatomic.h>
#include <string.h>

#import "AudioManager.h"
#import "AudioProcessingAdapter.h"

static atomic_bool gFogataMicSilent;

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

+ (void)setSilent:(BOOL)silent {
  static dispatch_once_t once;
  dispatch_once(&once, ^{
    [AudioManager.sharedInstance.capturePostProcessingAdapter
        addProcessing:[FogataMicSilenceProcessor new]];
  });
  atomic_store_explicit(&gFogataMicSilent, silent, memory_order_relaxed);
}

+ (BOOL)silent {
  return atomic_load_explicit(&gFogataMicSilent, memory_order_relaxed);
}

+ (void)apply:(float*)samples frames:(size_t)frames {
  if (samples == NULL || !atomic_load_explicit(&gFogataMicSilent, memory_order_relaxed)) return;
  memset(samples, 0, frames * sizeof(float));
}

@end
