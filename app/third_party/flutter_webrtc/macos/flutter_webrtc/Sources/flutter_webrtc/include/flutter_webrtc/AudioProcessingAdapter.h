#import <Foundation/Foundation.h>
#import <WebRTC/WebRTC.h>

@protocol ExternalAudioProcessingDelegate

- (void)audioProcessingInitializeWithSampleRate:(size_t)sampleRateHz channels:(size_t)channels;

- (void)audioProcessingProcess:(RTC_OBJC_TYPE(RTCAudioBuffer) * _Nonnull)audioBuffer;

- (void)audioProcessingRelease;

@end

@interface AudioProcessingAdapter : NSObject <RTCAudioCustomProcessingDelegate>

- (nonnull instancetype)init;

- (void)addProcessing:(id<ExternalAudioProcessingDelegate> _Nonnull)processor;

- (void)removeProcessing:(id<ExternalAudioProcessingDelegate> _Nonnull)processor;

// Fogata: runs after every processor added, whenever it was added (FogataMicSilence:
// the microphone's sound made zero last of all). Any thread.
- (void)setLastProcessing:(id<ExternalAudioProcessingDelegate> _Nullable)processor;

- (void)addAudioRenderer:(nonnull id<RTCAudioRenderer>)renderer;

- (void)removeAudioRenderer:(nonnull id<RTCAudioRenderer>)renderer;

@end
