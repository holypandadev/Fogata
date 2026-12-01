#include <cstdint>
#include <string>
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
  const bool jit = !strcmp(argv[1], "jit");
  const bool late = jit && argv[2][0] == 'R', mid = !jit && argc > 6;
  const int jd = jit && argc > 5 ? atoi(argv[5]) : 2;
  const int d1 = jit ? jd : atoi(argv[2]), d2 = jit ? jd : atoi(argv[3]), gap = jit ? atoi(argv[3]) : 0;
  const float db = jit ? -6.f : atof(argv[4]); const unsigned seed = atoi(argv[jit ? 4 : 5]);
  const int warm = 10, cyc = jit ? 8 : 20, ncyc = jit || mid ? 4 : 6, total = (warm + ncyc * cyc) * R;
  auto far = Speech(total + R, seed, 0.15f, 140.f, 0.7f), words = Speech(total, seed + 7, 0.f, 205.f, 0.53f);
  auto ir1 = Ir(seed + 100, 0.04f, db), ir2 = Ir(seed + 300, 0.025f, db);
  std::mt19937 rr(seed + 100); std::normal_distribution<float> g(0, 1);
  std::vector<float> nearv(total, 0.f), noise(total), echo(total, 0.f);
  for (auto& x : noise) x = 5.f * g(rr);
  struct W { int a, b; }; std::vector<W> wins;
  for (int c = 0; c < ncyc; ++c)
    for (int ms : jit ? std::vector<int>{2500, 5000} : std::vector<int>{9500, 12500, 16000}) {
      int a = (warm + c * cyc) * R + ms * R / 1000;
      for (int i = a; i < a + R * 6 / 10; ++i) nearv[i] = words[i];
      wins.push_back({a, a + R * 6 / 10});
    }
  auto since = [&](int n) { int t = n - warm * R; return t < 0 ? -1 : t % (cyc * R); };
  for (int n = 0; n < total; ++n) {
    int t = n - warm * R, c = t < 0 ? -1 : t / (cyc * R);
    if (!jit && t >= 0 && since(n) < 3 * R) --c;
    const bool o = !jit && ((c % 2) + 2) % 2;
    const auto& h = o ? ir2 : ir1; const int d = (o ? d2 : d1) * R / 1000; double e = 0;
    for (size_t k = 0; k < h.size(); ++k) { int m = n - d - (int)k; if (m < 0) break; e += h[k] * far[m]; }
    echo[n] = e;
  }

  const char* dir = getenv("DUMP");
  auto wav = [&](const char* name, const std::vector<float>& x, int n) {
    std::string p = std::string(dir) + "/" + name; FILE* f = fopen(p.c_str(), "wb");
    auto u32 = [&](uint32_t v) { fwrite(&v, 4, 1, f); }; auto u16 = [&](uint16_t v) { fwrite(&v, 2, 1, f); };
    fwrite("RIFF", 1, 4, f); u32(36 + n * 4); fwrite("WAVEfmt ", 1, 8, f); u32(16); u16(3); u16(1); u32(R); u32(R * 4); u16(4); u16(32);
    fwrite("data", 1, 4, f); u32(n * 4); for (int i = 0; i < n; ++i) { float v = x[i] / 32768.f; fwrite(&v, 4, 1, f); } fclose(f); };
  std::vector<float> mic(total);
  for (int i = 0; i < total; ++i) mic[i] = echo[i] + noise[i] + nearv[i];
  wav("far.wav", far, total); wav("mic.wav", mic, total); wav("voice.wav", nearv, total); wav("echo.wav", echo, total); wav("noise.wav", noise, total);
  FILE* ev = fopen((std::string(dir) + "/events.txt").c_str(), "w");
  int held = 0;
  for (int f = 0; f < total / F; ++f) {
    const int t = f * F, s = since(t);
    if (jit) {
      const bool in_gap = s >= R && s < R + gap * R / 1000;
      if (late && in_gap) { fprintf(ev, "%d render 0\n", f); ++held; }
      else { if (held) fprintf(ev, "%d render %d\n", f, held + 1); held = 0; if (!late && in_gap) fprintf(ev, "%d nocap\n", f); }
    } else {
      if (!mid && s == 9 * R) fprintf(ev, "%d restart_devices\n", f);
      if (!mid && s >= 0 && s < 9 * R) fprintf(ev, "%d nocap\n", f);
    }
  }
  fclose(ev);
  FILE* w = fopen((std::string(dir) + "/wins.txt").c_str(), "w");
  for (auto& x : wins) fprintf(w, "%d %d\n", x.a, x.b);
  fprintf(w, "warm %d cyc %d ncyc %d total %d\n", warm, cyc, ncyc, total); fclose(w);
}
