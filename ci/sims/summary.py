#!/usr/bin/env python3
"""Puts a sims run's parts together into RESULT.txt, the text the PC's tools print, with
the verdict lines gathered at the top (VERDICT.txt holds those alone).

    summary.py <results> <header-file> <out-folder>

<results> holds each part's folder as the jobs left it: aec3sim/<shard>/<part>.json,
patchsim/<shard>/<part>.json, bench/<chain>/<group>/report.{txt,json}, simfeed/simfeed.txt,
jpsim/jpsim.txt, lib/lib.txt. The bench's groups are put together as bench.py would have
for all of their scenarios at once: VERDICT from every group's worse and better measures,
each item's line from its goal measures (report.json items_detail).

The coverage gate (Dec 2): bit-identical to main, or the candidate's mechanism never
firing (its log markers, ci/sims/markers.py, in the bench's calls), is NOT MEASURED, never
NO WORSE or SAME. The last verdict line, OVERALL, is PASS only when every part of the full
gate (aec3sim, patchsim, bench in both chains, aec3-tests) ran and none is worse or failed,
the mechanism is named and fired in at least one bench scenario of each chain where the
candidate is not bit-identical to main; otherwise FAIL, INCOMPLETE or NOT MEASURED, with
the scenarios. queue/gate.sh on the PC starts no series without OVERALL: PASS.
"""
import contextlib, io, json, os, pathlib, shutil, sys

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE.parents[1] / 'tools/offline-bench'))
import sims as S           # noqa: E402
import corpus as C         # noqa: E402


def text_of(fn, *a):
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        fn(*a)
    return buf.getvalue()


def bench_chain(d):
    """(text, verdict line, item lines) of one chain's groups."""
    parts, worse, better, detail, measured, nm = [], [], [], {}, [], []
    for g in sorted(p for p in d.iterdir() if p.is_dir()):
        rep = json.loads((g / 'report.json').read_text())
        parts.append(f'---- group {g.name}\n' + (g / 'report.txt').read_text())
        v = rep['verdicts'].get('cand', {})
        worse += v.get('worse', []); better += v.get('better', [])
        detail.update(v.get('items_detail', {}))
        cov = rep.get('coverage', {}).get('cand')
        if cov is None:  # a bench without the coverage gate: nothing counts as measured
            nm.append(f'group {g.name} (bench without coverage)')
            continue
        measured += [f'{s} (fired {c["fired"]}/{c["seeds"]})' for s, c in cov.items() if c['measured']]
        nm += [f'{s} ({c["why"]})' for s, c in cov.items() if not c['measured']]
    verdict = 'VERDICT cand vs main: ' + ('WORSE in ' + ', '.join(worse) if worse else
                                         ('NOT MEASURED in every scenario' if not measured else
                                          ('BETTER in ' + ', '.join(better) if better else 'SAME (nothing outside the band)')))
    items = []
    for it in C.ITEMS:
        if it not in detail:
            continue
        g, w = detail[it]['goal_better'], detail[it]['worse']
        s = 'PASS' if g and not worse else ('FAIL (worse: ' + ', '.join(w) + ')' if w else
                                            ('NOT MEASURED' if not detail[it].get('measured') else
                                             ('NO GAIN' if not g else 'FAIL (worse elsewhere)')))
        items.append(f'  {it:5} {s}' + (f'; goal better: {", ".join(g)}' if g else ''))
    cov = ['COVERAGE cand: measured in ' + (', '.join(measured) or 'no scenario')]
    if nm:
        cov.append('NOT MEASURED in: ' + ', '.join(nm))
    return '\n'.join(parts), verdict, items, cov, bool(worse), bool(measured)


def identical_groups(res, cases, a='main', b='cand'):
    """The groups of cases where b's results equal a's exactly (None: a part missing)."""
    if a not in res or b not in res:
        return None
    same = {}
    for i, (g, _) in enumerate(cases):
        same[g] = same.get(g, True) and res[a][i] == res[b][i]
    return same


def sim_coverage(name, same):
    """The NOT MEASURED line of a simulator, or None when it measured every group."""
    if same is None:
        return None
    nm = [g for g, v in same.items() if v]
    if not nm:
        return None
    if len(nm) == len(same):
        return f'{name}: NOT MEASURED: bit-identical to main in every call (groups {", ".join(nm)}); its NO WORSE says nothing'
    return f'{name}: NOT MEASURED in groups {", ".join(nm)} (bit-identical to main there)'


def load_parts(d):
    return {f.stem: json.loads(f.read_text()) for f in d.glob('*/*.json')}


def main():
    res, header, out = pathlib.Path(sys.argv[1]), pathlib.Path(sys.argv[2]), pathlib.Path(sys.argv[3])
    out.mkdir(parents=True, exist_ok=True)
    # Only the measures asked for (MEASURES, the workflow's input): main's kept parts of
    # other measures come out of the cache too and are left out.
    asked = [m.strip() for m in os.environ.get('MEASURES', '').split(',') if m.strip()]
    ignored = []
    for d in list(res.iterdir()) if res.is_dir() else []:
        if asked and d.is_dir() and d.name not in asked:
            ignored.append(d.name)
            shutil.rmtree(d)
    body, top = [], []
    gate, gate_nm = {}, []  # the full gate's parts: NO WORSE, WORSE, NOT MEASURED, MISSING
    if ignored:
        top.append('note: parts of measures not asked for (kept from earlier runs) left out: ' + ', '.join(sorted(ignored)))
    missing = [m for m in asked if m != 'lib' and not (res / m).is_dir()]
    if missing:
        top.append('MISSING: no results for ' + ', '.join(missing))
    if (res / 'aec3sim').is_dir():
        t = text_of(S.main_report, 'aec3sim', res / 'aec3sim')
        body.append('==== aec3sim v2 (80 calls) and the A10c judge (owner rule 5, main with 6 noise draws)\n' + t)
        top += [f'aec3sim: {l.strip()}' for l in t.split('\n') if l.startswith(('VERDICT', 'aec3sim: parts missing')) or 'echo check:' in l]
        same = identical_groups(load_parts(res / 'aec3sim'), S.G)
        c = sim_coverage('aec3sim', same)
        top += [c] if c else []
        gate['aec3sim'] = ('MISSING' if same is None or 'parts missing' in t else
                           'WORSE' if ': WORSE than' in t or 'echo check: FAIL' in t else
                           'NOT MEASURED' if all(same.values()) else 'NO WORSE')
    if (res / 'jit12').is_dir():
        t = text_of(S.main_report, 'jit12', res / 'jit12')
        body.append('==== aec3sim JIT group, seeds 1-12 (72 calls)\n' + t)
        top += [f'jit12: {l}' for l in t.split('\n') if l.startswith('VERDICT')]
        c = sim_coverage('jit12', identical_groups(load_parts(res / 'jit12'), S.JIT12))
        top += [c] if c else []
        if ': WORSE than' in t:
            gate['jit12'] = 'WORSE'

    if (res / 'patchsim').is_dir():
        t = text_of(S.main_report, 'patchsim', res / 'patchsim')
        body.append('==== patchsim (run3.py cases, main vs candidate, per seed set)\n' + t)
        seeds = [l for l in t.split('\n') if l.startswith('-- seeds')]
        verd = [l for l in t.split('\n') if l.startswith('VERDICTS:')]
        top += [f'patchsim {s[3:]}: {v}' for s, v in zip(seeds, verd)]
        sames = []
        for sd in sorted(p for p in (res / 'patchsim').iterdir() if p.is_dir()):
            same = identical_groups({f.stem: json.loads(f.read_text()) for f in sd.glob('*.json')}, S.patchsim_cases(sd.name[1:]))
            c = sim_coverage(f'patchsim seeds {sd.name[1:]}', same)
            top += [c] if c else []
            sames.append(same)
        gate['patchsim'] = ('MISSING' if len(sames) < 2 or None in sames or len(verd) < 2 else
                            'WORSE' if any('=WORSE' in v for v in verd) else
                            'NOT MEASURED' if all(all(x.values()) for x in sames) else 'NO WORSE')
    for chain, what in (('aec3', 'the product chain: audio processing, AEC3 at 32 kHz'), ('ec3', 'AEC3 alone at 16 kHz')):
        d = res / 'bench' / chain
        if d.is_dir():
            t, v, items, cov, worse, measured = bench_chain(d)
            body.append(f'==== offline bench, chain {chain} ({what}), all groups\n{v}\n' + '\n'.join(items + cov) + '\n\n' + t)
            top.append(f'bench {chain}: {v}')
            top += [f'bench {chain}: {l.strip()}' for l in items + cov]
            groups = sorted(p.name for p in d.iterdir() if p.is_dir())
            gate[f'bench {chain}'] = ('WORSE' if worse else 'NOT MEASURED' if not measured else
                                      'MISSING' if groups != ['b1', 'b2', 'b3', 'b4', 'b5'] else 'NO WORSE')
            if not measured:
                gate_nm.append(f'bench {chain}: ' + cov[-1])
            elif groups != ['b1', 'b2', 'b3', 'b4', 'b5']:
                gate_nm.append(f'bench {chain}: groups {",".join(groups)}, not b1-b5')
    for name, f, title in (('simfeed', 'simfeed/simfeed.txt', 'simfeed (aec3sim MID/SHORT calls through the bench driver, both chains)'),
                           ('jpsim', 'jpsim/jpsim.txt', 'jpsim (echo jumps, A8)'),
                           ('aec3-tests', 'aec3-tests/aec3-tests.txt', "WebRTC's AEC3 unit tests (audio_processing_unittests)"), ('lib', 'lib/lib.txt', 'candidate fogata-libwebrtc (Linux lab build)')):
        if (res / f).exists():
            t = (res / f).read_text()
            body.append(f'==== {title}\n{t}')
            if name == 'simfeed':
                top += [f'simfeed: {l.strip()}' for l in t.split('\n') if l.strip().startswith(('aec3 cand', 'ec3  cand', 'ec3 cand'))]
            if name == 'jpsim':
                top += [f'jpsim: {l.strip()}' for l in t.split('\n') if 'false jumps' in l]
            if name == 'aec3-tests':
                top += [f'aec3-tests: {l.strip()}' for l in t.split('\n') if l.startswith(('-- ', '[  PASSED', '[  FAILED', 'newest patch'))]
                stack = t.split('-- without-newest')[0]
                gate['aec3-tests'] = ('WORSE' if '[  FAILED  ]' in stack else
                                      'NO WORSE' if '[  PASSED  ]' in stack else 'MISSING')
            if name == 'lib':
                top += [f'lib: {l.strip()}' for l in t.split('\n') if l.startswith(('libwebrtc', 'RESULT'))]
    top.append(overall(gate, gate_nm, asked))
    head = header.read_text()
    verdict = head + '\n'.join(top) + '\n'
    (out / 'VERDICT.txt').write_text(verdict)
    (out / 'RESULT.txt').write_text(verdict + '\n' + '\n\n'.join(body) + '\n')
    print(verdict)


FULL_GATE = ('aec3sim', 'patchsim', 'bench aec3', 'bench ec3', 'aec3-tests')


def overall(gate, nm, asked):
    """The run's one verdict for the queue (queue/gate.sh): PASS, FAIL, INCOMPLETE, NOT MEASURED."""
    markers = json.loads(os.environ.get('BENCH_MARKERS_JSON') or '[]')
    jobs_bad = [k for k in ('MEASURE_RESULT', 'TESTS_RESULT', 'LIB_RESULT') if os.environ.get(k, 'success') not in ('success', 'skipped')]
    worse = [k for k, v in gate.items() if v == 'WORSE']
    if worse:
        return 'OVERALL: FAIL (worse or failing: ' + ', '.join(worse) + ')'
    missing = [k for k in FULL_GATE if gate.get(k) in (None, 'MISSING')]
    if jobs_bad or missing:
        return 'OVERALL: INCOMPLETE (' + ', '.join([f'not run or missing: {", ".join(missing)}'] * bool(missing) +
                                          [f'jobs failed: {", ".join(jobs_bad)}'] * bool(jobs_bad)) + '): not a pass'
    if os.environ.get('BENCH_REF'):
        return 'OVERALL: INCOMPLETE (bench taken from bench_ref, not this branch\'s): not a pass'
    why = []
    if not markers:
        why.append("the mechanism is not named (no log line in the candidate's patches under modules/audio_processing or api/audio; give the input markers)")
    why += nm
    if all(gate[k] == 'NOT MEASURED' for k in FULL_GATE if k != 'aec3-tests'):
        why.append('bit-identical to main in aec3sim, patchsim and the bench')
    if why:
        return 'OVERALL: NOT MEASURED (' + '; '.join(why) + '): not a pass'
    return 'OVERALL: PASS (' + ', '.join(f'{k} {gate[k]}' for k in FULL_GATE) + '; markers ' + '; '.join(repr(m) for m in markers) + ')'


if __name__ == '__main__':
    main()
