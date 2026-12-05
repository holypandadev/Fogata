// The C functions of a mute's silence (src/fogata_mic_silence.cc) as the application
// reaches them: looked up by name in the process (dlsym with RTLD_DEFAULT, what dart:ffi's
// DynamicLibrary.process() does), from a shared library built with hidden symbols and
// linked to this program, as the plugin's library is to the application. run_tests.sh
// builds it; it also builds on macOS (the same commands with clang, no libwebrtc).
// Plain C++.

#include <dlfcn.h>

#include <cstdint>
#include <cstdio>
#include <string>

namespace {

int failures = 0;

void check(bool ok, const std::string& what) {
  if (!ok) {
    std::printf("FAIL: %s\n", what.c_str());
    failures++;
  }
}

template <typename Function>
Function Find(const char* name) {
  return reinterpret_cast<Function>(dlsym(RTLD_DEFAULT, name));
}

}  // namespace

int main() {
  using Set = void (*)(bool, int64_t);
  using Hold = void (*)(bool, int64_t);
  using IsSilent = bool (*)();
  const Set set = Find<Set>("FogataMicSilenceSet");
  const Hold hold = Find<Hold>("FogataMicSilenceHold");
  const IsSilent is_silent = Find<IsSilent>("FogataMicSilenceIsSilent");
  check(set != nullptr, "FogataMicSilenceSet is found in the process");
  check(hold != nullptr, "FogataMicSilenceHold is found in the process");
  check(is_silent != nullptr, "FogataMicSilenceIsSilent is found in the process");
  // Only the three are exported: the library's other symbols stay hidden.
  check(Find<void*>("_ZN21flutter_webrtc_plugin10MicSilence6SharedEv") == nullptr,
        "the silence's own class is not exported");
  if (set == nullptr || hold == nullptr || is_silent == nullptr) {
    std::printf("mic_silence_export_test: %d failed\n", failures);
    return 1;
  }
  check(!is_silent(), "not silent at first");
  set(true, 1);
  check(is_silent(), "silent once set for the latest call");
  set(false, 1);
  check(!is_silent(), "let through once unset");
  hold(true, 1);
  set(false, 2);
  check(is_silent(), "a stopping call's hold keeps it silent whatever a later call asks");
  hold(false, 1);
  check(!is_silent(), "let through once the hold goes");
  set(true, 1);
  check(!is_silent(), "a change for an older call changes nothing");
  if (failures != 0) {
    std::printf("mic_silence_export_test: %d failed\n", failures);
    return 1;
  }
  std::printf("mic_silence_export_test: ok\n");
  return 0;
}
