// patchsim (Dec 1): aec3sim v2's driver plus the realign calls each WebRTC patch stack makes,
// to tell which of Fogata's patches 0014/0015/0016 brings an open failure. SIMSTACK (env):
//   main  0014+0015+0016: unmute after other devices -> RestartForOtherDevices (0016); a device's
//         own recording restart (output change in a call) -> RestartForRecording (0014); a stream
//         PulseAudio moved -> RestartForRecording (0015 marks it, 0014 realigns)
//   no14  no realign at a device's own restart nor at a moved stream (0015 only marks for 0014)
//   no15  realign at the device's own restart, none at a moved stream
//   no16  unmute after other devices -> a new AEC3 (patch 0011's new controller)
//   up    upstream M158: no realign anywhere, the same AEC3 all call long (build without patches)
// New cases: chg D1 D2 DB SEED (A6: output change while recording runs every 20 s, 30 ms capture
// gap, words 0.5/3.5/12 s after), pmove D DB SEED (A7: PulseAudio moves the recording every 8 s,
// path unchanged, 30 ms gap, words 0.5/3.5 s after). Leak for both: 0-3 s after the change.
// aec3sim driver: AEC3 alone, synthetic speech, one call per run.
//  dev D1 D2 DB SEED [mid]: the output changes every 20 s (echo D1 ms <-> D2 ms).
//     Without "mid": mic off 0-9 s, output change at 3 s, RestartForOtherDevices at 9 s.
//  jit C|R GAP SEED [D]: echo D ms (2); every 8 s a gap of GAP ms in the capture (C) or
//     the render comes late, all at the gap's end (R).
// Prints the words (dB of each word kept in the output, 0 = intact; the part of the
// output that follows the word, so echo let through does not count) and the echo left
// in the echo-only run: max of 100 ms windows (dB to the mean echo) and lk10 (windows
// above -10 dB).
#include <algorithm>
#include <array>
#include <cmath>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <optional>
#include <random>
#include <string>
#include <vector>
#include "api/audio/echo_canceller3_config.h"
#include "api/environment/environment_factory.h"
#include "api/field_trials.h"
#include "modules/audio_processing/aec3/echo_canceller3.h"
#include "modules/audio_processing/audio_buffer.h"
#include "rtc_base/logging.h"
constexpr int R = 16000, F = 160;
static std::vector<float> Speech(int n, unsigned seed, float pause, float f0b, float f0p) {
  std::mt19937 r(seed); std::normal_distribution<float> g(0, 1); std::uniform_real_distribution<float> u(0, 1);
  std::vector<float> s(n); float b0 = 0, b1 = 0, b2 = 0, env = 0, tg = 0, ph = 0; int seg = 0;
  for (int i = 0; i < n; ++i) {
    if (seg-- <= 0) { seg = R / 8 + (int)(u(r) * R / 8); tg = u(r) < pause ? 0.f : 0.4f + u(r); }
    env += (tg - env) * 0.002f; float w = g(r);
    b0 = 0.99765f * b0 + w * 0.099046f; b1 = 0.963f * b1 + w * 0.2965164f; b2 = 0.57f * b2 + w * 1.0526913f;
    ph += 2 * M_PI * (f0b + 30.f * std::sin(i * 2 * M_PI / (R * f0p))) / R;
    float v = 0; for (int h = 1; h <= 12; ++h) v += std::sin(h * ph) / h;
    s[i] = 3000.f * env * (0.5f * (b0 + b1 + b2 + w * 0.1848f) + 0.6f * v);
  }
  return s;
}
static std::vector<float> Ir(unsigned seed, float tau, float db) {
  std::mt19937 r(seed); std::normal_distribution<float> g(0, 1); std::vector<float> h(1600); double e = 0;
  for (size_t k = 0; k < h.size(); ++k) { h[k] = g(r) * std::exp(-(float)k / (tau * R)); e += h[k] * h[k]; }
  for (float& x : h) x *= std::pow(10.f, db / 20.f) / std::sqrt(e);
  return h;
}
int main(int argc, char** argv) {
  if (getenv("SIMLOG")) { webrtc::LogMessage::LogToDebug(webrtc::LS_INFO); webrtc::LogMessage::LogTimestamps(false); }
  const char* st = getenv("SIMSTACK"); const std::string stack = st ? st : "main";
  const bool chg = !strcmp(argv[1], "chg"), pmove = !strcmp(argv[1], "pmove");
  const bool jit = !strcmp(argv[1], "jit") || pmove;
  const bool late = !pmove && jit && argv[2][0] == 'R', mid = !jit && !chg && argc > 6;
  const int jd = pmove ? atoi(argv[2]) : jit && argc > 5 ? atoi(argv[5]) : 2;
  const int d1 = jit ? jd : atoi(argv[2]), d2 = jit ? jd : atoi(argv[3]), gap = pmove ? 30 : jit ? atoi(argv[3]) : 0;
  const float db = pmove ? atof(argv[3]) : jit ? -6.f : atof(argv[4]); const unsigned seed = atoi(argv[pmove ? 4 : jit ? 4 : 5]);
  const int warm = 10, cyc = jit ? 8 : 20, ncyc = jit || mid || chg ? 4 : 6, total = (warm + ncyc * cyc) * R;
  auto far = Speech(total + R, seed, 0.15f, 140.f, 0.7f), words = Speech(total, seed + 7, 0.f, 205.f, 0.53f);
  auto ir1 = Ir(seed + 100, 0.04f, db), ir2 = Ir(seed + 300, 0.025f, db);
  std::mt19937 rr(seed + 100); std::normal_distribution<float> g(0, 1);
  std::vector<float> nearv(total, 0.f), noise(total), echo(total, 0.f);
  for (auto& x : noise) x = 5.f * g(rr);
  struct W { int a, b; }; std::vector<W> wins;
  for (int c = 0; c < ncyc; ++c)
    for (int ms : pmove ? std::vector<int>{1530, 4500} : chg ? std::vector<int>{530, 3500, 12000} : jit ? std::vector<int>{2500, 5000} : std::vector<int>{9500, 12500, 16000}) {
      int a = (warm + c * cyc) * R + ms * R / 1000;
      for (int i = a; i < a + R * 6 / 10; ++i) nearv[i] = words[i];
      wins.push_back({a, a + R * 6 / 10});
    }
  auto since = [&](int n) { int t = n - warm * R; return t < 0 ? -1 : t % (cyc * R); };
  for (int n = 0; n < total; ++n) {
    int t = n - warm * R, c = t < 0 ? -1 : t / (cyc * R);
    if (!jit && !chg && t >= 0 && since(n) < 3 * R) --c;
    const bool o = !jit && ((c % 2) + 2) % 2;
    const auto& h = o ? ir2 : ir1; const int d = (o ? d2 : d1) * R / 1000; double e = 0;
    for (size_t k = 0; k < h.size(); ++k) { int m = n - d - (int)k; if (m < 0) break; e += h[k] * far[m]; }
    echo[n] = e;
  }
  auto env = webrtc::CreateEnvironment(webrtc::FieldTrials::Create(""));
  webrtc::EchoCanceller3Config cfg; cfg.delay.delay_headroom_samples = 512;
  auto run = [&](bool with_near, std::vector<float>& out) {
    auto aec = std::make_unique<webrtc::EchoCanceller3>(env, cfg, std::nullopt, nullptr, R, 1, 1);
    webrtc::AudioBuffer ren(R, 1, R, 1, R, 1), cap(R, 1, R, 1, R, 1);
    out.assign(total, 0.f); std::vector<int> pend;
    bool realign_due = false;
    // What the stack does when recording restarts by itself (chg) or PulseAudio moves the stream (pmove).
    const bool realign_restart = stack == "main" || stack == "no15" || stack == "no16";
    const bool realign_move = stack == "main" || stack == "no16";
    for (int f = 0; f < total / F; ++f) {
      const int t = f * F, s = since(t);
      bool skip = false;
      if (jit) {
        // pmove: the gap starts 1 s into each cycle, as jit's.
        const bool in_gap = s >= R && s < R + gap * R / 1000;
        if (late && in_gap) { pend.push_back(t); }
        else {
          if (late) for (int tp : pend) { std::copy(&far[tp], &far[tp] + F, ren.channels()[0]); aec->AnalyzeRender(&ren); }
          pend.clear(); std::copy(&far[t], &far[t] + F, ren.channels()[0]); aec->AnalyzeRender(&ren);
        }
        skip = !late && in_gap;
        if (pmove && s == R) realign_due = realign_move;
      } else if (chg) {
        const bool in_gap = s >= 0 && s < 30 * R / 1000;
        if (s == 0) realign_due = realign_restart;
        std::copy(&far[t], &far[t] + F, ren.channels()[0]); aec->AnalyzeRender(&ren);
        skip = in_gap;
      } else {
        if (!mid && s == 9 * R) {
#ifdef HAVE_FOGATA_RESTARTS
          if (stack == "no16") aec = std::make_unique<webrtc::EchoCanceller3>(env, cfg, std::nullopt, nullptr, R, 1, 1);
          else if (stack != "up") aec->RestartForOtherDevices();
#else
          if (stack == "no16") aec = std::make_unique<webrtc::EchoCanceller3>(env, cfg, std::nullopt, nullptr, R, 1, 1);
#endif
        }
        std::copy(&far[t], &far[t] + F, ren.channels()[0]); aec->AnalyzeRender(&ren);
        skip = !mid && s >= 0 && s < 9 * R;
      }
      if (skip) continue;
      if (realign_due) {
        realign_due = false;
#ifdef HAVE_FOGATA_RESTARTS
        if (stack != "up") aec->RestartForRecording();
#endif
      }
      for (int i = 0; i < F; ++i) cap.channels()[0][i] = echo[t + i] + noise[t + i] + (with_near ? nearv[t + i] : 0.f);
      aec->AnalyzeCapture(&cap); aec->ProcessCapture(&cap, false);
      std::copy(cap.channels()[0], cap.channels()[0] + F, &out[t]);
    }
  };
  std::vector<float> a, b; run(true, a); run(false, b);
  auto en = [](const std::vector<float>& x, int p, int q) { double e = 0; for (int i = p; i < q; ++i) e += x[i] * (double)x[i]; return e / (q - p) + 1e-3; };
  // The word in the output: in 256-point frames, per tile of 3 frames x 5 bins, the
  // gain g = Re(sum O N*) / sum |N|^2 (0..2) of the output O on the word N; kept energy
  // is sum g^2 |N|^2. The output's lag L (0..255) is the one of the highest correlation.
  int L = 0; double best = -1e300;
  for (int l = 0; l < 256; ++l) { double c = 0; for (auto& w : wins) for (int i = w.a; i < w.b && i + l < total; i += 2) c += nearv[i] * (double)a[i + l]; if (c > best) { best = c; L = l; } }
  constexpr int N = 256, H = 128, K0 = 2, K1 = 122; std::vector<double> cs(N * 129), sn(N * 129), hw(N);
  for (int n = 0; n < N; ++n) { hw[n] = 0.5 - 0.5 * std::cos(2 * M_PI * n / N); for (int k = 0; k <= 128; ++k) { cs[n * 129 + k] = std::cos(2 * M_PI * n * k / N); sn[n * 129 + k] = std::sin(2 * M_PI * n * k / N); } }
  printf("W");
  for (auto& w : wins) {
    std::vector<std::array<double, 4>> fr;  // per frame and bin: Re O, Im O, Re N, Im N
    std::vector<double> cr, pw; int nf = 0;
    for (int f0 = w.a; f0 + N <= w.b; f0 += H, ++nf) {
      for (int k = K0; k < K1; ++k) { double orr = 0, oi = 0, nr = 0, ni = 0;
        for (int n = 0; n < N; ++n) { const double x = hw[n] * nearv[f0 + n], y = f0 + n + L < total ? hw[n] * a[f0 + n + L] : 0; nr += x * cs[n * 129 + k]; ni -= x * sn[n * 129 + k]; orr += y * cs[n * 129 + k]; oi -= y * sn[n * 129 + k]; }
        cr.push_back(orr * nr + oi * ni); pw.push_back(nr * nr + ni * ni); }
    }
    const int nk = K1 - K0; double kept = 0, all = 0;
    for (int f = 0; f < nf; f += 3) for (int k = 0; k < nk; k += 5) { double c = 0, p = 0;
      for (int df = 0; df < 3 && f + df < nf; ++df) for (int dk = 0; dk < 5 && k + dk < nk; ++dk) { c += cr[(f + df) * nk + k + dk]; p += pw[(f + df) * nk + k + dk]; }
      const double g = std::clamp(c / (p + 1e-9), 0.0, 2.0); kept += g * g * p; all += p; }
    printf(" %.1f", 10 * std::log10((kept + 1e-9) / (all + 1e-9)));
  }
  const double ref = en(echo, warm * R, total); double lk = -200; int lk10 = 0;
  for (int c = 0; c < ncyc; ++c) {
    const int c0 = (warm + c * cyc) * R;
    const int p0 = pmove ? c0 + R + gap * R / 1000 : chg ? c0 + 30 * R / 1000 : jit ? c0 + R + gap * R / 1000 + 3 * R / 10 : c0 + (mid ? 3 : 9) * R;
    const int p1 = pmove || chg ? p0 + 3 * R : jit ? c0 + cyc * R : p0 + (mid ? 16 : 11) * R;
    for (int p = p0; p + R / 10 <= std::min(p1, total); p += R / 20) {
      double v = 10 * std::log10(en(b, p, p + R / 10) / ref); lk = std::max(lk, v); lk10 += v > -10;
    }
  }
  printf(" | leak %.1f lk10 %d\n", lk, lk10);
}
