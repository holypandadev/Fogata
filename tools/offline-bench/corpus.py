#!/usr/bin/env python3
"""The offline bench's synthetic corpus: one scenario per open echo item, 8 seeds each, no
real voice. Every call is written as separate components, all 16-bit at 48 kHz on the same
integer grid, so that mic = voice + echo + noise holds exactly:

  far.wav    what the far side played (the render)
  voice.wav  the near-end words alone
  echo.wav   far.wav through the room's known response (delay + decaying noise tail)
  noise.wav  the microphone's own noise (pink, about -70 dBFS)
  mic.wav    voice + echo + noise (what the driver processes)
  events.txt the driver's events (render jitter, capture stops, restarts)
  case.json  the scenario's marks: words, events, what each item measures

Replica r (r >= 1) of a call changes only the noise's realization (a seed-shifted noise):
main against its own replicas gives the bench's noise band.

    python3 corpus.py --out DIR [--scenario NAME]... [--seeds 1-8] [--replicas 2] [--check corpus.sha256]
"""
import argparse, hashlib, json, pathlib, sys, wave
import numpy as np

RATE = 48000
FRAME = RATE // 100
VERSION = 1
SEEDS = list(range(1, 9))


# ------------------------------------------------------------------ signals

def rng_for(*key):
    h = hashlib.sha256(('offline-bench/%d/' % VERSION + '/'.join(map(str, key))).encode()).digest()
    return np.random.Generator(np.random.PCG64(int.from_bytes(h[:8], 'little')))


def shaped_noise(rng, n, slope_db_oct=-3.0, lo=60.0, hi=20000.0):
    """White noise shaped in frequency (slope per octave, band lo..hi Hz), unit RMS."""
    m = 1 << int(np.ceil(np.log2(n + 1)))
    w = rng.standard_normal(m)
    f = np.fft.rfftfreq(m, 1 / RATE)
    g = np.zeros_like(f)
    band = (f >= lo) & (f <= hi)
    g[band] = (f[band] / 1000.0) ** (slope_db_oct / (20 * np.log10(2)))
    y = np.fft.irfft(np.fft.rfft(w) * g, m)[:n]
    return y / (np.sqrt(np.mean(y * y)) + 1e-12)


def smooth(x, tau_s):
    """One-pole smoothing (time constant tau_s), as an FFT convolution with its kernel."""
    k = np.exp(-np.arange(int(tau_s * RATE * 6)) / (tau_s * RATE))
    k /= k.sum()
    m = 1 << int(np.ceil(np.log2(len(x) + len(k))))
    return np.fft.irfft(np.fft.rfft(x, m) * np.fft.rfft(k, m), m)[:len(x)]


def speech(rng, n, pause=0.15, f0=140.0, f0_period=0.7, bright=True):
    """Speech-like sound (the aec3sim generator's recipe at 48 kHz): syllables of 125-250 ms
    at random levels (silent with probability `pause`), a voiced part (12 harmonics of a
    gliding pitch) over pink-ish noise, and some fricative noise above 3 kHz. Peak about
    -20 dBFS; returned in 16-bit units."""
    env_t = np.zeros(n)
    i = 0
    while i < n:
        L = int(RATE / 8 + rng.uniform() * RATE / 8)
        env_t[i:i + L] = 0.0 if rng.uniform() < pause else 0.4 + rng.uniform()
        i += L
    env = smooth(env_t, 1 / (0.002 * 16000))
    t = np.arange(n) / RATE
    f = f0 + 30.0 * np.sin(2 * np.pi * t / f0_period)
    ph = 2 * np.pi * np.cumsum(f) / RATE
    v = sum(np.sin(h * ph) / h for h in range(1, 13))
    s = 0.6 * v + 0.9 * shaped_noise(rng, n, -3.0, 80, 6000)
    if bright:
        fr = shaped_noise(rng, n, 0.0, 3000, 16000)
        gate = smooth((rng.uniform(size=n // FRAME + 1) < 0.25).repeat(FRAME)[:n].astype(float), 0.01)
        s = s + 0.35 * gate * fr
    return 3000.0 * env * s


def music(rng, n, loop_s=2.0):
    """A loop of chords (four notes of 0.5 s, each three tones with 8 harmonics and a
    decaying envelope) repeated exactly, as a far side playing music."""
    L = int(loop_s * RATE)
    t = np.arange(L) / RATE
    y = np.zeros(L)
    base = 110.0 * 2 ** (rng.integers(0, 12) / 12)
    for k in range(4):
        a, b = int(k * L / 4), int((k + 1) * L / 4)
        tt = t[a:b] - t[a]
        env = np.minimum(tt / 0.01, 1.0) * np.exp(-tt / 0.6)
        root = base * 2 ** (rng.choice([0, 3, 5, 7, 8, 10]) / 12)
        for ratio in (1.0, 2 ** (4 / 12), 2 ** (7 / 12)):
            for h in range(1, 9):
                y[a:b] += env * np.sin(2 * np.pi * root * ratio * h * tt + rng.uniform(0, 2 * np.pi)) / h ** 1.2
    y *= 2500.0 / (np.sqrt(np.mean(y * y)) + 1e-9)
    return np.tile(y, n // L + 1)[:n]


def room_ir(rng, tau, gain_db, delay_ms):
    """Delay + a decaying noise tail of 0.1 s, energy gain_db."""
    h = rng.standard_normal(int(0.1 * RATE)) * np.exp(-np.arange(int(0.1 * RATE)) / (tau * RATE))
    h *= 10 ** (gain_db / 20) / np.sqrt(np.sum(h * h))
    return np.concatenate([np.zeros(int(round(delay_ms * RATE / 1000))), h])


def conv(x, h):
    m = 1 << int(np.ceil(np.log2(len(x) + len(h))))
    return np.fft.irfft(np.fft.rfft(x, m) * np.fft.rfft(h, m), m)[:len(x)]


def q16(x):
    return np.clip(np.round(x), -32768, 32767).astype(np.int64)


def rms_active(x):
    e = (x[: len(x) // FRAME * FRAME].reshape(-1, FRAME) ** 2).mean(axis=1)
    on = e > e.max() * 10 ** (-3)
    return float(np.sqrt(e[on].mean())) if on.any() else 1.0


# ------------------------------------------------------------------ a call

class Call:
    def __init__(self, name, seed, seconds, replica=0):
        self.name, self.seed, self.replica = name, seed, replica
        self.key = name  # what the random draws are keyed by (kept when a call is renamed)
        self.n = int(seconds * RATE)
        self.rng = rng_for(name, seed)
        self.far = np.zeros(self.n)
        self.voice = np.zeros(self.n)
        self.echo_paths = []  # (from s, ir or None)
        self.events = []      # (frame, text)
        self.words = []       # (from s, to s, label)
        self.marks = []       # (s, label): changes the metrics follow
        self.nocap = []       # (from s, to s)
        self.goal = {}
        self.info = {}
        self.room_noise = 0.0   # A4: room noise's RMS (16-bit units), 0 = none
        self.speaker = None     # A4: the speaker's nonlinearity, applied before the path
        self.lab_room = False   # A4: the call lab's room (lab_room below) instead of room_noise

    def far_speech(self, a=0.0, b=None, **kw):
        b = self.n / RATE if b is None else b
        i, j = int(a * RATE), int(b * RATE)
        self.far[i:j] = speech(self.rng, j - i, **kw)

    def path(self, t, ir):
        self.echo_paths.append((t, ir))

    def word(self, a, dur, label, level_db=0.0, src=None):
        """Near-end words a..a+dur s, level_db against the far side's active level."""
        i, j = int(a * RATE), int((a + dur) * RATE)
        if src is None:
            src = speech(rng_for(self.key, self.seed, 'words', label), j - i, pause=0.0, f0=205.0, f0_period=0.53)
        ramp = np.minimum(1, np.minimum(np.arange(j - i), np.arange(j - i)[::-1]) / (0.01 * RATE))
        ref = rms_active(self.far) if self.far.any() else 1500.0
        w = src[: j - i] * ramp
        w *= ref * 10 ** (level_db / 20) / (rms_active(w) + 1e-9)
        self.voice[i:j] += w
        self.words.append((a, a + dur, label))

    def ev(self, t, text):
        self.events.append((int(round(t * 100)), text))

    def stop_capture(self, a, b):
        for f in range(int(round(a * 100)), int(round(b * 100))):
            self.events.append((f, 'nocap'))
        self.nocap.append((a, b))

    def jitter(self, p=0.05, most=3, a=0.0, b=None):
        """Render jitter: each 10 ms render frame is held back 1..most frames with
        probability p (then delivered with the next), from a to b s."""
        r = rng_for(self.key, self.seed, 'jitter')
        f, end = int(a * 100), int((self.n / RATE if b is None else b) * 100)
        while f < end - most - 1:
            if r.uniform() < p:
                k = int(r.integers(1, most + 1))
                for j in range(k):
                    self.events.append((f + j, 'render 0'))
                self.events.append((f + k, f'render {k + 1}'))
                f += k + 1
            else:
                f += 1

    def render(self):
        far = q16(self.far)
        echo = np.zeros(self.n)
        bounds = [int(t * RATE) for t, _ in self.echo_paths] + [self.n]
        src = far.astype(float) if self.speaker is None else self.speaker(far.astype(float))
        for (t, ir), b in zip(self.echo_paths, bounds[1:]):
            a = int(t * RATE)
            if ir is not None and b > a:
                echo[a:b] = conv(src, ir)[a:b]
        nrng = rng_for(self.key, self.seed, 'noise', self.replica)
        noise = 8.0 * shaped_noise(nrng, self.n, -3.0, 40, 20000)
        if self.room_noise:
            # A4: a room's noise (pink-ish, slowly swelling by a few dB), drawn anew per
            # replica as the microphone's own noise.
            rr = rng_for(self.key, self.seed, 'room', self.replica)
            sw = smooth(rr.standard_normal(self.n), 0.5)
            swell = 10 ** (1.5 * sw / (sw.std() + 1e-12) / 20)
            noise = noise + self.room_noise * swell * shaped_noise(rr, self.n, -4.5, 50, 12000)
        if self.lab_room:
            noise = noise + lab_room(rng_for(self.key, self.seed, 'labroom', self.replica), self.n)
        noise = q16(noise)
        voice, echo = q16(self.voice), q16(echo)
        mic = voice + echo + noise
        if np.abs(mic).max() > 32767:
            raise SystemExit(f'{self.name} {self.seed}: the microphone clips')
        return dict(far=far, voice=voice, echo=echo, noise=noise, mic=mic)


# ------------------------------------------------------------------ the scenarios

def ir(c, tag, delay_ms, gain_db=-6.0, tau=0.04):
    return room_ir(rng_for(c.key, c.seed, 'ir', tag), tau, gain_db, delay_ms)


def a1_unmute_silent(seed, rep):
    """A1: a call that starts in silence and muted; the far side starts at 3 s; the
    speakers' echo is there all along but recording only starts at the unmute (8 s,
    restart for recording, no device event). Goal: the echo in the first second after the
    unmute (main's u1 d1000)."""
    c = Call('a1_unmute_silent', seed, 16, rep)
    c.far_speech(3.0)
    c.path(0, ir(c, 'spk', 30))
    c.stop_capture(0, 8.0)
    c.ev(8.0, 'restart_recording')
    c.marks.append((8.0, 'unmute'))
    c.word(9.0, 0.6, 'w1.0')
    c.word(11.0, 0.6, 'w3.0')
    c.goal = {'echo_0.0-1.0@unmute': 'lower'}
    return c


def a2_music_start(seed, rep):
    """A2: music on the far side from a call's first frame, through speakers: AEC3 trusts
    a linear filter that does not cancel music for seconds. Goal: echo 1-6 s."""
    c = Call('a2_music_start', seed, 12, rep)
    c.far = music(c.rng, c.n)
    c.path(0, ir(c, 'spk', 40))
    c.marks.append((0.0, 'start'))
    c.word(2.0, 0.6, 'w2.0')
    c.word(4.0, 0.6, 'w4.0')
    c.goal = {'echo_1.0-6.0@start': 'lower'}
    return c


def a2_headset_start(seed, rep):
    """A2's cost seen in series: a headset (no echo path) at a call's start, both sides
    talking from the first second. Goal (a constraint): the near words in 0.3-8 s."""
    c = Call('a2_headset_start', seed, 12, rep)
    c.far_speech(0.0)
    lab_call(c)
    c.path(0, None)
    c.marks.append((0.0, 'start'))
    for k in range(8):
        c.word(0.3 + k, 0.8, f'w{0.3 + k:.1f}')
    c.goal = {'words_mean': 'higher'}
    return c


def a2_far_restart(seed, rep):
    """A2 restart-echo far: recording restarts (60 ms stop, restart for recording) while
    the far side talks through speakers; words 0.5 s and 3.5 s after."""
    c = Call('a2_far_restart', seed, 20, rep)
    c.far_speech(0.0)
    c.path(0, ir(c, 'spk', 40))
    c.stop_capture(10.0, 10.06)
    c.ev(10.06, 'restart_recording')
    c.marks.append((10.06, 'restart'))
    c.word(10.5, 0.6, 'w0.5')
    c.word(13.5, 0.6, 'w3.5')
    c.goal = {'words_w0.5': 'higher', 'echo_0.0-1.0@restart': 'lower'}
    return c


def a6_output_change(seed, rep):
    """A6: outputs A (20 ms) and B (50 ms, moved 16 ms more at each of its returns:
    the channel's bsh16), ABABABA, a change every 10 s: capture stops 60 ms and the echo
    controller restarts for other devices. Words 0.1-0.4 s and 3.5-4.1 s after each change.
    Goal: the early words; the echo in the first 0.3 s must not grow."""
    c = Call('a6_output_change', seed, 70, rep)
    c.far_speech(0.0)
    irs = {'A': ir(c, 'A', 0), 'B': ir(c, 'B', 0, tau=0.025)}
    order, b_uses = 'ABABABA', 0
    for k, o in enumerate(order):
        d = 20 if o == 'A' else 50 + 16 * b_uses
        b_uses += o == 'B'
        t = 0.0 if k == 0 else 10.0 * k
        c.path(t, np.concatenate([np.zeros(int(d * RATE / 1000)), irs[o]]))
        if k:
            c.stop_capture(t, t + 0.06)
            c.ev(t + 0.06, 'restart_devices')
            c.marks.append((t + 0.06, f'c{k}{o}'))
            c.word(t + 0.1, 0.3, f'early.c{k}')
            c.word(t + 3.5, 0.6, f'late.c{k}')
    c.goal = {'words_early': 'higher'}
    return c


def _loud_echo(name, seed, rep, echo):
    c = Call(name, seed, 50, rep)
    c.far_speech(0.0)
    lab_call(c)
    c.path(0, ir(c, 'spk', 40, gain_db=-6.0 if echo else -150.0))
    for k in range(16):
        t = 6.0 + 2.5 * k
        lvl, tag = (-12.0, 'e6') if k % 2 == 0 else (-16.0, 'e10')
        c.word(t, 0.6, f'{tag}.{k}', level_db=lvl)
        c.words.append((t, t + 0.2, f'start.{tag}.{k}'))
    c.goal = {'words_start': 'higher'}
    return c


def a10b_loud_echo(seed, rep):
    """A10b: the near side talks under an echo louder than its voice (echo about 6 and
    10 dB over the words at the microphone, a stable path, the far side talking all
    along): AEC3 cuts the words' starts. Words of 0.6 s every 2.5 s from 6 s; measured
    whole and in their first 0.2 s (start.*). Compare with a10b_loud_echo_ctl."""
    return _loud_echo('a10b_loud_echo', seed, rep, True)


def a10b_loud_echo_ctl(seed, rep):
    """The control of a10b_loud_echo: the same far side and words, no echo path."""
    return _loud_echo('a10b_loud_echo_ctl', seed, rep, False)


def a6_output_return(seed, rep):
    """A6 as recorded live (a6share restart-far): two outputs, looped into the
    microphone, whose echo comes 60 ms (A) and 180 ms (B) after what is played, ABABABA, a change every 10 s: capture
    stops 30 ms and recording restarts (patch 0014). Each output comes back on the
    same path, so filters kept for it can cancel its echo again. Words 0.5 s and
    3.5 s after each change. Goal: the word at 0.5 s; the echo must not grow."""
    c = Call('a6_output_return', seed, 70, rep)
    c.far_speech(0.0)
    # As the lab's outputs, monitors looped into the microphone: short paths
    # (a few ms of decay), which filters can cancel by 20 dB and more.
    irs = {'A': ir(c, 'A', 0, tau=0.002), 'B': ir(c, 'B', 0, tau=0.003)}
    for k, o in enumerate('ABABABA'):
        d = 60 if o == 'A' else 180
        t = 0.0 if k == 0 else 10.0 * k
        c.path(t, np.concatenate([np.zeros(int(d * RATE / 1000)), irs[o]]))
        if k:
            c.stop_capture(t, t + 0.03)
            c.ev(t + 0.03, 'restart_recording')
            c.marks.append((t + 0.03, f'c{k}{o}'))
            c.word(t + 0.5, 0.6, f'w0.5.c{k}')
            c.word(t + 3.5, 0.6, f'w3.5.c{k}')
    c.goal = {'words_mean': 'higher'}
    return c


def a10b_headset_to_speakers(seed, rep):
    """A10b (A6's case through a headset): headset for 10 s, then speakers (30 ms) with a
    device change (60 ms stop, restart for other devices); words 0.5 s and 3.5 s after."""
    c = Call('a10b_headset_to_speakers', seed, 22, rep)
    c.far_speech(0.0)
    lab_call(c)
    c.path(0, None)
    c.path(10.0, ir(c, 'spk', 30))
    c.stop_capture(10.0, 10.06)
    c.ev(10.06, 'restart_devices')
    c.marks.append((10.06, 'change'))
    c.word(10.5, 0.6, 'w0.5')
    c.word(13.5, 0.6, 'w3.5')
    c.goal = {'words_w0.5': 'higher', 'echo_0.0-1.0@change': 'lower'}
    return c


def a7_srcmove(seed, rep):
    """A7: PulseAudio moves the recording stream with no change of path: capture stops 40
    ms, the echo comes 10-45 ms later in the new stream (by seed), and the realign
    (patch 0015: restart for recording). Goal: echo let through in the first second."""
    c = Call('a7_srcmove', seed, 20, rep)
    c.far_speech(0.0)
    shift = [10, 15, 20, 25, 30, 35, 40, 45][(seed - 1) % 8]
    spk = ir(c, 'spk', 0)
    c.path(0, np.concatenate([np.zeros(int(40 * RATE / 1000)), spk]))
    c.path(10.0, np.concatenate([np.zeros(int((40 + shift) * RATE / 1000)), spk]))
    c.stop_capture(10.0, 10.04)
    c.ev(10.04, 'restart_recording')
    c.marks.append((10.04, 'move'))
    c.word(10.5, 0.6, 'w0.5')
    c.word(13.5, 0.6, 'w3.5')
    c.info['shift_ms'] = shift
    c.goal = {'leak_ms@move': 'lower', 'echo_0.0-1.0@move': 'lower'}
    return c


def a7_srcmove_marked(seed, rep):
    """A7: PulseAudio moves the recording stream with no change of path: capture stops 40
    ms, the echo comes 10-45 ms later in the new stream (by seed), and the realign
    (patch 0015: restart for recording). Goal: echo let through in the first second."""
    c = Call('a7_srcmove_marked', seed, 20, rep)
    c.far_speech(0.0)
    shift = [10, 15, 20, 25, 30, 35, 40, 45][(seed - 1) % 8]
    spk = ir(c, 'spk', 0)
    c.path(0, np.concatenate([np.zeros(int(40 * RATE / 1000)), spk]))
    c.path(10.0, np.concatenate([np.zeros(int((40 + shift) * RATE / 1000)), spk]))
    c.stop_capture(10.0, 10.04)
    c.ev(10.04, 'move_stream')
    c.marks.append((10.04, 'move'))
    c.word(10.5, 0.6, 'w0.5')
    c.word(13.5, 0.6, 'w3.5')
    c.info['shift_ms'] = shift
    c.goal = {'leak_ms@move': 'lower', 'echo_0.0-1.0@move': 'lower'}
    return c


def a7_srcmove_same(seed, rep):
    """A7: PulseAudio moves the recording stream with no change of path: capture stops 40
    ms, the echo comes 10-45 ms later in the new stream (by seed), and the realign
    (patch 0015: restart for recording). Goal: echo let through in the first second."""
    c = Call('a7_srcmove_same', seed, 20, rep)
    c.far_speech(0.0)
    shift = 0
    spk = ir(c, 'spk', 0)
    c.path(0, np.concatenate([np.zeros(int(40 * RATE / 1000)), spk]))
    c.path(10.0, np.concatenate([np.zeros(int((40 + shift) * RATE / 1000)), spk]))
    c.stop_capture(10.0, 10.04)
    c.ev(10.04, 'move_stream')
    c.marks.append((10.04, 'move'))
    c.word(10.5, 0.6, 'w0.5')
    c.word(13.5, 0.6, 'w3.5')
    c.info['shift_ms'] = shift
    c.goal = {'leak_ms@move': 'lower', 'echo_0.0-1.0@move': 'lower'}
    return c


def _a8(name, seed, rep, d1, d2):
    c = Call(name, seed, 14, rep)
    c.far_speech(0.0)
    spk = ir(c, 'spk', 0)
    c.path(0, np.concatenate([np.zeros(int(d1 * RATE / 1000)), spk]))
    if d2 != d1:
        c.path(10.0, np.concatenate([np.zeros(int(d2 * RATE / 1000)), spk]))
    c.jitter(0.05, 3)
    c.marks.append((10.0, 'jump'))
    c.word(10.5, 0.4, 'w0.5', level_db=-28)
    c.word(11.0, 0.4, 'w1.0', level_db=-28)
    return c


def a8_drop(seed, rep):
    """A8: render jitter all along (each 10 ms frame held 1-3 frames with p 0.05: the echo
    comes before the delay headroom), and an unmarked drop of the echo's delay 60 -> 30 ms
    at 10 s; quiet words (-28 dB) 0.5 s and 1 s after. Goal: words and echo after the drop
    (compare with a8_drop_ref, the same call at 30 ms all along)."""
    c = _a8('a8_drop', seed, rep, 60, 30)
    c.goal = {'words_w1.0': 'higher', 'words_w0.5': 'higher', 'echo_0.2-1.0@jump': 'lower'}
    return c


def a8_drop_ref(seed, rep):
    """a8_drop without the drop: 30 ms all along, the same jitter and words."""
    c = _named(_a8('a8_drop', seed, rep, 30, 30), 'a8_drop_ref')
    c.goal = {}
    return c


def a8_jitter(seed, rep):
    """A8 jitter alone: 60 ms all along with the render jitter; the same words."""
    c = _named(_a8('a8_drop', seed, rep, 60, 60), 'a8_jitter')
    c.goal = {'echo_steady': 'lower', 'words_mean': 'higher'}
    return c


def _named(c, name):
    """The same signals (drawn under the a8_drop seeds) under another scenario name."""
    c.name = name
    return c


def a10c_mid(seed, rep):
    """A10c (aec3sim v2's MID group): the echo path changes mid-conversation with no event
    (120<->5 ms or 30<->2 ms by seed, every 20 s), near words at 6.5, 9.5 and 13 s after each
    change, both sides at the same level; comfort noise in the far-only stretches."""
    pairs = [(120, 5), (5, 120), (30, 2), (2, 30)]
    d1, d2 = pairs[(seed - 1) % 4]
    c = Call('a10c_mid', seed, 90, rep)
    c.far_speech(0.0, pause=0.15)
    i1, i2 = ir(c, 'A', 0), ir(c, 'B', 0, tau=0.025)
    for k in range(5):
        t = 0.0 if k == 0 else 10.0 + (k - 1) * 20 + 3.0
        d, h = (d1, i1) if k % 2 == 0 else (d2, i2)
        c.path(t, np.concatenate([np.zeros(int(d * RATE / 1000)), h]))
        if k:
            c.marks.append((t, f'c{k}'))
    for k in range(4):
        base = 10.0 + k * 20
        for ms in (9.5, 12.5, 16.0):
            c.word(base + ms, 0.6, f'w{k}.{ms}')
    c.info['delays_ms'] = [d1, d2]
    c.goal = {'words_mean': 'higher', 'cn_far_abs': 'lower'}
    return c


def a10c_reopen(seed, rep):
    """A10c d: a short echo (2 ms) and the microphone reopened (2 s stop, restart for
    recording): the buffer moves after the restart. Words 0.35 and 2 s after; comfort noise
    in the far-only stretches."""
    c = Call('a10c_reopen', seed, 20, rep)
    c.far_speech(0.0)
    c.path(0, ir(c, 'spk', 2))
    c.stop_capture(8.0, 10.0)
    c.ev(10.0, 'restart_recording')
    c.marks.append((10.0, 'reopen'))
    c.word(10.35, 0.6, 'w0.35')
    c.word(12.0, 0.6, 'w2.0')
    c.goal = {'echo_0.0-1.0@reopen': 'lower', 'words_w0.35': 'higher', 'cn_far_abs': 'lower'}
    return c


# ------------------------------------------------------------------ A4: a headset's call start

LAB_ROOM_DBFS = -52.0   # mic.sh's UNMUTE_NOISE_DB
LAB_FAR_DBFS = -22.5    # what a plays of b's speech in the series (out-a, measured)


def _butter_mag(f, fc, order, high):
    r = (f / fc) if high else (fc / np.maximum(f, 1e-9))
    with np.errstate(divide='ignore'):
        return 1.0 / np.sqrt(1.0 + r ** (-2 * order))


def lab_room(rng, n):
    """The call lab's room (unmute-sound.sh's room.sh, ffmpeg): a fan (brown noise, 40-800
    Hz), mains hum (100, 200, 300 Hz and 29 Hz, amplitudes 0.05/0.025/0.012/0.006) and hiss
    (white above 3 kHz), mixed as ffmpeg does and set to LAB_ROOM_DBFS RMS: almost all its
    power under 1 kHz, where speech through the call has little (16-bit units)."""
    m = 1 << int(np.ceil(np.log2(n + 1)))
    f = np.fft.rfftfreq(m, 1 / RATE)
    def shaped(g):
        y = np.fft.irfft(np.fft.rfft(rng.standard_normal(m)) * g, m)[:n]
        return y / (np.sqrt(np.mean(y * y)) + 1e-12)
    fan = shaped(np.where(f > 0, 1.0 / np.maximum(f, 1.0), 0.0) * _butter_mag(f, 40.0, 2, True) * _butter_mag(f, 800.0, 2, False))
    hiss = shaped(_butter_mag(f, 3000.0, 2, True))
    t = np.arange(n) / RATE
    hum = (0.05 * np.sin(2 * np.pi * 100 * t) + 0.025 * np.sin(2 * np.pi * 200 * t + 1)
           + 0.012 * np.sin(2 * np.pi * 300 * t + 2) + 0.006 * np.sin(2 * np.pi * 29 * t))
    # ffmpeg's levels: hum RMS 0.0407, hiss 0.0162 (white of amplitude 0.03 above 3 kHz),
    # the fan the rest of the room's 0.1096 (= -52 dBFS before its -32.8 dB of volume).
    y = 0.1005 * fan + 0.0162 * hiss + hum
    return y * (10 ** (LAB_ROOM_DBFS / 20) * 32768.0) / np.sqrt(np.mean(y * y))


def call_voice(c):
    """The far end as the series' copy a plays it: speech through the other copy's
    processing and Opus has almost nothing under 250 Hz and little over 4 kHz (out-a of series
    34: -47 dB at 62-125 Hz, -28 at 187-250, -9 at 500-1000, -37 at 6-8 kHz against its
    total; fitted within 3 dB), at LAB_FAR_DBFS while it talks."""
    m = 1 << int(np.ceil(np.log2(c.n + 1)))
    f = np.fft.rfftfreq(m, 1 / RATE)
    g = _butter_mag(f, 400.0, 4, True) * _butter_mag(f, 3000.0, 2, False)  # fitted to out-a
    y = np.fft.irfft(np.fft.rfft(c.far, m) * g, m)[:c.n]
    c.far = y * (10 ** (LAB_FAR_DBFS / 20) * 32768.0) / rms_active(y)


def lab_call(c):
    """A call as the lab's series make it: its room (lab_room) and the far end as copy a
    plays it (call_voice). Every scenario without an echo path for part of the call has
    it (a headset is where the early no-echo routes act: in a quiet room they find what
    the lab's never lets them)."""
    c.lab_room = True
    call_voice(c)


def far_spurts(c, start, end=None):
    """A far end that talks in sentences: spurts of 1.5-3.5 s of speech and gaps of
    0.9-1.8 s of silence (the room's noise only), from `start` s."""
    end = c.n / RATE if end is None else end
    r = rng_for(c.key, c.seed, 'spurts')
    t = start
    while t < end:
        d = float(r.uniform(1.5, 3.5))
        c.far_speech(t, min(end, t + d))
        t += d + float(r.uniform(0.9, 1.8))


A4_FAR_START = [0.0, 0.0, 0.0, 0.0, 0.5, 1.0, 1.5, 2.0]


def a4_headset_start(seed, rep):
    """A4: a headset (no echo path) at a call's start, the far end talking in sentences
    from 0-2 s (by seed) with gaps of room noise, and the near end talking from 0.3 s: a
    0.6 s word every second for 20 s, in the far end's speech and in its gaps. Main holds
    the first words until the legacy transparent mode switches. As the call lab has it
    (series 34): its room (lab_room: fan, hum and hiss at -52 dBFS), the far end as a plays
    it (call_voice: nothing under 250 Hz, -22.5 dBFS) and words at -28 dBFS (5.5 dB under
    the far end). Goal: the words."""
    c = Call('a4_headset_start', seed, 20, rep)
    c.lab_room = True
    far_spurts(c, A4_FAR_START[seed - 1])
    call_voice(c)
    c.path(0, None)
    c.marks.append((0.0, 'start'))
    for k in range(19):
        c.word(0.3 + k, 0.6, f'w{0.3 + k:.1f}', level_db=-5.5)
    c.goal = {'words_mean': 'higher'}
    return c


def a4_headset_lab(seed, rep):
    """A4 as series 34 measured it (mic.sh unmute, UNMUTE_OFFS=2, UNMUTE_SETTLE=20): a
    headset (no echo path), the far end talking from the start without sentences' gaps (the
    lab's speech file), the lab's room in the microphone; after 20 s the microphone is
    muted 2 s (recording stops, patch 0018) and comes back (restart for recording); words at
    -28 dBFS 0.5, 3.5 and 6.5 s after. Goal: the words after the unmute."""
    c = Call('a4_headset_lab', seed, 30, rep)
    c.lab_room = True
    c.far_speech(0.0, pause=0.05)
    call_voice(c)
    c.path(0, None)
    c.stop_capture(20.0, 22.0)
    c.ev(22.0, 'restart_recording')
    c.marks.append((22.0, 'unmute'))
    for k, t in enumerate((0.5, 3.5, 6.5)):
        c.word(22.0 + t, 0.6, f'w{t}', level_db=-5.5)
    c.goal = {'words_mean': 'higher'}
    return c


def spk_clipped_ir(c):
    """A speaker's path with reflections: a direct sound at 15-25 ms (by seed), three
    reflections 12, 27 and 55 ms later (-4, -8, -12 dB) and a room's tail."""
    d = 15 + 10 * ((c.seed - 1) % 3) / 2
    h = np.zeros(int(0.2 * RATE))
    i0 = int(d * RATE / 1000)
    h[i0] = 1.0
    for dt, g in ((12, -4), (27, -8), (55, -12)):
        h[i0 + int(dt * RATE / 1000)] += 10 ** (g / 20) * (1 if dt != 27 else -1)
    tail = room_ir(rng_for(c.key, c.seed, 'ir', 'tail'), 0.05, -12.0, d)
    h[:len(tail)] += tail
    return h


def a4_spk_clipped(seed, rep):
    """A4 safety: speakers whose path clips (the render driven 10 dB into a hard limit)
    and has reflections, the far end talking in sentences with gaps of room noise, near
    words in double talk every 2 s. No evidence of 'no echo' may ever be found here."""
    c = Call('a4_spk_clipped', seed, 20, rep)
    c.room_noise = 60.0
    far_spurts(c, A4_FAR_START[seed - 1])
    c.speaker = lambda x: np.clip(3.2 * x, -5000.0, 5000.0) / 3.2
    c.path(0, 0.5 * spk_clipped_ir(c))
    c.marks.append((0.0, 'start'))
    for k in range(9):
        c.word(1.0 + 2 * k, 0.6, f'w{1.0 + 2 * k:.1f}')
    c.goal = {'words_mean': 'higher'}
    return c


def a4_spk_quiet(seed, rep):
    """A4 safety margin: speakers with a weak coupling (-26 dB, as some laptops), the far
    end in sentences with gaps of room noise, near words every 2 s. The evidence's bound
    is an echo gain below about 0.007 (-43 dB): none may be found here."""
    c = Call('a4_spk_quiet', seed, 20, rep)
    c.room_noise = 60.0
    far_spurts(c, A4_FAR_START[seed - 1])
    c.path(0, ir(c, 'spk', 25, gain_db=-26.0))
    c.marks.append((0.0, 'start'))
    for k in range(9):
        c.word(1.0 + 2 * k, 0.6, f'w{1.0 + 2 * k:.1f}')
    c.goal = {'words_mean': 'higher'}
    return c


def a4_spk_steady(seed, rep):
    """A4 safety: speakers (-6 dB, 40 ms) with the far end talking from the first frame
    to the end, the near end silent, the room's noise. No evidence may be found."""
    c = Call('a4_spk_steady', seed, 20, rep)
    c.room_noise = 60.0
    c.far_speech(0.0)
    c.path(0, ir(c, 'spk', 40))
    c.marks.append((0.0, 'start'))
    c.goal = {}
    return c


def _a4_spk_weak(name, seed, rep, gain_db, room):
    """A4 safety at the evidence's bound: speakers coupled weakly (gain_db), the far end
    in sentences with gaps, near words every 2 s, with or without a room's noise. The
    transparent mode assumes an echo at -40 dB: a switch here lets more echo through."""
    c = Call(name, seed, 20, rep)
    c.room_noise = 60.0 if room else 0.0
    far_spurts(c, A4_FAR_START[seed - 1])
    c.path(0, ir(c, 'spk', 25, gain_db=gain_db))
    c.marks.append((0.0, 'start'))
    for k in range(9):
        c.word(1.0 + 2 * k, 0.6, f'w{1.0 + 2 * k:.1f}')
    c.goal = {'words_mean': 'higher'}
    return c


def a4_spk_33(seed, rep):
    return _a4_spk_weak('a4_spk_33', seed, rep, -33.0, True)


def a4_spk_36(seed, rep):
    return _a4_spk_weak('a4_spk_36', seed, rep, -36.0, True)


def a4_spk_38(seed, rep):
    return _a4_spk_weak('a4_spk_38', seed, rep, -38.0, True)


def a4_spk_33q(seed, rep):
    return _a4_spk_weak('a4_spk_33q', seed, rep, -33.0, False)


def a4_spk_36q(seed, rep):
    return _a4_spk_weak('a4_spk_36q', seed, rep, -36.0, False)


def a4_spk_38q(seed, rep):
    return _a4_spk_weak('a4_spk_38q', seed, rep, -38.0, False)


def band_limited_ir(c, gain_db, lo=1000.0, hi=3000.0):
    """A small speaker's path: the room's response (25 ms) band-limited to lo..hi Hz, its
    power gain gain_db inside that band (none outside)."""
    h = ir(c, 'spk', 25, gain_db=0.0)
    m = 1 << int(np.ceil(np.log2(len(h) * 4)))
    H = np.fft.rfft(h, m)
    f = np.fft.rfftfreq(m, 1 / RATE)
    band = (f >= lo) & (f <= hi)
    H[~band] = 0.0
    H *= np.sqrt(10 ** (gain_db / 10) / np.mean(np.abs(H[band]) ** 2))
    return np.fft.irfft(H, m)[: len(h)]


def _a4_spk_band(name, seed, rep, gain_db, room):
    """A4 safety: a small speaker whose echo is only in 1-3 kHz (gain_db there, nothing
    elsewhere), the far end in sentences with gaps, near words every 2 s, with or without
    a room's noise. Every band the far end excites must show; none may be found here."""
    c = Call(name, seed, 20, rep)
    c.room_noise = 60.0 if room else 0.0
    far_spurts(c, A4_FAR_START[seed - 1])
    c.path(0, band_limited_ir(c, gain_db))
    c.marks.append((0.0, 'start'))
    for k in range(9):
        c.word(1.0 + 2 * k, 0.6, f'w{1.0 + 2 * k:.1f}')
    c.goal = {'words_mean': 'higher'}
    return c


def a4_band_30(seed, rep):
    return _a4_spk_band('a4_band_30', seed, rep, -30.0, True)


def a4_band_36(seed, rep):
    return _a4_spk_band('a4_band_36', seed, rep, -36.0, True)


def a4_band_40(seed, rep):
    return _a4_spk_band('a4_band_40', seed, rep, -40.0, True)


def a4_band_30q(seed, rep):
    return _a4_spk_band('a4_band_30q', seed, rep, -30.0, False)


def a4_band_36q(seed, rep):
    return _a4_spk_band('a4_band_36q', seed, rep, -36.0, False)


def a4_band_40q(seed, rep):
    return _a4_spk_band('a4_band_40q', seed, rep, -40.0, False)


SCENARIOS = {f.__name__: f for f in (a1_unmute_silent, a2_music_start, a2_headset_start, a2_far_restart,
                                     a6_output_change, a6_output_return, a10b_loud_echo, a10b_loud_echo_ctl, a10b_headset_to_speakers, a7_srcmove, a7_srcmove_marked, a7_srcmove_same, a8_drop,
                                     a8_drop_ref, a8_jitter, a10c_mid, a10c_reopen,
                                     a4_headset_start, a4_headset_lab, a4_spk_clipped, a4_spk_quiet, a4_spk_steady,
                                     a4_spk_33, a4_spk_36, a4_spk_38, a4_spk_33q, a4_spk_36q, a4_spk_38q,
                                     a4_band_30, a4_band_36, a4_band_40, a4_band_30q, a4_band_36q, a4_band_40q)}
ITEMS = {'A1': ['a1_unmute_silent'], 'A2': ['a2_music_start', 'a2_headset_start', 'a2_far_restart'],
         'A6': ['a6_output_change', 'a6_output_return'], 'A10b': ['a10b_headset_to_speakers', 'a10b_loud_echo', 'a10b_loud_echo_ctl'], 'A7': ['a7_srcmove', 'a7_srcmove_marked', 'a7_srcmove_same'],
         'A8': ['a8_drop', 'a8_jitter'], 'A10c': ['a10c_mid', 'a10c_reopen'],
         'A4': ['a4_headset_start', 'a4_headset_lab', 'a4_spk_clipped', 'a4_spk_quiet', 'a4_spk_steady',
                'a4_spk_33', 'a4_spk_36', 'a4_spk_38', 'a4_spk_33q', 'a4_spk_36q', 'a4_spk_38q',
                'a4_band_30', 'a4_band_36', 'a4_band_40', 'a4_band_30q', 'a4_band_36q', 'a4_band_40q']}


# ------------------------------------------------------------------ writing

def write_wav(path, x):
    with wave.open(str(path), 'wb') as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(RATE)
        w.writeframes(x.astype('<i2').tobytes())


def write_call(c, d):
    d.mkdir(parents=True, exist_ok=True)
    sig = c.render()
    for k, x in sig.items():
        write_wav(d / f'{k}.wav', x)
    ev = sorted(c.events)
    (d / 'events.txt').write_text(''.join(f'{f} {t}\n' for f, t in ev))
    meta = dict(scenario=c.name, seed=c.seed, replica=c.replica, rate=RATE, seconds=c.n / RATE,
                words=c.words, marks=c.marks, nocap=c.nocap, goal=c.goal, info=c.info,
                echo_on=[(t, ir is not None) for t, ir in c.echo_paths], version=VERSION)
    (d / 'case.json').write_text(json.dumps(meta, indent=1))


def call_dir(root, scen, seed, rep):
    return root / scen / (f's{seed}' + (f'r{rep}' if rep else ''))


def generate(root, scenarios, seeds, replicas):
    root.mkdir(parents=True, exist_ok=True)
    made = []
    for s in scenarios:
        for seed in seeds:
            for rep in range(replicas + 1):
                d = call_dir(root, s, seed, rep)
                if not (d / 'case.json').exists():
                    write_call(SCENARIOS[s](seed, rep), d)
                made.append(d)
    return made


def digest(dirs, root):
    lines = []
    for d in dirs:
        for f in sorted(d.iterdir()):
            lines.append(f'{hashlib.sha256(f.read_bytes()).hexdigest()}  {f.relative_to(root).as_posix()}')
    return '\n'.join(lines) + '\n'


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    ap.add_argument('--out', required=True)
    ap.add_argument('--scenario', action='append')
    ap.add_argument('--seeds', default='1-8')
    ap.add_argument('--replicas', type=int, default=2)
    ap.add_argument('--write-sha', help='write the corpus digest here')
    ap.add_argument('--check', help='compare with this digest; exit 1 on a difference')
    a = ap.parse_args()
    lo, _, hi = a.seeds.partition('-')
    seeds = list(range(int(lo), int(hi or lo) + 1))
    root = pathlib.Path(a.out).expanduser().resolve()
    dirs = generate(root, a.scenario or list(SCENARIOS), seeds, a.replicas)
    text = digest(dirs, root)
    if a.write_sha:
        pathlib.Path(a.write_sha).write_text(text)
    if a.check:
        want = set(pathlib.Path(a.check).read_text().split('\n'))
        got = set(text.split('\n'))
        bad = sorted(x.split()[-1] for x in (want ^ got) if x)
        if bad:
            sys.exit('corpus differs from the digest: ' + ', '.join(bad[:20]))
        print(f'corpus matches {a.check} ({len(got) - 1} files)')
    print(f'{len(dirs)} calls in {root}')


if __name__ == '__main__':
    main()
