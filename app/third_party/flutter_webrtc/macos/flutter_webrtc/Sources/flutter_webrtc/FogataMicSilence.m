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
// gFogataMicSilent is what the processor reads: silent while a call holds the silence
// (gHolds) or as the latest call wants it (gWanted, for call gWantedCall). A change asked
// for a call whose start is not told yet waits for that start (gPendingCall, 0: none).
static BOOL gWanted;
static long gWantedCall;
static long gPendingCall;
static BOOL gPendingSilent;
static NSCountedSet* gHolds;

// What the processor reads, from the state above. Inside @synchronized(self).
static void FogataMicSilenceUpdate(void) {
  atomic_store(&gFogataMicSilent, gWanted || gHolds.count > 0);
}

+ (void)newCall:(long)number {
  [self install];
  @synchronized(self) {
    atomic_store(&gFogataMicCall, number);
    if (number > gWantedCall) gWantedCall = number;
    if (gPendingCall == number) gWanted = gPendingSilent;
    gPendingCall = 0;
    FogataMicSilenceUpdate();
  }
}

+ (void)callEnded:(long)number {
  @synchronized(self) {
    // Only the current call's end: a late end of one that stopped while the next began
    // leaves the next one as it is. The silence stays as the call left it.
    if (atomic_load(&gFogataMicCall) != number) return;
    atomic_store(&gFogataMicCall, 0);
  }
}

+ (void)setSilent:(BOOL)silent forCall:(long)number {
  [self install];
  @synchronized(self) {
    // Never a call older than the latest one seen.
    if (number < gWantedCall) return;
    const long current = atomic_load(&gFogataMicCall);
    if (current != 0 && number > current) {
      gPendingCall = number;
      gPendingSilent = silent;
      return;
    }
    gWanted = silent;
    gWantedCall = number;
    FogataMicSilenceUpdate();
  }
}

+ (void)hold:(BOOL)held forCall:(long)number {
  [self install];
  @synchronized(self) {
    if (gHolds == nil) gHolds = [NSCountedSet new];
    if (held) {
      [gHolds addObject:@(number)];
    } else {
      [gHolds removeObject:@(number)];
    }
    FogataMicSilenceUpdate();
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

void FogataMicSilenceSet(bool silent, int64_t call) {
  [FogataMicSilence setSilent:silent forCall:(long)call];
}

void FogataMicSilenceHold(bool held, int64_t call) {
  [FogataMicSilence hold:held forCall:(long)call];
}

bool FogataMicSilenceIsSilent(void) {
  return [FogataMicSilence silent];
}
