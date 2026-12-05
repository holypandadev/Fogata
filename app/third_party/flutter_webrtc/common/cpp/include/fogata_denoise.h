#ifndef FOGATA_DENOISE_H
#define FOGATA_DENOISE_H

// Fogata: libwebrtc's capture post-processing (Linux, Windows): it runs on WebRTC's audio
// thread on every 10 ms of microphone sound, after echo cancelling and gain control,
// before encoding. Two things, in this order:
// - the microphone's noise suppression (RNNoise, in the application's Rust library),
//   once the application handed its table over; the switch only flips a flag it reads,
//   so a change applies from the next 10 ms without opening the microphone again;
// - a mute's silence (fogata_mic_silence.h): while silent, the sound is made zero, last
//   of all, so nothing of the voice goes out whatever the senders wait for.
// Set as the capture post-processing once, as libwebrtc starts, and never freed:
// libwebrtc keeps a plain pointer to it and cannot be given none.

#include <atomic>
#include <cstddef>
#include <cstdint>

#include "fogata_mic_silence.h"
#include "rtc_audio_processing.h"

namespace flutter_webrtc_plugin {

// The table of functions the application's Rust library hands over (fogata-ffi's
// denoise.rs, `DenoiseApi`).
struct FogataDenoiseApi {
  uint32_t version;
  void* (*create)();
  void (*process)(void* state, bool on, int32_t rate, float* samples,
                  size_t frames);
};

constexpr uint32_t kFogataDenoiseApiVersion = 1;

class FogataCaptureProcessing
    : public libwebrtc::RTCAudioProcessing::CustomProcessing {
 public:
  // 10 ms at 48 kHz, the highest rate WebRTC processes at.
  static constexpr int kMaxFrames = 480;

  explicit FogataCaptureProcessing(MicSilence& silence = MicSilence::Shared())
      : silence_(silence) {}
  ~FogataCaptureProcessing() override = default;

  // The noise suppressor, made from [api] on the first call only (platform thread);
  // whether there is one. Never freed, as this.
  bool SetDenoiser(const FogataDenoiseApi* api) {
    if (denoiser_.load(std::memory_order_acquire) != nullptr) return true;
    if (api == nullptr) return false;
    denoiser_.store(new Denoiser{api, api->create()}, std::memory_order_release);
    return true;
  }

  bool HasDenoiser() const {
    return denoiser_.load(std::memory_order_acquire) != nullptr;
  }

  void SetOn(bool on) { on_.store(on, std::memory_order_relaxed); }

  void Initialize(int, int) override {}

  // The first channel (the microphone is processed in one), its whole band (not split
  // into bands), 10 ms at the rate WebRTC processes at (16, 32 or 48 kHz), samples as
  // 16-bit values in floats. Called with libwebrtc's lock held, one call at a time. A
  // frame longer than the buffer it says it has, or longer than 10 ms at 48 kHz, goes
  // through the noise suppressor untouched; the silence zeroes it all the same, as far as
  // the buffer goes.
  void Process(int, int num_frames, int buffer_size, float* buffer) override {
    if (buffer == nullptr || num_frames <= 0) return;
    const Denoiser* denoiser = denoiser_.load(std::memory_order_acquire);
    if (denoiser != nullptr && num_frames <= kMaxFrames &&
        buffer_size >= num_frames) {
      denoiser->api->process(denoiser->state, on_.load(std::memory_order_relaxed),
                             num_frames * 100, buffer,
                             static_cast<size_t>(num_frames));
    }
    const int frames = buffer_size > 0 && buffer_size < num_frames ? buffer_size
                                                                    : num_frames;
    silence_.Apply(buffer, static_cast<size_t>(frames));
  }

  // The rate is read from each frame.
  void Reset(int) override {}

  void Release() override {}

 private:
  struct Denoiser {
    const FogataDenoiseApi* api;
    void* state;
  };

  MicSilence& silence_;
  std::atomic<const Denoiser*> denoiser_{nullptr};
  std::atomic<bool> on_{false};
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_DENOISE_H
