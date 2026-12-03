# Offline echo bench

A branch's AEC3 (the pinned WebRTC with the branch's `tools/webrtc/patches/webrtc`) on
synthetic calls, without real time and without sound devices, against main, paired by
seed. One command per comparison:

    nice -n 19 python3 tools/offline-bench/bench.py --jobs 4 \
        --variant main=origin/main --variant x=lab/aec3-BRANCH [--item A8] [--scenario NAME]

Variants: `NAME=REF[,EXTRA.patch...]`, `NAME=upstream[@REF]` (the WebRTC REF pins with no
Fogata patch), `NAME=REF:N` (REF's first N patches, to bisect the stack), `NAME=exe:PATH`.

## Parts

- `build.py`: takes the sources with `git archive` from a WebRTC checkout (default
  `~/webrtc-work/webrtc/src`, only read; `fetch-webrtc.sh` fetches just what is needed where
  there is none), applies the patches, compiles ~540 files with clang (no gn) into a
  content-addressed object cache (a branch recompiles only what its patches touch) and links
  `bench.cc`. Writes the frozen-source manifest (sha256 of every file the driver was built
  from, per WebRTC commit + patch set); `manifests/` holds the frozen ones, a build that
  differs from its frozen manifest stops. An object is taken from the cache only when its
  source and every header it included (its dependency file, read from the compiler's working
  folder when ccache with CCACHE_BASEDIR writes relative paths) are the same; an entry that
  does not name its own source is never taken. `test_build.py` checks that a changed source
  or header compiles again, plainly, with relative dependency paths and behind ccache.
- `bench.cc`: the driver. Fogata's AEC3 configuration (512 samples of delay headroom), 48 kHz
  files, 10 ms frames, as fast as it goes; events for render jitter, capture stops and the
  restarts Fogata's patches add (a tree without them, upstream or a prefix of the stack, does
  what it has). Deterministic. Chains (`--chain`): `aec3` (default) = the audio processing
  with the echo canceller alone, AEC3 at its internal 32 kHz as Fogata runs it; `ec3` = AEC3
  itself at 16 kHz with no audio processing around it, as the channel's simulators (aec3sim,
  jp, bsh) drive it; `app` = also the high-pass filter, noise suppression and AGC1. The two
  first do not always agree (see the validation below): run both.
- `corpus.py`: the synthetic corpus (no real voice), one scenario per open item, 8 seeds,
  every component written apart (`mic = voice + echo + noise` exactly), and noise replicas.
  `corpus.sha256` is its digest; the bench checks it.
- `metrics.py`: words, residual echo (also in double talk), comfort noise level and spectrum,
  reconvergence after each event; `test_metrics.py` checks them on outputs made by hand.
- `bench.py`: corpus, builds, runs (cached per driver binary), the paired report, the
  noise band, the verdicts.
- `.github/workflows/offline-bench.yml`: the same on GitHub, one job per scenario (by hand).

## Scenarios

| scenario | item | what | goal |
|---|---|---|---|
| a1_unmute_silent | A1 | starts in silence and muted, far from 3 s, unmute at 8 s (restart for recording) | echo 0-1 s after the unmute |
| a2_music_start | A2 | music (an exact loop) through speakers from the first frame | echo 1-6 s |
| a2_headset_start | A2 | headset (no echo), both talking from the start | words (A2 v2's cost) |
| a2_far_restart | A2 | recording restarted with the far side talking | word at 0.5 s, echo 0-1 s |
| a6_output_change | A6 | outputs A/B, B moved 16 ms at each return (bsh16), ABABABA | early words; echo 0-0.3 s |
| a10b_headset_to_speakers | A10b | headset, then speakers with a device change | word at 0.5 s, echo 0-1 s |
| a7_srcmove | A7 | recording stream moved: 40 ms stop, echo 10-45 ms later, realign | echo let through |
| a8_drop | A8 | render jitter all along, unmarked drop 60 -> 30 ms, quiet words | words at 0.5/1 s, echo |
| a8_drop_ref | A8 | the same at 30 ms all along (the jump cost's reference) | none |
| a8_jitter | A8 | the jitter alone at 60 ms | echo, words |
| a10c_mid | A10c | aec3sim's MID: the echo path changes mid-call with no event | words, comfort noise |
| a10c_reopen | A10c | short echo (2 ms), microphone reopened (buffer change) | echo 0-1 s, word at 0.35 s, comfort noise |
| a4_headset_start | A4 | headset (no echo path), the far end in sentences from 0-2 s, a room's noise, a word every second | words |
| a4_spk_clipped, a4_spk_quiet, a4_spk_steady | A4 | speakers that clip, couple at -26 dB, or with the far end talking all along | nothing worse (no early switch) |
| a4_spk_33/36/38, a4_spk_33q/36q/38q | A4 | weak speakers at -33/-36/-38 dB, with and without a room's noise | nothing worse |
| a4_band_30/36/40, a4_band_30q/36q/40q | A4 | a small speaker's echo only in 1-3 kHz at -30/-36/-40 dB there | nothing worse |

## Noise band and verdicts

The reference also runs each call with the microphone's noise drawn anew (2 replicas;
voice and echo identical). Per scenario and measure, `d_k` = mean over seeds of (replica k
- reference); band = 2 x max(RMS of the `d_k`, SD of the per-seed differences / sqrt(seeds)),
with a floor (0.1 dB, 50 ms, 0.05 s). A variant's paired mean difference counts only outside
the band. "Never worse in anything": a variant is WORSE if any measure of any scenario is
worse beyond its band (better words with more echo is worse); an item PASSES if one of its
goal measures is better and nothing anywhere is worse.

## Validation (Dec 1, this PC, 8 seeds, 2 noise replicas of main)

Against what the series and the channel's simulators measured:

| branch | measured before | bench, `aec3` (product path) | bench, `ec3` (AEC3 at 16 kHz) |
|---|---|---|---|
| A2 v2 `c3a14660` | worse with headsets (series) | SAME: no measure outside the band; with no echo path its output is the same as main's | SAME |
| A6 hueco `019a3715` | +7 dB echo in shift cases (channel) | WORSE: echo 1-6 s after the shifted returns +1.2/+1.4 dB (c3B 4/8, c5B 6/8 seeds), echo in double talk +2.4 dB (8/8, worst +6 dB), early word c4 -3.1 dB | WORSE: echo 1-6 s c3B +1.1 dB (7/8), double talk +1.6 dB (5/8) |
| A8 fix2 `89f027f5` | ~11 dB at 1 s, jitter / 60->30 (channel) | SAME: bit for bit as main; its "echo delay jumped" never logged (0 of 8) | SAME |
| A10c d-0020-fix `7689c174` | MID words -0.24 dB (aec3sim) | SAME: as main but for one window | WORSE: echo 0-1 s after the microphone reopens +0.74 dB (4/8, worst +2.6); MID words -0.06 dB (band 0.54) |

Not reproduced: A2 v2 and A8 fix2 (their patches never act on these calls), A10c's MID word
cost (aec3sim built from the same trees gives -0.38 dB on this PC; the bench's MID calls
are not aec3sim's signals). The `aec3` and `ec3` chains differ: on the A10c line only the
16 kHz AEC3 alone shows the cost; the patch is all but inert through the audio processing
at 32 kHz.

## Upstream and the patch stack (Dec 1, `aec3` chain)

Upstream WebRTC (the pinned commit, no Fogata patch) against main: the same as main on
a1_unmute_silent, a2_music_start, a2_headset_start, a8_*, a10c_mid (those costs are
WebRTC's own); far more echo after every restart or device change (+11 to +38 dB in the
first 0.3-1 s) but better words there (+5 to +30 dB). Bisected over main's stack
(`REF:N`; prefixes with the same driver binary share results): 0001-0008 change nothing
here; 0009 and 0010 bring the word cost after a restart together with the echo gain
(a6 early words -9.4 -> -38.7 -> -39.6 dB, echo 0-0.3 s at c3B -4.8 -> -35.4 -> -43.4 dB;
a2_far_restart, a7_srcmove and a10c_reopen the same way at 0010); 0011-0015 change
nothing here but 0014; 0016 brings a10b's (headset to speakers) word cost at 0.5 s (-6.2
-> -23.6 dB) with its echo gain (-9.6 -> -39.0 dB). No patch is better or worse in
everything: each trades words for echo.
