#!/usr/bin/env python3
"""False jumps: echo jumps AEC3 logs in jp's no-jump calls (NOJUMP=1 at LOOP_B, 2 at LOOP_A), seeds 1-8,
plus ROUGH=1 (reflections). falsej.py var1,var2"""
import subprocess, os, sys, concurrent.futures as cf
S = os.environ['JP_DIR']  # holds p/<variant>/jp
SND = os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'sounds')
def run(v, nj, seed, rough):
    env = dict(os.environ, FAR=os.path.join(SND, 'speech16.raw'), CYCLES='6', NOJUMP=str(nj))
    if rough: env['ROUGH'] = '1'
    out = subprocess.run([f'{S}/p/{v}/jp', str(seed)], env=env, capture_output=True, text=True).stdout
    return int([l for l in out.splitlines() if l.startswith('JUMPS ')][0].split()[1])
with cf.ThreadPoolExecutor(int(os.environ.get('JOBS', 2))) as ex:
    for v in sys.argv[1].split(','):
        jobs = {(nj, s, rg): ex.submit(run, v, nj, s, rg) for nj in (1, 2) for s in range(1, 9) for rg in (0, 1)}
        res = {k: j.result() for k, j in jobs.items()}
        print(f'{v}: false jumps plain {sum(n for (nj, s, rg), n in res.items() if not rg)} / 16 calls, '
              f'ROUGH {sum(n for (nj, s, rg), n in res.items() if rg)} / 16 calls', flush=True)
