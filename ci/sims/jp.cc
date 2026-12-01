// Jump of the echo's delay as the PC lab makes it (device-echo.sh jump): a's output looped back into
// its microphone by module-loopback at LOOP_A ms; at each cycle the loop is unloaded (echo stops at once)
// and loaded again at the other latency (echo comes back LOAD_MS + latency later). Real voice far end.
// Args: seed. Env: CYCLES (8), CYCLE (20 s), SETTLE (20 s), LOOP_A (60), LOOP_B (180), LOAD_MS (40),
// ECHO_DB (0, echo vs played), FAR (raw 16k s16), FAR_DB (-28), WORDS (raw; a's words at 0.5 and 3.5 s
// after each jump), WORDS_AT ("0.5,3.5"), ROUGH=1 (reflections 40/75/120 ms 6/9/13 dB down + tanh),
// DRIFT_MS (initial latency error of the new loop, converging linearly over DRIFT_S s), HS=1 (no loop:
// headphones), REPORT (SetAudioBufferDelay value, -1 none; default 30).
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <optional>
#include <random>
#include <string>
#include <vector>
#include <algorithm>
#include "api/audio/echo_canceller3_config.h"
#include "api/environment/environment_factory.h"
#include "api/field_trials.h"
#include "modules/audio_processing/aec3/echo_canceller3.h"
#include "modules/audio_processing/audio_buffer.h"
#include "rtc_base/logging.h"
// (PC copy: counts the echo jumps AEC3 logs and prints "JUMPS n" at the end.)
struct JumpSink : webrtc::LogSink { int n = 0; void OnLogMessage(const std::string& m) override { if (m.find("echo delay jumped") != std::string::npos) ++n; } };
extern int g_a8dbg __attribute__((weak));
extern double g_now_s __attribute__((weak));
extern int g_a8dw __attribute__((weak));
extern std::vector<float>* g_words_in __attribute__((weak));
extern std::vector<float>* g_words_out __attribute__((weak));
double g_now_s_log = 0;
constexpr int kRate = 16000, kFrame = 160;
static double envf(const char* n, double d) { const char* v = getenv(n); return v ? atof(v) : d; }
static std::vector<float> rawfile(const char* p) { std::vector<float> v; FILE* f = fopen(p, "rb"); if (!f) { perror(p); exit(1); } short s; while (fread(&s, 2, 1, f) == 1) v.push_back(s); fclose(f); return v; }
int main(int argc, char** argv) {
  static JumpSink jump_sink; webrtc::LogMessage::AddLogToStream(&jump_sink, webrtc::LS_INFO);
  unsigned seed = argc > 1 ? atoi(argv[1]) : 1;
  const int cycles = envf("CYCLES", 8), cycle = envf("CYCLE", 20) * kRate, settle = envf("SETTLE", 20) * kRate;
  const int loop_a = envf("LOOP_A", 60), loop_b = envf("LOOP_B", 180), load_ms = envf("LOAD_MS", 40);
  const int total = settle + cycles * cycle;
  std::mt19937 r(seed);
  // far end: real voice, looped from a seed-dependent start, at FAR_DB rms
  auto far0 = rawfile(getenv("FAR") ? getenv("FAR") : "speech16.raw");
  { double e = 0; int n = 0; for (float x : far0) if (std::fabs(x) > 30) { e += x * x; ++n; } float sc = 32768.f * std::pow(10.f, envf("FAR_DB", -28) / 20) / std::sqrt(e / n); for (float& x : far0) x *= sc; }
  std::vector<float> far(total + 2 * kRate);
  { size_t off = (seed * 7919u * 37u) % far0.size(); for (size_t i = 0; i < far.size(); ++i) far[i] = far0[(off + i) % far0.size()]; }
  if (const char* fz = getenv("FAR_OFF")) { // far silent spans "a-b,c-d" seconds within each cycle (after settle)
    std::string s = fz; float a, b; const char* p = s.c_str();
    while (sscanf(p, "%f-%f", &a, &b) == 2) { for (int c = 0; c < cycles; ++c) for (int i = settle + c * cycle + (int)(a * kRate); i < std::min(total, settle + c * cycle + (int)(b * kRate)); ++i) far[i] = 0; p = strchr(p, ','); if (!p) break; ++p; }
  }
  // echo path(s)
  const float eg = std::pow(10.f, envf("ECHO_DB", 0) / 20);
  const bool rough = getenv("ROUGH"), hs = getenv("HS");
  const int drift_ms = envf("DRIFT_MS", 0); const double drift_s = envf("DRIFT_S", 5);
  std::vector<float> echo(total, 0.f);
  // loop segments: [start, end) with latency L (samples) and start time of the loop (for drift)
  struct Seg { int from, to, lat, t_load; };
  std::vector<Seg> segs;
  { int lat = loop_a, from = 0, tl = 0;
    for (int c = 0; c <= cycles; ++c) {
      int t_jump = settle + c * cycle; if (c == cycles) t_jump = total;
      segs.push_back({from, t_jump, lat, tl});
      lat = (c % 2 == 0) ? loop_b : loop_a; tl = t_jump + load_ms * kRate / 1000; from = tl;
    }
    // NOJUMP=1: the same signal with no jump: one loop the whole call at LOOP_B (compare up jumps);
    // NOJUMP=2: at LOOP_A (compare down jumps)
    if (int nj = envf("NOJUMP", 0)) { segs.clear(); segs.push_back({0, total, nj == 1 ? loop_b : loop_a, 0}); } }
  for (auto& s : segs) for (int n = s.from; n < s.to; ++n) {
    int L = s.lat * kRate / 1000;
    if (drift_ms && s.t_load > 0) { double el = (n - s.t_load) / (double)kRate; double f = std::max(0.0, 1 - el / drift_s); L += (int)(drift_ms * f * kRate / 1000); }
    int m = n - L; if (m < s.t_load) continue; if (m < 0) continue;
    float x = far[m];
    if (rough) { const int dl[3] = {40, 75, 120}; const float g[3] = {0.5f, 0.35f, 0.22f}; for (int k = 0; k < 3; ++k) { int mm = m - dl[k] * kRate / 1000; if (mm >= s.t_load) x += g[k] * far[mm]; } float dr = std::pow(10.f, 6 / 20.f); x = 32768.f * std::tanh(x * dr / 32768.f) * std::pow(10.f, -9 / 20.f); }
    echo[n] = hs ? 0.f : eg * x;
  }
  std::vector<float> noise(total); { std::normal_distribution<float> g(0, 32768.f * std::pow(10.f, envf("NOISE_DB", -52) / 20)); for (auto& x : noise) x = g(r); }
  std::vector<float> words(total, 0.f); std::vector<std::pair<int,int>> wwin;
  if (const char* wp = getenv("WORDS")) {
    auto w0 = rawfile(wp); { double e = 0; int n = 0; for (float x : w0) if (std::fabs(x) > 30) { e += x * x; ++n; } float sc = 32768.f * std::pow(10.f, envf("WORDS_DB", -28) / 20) / std::sqrt(e / n); for (float& x : w0) x *= sc; }
    std::vector<float> at; { std::string s = getenv("WORDS_AT") ? getenv("WORDS_AT") : "0.5,3.5"; const char* p = s.c_str(); while (*p) { at.push_back(atof(p)); p = strchr(p, ','); if (!p) break; ++p; } }
    for (int c = 0; c < cycles; ++c) for (float a : at) { int s0 = settle + c * cycle + (int)(a * kRate); int len = std::min((int)w0.size(), (int)(envf("WORDS_LEN", 0.6) * kRate)); for (int i = 0; i < len && s0 + i < total; ++i) words[s0 + i] = w0[i]; wwin.push_back({s0, std::min(total, s0 + len)}); }
  }
  auto env = webrtc::CreateEnvironment(webrtc::FieldTrials::Create(getenv("TRIALS") ? getenv("TRIALS") : ""));
  webrtc::EchoCanceller3Config config; config.delay.delay_headroom_samples = 512;
  const int report = envf("REPORT", 30);
  auto run = [&](bool with_words, std::vector<float>& out) {
    auto aec = std::make_unique<webrtc::EchoCanceller3>(env, config, std::nullopt, nullptr, kRate, 1, 1);
    webrtc::AudioBuffer render(kRate,1,kRate,1,kRate,1), capture(kRate,1,kRate,1,kRate,1);
    out.assign(total, 0.f);
    std::mt19937 rj(seed + 999); std::uniform_real_distribution<float> uj(0, 1);
    const float jit_p = envf("JIT_P", 0); const int jit_max = envf("JIT_MAX", 1);
    std::vector<std::vector<float>> pend; int hold = 0, cstall = 0; std::vector<int> cq;
    for (int t = 0; t + kFrame <= total; t += kFrame) {
      if (&g_now_s) g_now_s = (double)t / kRate;
      g_now_s_log = (double)t / kRate;
      { static const int ahead = envf("RENDER_AHEAD", 0); if (t == 0) for (int k = 0; k < ahead; ++k) pend.push_back(std::vector<float>(far.begin() + k * kFrame, far.begin() + (k + 1) * kFrame));
        int tr = t + ahead * kFrame; pend.push_back(std::vector<float>(far.begin() + tr, far.begin() + tr + kFrame)); }
      { static const int gr = envf("GLITCH_R", 0), gc = envf("GLITCH_C", 0);
        if (t >= settle && (t - settle) % cycle == 0 && (t - settle) / cycle < cycles) { if (gr) hold = gr; if (gc) cstall = gc; } }
      if (hold > 0) --hold; else if (jit_p > 0 && uj(rj) < jit_p) hold = 1 + (int)(uj(rj) * jit_max);
      if (hold == 0) { for (auto& fr : pend) { for (int i = 0; i < kFrame; ++i) render.channels()[0][i] = fr[i]; aec->AnalyzeRender(&render); } pend.clear(); }
      cq.push_back(t);
      if (cstall > 0) { --cstall; continue; }
      for (int tc : cq) {
      for (int i = 0; i < kFrame; ++i) { float v = echo[tc + i] + noise[tc + i] + (with_words ? words[tc + i] : 0.f); capture.channels()[0][i] = std::clamp(v, -32768.f, 32767.f); }
      if (report >= 0) aec->SetAudioBufferDelay(report);
      aec->AnalyzeCapture(&capture);
      aec->ProcessCapture(&capture, false);
      for (int i = 0; i < kFrame; ++i) out[tc + i] = capture.channels()[0][i];
      }
      cq.clear();
    }
  };
  std::vector<float> outE, outW;
  if (&g_a8dbg) g_a8dbg = getenv("A8DBG") ? 1 : 0;
  if (&g_a8dw) g_a8dw = getenv("A8DWE") ? 1 : 0;
  run(false, outE);
  if (&g_a8dw) g_a8dw = 0;
  if (&g_a8dbg) g_a8dbg = 0;
  if (&g_a8dw) g_a8dw = getenv("A8DW") ? 1 : 0;
  std::vector<float> wout(total, 0.f);
  if (&g_words_in) { g_words_in = &words; g_words_out = &wout; }
  if (!wwin.empty()) run(true, outW);
  if (&g_words_in) g_words_in = nullptr;
  if (&g_a8dw) g_a8dw = 0;
  auto P = [](const std::vector<float>& x, int a, int b) { double e = 0; for (int i = a; i < b; ++i) e += (double)x[i] * x[i]; return 10 * std::log10(e / (b - a) + 1e-3); };
  // per jump: echo-only output level per 20 ms vs the stable level (median of 20 ms windows 4-5 s after... use 10-19 s)
  printf("seed %u\n", seed);
  for (int c = 0; c < cycles; ++c) {
    int t0 = settle + c * cycle;
    std::vector<double> st; for (int a = t0 + 10 * kRate; a + 320 <= t0 + 19 * kRate; a += 320) st.push_back(P(outE, a, a + 320));
    std::sort(st.begin(), st.end()); double stable = st[st.size() / 2];
    double mic = P(echo, t0 + 10 * kRate, t0 + 19 * kRate);
    int over = 0; double mx = -200; double s01 = 0, s0413 = 0;
    for (int a = t0; a + 320 <= t0 + 2 * kRate; a += 320) { double v = P(outE, a, a + 320) - stable; if (v > 20) over += 20; mx = std::max(mx, v); }
    s01 = P(outE, t0, t0 + kRate / 2) - mic; s0413 = P(outE, t0 + kRate * 4 / 10, t0 + kRate * 13 / 10) - mic;
    printf("J %d %s over20 %d ms max %.1f | e0-0.5 %.1f e0.4-1.3 %.1f stable %.1f (re mic)", c, (c % 2 == 0) ? "up" : "dn", over, mx, s01, s0413, stable - mic);
    if (!wwin.empty()) for (auto& w : wwin) if (w.first >= t0 && w.first < t0 + cycle) printf(" w%.1f %.2f", (w.first - t0) / (double)kRate, P(outW, w.first, w.second) - P(words, w.first, w.second)); if (&g_words_in) for (auto& w : wwin) if (w.first >= t0 && w.first < t0 + cycle) printf(" v %.2f", P(wout, w.first, w.second) - P(words, w.first, w.second));
    printf("\n");
    if (getenv("E100")) { printf("  E100"); for (int a = t0 + kRate / 5; a + 1600 <= t0 + kRate; a += 1600) printf(" %.1f", P(outE, a, a + 1600) - mic); printf("\n"); }
    if (getenv("WSEG") && !wwin.empty()) { printf("  seg"); for (int a = t0 + kRate / 2; a + 1600 <= t0 + kRate * 13 / 10; a += 1600) printf(" %.1f", P(outW, a, a + 1600) - P(words, a, a + 1600)); printf(" | E"); for (int a = t0 + kRate / 2; a + 1600 <= t0 + kRate * 13 / 10; a += 1600) printf(" %.1f", P(outE, a, a + 1600) - P(words, a, a + 1600)); printf("\n"); }
  }
  // start of the call: echo vs mic in 0-1, 1-3, 3-6, 6-10 s
  printf("JUMPS %d\n", jump_sink.n);
  printf("S0 %.1f %.1f %.1f %.1f\n", P(outE,0,kRate)-P(echo,0,kRate), P(outE,kRate,3*kRate)-P(echo,kRate,3*kRate), P(outE,3*kRate,6*kRate)-P(echo,3*kRate,6*kRate), P(outE,6*kRate,10*kRate)-P(echo,6*kRate,10*kRate));
  if (const char* o = getenv("DUMP")) { FILE* f = fopen(o, "wb"); for (float x : outE) { short s = (short)std::clamp(x, -32768.f, 32767.f); fwrite(&s, 2, 1, f); } fclose(f); }
  return 0;
}
