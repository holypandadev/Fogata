// The offline bench's driver: one call through the branch's audio processing (AEC3 as
// Fogata configures it: WebRTC's default config with 512 samples of delay headroom, mono
// and multichannel, as wrapper patch 0019 sets), 10 ms at a time, as fast as it goes.
// Deterministic: the same files give the same output, bit for bit, on one machine.
//
//   bench far.wav mic.wav events.txt out.wav log.txt [aec3|app]
//
// far.wav: what the far side played (the render); mic.wav: the microphone (near voice +
// echo + noise); both mono, the same rate (16 or 48 kHz), 16-bit or 32-bit float. out.wav:
// the processed microphone, 32-bit float, the same length (zeros where no capture ran).
// The chain: aec3 (default) = the audio processing with the echo canceller alone (AEC3 at
// its internal 32 kHz, as Fogata runs it); app = also the high-pass filter, noise
// suppression (high) and AGC1 (adaptive analog) of Fogata's Linux processing; ec3 = AEC3
// itself at 16 kHz without the audio processing around it (the files resampled by
// AudioBuffer), as the channel's simulators (aec3sim, jp, bsh) drive it.
//
// events.txt, one per line, "<frame> <event> [n]" (frame = 10 ms tick from 0):
//   render N            this tick feeds N render frames (default 1): N=0 holds the render
//                       back, a later N>1 catches up (render jitter, a late render)
//   nocap               no capture this tick (microphone stopped or muted; render goes on)
//   restart_recording   RestartEchoControllerForRecording (recording restarted / unmute)
//   restart_devices     RestartEchoControllerForOtherDevices (a change of audio devices)
//   restart             RestartEchoController (the echo controller made anew)
//   resume_recording    ResumeEchoControllerForRecording (an unmute with the same devices,
//                       A1 v3), else as restart_recording
// Events of a tick run before its render and capture. A tree without Fogata's restarts
// (upstream WebRTC, or a prefix of the patch stack) does what its AudioProcessing has, as
// the patched defaults do: for other devices -> for recording -> anew -> nothing (upstream
// has no restart: the device change reaches AEC3 only through the signals).
//
// log.txt: "<seconds> <text>": libwebrtc's log lines (INFO and up) and "delay <ms>" each
// time the delay AEC3 applies changes, then "done frames <n> errors <n>".
#include <algorithm>
#include <cmath>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <map>
#include <memory>
#include <string>
#include <vector>
#include "absl/strings/string_view.h"
#include "api/audio/audio_device.h"
#include "api/audio/audio_processing.h"
#include "api/audio/builtin_audio_processing_builder.h"
#include "api/audio/echo_canceller3_config.h"
#include "api/environment/environment_factory.h"
#include "api/field_trials.h"
#include "modules/audio_processing/aec3/echo_canceller3.h"
#include "modules/audio_processing/audio_buffer.h"
#include "rtc_base/logging.h"

namespace {
double g_now = 0;
FILE* g_log = nullptr;

struct Wav { int rate = 0; std::vector<float> x; };

uint32_t U32(const unsigned char* p) { return p[0] | p[1] << 8 | p[2] << 16 | (uint32_t)p[3] << 24; }
uint16_t U16(const unsigned char* p) { return p[0] | p[1] << 8; }

Wav ReadWav(const char* path) {
  FILE* f = fopen(path, "rb");
  if (!f) { fprintf(stderr, "bench: cannot open %s\n", path); exit(2); }
  std::vector<unsigned char> d;
  unsigned char buf[65536]; size_t n;
  while ((n = fread(buf, 1, sizeof buf, f)) > 0) d.insert(d.end(), buf, buf + n);
  fclose(f);
  if (d.size() < 12 || memcmp(d.data(), "RIFF", 4) || memcmp(d.data() + 8, "WAVE", 4)) { fprintf(stderr, "bench: %s is not a WAV\n", path); exit(2); }
  Wav w; int fmt = 0, ch = 0, bits = 0; size_t p = 12;
  while (p + 8 <= d.size()) {
    const uint32_t sz = U32(&d[p + 4]); const unsigned char* c = &d[p + 8];
    if (!memcmp(&d[p], "fmt ", 4)) {
      fmt = U16(c); ch = U16(c + 2); w.rate = U32(c + 4); bits = U16(c + 14);
      if (fmt == 0xFFFE && sz >= 26) fmt = U16(c + 24);
    } else if (!memcmp(&d[p], "data", 4)) {
      const size_t len = std::min<size_t>(sz, d.size() - p - 8);
      if (ch != 1 || !((fmt == 1 && bits == 16) || (fmt == 3 && bits == 32))) { fprintf(stderr, "bench: %s: mono 16-bit or float only\n", path); exit(2); }
      if (fmt == 1) { w.x.resize(len / 2); for (size_t i = 0; i < w.x.size(); ++i) w.x[i] = (int16_t)U16(c + 2 * i) / 32768.f; }
      else { w.x.resize(len / 4); memcpy(w.x.data(), c, w.x.size() * 4); }
      return w;
    }
    p += 8 + sz + (sz & 1);
  }
  fprintf(stderr, "bench: %s has no data\n", path); exit(2);
}

void WriteWav(const char* path, int rate, const std::vector<float>& x) {
  FILE* f = fopen(path, "wb");
  if (!f) { fprintf(stderr, "bench: cannot write %s\n", path); exit(2); }
  auto u32 = [&](uint32_t v) { fwrite(&v, 4, 1, f); };
  auto u16 = [&](uint16_t v) { fwrite(&v, 2, 1, f); };
  const uint32_t bytes = x.size() * 4;
  fwrite("RIFF", 1, 4, f); u32(36 + bytes); fwrite("WAVEfmt ", 1, 8, f);
  u32(16); u16(3); u16(1); u32(rate); u32(rate * 4); u16(4); u16(32);
  fwrite("data", 1, 4, f); u32(bytes); fwrite(x.data(), 4, x.size(), f); fclose(f);
}

class Sink : public webrtc::LogSink {
 public:
  void OnLogMessage(const std::string& m) override { Keep(m); }
  void OnLogMessage(absl::string_view m) override { Keep(std::string(m)); }
 private:
  void Keep(std::string m) {
    while (!m.empty() && (m.back() == '\n' || m.back() == ' ')) m.pop_back();
    for (auto& c : m) if (c == '\n') c = ' ';
    if (g_log) fprintf(g_log, "%.3f %s\n", g_now, m.c_str());
  }
};

webrtc::EchoCanceller3Config Fogata(webrtc::EchoCanceller3Config c) {
  c.delay.delay_headroom_samples = 512;  // wrapper patch 0019
  return c;
}
}  // namespace

int main(int argc, char** argv) {
  if (argc < 6) { fprintf(stderr, "usage: bench far.wav mic.wav events.txt out.wav log.txt [aec3|app]\n"); return 2; }
  const Wav far = ReadWav(argv[1]), mic = ReadWav(argv[2]);
  const bool app = argc > 6 && !strcmp(argv[6], "app");
  const bool ec3 = argc > 6 && !strcmp(argv[6], "ec3");
  if (far.rate != mic.rate || (far.rate != 16000 && far.rate != 32000 && far.rate != 48000)) { fprintf(stderr, "bench: rates %d/%d\n", far.rate, mic.rate); return 2; }
  const int rate = mic.rate, F = rate / 100;
  std::multimap<long, std::pair<std::string, int>> ev;
  if (FILE* f = fopen(argv[3], "r")) {
    char line[256];
    while (fgets(line, sizeof line, f)) {
      long at; char k[64]; int n = 1;
      const int got = sscanf(line, "%ld %63s %d", &at, k, &n);
      if (got >= 2) ev.insert({at, {k, got == 3 ? n : 1}});
    }
    fclose(f);
  } else { fprintf(stderr, "bench: cannot open %s\n", argv[3]); return 2; }
  g_log = fopen(argv[5], "w");
  Sink sink;
  webrtc::LogMessage::LogToDebug(webrtc::LS_NONE);
  webrtc::LogMessage::SetLogToStderr(false);
  webrtc::LogMessage::AddLogToStream(&sink, webrtc::LS_INFO);

  webrtc::AudioProcessing::Config cfg;
  cfg.echo_canceller.enabled = true;
  if (app) {
    cfg.high_pass_filter.enabled = true;
    cfg.noise_suppression.enabled = true;
    cfg.noise_suppression.level = webrtc::AudioProcessing::Config::NoiseSuppression::Level::kHigh;
    cfg.gain_controller1.enabled = true;
    cfg.gain_controller1.mode = webrtc::AudioProcessing::Config::GainController1::kAdaptiveAnalog;
  }
  auto env = webrtc::CreateEnvironment(webrtc::FieldTrials::Create(""));
  webrtc::BuiltinAudioProcessingBuilder b(cfg);
  b.SetEchoCancellerConfig(Fogata(webrtc::EchoCanceller3Config()),
                           Fogata(webrtc::EchoCanceller3Config::CreateDefaultMultichannelConfig()));
  auto apm = b.Build(env);
  if (!apm) { fprintf(stderr, "bench: no audio processing\n"); return 3; }
  webrtc::StreamConfig sc(rate, 1);

  std::unique_ptr<webrtc::EchoCanceller3> aec;
  std::unique_ptr<webrtc::AudioBuffer> rbuf, cbuf;
  if (ec3) {
    aec = std::make_unique<webrtc::EchoCanceller3>(env, Fogata(webrtc::EchoCanceller3Config()), std::nullopt, nullptr, 16000, 1, 1);
    rbuf = std::make_unique<webrtc::AudioBuffer>(rate, 1, 16000, 1, rate, 1);
    cbuf = std::make_unique<webrtc::AudioBuffer>(rate, 1, 16000, 1, rate, 1);
  }
  const long frames = (long)mic.x.size() / F;
  std::vector<float> out(mic.x.size(), 0.f), r(F), ro(F), c(F), o(F);
  long ri = 0;  // the next render frame to feed
  int errs = 0, last_delay = -2, lvl = 255;
  for (long t = 0; t < frames; ++t) {
    g_now = (double)t / 100;
    int nren = 1; bool cap = true;
    auto range = ev.equal_range(t);
    for (auto it = range.first; it != range.second; ++it) {
      const std::string& k = it->second.first;
      if (k == "render") nren = it->second.second;
      else if (k == "nocap") cap = false;
      else if (k == "restart_recording" && ec3) {
#if defined(BENCH_EC3_HAS_RESTARTFORRECORDING)
        aec->RestartForRecording();
#endif
      } else if (k == "restart_devices" && ec3) {
#if defined(BENCH_EC3_HAS_RESTARTFOROTHERDEVICES)
        aec->RestartForOtherDevices();
#elif defined(BENCH_EC3_HAS_RESTARTFORRECORDING)
        aec->RestartForRecording();
#endif
      } else if (k == "move_stream" && ec3) {
        // A stream the sound server moved (patch 0015, and realign v2's own
        // restart for it where the tree has one).
#if defined(BENCH_EC3_HAS_RESTARTFORMOVEDSTREAM)
        aec->RestartForMovedStream();
#elif defined(BENCH_EC3_HAS_RESTARTFORRECORDING)
        aec->RestartForRecording();
#endif
      } else if (k == "move_stream") {
        // As PulseAudio's PaStreamMovedCallback marks it: the audio processing
        // follows the count at its next recorded frame (patch 0014).
#if defined(BENCH_HAS_MARKAUDIOSTREAMMOVED)
        webrtc::MarkAudioStreamMoved();
#endif
#if defined(BENCH_HAS_MARKAUDIODEVICERESTARTED)
        webrtc::MarkAudioDevicesChanged();
        webrtc::MarkAudioDeviceRestarted();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLERFORRECORDING)
        apm->RestartEchoControllerForRecording();
#endif
      } else if (k == "restart" && ec3) {
        aec = std::make_unique<webrtc::EchoCanceller3>(env, Fogata(webrtc::EchoCanceller3Config()), std::nullopt, nullptr, 16000, 1, 1);
      }
      else if (k == "resume_recording" && ec3) {
#if defined(BENCH_EC3_HAS_RESUMEFORRECORDING)
        aec->ResumeForRecording();
#elif defined(BENCH_EC3_HAS_RESTARTFORRECORDING)
        aec->RestartForRecording();
#endif
      } else if (k == "resume_recording") {
#if defined(BENCH_HAS_RESUMEECHOCONTROLLERFORRECORDING)
        apm->ResumeEchoControllerForRecording();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLERFORRECORDING)
        apm->RestartEchoControllerForRecording();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLER)
        apm->RestartEchoController();
#endif
      }
      else if (k == "restart_recording") {
#if defined(BENCH_HAS_RESTARTECHOCONTROLLERFORRECORDING)
        apm->RestartEchoControllerForRecording();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLER)
        apm->RestartEchoController();
#endif
      } else if (k == "restart_devices") {
#if defined(BENCH_HAS_RESTARTECHOCONTROLLERFOROTHERDEVICES)
        apm->RestartEchoControllerForOtherDevices();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLERFORRECORDING)
        apm->RestartEchoControllerForRecording();
#elif defined(BENCH_HAS_RESTARTECHOCONTROLLER)
        apm->RestartEchoController();
#endif
      } else if (k == "restart") {
#if defined(BENCH_HAS_RESTARTECHOCONTROLLER)
        apm->RestartEchoController();
#endif
      }
      else { fprintf(stderr, "bench: unknown event %s\n", k.c_str()); return 2; }
      if (k != "render" && k != "nocap" && g_log) fprintf(g_log, "%.3f bench: %s\n", g_now, k.c_str());
    }
    for (int j = 0; j < nren; ++j, ++ri) {
      for (int i = 0; i < F; ++i) { const long s = ri * F + i; r[i] = s < (long)far.x.size() ? far.x[s] : 0.f; }
      const float* rp[1] = {r.data()}; float* rop[1] = {ro.data()};
      if (ec3) { rbuf->CopyFrom(rp, sc); aec->AnalyzeRender(rbuf.get()); }
      else errs += apm->ProcessReverseStream(rp, sc, sc, rop) != 0;
    }
    if (!cap) continue;
    std::copy(&mic.x[t * F], &mic.x[t * F] + F, c.begin());
    if (ec3) {
      const float* cp[1] = {c.data()}; float* op[1] = {o.data()};
      cbuf->CopyFrom(cp, sc);
      aec->AnalyzeCapture(cbuf.get());
      aec->ProcessCapture(cbuf.get(), false);
      cbuf->CopyTo(sc, op);
      const int d = aec->GetMetrics().delay_ms;
      if (d != last_delay) { if (g_log) fprintf(g_log, "%.3f delay %d\n", g_now, d); last_delay = d; }
      std::copy(o.begin(), o.end(), &out[t * F]);
      continue;
    }
    const float* cp[1] = {c.data()}; float* op[1] = {o.data()};
    apm->set_stream_delay_ms(0);
    if (app) apm->set_stream_analog_level(lvl);
    errs += apm->ProcessStream(cp, sc, sc, op) != 0;
    if (app) lvl = apm->recommended_stream_analog_level();
    const auto st = apm->GetStatistics();
    const int d = st.delay_ms ? *st.delay_ms : -1;
    if (d != last_delay) { if (g_log) fprintf(g_log, "%.3f delay %d\n", g_now, d); last_delay = d; }
    std::copy(o.begin(), o.end(), &out[t * F]);
  }
  webrtc::LogMessage::RemoveLogToStream(&sink);
  if (g_log) { fprintf(g_log, "%.3f done frames %ld errors %d\n", g_now, frames, errs); fclose(g_log); }
  WriteWav(argv[4], rate, out);
  return errs ? 4 : 0;
}
