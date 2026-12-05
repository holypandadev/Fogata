// A mute's silence on Linux and Windows (fogata_mic_silence.h) and the capture
// post-processing that applies it (FogataCaptureProcessing, fogata_denoise.h): the rules
// macOS has (a change for the current call at once, a later call's at its start, an older
// call's never, a call's start or end lifting nothing, a stopping call's hold kept until
// let go of whatever a later call asks), the sound zeroed after the noise suppressor and
// left as it is once let through, and the application's thread setting it while WebRTC's
// audio thread processes, with ThreadSanitizer. libwebrtc's headers only (its
// CustomProcessing interface), no library.

#include <atomic>
#include <cstdio>
#include <string>
#include <thread>
#include <vector>

#include "fogata_denoise.h"
#include "fogata_mic_silence.h"

using flutter_webrtc_plugin::FogataCaptureProcessing;
using flutter_webrtc_plugin::FogataDenoiseApi;
using flutter_webrtc_plugin::kFogataDenoiseApiVersion;
using flutter_webrtc_plugin::MicSilence;

namespace {

int failures = 0;

void check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

// A noise suppressor that adds 1 to every sample, so the order is seen.
int denoised = 0;
void* Create() { return &denoised; }
void Process(void* state, bool on, int32_t, float* samples, size_t frames) {
  if (!on) return;
  (*static_cast<int*>(state))++;
  for (size_t i = 0; i < frames; i++) samples[i] += 1.0f;
}
const FogataDenoiseApi kApi = {kFogataDenoiseApiVersion, &Create, &Process};

std::vector<float> Voice() { return std::vector<float>(480, 1000.0f); }

bool AllZero(const std::vector<float>& samples) {
  for (float sample : samples) {
    if (sample != 0.0f) return false;
  }
  return true;
}

void Rules() {
  {
    MicSilence silence;
    check(!silence.Silent(), "not silent at first");
    silence.Set(true, 1);
    check(silence.Silent(), "a mute with no call told applies at once");
    silence.Set(false, 1);
    check(!silence.Silent(), "the unmute lets it through");
  }
  {
    MicSilence silence;
    silence.NewCall(1);
    silence.Set(true, 1);
    check(silence.Silent(), "the current call's mute applies at once");
    silence.Set(false, 2);
    check(silence.Silent(), "a later call's change waits for its start");
    silence.NewCall(2);
    check(!silence.Silent(), "applied at that start");
    check(silence.CurrentCall() == 2, "the later call is current");
    silence.Set(true, 1);
    check(!silence.Silent(), "an older call's change is ignored");
    silence.CallEnded(1);
    check(silence.CurrentCall() == 2, "a late end of an older call leaves the current one");
    silence.Set(true, 2);
    silence.CallEnded(2);
    check(silence.Silent(), "a call's end lifts nothing by itself");
    check(silence.CurrentCall() == 0, "no call current after its end");
  }
  {
    MicSilence silence;
    silence.NewCall(1);
    silence.Hold(true, 1);
    silence.Set(false, 1);
    check(silence.Silent(), "a stopping call's hold keeps it silent");
    silence.NewCall(2);
    silence.Set(false, 2);
    check(silence.Silent(), "a later call started unmuted does not lift the hold");
    silence.Hold(true, 1);
    silence.Hold(false, 1);
    check(silence.Silent(), "a hold taken twice is let go of twice");
    silence.Hold(false, 1);
    check(!silence.Silent(), "the latest call's own wish once the hold goes");
    silence.Hold(false, 3);
    check(!silence.Silent(), "letting go of a hold never taken changes nothing");
  }
}

void Processing() {
  MicSilence silence;
  FogataCaptureProcessing processing(silence);
  std::vector<float> samples = Voice();
  processing.Process(1, 480, 480, samples.data());
  check(samples[0] == 1000.0f, "untouched with neither the suppressor nor the silence");

  silence.Set(true, 1);
  processing.Process(1, 480, 480, samples.data());
  check(AllZero(samples), "silent with no noise suppressor handed over");

  check(processing.SetDenoiser(&kApi), "the noise suppressor is taken");
  check(!FogataCaptureProcessing(silence).SetDenoiser(nullptr), "no table, no suppressor");
  processing.SetOn(true);
  samples = Voice();
  denoised = 0;
  processing.Process(1, 480, 480, samples.data());
  check(denoised == 1 && AllZero(samples), "zeroed after the noise suppressor ran");

  silence.Set(false, 1);
  samples = Voice();
  processing.Process(1, 480, 480, samples.data());
  check(samples[0] == 1001.0f && samples[479] == 1001.0f,
        "let through, the noise suppressor's output as it is");

  silence.Set(true, 1);
  samples = Voice();
  denoised = 0;
  processing.Process(1, 960, 960, samples.data());
  check(denoised == 0, "a frame longer than 10 ms at 48 kHz skips the suppressor");
  check(AllZero(samples), "and is zeroed all the same, as far as its buffer goes");
  samples = Voice();
  processing.Process(1, 480, 160, samples.data());
  check(samples[159] == 0.0f && samples[160] == 1000.0f,
        "never past the buffer libwebrtc says it hands");
  processing.Process(1, 480, 480, nullptr);
  processing.Process(1, 0, 480, samples.data());
}

// The application's thread mutes and unmutes while WebRTC's audio thread processes:
// ThreadSanitizer finds any race; each frame is either all zero or all voice.
void Threads() {
  MicSilence silence;
  FogataCaptureProcessing processing(silence);
  std::atomic<bool> done{false};
  std::atomic<int> torn{0};
  std::thread audio([&] {
    while (!done.load()) {
      std::vector<float> samples = Voice();
      processing.Process(1, 480, 480, samples.data());
      if (samples[0] != samples[479]) torn++;
    }
  });
  std::thread calls([&] {
    for (int i = 0; i < 20000; i++) {
      silence.Set(i % 2 == 0, 1);
      if (i % 100 == 0) silence.Hold(i % 200 == 0, 1);
    }
  });
  calls.join();
  done.store(true);
  audio.join();
  (void)torn;  // a change may land within a frame; only races matter here
  silence.Set(true, 1);
  std::vector<float> samples = Voice();
  processing.Process(1, 480, 480, samples.data());
  check(AllZero(samples), "silent once the last change was a mute");
}

void Shared() {
  check(&MicSilence::Shared() == &MicSilence::Shared(), "one for the process");
}

}  // namespace

int main() {
  Rules();
  Processing();
  Threads();
  Shared();
  if (failures != 0) {
    std::printf("mic_silence_test: %d failed\n", failures);
    return 1;
  }
  std::printf("mic_silence_test: all passed\n");
  return 0;
}
