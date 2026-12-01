#!/usr/bin/env python3
"""The offline bench's measures of one processed call, always together:

Per tile of 3 frames x 5 bins (768-point frames, hop 384, 125 Hz to 7.6 kHz) the output O
is fitted by least squares on the near words alone (voice.wav, V) and the echo alone
(echo.wav, E) at once: O ~ a V + b E. Fitting both together keeps a word's chance likeness
to the echo out of the echo, and the echo's out of the word, so double talk is measured.
- words: how much of each near-end word is in the output (dB, 0 = intact): clip(Re a,
  0, 2)^2 sum |V|^2 against sum |V|^2 over the word (aec3sim's measure, at 48 kHz, with the
  echo fitted beside it). Echo let through does not count as word.
- echo: the echo left in the output, dB against the echo at the microphone: |b|^2 sum |E|^2
  (|b| <= 2) against sum |E|^2, per window of 4 tiles (~100 ms, hop ~50 ms). Its floor is
  about -50 dB (the room noise's chance likeness to the echo). Windows where the echo is
  under 10 dB over the noise, or where the capture was stopped, are left out.
  echo_A-B@MARK: mean over the windows A..B s after the mark; leak_ms@MARK: time over
  -10 dB in the 3 s after it; reconv_s@MARK: from the mark to the first 0.5 s whose
  windows all stay within 6 dB of the echo 3-6 s after it; echo_steady: the windows
  away from marks (3 s) and words; echo_dt: the windows inside words (double talk).
- comfort noise: in far-only windows, the output's floor (per bin the 10th percentile of
  |O|^2 over those frames; residual echo bursts stay above it) against the same of the
  microphone's own noise (noise.wav), 250 Hz - 7.6 kHz: cn_far_db (0 = the room's noise
  kept as it is), cn_far_abs = |cn_far_db|; cn_spread_db, the spread (max - min) of the same
  per octave band 250 Hz - 16 kHz (the comfort noise's spectrum against the room's);
  cn_quiet_db, the same where the far side is silent.
"""
import json, pathlib, re, wave
import numpy as np

RATE = 48000
N, HOP = 768, 384
TF, TK = 3, 5                  # tile: frames x bins
K0, K1 = 2, 122                # 125 Hz .. 7.6 kHz (bin 62.5 Hz)
WIN, WHOP = 4, 2               # echo windows, in tiles
TILE_S = TF * HOP / RATE       # 24 ms
BANDS = [(250, 500), (500, 1000), (1000, 2000), (2000, 4000), (4000, 8000), (8000, 16000)]
LOWER_BETTER = re.compile(r'^(echo_|leak_ms|reconv_s|cn_far_abs|cn_spread)')
HIGHER_BETTER = re.compile(r'^words_')
INFO = re.compile(r'^(cn_far_db|cn_quiet_db|delay_changes|jumps_logged)')


def direction(name):
    if INFO.match(name):
        return 0
    if HIGHER_BETTER.match(name):
        return 1
    if LOWER_BETTER.match(name):
        return -1
    return 0


def read_wav(p):
    with wave.open(str(p)) as w:
        raw = w.readframes(w.getnframes())
        if w.getsampwidth() == 2:
            return np.frombuffer(raw, '<i2').astype(np.float64)
    # 32-bit float (the driver's output), in [-1, 1]: back to 16-bit units
    return np.frombuffer(raw, '<f4').astype(np.float64) * 32768.0


def read_float_wav(p):
    d = pathlib.Path(p).read_bytes()
    i = d.find(b'data')
    n = int.from_bytes(d[i + 4:i + 8], 'little')
    return np.frombuffer(d[i + 8:i + 8 + n], '<f4').astype(np.float64) * 32768.0


def stft(x):
    nf = (len(x) - N) // HOP + 1
    idx = np.arange(N)[None, :] + HOP * np.arange(nf)[:, None]
    win = 0.5 - 0.5 * np.cos(2 * np.pi * np.arange(N) / N)
    return np.fft.rfft(x[idx] * win, axis=1)


def tiles(a, k0, k1):
    """Sum over tiles of TF frames x TK bins of a (frames x bins) array -> (T, K)."""
    nf = a.shape[0] // TF * TF
    nk = (k1 - k0) // TK * TK
    b = a[:nf, k0:k0 + nk]
    return b.reshape(nf // TF, TF, nk // TK, TK).sum(axis=(1, 3))


def joint(O, V, E, k0, k1):
    """Per tile, the least-squares fit O ~ a V + b E (complex a, b): (kept word energy
    clip(Re a, 0, 2)^2 sum|V|^2, kept echo |b|^2 sum|E|^2 (|b| <= 2), the residual's energy,
    sum|V|^2, sum|E|^2). Fitting both at once keeps a word's chance likeness to the echo
    (and the echo's to the word) out of each."""
    vv, ee = tiles(np.abs(V) ** 2, k0, k1), tiles(np.abs(E) ** 2, k0, k1)
    ve = tiles(np.conj(V) * E, k0, k1)
    vo, eo = tiles(np.conj(V) * O, k0, k1), tiles(np.conj(E) * O, k0, k1)
    oo = tiles(np.abs(O) ** 2, k0, k1)
    eps = 1e-6 * (vv + ee) + 1e-6
    a11, a22 = vv + eps, ee + eps
    det = a11 * a22 - np.abs(ve) ** 2
    a = (a22 * vo - ve * eo) / det
    b = (a11 * eo - np.conj(ve) * vo) / det
    res = np.maximum(oo - (np.conj(a) * vo + np.conj(b) * eo).real, 0)
    ga = np.clip(a.real, 0, 2)
    gb = np.minimum(np.abs(b), 2)
    return ga * ga * vv, gb * gb * ee, res, vv, ee


def lag_of(out, voice, words):
    """The output's delay against its input (the band filters), 0..1023 samples, from the
    words."""
    seg = np.zeros(len(voice), bool)
    for a, b, _ in words:
        seg[int(a * RATE):int(b * RATE)] = True
    v = np.where(seg, voice, 0.0)
    m = 1 << int(np.ceil(np.log2(len(v) + 1024)))
    c = np.fft.irfft(np.fft.rfft(out, m) * np.conj(np.fft.rfft(v, m)), m)[:1024]
    return int(np.argmax(c))


def measure(call_dir, out_wav, log_txt=None):
    d = pathlib.Path(call_dir)
    case = json.loads((d / 'case.json').read_text())
    voice, echo, noise = (read_wav(d / f'{k}.wav') for k in ('voice', 'echo', 'noise'))
    out = read_float_wav(out_wav)
    n = len(voice)
    L = lag_of(out, voice, case['words'])
    o = np.concatenate([out[L:], np.zeros(L)])[:n]
    O, V, E, Nz = stft(o), stft(voice), stft(echo), stft(noise)
    pV, pE, pO, pN = (np.abs(X) ** 2 for X in (V, E, O, Nz))
    kv, ke, res_e, tV, tE = joint(O, V, E, K0, K1)
    tO, tN = tiles(pO, K0, K1), tiles(pN, K0, K1)
    T = tV.shape[0]
    t_start = np.arange(T) * TF * HOP / RATE     # a tile's first sample, s
    t_end = t_start + ((TF - 1) * HOP + N) / RATE

    stopped = np.zeros(T, bool)
    for a, b in case['nocap']:
        stopped |= (t_end > a) & (t_start < b + 0.03)
    in_word = np.zeros(T, bool)
    for a, b, _ in case['words']:
        in_word |= (t_end > a) & (t_start < b)

    res = {}
    # words
    wv = []
    for a, b, lab in case['words']:
        m = (t_start >= a) & (t_end <= b + 1e-9)
        if m.any():
            v = 10 * np.log10((kv[m].sum() + 1e-9) / (tV[m].sum() + 1e-9))
            res[f'words_{lab}'] = round(float(v), 2)
            wv.append(v)
    if wv:
        res['words_mean'] = round(float(np.mean(wv)), 2)
    starts = [res[k] for k in res if k.startswith('words_start.')]
    if starts:
        res['words_start'] = round(float(np.mean(starts)), 2)
        for tag in ('e6', 'e10'):
            v = [res[k] for k in res if k.startswith(f'words_start.{tag}.')]
            if v:
                res[f'words_start_{tag}'] = round(float(np.mean(v)), 2)
    early = [res[k] for k in res if k.startswith('words_early.')]
    if early:
        res['words_early'] = round(float(np.mean(early)), 2)
        res['words_late'] = round(float(np.mean([res[k] for k in res if k.startswith('words_late.')])), 2)

    # echo windows
    starts = np.arange(0, T - WIN + 1, WHOP)
    wE = np.array([tE[s:s + WIN].sum() for s in starts])
    wK = np.array([ke[s:s + WIN].sum() for s in starts])
    wN = np.array([tN[s:s + WIN].sum() for s in starts])
    wstop = np.array([stopped[s:s + WIN].any() for s in starts])
    wword = np.array([in_word[s:s + WIN].any() for s in starts])
    wt = t_start[starts]
    valid = (wE > 10 * wN) & ~wstop
    erel = np.where(valid, 10 * np.log10((wK + 1e-3) / (wE + 1e-9)), np.nan)

    def mean_in(a, b, extra=None):
        m = valid & (wt >= a) & (wt + WIN * TILE_S <= b + 1e-9)
        if extra is not None:
            m &= extra
        return float(np.mean(erel[m])) if m.any() else None

    near_mark = np.zeros(len(wt), bool)
    for t, lab in case['marks']:
        near_mark |= (wt >= t - 0.1) & (wt < t + 3)
        for a, b in ((0.0, 0.3), (0.3, 1.0), (0.0, 1.0), (0.2, 1.0), (1.0, 6.0)):
            v = mean_in(t + a, t + b)
            if v is not None:
                res[f'echo_{a:.1f}-{b:.1f}@{lab}'] = round(v, 2)
        m = valid & (wt >= t) & (wt < t + 3)
        if m.any():
            res[f'leak_ms@{lab}'] = int(round(1000 * WHOP * TILE_S * int((erel[m] > -10).sum())))
        ref = mean_in(t + 3, t + 6)
        if ref is not None:
            sel = np.where(valid & (wt >= t) & (wt < t + 6))[0]
            r = 6.0
            for i, s in enumerate(sel):
                span = [j for j in sel[i:] if wt[j] < wt[s] + 0.5]
                if all(erel[j] <= ref + 6 for j in span):
                    r = float(wt[s] - t)
                    break
            res[f'reconv_s@{lab}'] = round(r, 3)
    v = mean_in(3.0, n / RATE, ~near_mark & ~wword)
    if v is not None:
        res['echo_steady'] = round(v, 2)
    v = mean_in(0, n / RATE, wword)
    if v is not None:
        res['echo_dt'] = round(v, 2)

    # comfort noise: the output's floor in far-only windows (echo 10 dB over the noise, no
    # word, capture on) against the room's: per bin, the 10th percentile of |O|^2 over those
    # frames over the same of |N|^2 (a floor: the residual echo's bursts stay above it; the
    # same statistic on both sides, so a stationary noise kept as it is reads 0 dB)
    far_only = valid & ~wword & (wt > 1.0)
    quiet = (wE < wN) & ~wword & ~wstop & (wt > 1.0)
    f = np.fft.rfftfreq(N, 1 / RATE)

    def floor_db(sel_w, lo, hi):
        fr = np.zeros(O.shape[0], bool)
        for s0 in starts[sel_w]:
            fr[s0 * TF:(s0 + WIN) * TF] = True
        if fr.sum() < 20:
            return None
        k = (f >= lo) & (f < hi)
        po = np.percentile(pO[fr][:, k], 10, axis=0).sum()
        pn = np.percentile(pN[fr][:, k], 10, axis=0).sum()
        return float(10 * np.log10(po / (pn + 1e-12) + 1e-12))

    v = floor_db(far_only, 250, 7600)
    if v is not None:
        res['cn_far_db'] = round(v, 2)
        res['cn_far_abs'] = round(abs(v), 2)
        bands = [floor_db(far_only, lo, hi) for lo, hi in BANDS]
        res['cn_spread_db'] = round(max(bands) - min(bands), 2)
        res['cn_bands_db'] = [round(x, 1) for x in bands]
    v = floor_db(quiet, 250, 7600)
    if v is not None:
        res['cn_quiet_db'] = round(v, 2)
    res['lag_samples'] = L
    if log_txt and pathlib.Path(log_txt).exists():
        lt = pathlib.Path(log_txt).read_text(errors='replace')
        res['delay_changes'] = lt.count('Delay changed')
        res['jumps_logged'] = lt.count('echo delay jumped')
    return res


if __name__ == '__main__':
    import sys
    print(json.dumps(measure(sys.argv[1], sys.argv[2], sys.argv[3] if len(sys.argv) > 3 else None), indent=1))
