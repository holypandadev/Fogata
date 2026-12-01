"""Sums up a series run in GitHub Actions (or on the PC) from the runs' metrics.json files
(ci/series_metrics.py), as Markdown.

  series_summary.py collect <results folder> <metrics.jsonl>
      every metrics.json under the folder, one JSON line each
  series_summary.py summary <metrics.jsonl> [--title <text>] [--same]
      validity (runs dropped for an xrun or an underrun, a run with one does not count),
      per scenario and measure: each build's median, the candidate minus the baseline paired
      by seed and repeat, the noise (spread of the baseline across seeds, and of each build's
      median across repeats), the headset hold, the checks of the validation that apply to
      this run (--same: both builds are main, the noise check; otherwise the agreement with
      the PC's A2 v3 - main), and five lines for RESUMEN
  series_summary.py verdict <main x3 metrics.jsonl> <A2 v3 metrics.jsonl>
  [--rule window|window-err|strict|none] with any of them: which runs are dropped (see RULE)
      the validation's verdict from both runs, with its numbers

The validation (director, 2026-12-01). Validity: a run is dropped for an xrun or an underrun
inside its measured window (from the call connected to the end; RULE window); pw-top's xrun
counts over each node's life are not used, and window-err and strict are told beside it. More
than 10 % dropped: FAIL (the runners are unusable); a candidate dropped more than 10 points
more often than the baseline is marked worse.
Notes: in GitHub's runs every run had pw-top xrun counts of a few on its streams (1-9 rises in
the window in the first two); a check of the same runs on the PC (2026-12-01, 6 runs) is not a
fair baseline: the PC had a load of 48-50 on 16 threads meanwhile (counts in the thousands).
Per measure:
- noise: main against main in Actions, the spread (max - min) of each build's median over the
  seeds across the 3 repeats, at most 1.25 times the PC's (PC_NOISE);
- agreement: A2 v3 - main in Actions (median over seeds and repeats of the paired
  differences) within the PC's value (PC_A2) +- the PC's noise, with the same sign where the
  PC's difference is larger than its noise;
- the headset hold (bimodal, no means): n >= 16 per build; each build's share of runs held
  under 4 s within +-15 points of the PC's, and its median on the same side of 4 s as the
  PC's.
Outcome: everything passes: Actions confirms all 7 items in parallel; only timing measures
(the hold, the reconvergence) fail: Actions confirms the non-timing items, A8 and the delay
items stay on the PC; the validity or a noise check fails: Actions is not used."""
import collections, json, pathlib, sys
import numpy as np

# The PC's references, computed with ci/series_metrics.py's own measures from the PC's
# series folders on 2026-12-01 (the runs listed in each folder's m-* manifests, every run,
# as the PC's series counted them). The noise: max - min of main's median (a6main, 0001-0016)
# across the PC's series with at least 3 runs of it.
PC_NOISE = {
    # a2v3m/m-start -26.71, a2v2m/m-start -29.96, a8m/m-start -29.34 dB
    ('music-start', 'echo_1_6'): 3.25,
    # a2v3m -57.32, a2v2m -56.35, a8m -56.05 dBFS
    ('music-start', 'floor'): 1.27,
    # a2v3m/m-dw +2.34, a2v2m/m-dw +1.33 dB
    ('dt-start', 'start_vs_ref'): 1.01,
    # a2v3m/m-re 3.03, a2v2m/m-re 2.85, a8m/m-re 2.12 dB (far)
    ('restart-far', 'words_lost'): 0.91,
    # a2v3m 2.53, a2v2m 0.66, a8m 2.87 dB
    ('restart-far', 'reconv_1_2'): 2.21,
}
# A2 v3 (a2v3n, lab/aec3-a2-v3@3a357939) - main (a6main), a2v3m/series.log's series
# (2026-12-01 06:57-08:15), paired by round, median.
PC_A2 = {
    ('music-start', 'echo_1_6'): -6.07,      # medians -34.02 vs -26.71 (n 6)
    ('music-start', 'floor'): -1.03,         # -58.13 vs -57.32 (n 6)
    ('dt-start', 'start_vs_ref'): 0.54,      # +2.57 vs +2.34 (n 10)
    ('restart-far', 'words_lost'): 0.07,     # 2.81 vs 3.03 (n 6)
    ('restart-far', 'reconv_1_2'): -0.86,    # 1.05 vs 2.53 (n 6)
}
# The headset hold at a call's start in a2v3m (n 10 each): median and share under 4 s.
PC_HOLD = {'baseline': (2.0, 60.0), 'candidate': (8.0, 20.0)}
# The PC's noise of the hold, for reference only (a2v3m 2.0, a2v2m 2.5, a8m 3.5 s).
PC_HOLD_NOISE = 1.5

ITEMS = [  # (scenario, measure, the item's name, timing)
    ('music-start', 'echo_1_6', 'far echo (music at the start, 1-6 s, dB)', False),
    ('dt-start', 'start_vs_ref', 'echo in double talk (start words vs references, dB)', False),
    ('restart-far', 'words_lost', 'words after an output change (dB lost)', False),
    ('music-start', 'floor', 'comfort noise (floor at b, dBFS)', False),
    ('restart-far', 'reconv_1_2', 'reconvergence (echo 1-2 s after a change, dB)', True),
]
HOLD = ('headset-start', 'held_s')
SCENARIOS = ['music-start', 'dt-start', 'headset-start', 'restart-far', 'restart-same',
             'jump-plain', 'jump-music', 'jump-voice', 'srcmove', 'sinkmove',
             'unmute-headset', 'unmute-speakers']
MEASURES = {
    'music-start': ['echo_1_6', 'floor', 'loudest5s'], 'dt-start': ['start_vs_ref', 'held'],
    'headset-start': ['held_s', 'first3s'],
    'restart-far': ['words_lost', 'dt05_lost', 'reconv_1_2', 'echo_0_1', 'bursts'],
    'restart-same': ['words_lost', 'dt05_lost', 'reconv_1_2', 'echo_0_1', 'bursts'],
    'jump-plain': ['over20_ms', 'bursts'], 'jump-music': ['over20_ms', 'words_lost', 'bursts'],
    'jump-voice': ['over20_ms', 'words_lost', 'bursts'],
    'srcmove': ['over20_ms', 'words_lost', 'bursts'], 'sinkmove': ['over20_ms', 'words_lost', 'bursts'],
    'unmute-headset': ['passed'], 'unmute-speakers': ['passed'],
}
MAX_DROPPED = 10.0


def collect(folder, out):
    n = 0
    with open(out, 'w') as f:
        for p in sorted(pathlib.Path(folder).rglob('metrics.json')):
            try:
                d = json.loads(p.read_text())
            except ValueError:
                continue
            d['path'] = str(p.parent.relative_to(folder))
            f.write(json.dumps(d) + '\n')
            n += 1
    print(f'{n} runs collected into {out}')


def load(path):
    return [json.loads(l) for l in pathlib.Path(path).read_text().split('\n') if l.strip()]


def med(v):
    return float(np.median(v)) if len(v) else float('nan')


def f(x, nd=2):
    return 'n/a' if x is None or x != x else f'{x:+.{nd}f}' if nd else f'{x:.0f}'


def g(x):
    return 'n/a' if x is None or x != x else f'{x:.2f}'


# --rule: which runs are dropped (ci/series_metrics.py's validity()).
#   window      (default, the director's of 2026-12-01) an xrun the server logged or an
#               underrun a copy logged inside the measured window (from connected to the end)
#   window-err  the same, and a rise of pw-top's xrun count of a node inside the window
#   strict      anything at all: pw-top's counts over the nodes' lives, every xrun or underrun
#   none        nothing dropped
RULE = 'window'
RULES = ('window', 'window-err', 'strict', 'none')
# The guard: a candidate whose share of runs with an event in the window is more than this many
# points above the baseline's is marked worse.
GUARD_POINTS = 10.0


def counts(r):
    if RULE == 'none':
        return True
    if RULE == 'strict':
        return bool(r.get('valid'))
    return bool(r.get('valid_window_err' if RULE == 'window-err' else 'valid_window'))


class Series:
    def __init__(self, rows):
        self.rows = rows
        self.made = [r for r in rows if r.get('metrics')]
        self.failed = [r for r in rows if not r.get('metrics')]
        self.dropped = [r for r in self.made if not counts(r)]
        self.valid = [r for r in self.made if counts(r)]
        self.by = collections.defaultdict(dict)  # (scenario, label) -> {(seed, repeat): metrics}
        for r in self.valid:
            self.by[(r['scenario'], r['label'])][(r['seed'], r.get('repeat', 1))] = r['metrics']
        self.repeats = sorted({r.get('repeat', 1) for r in rows})

    def dropped_pct(self):
        return 100.0 * len(self.dropped) / len(self.made) if self.made else float('nan')

    def values(self, sc, m, label, repeat=None):
        return [v[m] for (s, rp), v in sorted(self.by[(sc, label)].items())
                if m in v and (repeat is None or rp == repeat)]

    def paired(self, sc, m):
        a, b = self.by[(sc, 'candidate')], self.by[(sc, 'baseline')]
        return [a[k][m] - b[k][m] for k in sorted(set(a) & set(b)) if m in a[k] and m in b[k]]

    def repeat_spread(self, sc, m, label):
        meds = [med(self.values(sc, m, label, rp)) for rp in self.repeats]
        meds = [x for x in meds if x == x]
        return (max(meds) - min(meds), meds) if len(meds) > 1 else (None, meds)

    def hold(self, label):
        v = np.array(self.values(*HOLD, label))
        return (len(v), med(v), 100.0 * float(np.mean(v < 4)) if len(v) else float('nan'))


def validity_lines(s):
    nos = sum(1 for r in s.made if not r.get('pw_samples'))
    ok = s.dropped_pct() <= MAX_DROPPED
    errs = [r.get('pw_err', 0) for r in s.made]
    rises = [r.get('pw_err_rises_in_window', 0) for r in s.made]
    shares = {}
    for lab in ('baseline', 'candidate'):
        rr = [r for r in s.made if r.get('label') == lab]
        shares[lab] = 100.0 * sum(1 for r in rr if not counts(r)) / len(rr) if rr else float('nan')
    worse = shares['candidate'] - shares['baseline'] > GUARD_POINTS
    return ok, [f"- rule: {RULE}; dropped per build: baseline {shares['baseline']:.1f} %, candidate {shares['candidate']:.1f} %"
                + (f" (WORSE: the candidate more than {GUARD_POINTS:.0f} points above)" if worse else ''),
                f"- pw-top's xrun count per run (the most each node had, summed): "
                f"0 in {sum(1 for e in errs if not e)} of {len(errs)} runs, median {med(errs):.0f}, most {max(errs, default=0)}; "
                f"its rises inside the window: 0 in {sum(1 for e in rises if not e)} runs, median {med(rises):.0f}",
                f"- in the window: runs with an xrun the server logged {sum(1 for r in s.made if r.get('pw_log_xruns_in_window', 0))}, "
                f"with an underrun a copy logged {sum(1 for r in s.made if r.get('app_underruns_in_window', 0))}",f"- runs: {len(s.rows)} reported, {len(s.made)} measured, {len(s.failed)} without measures "
                f"(the lab made no usable recording)",
                f"- dropped: {len(s.dropped)} of {len(s.made)} = {s.dropped_pct():.1f} % under the rule {RULE}; "
                f"runs where pw-top could not be read: {nos}",
                f"- validity: {'PASS' if ok else 'FAIL'} (at most {MAX_DROPPED:.0f} % dropped)"]


def noise_checks(s):
    out = []
    for sc, m, name, timing in ITEMS:
        pc = PC_NOISE[(sc, m)]
        spreads = [(lab, *s.repeat_spread(sc, m, lab)) for lab in ('baseline', 'candidate')]
        worst = max((x[1] for x in spreads if x[1] is not None), default=None)
        ok = worst is not None and worst <= 1.25 * pc
        detail = '; '.join(f"{lab} medians {' '.join(f(x) for x in meds)} spread {g(sp)}" for lab, sp, meds in spreads)
        out.append((name, timing, ok, f"Actions spread {g(worst)} vs 1.25 x PC {pc:.2f} = {1.25 * pc:.2f} ({detail})"))
    return out


def agreement_checks(s):
    out = []
    for sc, m, name, timing in ITEMS:
        pc, noise = PC_A2[(sc, m)], PC_NOISE[(sc, m)]
        d = s.paired(sc, m)
        x = med(d)
        ok = x == x and pc - noise <= x <= pc + noise
        sign = abs(pc) > noise
        if sign and x == x:
            ok = ok and np.sign(x) == np.sign(pc)
        out.append((name, timing, ok, f"Actions {f(x)} (n {len(d)}) vs PC {pc:+.2f} +- {noise:.2f}"
                                      + (' with the same sign' if sign else '')))
    return out


def hold_check(s, same=False):
    lines, ok = [], True
    for lab in ('baseline', 'candidate'):
        n, md, under = s.hold(lab)
        # Main against main: both builds are compared with the PC's main.
        pmd, punder = PC_HOLD['baseline' if same else lab]
        good = n >= 16 and abs(under - punder) <= 15 and (md < 4) == (pmd < 4)
        ok = ok and good
        lines.append(f"{lab}: n {n}, median {md:.2f} s, under 4 s {under:.0f} % vs PC median {pmd:.1f} s, "
                     f"{punder:.0f} % ({'pass' if good else 'fail'})")
    return ok, lines


def summary(path, title, same):
    s = Series(load(path))
    out = [f"### {title}", ""]
    ok_valid, vl = validity_lines(s)
    out += ["#### Validity", ""] + vl + [""]
    out += ["#### Per scenario", "",
            "| scenario | measure | baseline median | candidate median | candidate - baseline (paired) | n pairs | baseline across seeds (IQR) | spread across repeats (baseline / candidate) |",
            "|---|---|---|---|---|---|---|---|"]
    for sc in SCENARIOS:
        if not any(k[0] == sc for k in s.by):
            continue
        for m in MEASURES[sc]:
            b, c, d = s.values(sc, m, 'baseline'), s.values(sc, m, 'candidate'), s.paired(sc, m)
            if not b and not c:
                continue
            iqr = float(np.subtract(*np.percentile(b, [75, 25]))) if b else float('nan')
            rb, rc = s.repeat_spread(sc, m, 'baseline')[0], s.repeat_spread(sc, m, 'candidate')[0]
            rng = f" [{min(d):+.2f}, {max(d):+.2f}]" if d else ''
            out.append(f"| {sc} | {m} | {g(med(b))} (n {len(b)}) | {g(med(c))} (n {len(c)}) | {f(med(d))}{rng} | {len(d)} "
                       f"| {g(iqr)} | {g(rb)} / {g(rc)} |")
    out += ["", "#### Headset hold at a call's start (no means: median and share under 4 s)", ""]
    for lab in ('baseline', 'candidate'):
        n, md, under = s.hold(lab)
        out.append(f"- {lab}: n {n}, median {md:.2f} s, under 4 s {under:.0f} %")
    checks = []
    out += ["", "#### Checks of the validation", ""]
    if same:
        checks = noise_checks(s)
        out.append("Main against main: the noise of each measure against the PC's.")
    else:
        checks = agreement_checks(s)
        out.append("The candidate against main, against the PC's A2 v3 - main (meaningful when the candidate is A2 v3).")
    out.append("")
    for name, timing, ok, text in checks:
        out.append(f"- {'PASS' if ok else 'FAIL'} {name}{' [timing]' if timing else ''}: {text}")
    hok, hl = hold_check(s, same)
    out += [f"- {'PASS' if hok else 'FAIL'} headset hold [timing]: " + '; '.join(hl), ""]
    # Five lines for RESUMEN.
    worst = sorted(((abs(med(s.paired(sc, m))), sc, m) for sc, m, *_ in ITEMS if s.paired(sc, m)), reverse=True)
    failed = [n for n, _, ok, _ in checks if not ok] + ([] if hok else ['headset hold'])
    out += ["#### For RESUMEN", "", "```",
            f"{title}: {len(s.made)} runs measured, {len(s.dropped)} dropped ({s.dropped_pct():.1f} %), validity {'PASS' if ok_valid else 'FAIL'}",
            "largest paired differences: " + ', '.join(f"{sc} {m} {med(s.paired(sc, m)):+.2f}" for _, sc, m in worst[:3]),
            "hold: " + '; '.join(f"{lab} median {s.hold(lab)[1]:.2f} s, {s.hold(lab)[2]:.0f} % under 4 s (n {s.hold(lab)[0]})" for lab in ('baseline', 'candidate')),
            ("noise checks: " if same else "agreement with the PC: ") + (f"{len(checks) + 1 - len(failed)} of {len(checks) + 1} pass" + (f"; failing: {', '.join(failed)}" if failed else '')),
            f"runs without measures: {len(s.failed)}; repeats {s.repeats}",
            "```"]
    print('\n'.join(out))


def verdict(main_path, a2_path):
    m, a = Series(load(main_path)), Series(load(a2_path))
    out = ["### Validation verdict (main x3 and A2 v3 against the PC)", ""]
    vm, vlm = validity_lines(m)
    va, vla = validity_lines(a)
    out += ["Main x3:"] + vlm + ["", "A2 v3:"] + vla + [""]
    global RULE
    kept = RULE
    for other in [x for x in ('window', 'window-err', 'strict') if x != kept]:
        RULE = other
        mo, ao = Series(load(main_path)), Series(load(a2_path))
        out.append(f"With the rule {other}: dropped {mo.dropped_pct():.1f} % (main x3), {ao.dropped_pct():.1f} % (A2 v3)")
    RULE = kept
    out.append("")
    nc, ac = noise_checks(m), agreement_checks(a)
    hok_m, hl_m = hold_check(m, True)
    hok_a, hl_a = hold_check(a)
    out.append("Noise (main x3):")
    out += [f"- {'PASS' if ok else 'FAIL'} {n}: {t}" for n, _, ok, t in nc]
    out += ["", "Agreement (A2 v3 - main):"]
    out += [f"- {'PASS' if ok else 'FAIL'} {n}: {t}" for n, _, ok, t in ac]
    out += ["", f"Headset hold, main x3 ({'PASS' if hok_m else 'FAIL'}): " + '; '.join(hl_m),
            f"Headset hold, A2 v3 run ({'PASS' if hok_a else 'FAIL'}): " + '; '.join(hl_a), ""]
    noise_fail = [n for n, _, ok, _ in nc if not ok]
    agree_fail = [(n, t) for n, t, ok, _ in ac if not ok] + ([] if hok_m and hok_a else [('headset hold', True)])
    if not (vm and va) or noise_fail:
        why = (['validity'] if not (vm and va) else []) + noise_fail
        out.append(f"**Verdict: FAIL, Actions is not used** (failing: {', '.join(why)}).")
    elif not agree_fail:
        out.append("**Verdict: PASS, Actions confirms all 7 items in parallel.**")
    elif all(t for _, t in agree_fail):
        out.append("**Verdict: PARTIAL, it fails only in timing (" + ', '.join(n for n, _ in agree_fail)
                   + "): Actions confirms the non-timing items; A8 and the delay items stay on the PC.**")
    else:
        out.append("**Verdict: FAIL in agreement on non-timing measures (" + ', '.join(n for n, t in agree_fail if not t)
                   + "): not covered by the rules given; Actions not confirmed for those items.**")
    print('\n'.join(out))


if __name__ == '__main__':
    a = sys.argv[1:]
    if '--rule' in a:
        RULE = a[a.index('--rule') + 1]
        assert RULE in RULES, RULE
        del a[a.index('--rule'):a.index('--rule') + 2]
    if a[:1] == ['collect'] and len(a) == 3:
        collect(a[1], a[2])
    elif a[:1] == ['summary'] and len(a) >= 2:
        title = a[a.index('--title') + 1] if '--title' in a else 'Series'
        summary(a[1], title, '--same' in a)
    elif a[:1] == ['verdict'] and len(a) == 3:
        verdict(a[1], a[2])
    else:
        sys.exit(__doc__)
