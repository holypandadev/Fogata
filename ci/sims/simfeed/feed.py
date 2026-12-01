"""Feeds aec3sim v2's own MID and SHORT calls (sim.cc's signals, dumped by simdump) to the
bench driver in both chains: ec3 (AEC3 alone at 16 kHz on the 16 kHz files, as sim.cc) and
aec3 (the audio processing, AEC3 at 32 kHz, on the files upsampled to 48 kHz)."""
import os, sys, json, pathlib, subprocess, re, numpy as np, concurrent.futures as cf, wave
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[3] / 'tools/offline-bench'))
import metrics as M
HERE = pathlib.Path(__file__).resolve().parent
# The PC's paths from the environment: FEED_CALLS (the dumped calls), FEED_SIMDUMP (simdump),
# FEEDTREES (<variant>/build/bench).
CALLS = pathlib.Path(os.environ.get('FEED_CALLS', HERE / 'calls'))
SIMDUMP = os.environ.get('FEED_SIMDUMP', str(HERE / 'simdump'))
VARS = ['main'] + os.environ.get('FEEDVARS', 'tune').split(',')
TREES = {}
for _v in VARS:
    TREES.setdefault(_v, pathlib.Path(os.environ['FEEDTREES']) / _v)
CASES = [('MID', ['dev', a, b, '-6', s, 'mid']) for a, b in [('120', '5'), ('5', '120'), ('30', '2'), ('2', '30')] for s in '12']
CASES += [('SHORT', ['jit', m, g, s, '2']) for m in 'CR' for g in ('60', '100', '300') for s in '1234']

def rd(p):
    d = pathlib.Path(p).read_bytes(); i = d.find(b'data'); n = int.from_bytes(d[i+4:i+8], 'little')
    return np.frombuffer(d[i+8:i+8+n], '<f4').astype(float) * 32768
def up3(x):
    n = len(x); X = np.fft.rfft(x); Y = np.zeros(3*n//2+1, complex); Y[:len(X)] = X
    return np.fft.irfft(Y, 3*n) * 3
def down3(x):
    n = len(x); m = n // 3; X = np.fft.rfft(x); return np.fft.irfft(X[:m//2+1], m) / 3
def w16(p, x):
    with wave.open(str(p), 'wb') as w:
        w.setnchannels(1); w.setsampwidth(2); w.setframerate(48000); w.writeframes(np.clip(np.round(x), -32768, 32767).astype('<i2').tobytes())
def wf(p, x, rate):
    b = (x / 32768).astype('<f4').tobytes()
    pathlib.Path(p).write_bytes(b'RIFF' + (36+len(b)).to_bytes(4,'little') + b'WAVEfmt ' + (16).to_bytes(4,'little') + (3).to_bytes(2,'little') + (1).to_bytes(2,'little') + rate.to_bytes(4,'little') + (rate*4).to_bytes(4,'little') + (4).to_bytes(2,'little') + (32).to_bytes(2,'little') + b'data' + len(b).to_bytes(4,'little') + b)

def prep(case):
    grp, args = case
    d = CALLS / '_'.join(args); d.mkdir(parents=True, exist_ok=True)
    if (d / 'case.json').exists(): return d
    subprocess.run([SIMDUMP] + args, env={'DUMP': str(d)}, check=True)
    for k in ('far', 'mic', 'voice', 'echo', 'noise'):
        x = rd(d / f'{k}.wav'); w16(d / f'{k}48.wav', up3(x))
        (d / f'{k}.wav').rename(d / f'{k}16.wav')
    for k in ('voice', 'echo', 'noise'):
        (d / f'{k}48.wav').rename(d / f'{k}.wav')
    lines = (d / 'wins.txt').read_text().split('\n')
    wins = [tuple(map(int, l.split())) for l in lines if l and l[0].isdigit()]
    meta = dict(re.findall(r'(\w+) (\d+)', [l for l in lines if l.startswith('warm')][0])); meta = {k: int(v) for k, v in meta.items()}
    ev = [l.split() for l in (d / 'events.txt').read_text().split('\n') if l]
    noc = sorted(int(f) for f, k, *_ in ev if k == 'nocap')
    spans = []
    for f in noc:
        if spans and spans[-1][1] == f: spans[-1][1] = f + 1
        else: spans.append([f, f + 1])
    marks = []
    for c in range(meta['ncyc']):
        t0 = meta['warm'] + c * meta['cyc']
        marks.append((t0 + (1.0 if grp == 'SHORT' else 3.0), f'c{c}'))
    case_json = dict(words=[(a/16000, b/16000, f'w{i}') for i, (a, b) in enumerate(wins)], marks=marks,
                     nocap=[(a/100, b/100) for a, b in spans], goal={})
    (d / 'case.json').write_text(json.dumps(case_json))
    return d

def run(job):
    d, v, chain = job
    tag = v if v == 'main' else os.environ.get('FEEDTAG', v); o = d / f'o-{tag}-{chain}.wav'; l = d / f'l-{tag}-{chain}.txt'
    if chain == 'ec3': far, mic = d / 'far16.wav', d / 'mic16.wav'
    else: far, mic = d / 'far48.wav', d / 'mic48.wav'
    subprocess.run(['nice', '-n', '19', str(TREES[v] / 'build/bench'), str(far), str(mic), str(d / 'events.txt'), str(o), str(l), chain], check=True)
    if chain == 'ec3':
        wf(o, up3(rd(o)), 48000)
    r = M.measure(d, o, l); o.unlink()
    t = l.read_text()
    r['delay0'] = len(re.findall(r'Delay changed to 0 ', t))
    r['delay_lines'] = t.count('Delay changed')
    r['applied_ms'] = sorted(set(int(x) for x in re.findall(r' delay (-?\d+)$', t, re.M)))
    return r

def main():
    jobs = int(sys.argv[1]) if len(sys.argv) > 1 else 6
    with cf.ProcessPoolExecutor(jobs) as ex:
        dirs = list(ex.map(prep, CASES))
        J = [(d, v, ch) for d in dirs for v in VARS for ch in ('ec3', 'aec3')]
        R = dict(zip(J, ex.map(run, J)))
    for grp in ('MID', 'SHORT'):
        idx = [i for i, (g, _) in enumerate(CASES) if g == grp]
        print(f'== {grp} ({len(idx)} calls)')
        for ch in ('ec3', 'aec3'):
            for v in VARS:
                rr = [R[(dirs[i], v, ch)] for i in idx]
                ref = [R[(dirs[i], 'main', ch)] for i in idx]
                lk = sum(r.get(k, 0) for r in rr for k in r if k.startswith('leak_ms@'))
                d0 = sum(r['delay0'] for r in rr); dl = sum(r['delay_lines'] for r in rr)
                ap = sorted(set(x for r in rr for x in r['applied_ms']))
                dw = np.mean([a['words_mean'] - b['words_mean'] for a, b in zip(rr, ref)])
                de = np.mean([a.get('echo_steady', 0) - b.get('echo_steady', 0) for a, b in zip(rr, ref)])
                print(f'  {ch:4} {v:5} words {np.mean([r["words_mean"] for r in rr]):6.2f} (d {dw:+.2f})  echo_steady {np.mean([r.get("echo_steady", np.nan) for r in rr]):6.1f} (d {de:+.2f})  '
                      f'leak ms over -10 dB after the events {lk:5d}  "Delay changed to 0" {d0}/{dl} lines  delays applied (ms) {ap}')
if __name__ == '__main__':
    main()
