#!/usr/bin/env python3
"""Puts a sims run's parts together into RESULT.txt, the text the PC's tools print, with
the verdict lines gathered at the top (VERDICT.txt holds those alone).

    summary.py <results> <header-file> <out-folder>

<results> holds each part's folder as the jobs left it: aec3sim/<shard>/<part>.json,
patchsim/<shard>/<part>.json, bench/<chain>/<group>/report.{txt,json}, simfeed/simfeed.txt,
jpsim/jpsim.txt, lib/lib.txt. The bench's groups are put together as bench.py would have
for all of their scenarios at once: VERDICT from every group's worse and better measures,
each item's line from its goal measures (report.json items_detail).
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
    parts, worse, better, detail = [], [], [], {}
    for g in sorted(p for p in d.iterdir() if p.is_dir()):
        rep = json.loads((g / 'report.json').read_text())
        parts.append(f'---- group {g.name}\n' + (g / 'report.txt').read_text())
        v = rep['verdicts'].get('cand', {})
        worse += v.get('worse', []); better += v.get('better', [])
        detail.update(v.get('items_detail', {}))
    verdict = 'VERDICT cand vs main: ' + ('WORSE in ' + ', '.join(worse) if worse else
                                         ('BETTER in ' + ', '.join(better) if better else 'SAME (nothing outside the band)'))
    items = []
    for it in C.ITEMS:
        if it not in detail:
            continue
        g, w = detail[it]['goal_better'], detail[it]['worse']
        s = 'PASS' if g and not worse else ('FAIL (worse: ' + ', '.join(w) + ')' if w else
                                            ('NO GAIN' if not g else 'FAIL (worse elsewhere)'))
        items.append(f'  {it:5} {s}' + (f'; goal better: {", ".join(g)}' if g else ''))
    return '\n'.join(parts), verdict, items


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
    if ignored:
        top.append('note: parts of measures not asked for (kept from earlier runs) left out: ' + ', '.join(sorted(ignored)))
    missing = [m for m in asked if m != 'lib' and not (res / m).is_dir()]
    if missing:
        top.append('MISSING: no results for ' + ', '.join(missing))
    if (res / 'aec3sim').is_dir():
        t = text_of(S.main_report, 'aec3sim', res / 'aec3sim')
        body.append('==== aec3sim v2 (80 calls) and the A10c judge (owner rule 5, main with 6 noise draws)\n' + t)
        top += [f'aec3sim: {l.strip()}' for l in t.split('\n') if l.startswith(('VERDICT', 'aec3sim: parts missing')) or 'echo check:' in l]
    if (res / 'jit12').is_dir():
        t = text_of(S.main_report, 'jit12', res / 'jit12')
        body.append('==== aec3sim JIT group, seeds 1-12 (72 calls)\n' + t)
        top += [f'jit12: {l}' for l in t.split('\n') if l.startswith('VERDICT')]
    if (res / 'patchsim').is_dir():
        t = text_of(S.main_report, 'patchsim', res / 'patchsim')
        body.append('==== patchsim (run3.py cases, main vs candidate, per seed set)\n' + t)
        seeds = [l for l in t.split('\n') if l.startswith('-- seeds')]
        verd = [l for l in t.split('\n') if l.startswith('VERDICTS:')]
        top += [f'patchsim {s[3:]}: {v}' for s, v in zip(seeds, verd)]
    for chain, what in (('aec3', 'the product chain: audio processing, AEC3 at 32 kHz'), ('ec3', 'AEC3 alone at 16 kHz')):
        d = res / 'bench' / chain
        if d.is_dir():
            t, v, items = bench_chain(d)
            body.append(f'==== offline bench, chain {chain} ({what}), all groups\n{v}\n' + '\n'.join(items) + '\n\n' + t)
            top.append(f'bench {chain}: {v}')
            top += [f'bench {chain}: {l.strip()}' for l in items]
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
            if name == 'lib':
                top += [f'lib: {l.strip()}' for l in t.split('\n') if l.startswith(('libwebrtc', 'RESULT'))]
    head = header.read_text()
    verdict = head + '\n'.join(top) + '\n'
    (out / 'VERDICT.txt').write_text(verdict)
    (out / 'RESULT.txt').write_text(verdict + '\n' + '\n\n'.join(body) + '\n')
    print(verdict)


if __name__ == '__main__':
    main()
