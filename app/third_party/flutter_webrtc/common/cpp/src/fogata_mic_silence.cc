// Fogata: the C functions the application calls directly through dart:ffi (looked up by
// name in the process) for a mute's silence (fogata_mic_silence.h), on its own thread,
// never through the platform thread: they wait for nothing of libwebrtc's.

#include <cstdint>

#include "fogata_mic_silence.h"

#ifdef _WIN32
#define FOGATA_EXPORT __declspec(dllexport)
#else
#define FOGATA_EXPORT __attribute__((visibility("default"), used))
#endif

extern "C" {

FOGATA_EXPORT void FogataMicSilenceSet(bool silent, int64_t call) {
  flutter_webrtc_plugin::MicSilence::Shared().Set(silent, call);
}

FOGATA_EXPORT void FogataMicSilenceHold(bool held, int64_t call) {
  flutter_webrtc_plugin::MicSilence::Shared().Hold(held, call);
}

// Whether it is silent now (the application's own checks).
FOGATA_EXPORT bool FogataMicSilenceIsSilent() {
  return flutter_webrtc_plugin::MicSilence::Shared().Silent();
}

}  // extern "C"
