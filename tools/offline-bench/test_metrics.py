#!/usr/bin/env python3
"""Checks the measures on outputs made by hand from a call's own components:
out = gv * voice + ge * echo (delayed by L samples) + noise, so the words must read
20 log gv and the echo 20 log ge, in double talk too, and the comfort noise 0 dB.

    python3 test_metrics.py CORPUS_DIR   (uses a2_far_restart/s1; corpus.py makes it)
"""
import pathlib, sys, tempfile
import numpy as np
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import metrics as M  # noqa: E402


def write_f32(p, x):
    b = (x / 32768.0).astype('<f4').tobytes()
    h = b'RIFF' + (36 + len(b)).to_bytes(4, 'little') + b'WAVEfmt ' + (16).to_bytes(4, 'little') + (3).to_bytes(2, 'little') + \
        (1).to_bytes(2, 'little') + (48000).to_bytes(4, 'little') + (192000).to_bytes(4, 'little') + (4).to_bytes(2, 'little') + \
        (32).to_bytes(2, 'little') + b'data' + len(b).to_bytes(4, 'little')
    pathlib.Path(p).write_bytes(h + b)


def main():
    call = pathlib.Path(sys.argv[1]) / 'a2_far_restart' / 's1'
    v, e, n = (M.read_wav(call / f'{k}.wav') for k in ('voice', 'echo', 'noise'))
    fails = 0
    for gv_db, ge_db, L in ((0, -20, 0), (-6, -30, 64), (-3, -10, 200), (-1, -60, 300)):
        gv, ge = 10 ** (gv_db / 20), 10 ** (ge_db / 20)
        out = gv * v + ge * e + n
        out = np.concatenate([np.zeros(L), out])[:len(v)]
        with tempfile.TemporaryDirectory() as td:
            write_f32(pathlib.Path(td) / 'o.wav', out)
            r = M.measure(call, pathlib.Path(td) / 'o.wav')
        checks = [('lag_samples', L, 0), ('words_w0.5', gv_db, 0.3), ('words_w3.5', gv_db, 0.3),
                  ('echo_steady', ge_db, 1.0), ('echo_dt', ge_db, 2.0)]
        if ge_db <= -45:
            # the echo under the room's noise: the echo measure reads its floor (the noise's
            # chance likeness to the echo, about -50 dB), the comfort noise the room's
            checks = checks[:3] + [('echo_steady', -55.0, 7.0), ('echo_dt', -55.0, 7.0),('cn_far_db', 0.0, 0.5), ('cn_spread_db', 0.0, 1.0), ('cn_quiet_db', 0.0, 0.5)]
        for k, want, tol in checks:
            got = r.get(k)
            ok = got is not None and abs(got - want) <= tol
            fails += not ok
            print(f'{"ok  " if ok else "FAIL"} gv {gv_db} ge {ge_db} L {L}: {k} = {got} (want {want} +-{tol})')
    sys.exit(1 if fails else 0)


if __name__ == '__main__':
    main()
