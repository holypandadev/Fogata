#ifndef FOGATA_MIC_SILENCE_H_
#define FOGATA_MIC_SILENCE_H_

// Fogata: a mute's hold on the microphone that waits for nothing of libwebrtc's (Linux,
// Windows), as FogataMicSilence does on macOS (macos/.../FogataMicSilence.h). A mute
// changes the senders (rtpSenderReplaceTrack with no track) and, before this, disabled
// the microphone's track (mediaStreamTrackSetEnable): both are calls that wait for
// libwebrtc's signalling thread, and while that thread is held (another connection's
// close stalled in it) the senders went on sending the voice until it ended. Silent,
// every 10 ms of microphone sound the audio processing module hands to its capture
// post-processing (after echo cancelling, gain control and the noise suppression, before
// encoding) is made zero on WebRTC's audio thread (FogataCaptureProcessing in
// fogata_denoise.h), so nothing of the voice goes out from the next 10 ms, whatever the
// senders wait for. A shared screen's sound never goes through that module.
//
// The application asks it through the C functions FogataMicSilenceSet and
// FogataMicSilenceHold (fogata_mic_silence.cc), which it calls directly (dart:ffi) on its
// own thread, never through the platform thread; the methods fogataMicSilence and
// fogataMicSilenceHold remain for a process without them.
//
// The rules are macOS's: each change names the call it is for (the application's call
// number). A change for the current call (NewCall), or for the latest call seen with
// none told, applies at once; one for a later call (asked before that call's start was
// told) waits for that start; one for a call older than the latest seen changes nothing.
// A call's start or end lifts nothing by itself. A call that is stopping holds the
// silence (Hold) until nothing of it can still send the microphone: meanwhile no later
// call lifts it. Any thread.
//
// Header only, with no libwebrtc, so that its test (test/mic_silence_test.cc) builds
// anywhere.

#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <map>
#include <mutex>

namespace flutter_webrtc_plugin {

class MicSilence {
 public:
  // The process's own, which the C functions and the capture processing use. Never
  // destroyed: the application may still call the C functions while the process exits
  // (a call stopping as it quits), and WebRTC's audio thread, never stopped, still reads
  // it; a static object would be gone by then.
  static MicSilence& Shared() {
    static MicSilence* shared = new MicSilence;
    return *shared;
  }

  void NewCall(int64_t number) {
    std::lock_guard<std::mutex> guard(lock_);
    current_.store(number);
    if (number > wanted_call_) wanted_call_ = number;
    if (pending_call_ == number) wanted_ = pending_silent_;
    pending_call_ = 0;
    Update();
  }

  // Only the current call's end: a late end of one that stopped while the next began
  // leaves the next one as it is. The silence stays as the call left it.
  void CallEnded(int64_t number) {
    std::lock_guard<std::mutex> guard(lock_);
    if (current_.load() != number) return;
    current_.store(0);
  }

  void Set(bool silent, int64_t number) {
    std::lock_guard<std::mutex> guard(lock_);
    // Never a call older than the latest one seen.
    if (number < wanted_call_) return;
    const int64_t current = current_.load();
    if (current != 0 && number > current) {
      pending_call_ = number;
      pending_silent_ = silent;
      return;
    }
    wanted_ = silent;
    wanted_call_ = number;
    Update();
  }

  // Counted: a call may hold more than once, and lets go as many times.
  void Hold(bool held, int64_t number) {
    std::lock_guard<std::mutex> guard(lock_);
    if (held) {
      holds_[number]++;
    } else {
      auto it = holds_.find(number);
      if (it != holds_.end() && --it->second <= 0) holds_.erase(it);
    }
    Update();
  }

  bool Silent() const { return silent_.load(std::memory_order_relaxed); }

  // The call told current (0: none).
  int64_t CurrentCall() const { return current_.load(); }

  // What the capture processing does to one channel of 10 ms: zeroes it while silent.
  void Apply(float* samples, size_t frames) const {
    if (samples == nullptr || frames == 0 || !Silent()) return;
    std::memset(samples, 0, frames * sizeof(float));
  }

 private:
  // What Apply reads, from the state above. Under lock_.
  void Update() { silent_.store(wanted_ || !holds_.empty()); }

  mutable std::mutex lock_;
  bool wanted_ = false;
  int64_t wanted_call_ = 0;
  int64_t pending_call_ = 0;
  bool pending_silent_ = false;
  std::map<int64_t, int> holds_;
  std::atomic<bool> silent_{false};
  std::atomic<int64_t> current_{0};
};

}  // namespace flutter_webrtc_plugin

#endif  // FOGATA_MIC_SILENCE_H_
