#!/usr/bin/env python3
"""aec3sim v2 (with the A10c judge's rule 5) and patchsim on GitHub's computers, in parts:
each part runs one simulator executable over its cases and keeps the parsed lines in a
JSON file, so that main's parts can be kept by commit and a candidate's run on their own;
the report then prints what the PC's scripts print, from those files.

    sims.py run aec3sim cand|main-a|main-b --main DIR --cand DIR --out DIR [--jobs N]
    sims.py run patchsim s1234|s5678 [--parts main,cand] --main DIR --cand DIR --out DIR
    sims.py report aec3sim|patchsim DIR

DIR (--main, --cand) is what apm_build.py made for that commit (aec3sim, patchsim).

aec3sim: the 80 calls of ~/fogata-agents/aec3sim-v2/sim-pc/aec3sim.py; main with 6 noise
draws (A10_NOISE unset, 1..5: the mainN<d>.sh of the A10c judge in a10cv/simpc2), the
candidate once. Its report is a10cv/simpc2/aec3sim.py's printing with variants main,
mainN1..5, cand: the per-group lines, VERDICT (the standard rule), the excluded words and
the echo check, and VERDICT-RULE (the owner's rule 5, Dec 1).

patchsim: wt4/realign/run3.py's cases (CHG-A6, PMOVE-A7, G-A10c, MID, SHORT) for seeds 1234
and 5678, main (SIMSTACK=main) against the candidate (SIMSTACK=main, FOGATA_EXP=real, as
wt4/cand-judge.sh on the PC runs it); its report is run3.py's printing, per seed set.
"""
import argparse, concurrent.futures as cf, json, os, pathlib, re, statistics as st, subprocess, sys

# ---------------------------------------------------------------- aec3sim v2 (sim-pc/aec3sim.py)

G = [('G', ['dev', a, b, '-6', s]) for a, b in [('30', '2'), ('2', '30'), ('5', '10'), ('10', '5'), ('3', '8'), ('8', '3')] for s in '123']
G += [('MID', ['dev', a, b, '-6', s, 'mid']) for a, b in [('120', '5'), ('5', '120'), ('30', '2'), ('2', '30')] for s in '12']
G += [('NORMAL', ['dev', a, b, '-6', s]) for a, b in [('180', '60'), ('60', '180'), ('120', '30')] for s in '12']
G += [('JIT', ['jit', m, g, s, '40']) for m in 'CR' for g in ('60', '100', '300') for s in '1234']
G += [('SHORT', ['jit', m, g, s, '2']) for m in 'CR' for g in ('60', '100', '300') for s in '1234']

AEC3SIM_PARTS = {'cand': [('cand', 0)], 'main-a': [('main', 0), ('mainN1', 1), ('mainN2', 2)],
                 'main-b': [('mainN3', 3), ('mainN4', 4), ('mainN5', 5)]}


def run_aec3sim(exe, case, draw):
    env = dict(os.environ)
    env.pop('A10_NOISE', None)
    if draw:
        env['A10_NOISE'] = str(draw)
    out = subprocess.run([str(exe)] + case, capture_output=True, text=True, env=env).stdout
    m = re.match(r'W ([-\d. ]+)\| leak (\S+) lk10 (\d+)', out) or sys.exit(f'{case}: {out!r}')
    e = re.search(r'^E ([-\d. inf]+)$', out, re.M)
    return [float(x) for x in m.group(1).split()], float(m.group(2)), int(m.group(3)), [float(x) for x in e.group(1).split()]


def report_aec3sim(res):
    """a10cv/simpc2/aec3sim.py's printing, unchanged, over res[name] = list of 80 results."""
    names = ['main'] + [f'mainN{d}' for d in range(1, 6) if f'mainN{d}' in res] + ['cand']
    for n in names:
        print(f'{n}: {"main" if n.startswith("main") else "the candidate"}' + (f' (A10_NOISE={n[5:]})' if n.startswith('mainN') else ''))
    ref = names[0]
    EXCL = -20.0  # owner's rule: words where main lets echo through above -20 dB of the word
    # Tolerance of the echo check per word: main's own spread there under a new noise draw
    # (variant named mainN: the reference's exe with A10_NOISE=1), at least 0.1 dB.
    draws = [n for n in names if n.startswith('mainN')]
    def tol(i, k):
        if not draws:
            return 0.5
        v = [res[ref][i][3][k]] + [res[d][i][3][k] for d in draws]
        return max(0.1, max(v) - min(v))
    for d in draws:
        names.remove(d)
    for n in names[1:]:
        print(f'\n== {n}: words excluded (main lets echo > {EXCL:.0f} dB of the word through), echo check (candidate <= main + main\'s spread over {len(draws) + 1} noise draws there)')
        nex = 0; bad = 0
        for i, (g, c) in enumerate(G):
            for k, (em, ec) in enumerate(zip(res[ref][i][3], res[n][i][3])):
                if em > EXCL:
                    nex += 1; t = tol(i, k); ok = ec <= em + t; bad += not ok
                    print(f'  {g:6} {" ".join(c):24} word {k:2}  main echo {em:6.1f} dB  {n} echo {ec:6.1f} dB  tolerance {t:4.1f}  dword {res[n][i][0][k] - res[ref][i][0][k]:+6.1f}  {"ok" if ok else "MORE ECHO"}')
        print(f'  {nex} words excluded; echo check: ' + ('PASS' if not bad else f'FAIL in {bad}'))
    for n in names:
        print(f'\n== {n}' + ('' if n == ref else f' vs {ref}'))
        bad = []
        for grp in dict.fromkeys(g for g, _ in G):
            ix = [i for i, (g, _) in enumerate(G) if g == grp]
            w = [x for i in ix for x in res[n][i][0]]
            lk10 = sum(res[n][i][2] for i in ix); leak = max(res[n][i][1] for i in ix)
            line = f'{grp:7} words {sum(w) / len(w):6.2f} dB  lk10 {lk10:4d}  max leak {leak:5.1f}'
            if n != ref:
                d = [x - y for i in ix for x, y in zip(res[n][i][0], res[ref][i][0])]
                r10 = sum(res[ref][i][2] for i in ix)
                dm = sum(d) / len(d); w1 = sum(x <= -1 for x in d); b1 = sum(x >= 1 for x in d); w3 = sum(x <= -3 for x in d)
                line += f'  | dwords {dm:+.2f}  worse>=1 {w1}  better>=1 {b1}  worse>=3 {w3}  dlk10 {lk10 - r10:+d}'
                if dm < -0.1 or w3 > sum(x >= 3 for x in d) or lk10 > r10 * 1.05 + 2:
                    bad.append(grp)
            print(line)
        if n != ref:
            print(f'VERDICT {n}: ' + ('NO WORSE than ' + ref if not bad else 'WORSE than ' + ref + ' in ' + ', '.join(bad)))
            print(f'-- {n} under the owner rule (excluded words left out of words and counts)')
            bad2 = []
            for grp in dict.fromkeys(g for g, _ in G):
                ix = [i for i, (g, _) in enumerate(G) if g == grp]
                keep = [(i, k) for i in ix for k in range(len(res[ref][i][0])) if res[ref][i][3][k] <= EXCL]
                w = [res[n][i][0][k] for i, k in keep]
                d = [res[n][i][0][k] - res[ref][i][0][k] for i, k in keep]
                lk10 = sum(res[n][i][2] for i in ix); r10 = sum(res[ref][i][2] for i in ix)
                dm = sum(d) / max(1, len(d)); w3 = sum(x <= -3 for x in d)
                echo_ok = all(res[n][i][3][k] <= res[ref][i][3][k] + tol(i, k) for i in ix for k in range(len(res[ref][i][0])) if res[ref][i][3][k] > EXCL)
                print(f'{grp:7} words {sum(w)/max(1,len(w)):6.2f} dB ({len(keep)} words)  lk10 {lk10:4d}  | dwords {dm:+.2f}  worse>=1 {sum(x <= -1 for x in d)}  better>=1 {sum(x >= 1 for x in d)}  worse>=3 {w3}  better>=3 {sum(x >= 3 for x in d)}  dlk10 {lk10 - r10:+d}  echo check {"ok" if echo_ok else "FAIL"}')
                if dm < -0.1 or w3 > sum(x >= 3 for x in d) or lk10 > r10 * 1.05 + 2 or not echo_ok:
                    bad2.append(grp)
            print(f'VERDICT-RULE {n}: ' + ('NO WORSE than ' + ref if not bad2 else 'WORSE than ' + ref + ' in ' + ', '.join(bad2)))


# ---------------------------------------------------------------- jit12: aec3sim's JIT group with 12 seeds

JIT12 = [('JIT', ['jit', m, g, str(s), '40']) for m in 'CR' for g in ('60', '100', '300') for s in range(1, 13)]


def report_jit12(res):
    """aec3sim's group line and standard rule for the JIT group over seeds 1-12 (72 calls)."""
    ix = range(len(JIT12))
    for n in ('main', 'cand'):
        w = [x for i in ix for x in res[n][i][0]]
        lk10 = sum(res[n][i][2] for i in ix); leak = max(res[n][i][1] for i in ix)
        line = f'JIT12   words {sum(w) / len(w):6.2f} dB  lk10 {lk10:4d}  max leak {leak:5.1f}'
        if n == 'cand':
            d = [x - y for i in ix for x, y in zip(res[n][i][0], res['main'][i][0])]
            r10 = sum(res['main'][i][2] for i in ix)
            dm = sum(d) / len(d); w3 = sum(x <= -3 for x in d)
            line += (f'  | dwords {dm:+.2f}  worse>=1 {sum(x <= -1 for x in d)}  better>=1 {sum(x >= 1 for x in d)}  '
                     f'worse>=3 {w3}  better>=3 {sum(x >= 3 for x in d)}  dlk10 {lk10 - r10:+d}')
            bad = dm < -0.1 or w3 > sum(x >= 3 for x in d) or lk10 > r10 * 1.05 + 2
        print(f'{n:5} {line}')
    print('VERDICT jit12 cand: ' + ('WORSE than main' if bad else 'NO WORSE than main'))


# ---------------------------------------------------------------- patchsim (wt4/realign/run3.py)

def patchsim_cases(SE):
    P = [('CHG-A6', ['chg', a, b, '-6', s]) for a, b in [('60', '180'), ('180', '60'), ('30', '2'), ('120', '30')] for s in SE]
    P += [('PMOVE-A7', ['pmove', d, '-6', s]) for d in ('2', '30', '60', '120') for s in SE]
    P += [('G-A10c', ['dev', a, b, '-6', s]) for a, b in [('30', '2'), ('2', '30'), ('5', '10'), ('10', '5'), ('3', '8'), ('8', '3')] for s in SE[:3]]
    P += [('MID', ['dev', a, b, '-6', s, 'mid']) for a, b in [('120', '5'), ('5', '120'), ('30', '2'), ('2', '30')] for s in SE[:2]]
    P += [('SHORT', ['jit', m, g, s, '2']) for m in 'CR' for g in ('60', '100', '300') for s in SE[:2]]
    return P


PATCHSIM_ENV = {'main': {'SIMSTACK': 'main'}, 'cand': {'SIMSTACK': 'main', 'FOGATA_EXP': 'real'}}


def run_patchsim(exe, env, case):
    o = subprocess.run([str(exe)] + case, capture_output=True, text=True, timeout=900, env=dict(os.environ, **env)).stdout
    m = re.match(r'W ([-\d. ]+)\| leak (\S+) lk10 (\d+)', o) or sys.exit(f'{env} {case}: {o!r}')
    return [float(x) for x in m.group(1).split()], float(m.group(2)), int(m.group(3))


def report_patchsim(res, SE):
    """run3.py's printing for one seed set, V = main, cand."""
    G3 = patchsim_cases(SE)
    V = ['main', 'cand']
    print(f'-- seeds {SE}')
    ok = {}
    for grp in dict.fromkeys(g for g, _ in G3):
        ix = [i for i, (g, _) in enumerate(G3) if g == grp]
        print(f'== {grp}')
        for n in V:
            w = [x for i in ix for x in res[n][i][0]]; lk = sum(res[n][i][2] for i in ix); mx = max(res[n][i][1] for i in ix)
            line = f'  {n:6} words {st.mean(w):6.2f}  lk10 {lk:5d}  max {mx:5.1f}'
            if n != 'main':
                d = [x - y for i in ix for x, y in zip(res[n][i][0], res['main'][i][0])]; r = sum(res['main'][i][2] for i in ix)
                w3, b3 = sum(x <= -3 for x in d), sum(x >= 3 for x in d)
                rm = max(res['main'][i][1] for i in ix)
                nw = st.mean(d) >= -0.1 and w3 <= b3 and lk <= r * 1.05 + 2 and mx <= rm + 0.5
                ok.setdefault(n, []).append(nw)
                line += f' | dwords {st.mean(d):+.2f} w3 {w3} b3 {b3} dlk10 {lk - r:+d} dmax {mx - rm:+.1f} {"ok" if nw else "WORSE"}'
            print(line, flush=True)
    print('VERDICTS:', ' '.join(f'{n}={"NO WORSE" if all(v) else "WORSE"}' for n, v in ok.items()))


# ---------------------------------------------------------------- the commands

def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    sub = ap.add_subparsers(dest='cmd', required=True)
    r = sub.add_parser('run')
    r.add_argument('measure', choices=['aec3sim', 'patchsim', 'jit12'])
    r.add_argument('shard')
    r.add_argument('--parts', help='only these parts (names), default all of the shard')
    r.add_argument('--main'); r.add_argument('--cand')
    r.add_argument('--out', required=True)
    r.add_argument('--jobs', type=int, default=os.cpu_count() or 4)
    p = sub.add_parser('report')
    p.add_argument('measure', choices=['aec3sim', 'patchsim', 'jit12'])
    p.add_argument('dir')
    a = ap.parse_args()
    if a.cmd == 'run':
        out = pathlib.Path(a.out); out.mkdir(parents=True, exist_ok=True)
        want = a.parts.split(',') if a.parts else None
        if a.measure == 'aec3sim':
            for name, draw in AEC3SIM_PARTS[a.shard]:
                if want and name not in want:
                    continue
                exe = pathlib.Path(a.cand if name == 'cand' else a.main) / 'aec3sim'
                with cf.ThreadPoolExecutor(a.jobs) as ex:
                    res = list(ex.map(lambda c: run_aec3sim(exe, c[1], draw), G))
                (out / f'{name}.json').write_text(json.dumps(res))
                print(f'aec3sim {name}: {len(res)} calls', flush=True)
        elif a.measure == 'jit12':
            for name in ('main', 'cand'):
                if want and name not in want:
                    continue
                exe = pathlib.Path(a.cand if name == 'cand' else a.main) / 'aec3sim'
                with cf.ThreadPoolExecutor(a.jobs) as ex:
                    res = list(ex.map(lambda c: run_aec3sim(exe, c[1], 0), JIT12))
                (out / f'{name}.json').write_text(json.dumps(res))
                print(f'jit12 {name}: {len(res)} calls', flush=True)
        else:
            SE = a.shard[1:]
            cases = patchsim_cases(SE)
            for name in ('main', 'cand'):
                if want and name not in want:
                    continue
                exe = pathlib.Path(a.cand if name == 'cand' else a.main) / 'patchsim'
                with cf.ThreadPoolExecutor(a.jobs) as ex:
                    res = list(ex.map(lambda c: run_patchsim(exe, PATCHSIM_ENV[name], c[1]), cases))
                (out / f'{name}.json').write_text(json.dumps(res))
                print(f'patchsim {SE} {name}: {len(res)} calls', flush=True)
    else:
        main_report(a.measure, pathlib.Path(a.dir))


def main_report(measure, d):
    if measure == 'aec3sim':
        res = {}
        for f in d.glob('*/*.json'):
            res[f.stem] = json.loads(f.read_text())
        missing = [n for n in ['main', 'cand'] + [f'mainN{k}' for k in range(1, 6)] if n not in res]
        if missing:
            print('aec3sim: parts missing: ' + ', '.join(missing))
        report_aec3sim(res)
    elif measure == 'jit12':
        report_jit12({f.stem: json.loads(f.read_text()) for f in d.glob('*/*.json')})
    else:
        for sd in sorted(d.iterdir()):
            res = {f.stem: json.loads(f.read_text()) for f in sd.glob('*.json')}
            report_patchsim(res, sd.name[1:])
            print()


if __name__ == '__main__':
    main()
