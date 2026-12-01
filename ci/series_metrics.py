"""The measures of one series run (ci/series-run.sh), written to <run>/metrics.json and printed.

Whether the run counts (`valid_window`, see validity()): no xrun or underrun inside the
measured window; `valid` is the strict rule (any at all, pw-top's counts included).

The measures, per scenario, as the PC's series print them:
  music-start    echo_1_6   the echo's level at b 1-6 s after a saw b connected, dB
                            (a2v3m/series.sh's block)
                 floor      the 20th percentile of b's 100 ms levels in seconds 5-10 after
                            connecting, dBFS: the room's noise as b hears it once settled
                            (a2/start_echo.py's floor)
                 loudest5s  the loudest 100 ms in the first 5 s, dBFS (start_echo.py)
  dt-start       start_vs_ref   a's start words at b against the run's reference words, dB
                            (median of the run's three; a2v3m/words_at_b.py)
                 held       start words more than 6 dB below the references
  headset-start  held_s     how long the start was held down: the last 0.5 s block more
                            than 3 dB below the settled level, s (a2v3m/series.sh's block)
                 first3s    the first 3 s against the settled level, dB
  restart-*      words_lost the words in double talk after an output change, dB lost
                            against the run's reference words (median sub-word;
                            restart_echo.py / restart_echo_sum.py)
                 dt05_lost  the same for the words 0.5 s after the change
                 reconv_1_2 the echo 1-2 s after a change, dB above the steady level
                            before it (median over the run's changes)
                 echo_0_1   the same 0-1 s after
                 bursts     changes with a burst of echo
  jump-*, srcmove, sinkmove
                 over20_ms  time in the first 2 s after a jump more than 20 dB over the
                            steady level, ms (median over the run's jumps; device_echo.py)
                 words_lost a's words after a jump, dB lost (median sub-word), when said
                 bursts     jumps with a burst
  unmute-*       passed     1 when the lab's judgement passed (mic.sh's exit status)
Usage: series_metrics.py <run> [--print]  (--print: only print, write nothing)"""
import json, pathlib, re, sys, time, wave
import numpy as np


def wav(path):
    with wave.open(str(path)) as w:
        rate = w.getframerate()
        x = np.frombuffer(w.readframes(w.getnframes()), '<i2').astype(float)
        if w.getnchannels() > 1:
            x = x.reshape(-1, w.getnchannels()).mean(1)
    return x, rate


def start_of(path):
    s = path.read_text().split()[0]
    return float(s) if '.' in s else int(s) / 1000


def mark(run, name):
    return int((run / 'meet' / name).read_text()) / 1000


def db(v):
    return float(20 * np.log10(max(v, 1e-9) / 32768))


def music_start(run):
    x, rate = wav(run / 'played-b.wav')
    t0 = start_of(run / 'played-b.start')
    c, e = mark(run, 'mark-a-connected'), mark(run, 'mark-a-settled')
    seg = x[int((c + 1 - t0) * rate):int((c + 6 - t0) * rate)]
    m = dict(echo_1_6=float(10 * np.log10(np.mean(seg ** 2) / 32768 ** 2)))
    seg = x[int((c - t0) * rate):int((e - t0) * rate)]
    n = rate // 10
    dbs = np.array([db(np.sqrt(np.mean(seg[i:i + n] ** 2))) for i in range(0, len(seg) - n, n)])
    m['floor'] = float(np.percentile(dbs[50:], 20))
    m['loudest5s'] = float(dbs[:50].max())
    return m


def dt_start(run):
    x, rate = wav(run / 'played-b.wav')
    t0 = start_of(run / 'played-b.start')
    with wave.open(str(run / 'sound' / 'words.wav')) as w:
        dur = w.getnframes() / w.getframerate()
    start, ref = [], []
    for line in (run / 'words.log').read_text().split('\n'):
        q = line.split()
        if len(q) != 3:
            continue
        t = int(q[2]) / 1000
        seg = x[max(int((t - t0) * rate), 0):max(int((t - t0 + dur + 0.3) * rate), 0)]
        lv = db(np.sqrt(np.mean(seg ** 2)) if len(seg) else 0)
        (start if q[0] == '0' else ref).append(lv)
    refm = float(np.median(ref))
    return dict(start_vs_ref=float(np.median([v - refm for v in start])),
                held=int(sum(v < refm - 6 for v in start)), start_words=len(start))


def headset_start(run):
    x, rate = wav(run / 'played-b.wav')
    t0 = start_of(run / 'played-b.start')
    c, e = mark(run, 'mark-a-connected'), mark(run, 'mark-a-settled')
    seg = x[int((c - t0) * rate):int((e - t0) * rate)]
    n = rate // 2
    b = 20 * np.log10(np.maximum(np.array([np.sqrt(np.mean(seg[i:i + n] ** 2))
                                           for i in range(0, len(seg) - n, n)]), 1e-9) / 32768)
    s = np.median(b[-10:])
    low = np.where(b[1:] < s - 3)[0]
    return dict(held_s=float((low[-1] + 2) / 2 if len(low) else 0), first3s=float(b[1:7].mean() - s))


def restart(run):
    j = json.loads((run / 'restart-echo.json').read_text())
    echo = [c for c in j['changes'] if 'secs' in c]
    dt = [w for c in j['changes'] if 'dt' in c for w in c['dt'] if w['corr'] > 0.3]
    m = dict(changes=len(echo), words=len(dt))
    if echo:
        m['echo_0_1'] = float(np.median([c['secs'][0] - c['steady'] for c in echo]))
        m['reconv_1_2'] = float(np.median([c['secs'][1] - c['steady'] for c in echo]))
        m['bursts'] = sum(1 for c in echo if c['bursts'])
    if dt:
        m['words_lost'] = float(np.median(np.array([w['loss'] for w in dt])[:, :, 0]))
        d5 = [w['loss'] for w in dt if w['what'] == 'dt0.5']
        if d5:
            m['dt05_lost'] = float(np.median(np.array(d5)[:, :, 0]))
    return m


def jump(run):
    j = json.loads((run / 'device-echo.json').read_text())
    ev = j['events']
    echo = [e for e in ev if not e['dt']]
    dt = [w for e in ev for w in e['dt'] if w['corr'] > 0.3]
    m = dict(events=len(echo), words=len(dt))
    if echo:
        m['over20_ms'] = float(np.median([e['over20_ms'] for e in echo]))
        m['bursts'] = sum(1 for e in echo if e['bursts'])
    if dt:
        m['words_lost'] = float(np.median(np.array([w['loss'] for w in dt])[:, :, 0]))
    return m


def window(run):
    """The measured window, in seconds since the epoch: from the moment a saw b connected
    (mark-a-connected; restart-echo and device-echo runs: a watching b's screen,
    mark-a-watching) to the run's end (rig-end, or series.json's end)."""
    start = end = None
    for name in ('mark-a-connected', 'mark-a-watching'):
        f = run / 'meet' / name
        if f.exists() and f.read_text().strip():
            start = int(f.read_text().split()[0]) / 1000
            break
    if (run / 'meet' / 'rig-end').exists():
        end = (run / 'meet' / 'rig-end').stat().st_mtime
    elif (run / 'series.json').exists():
        end = float(json.loads((run / 'series.json').read_text()).get('ended', 0)) or None
    return start, end


def clock(hms, near):
    """A log's time of day (local, as the logs write it) as seconds since the epoch, on the day
    nearest to `near`."""
    h, m, sec = hms.split(':')
    day = time.localtime(near)
    t = time.mktime((day.tm_year, day.tm_mon, day.tm_mday, int(h), int(m), 0, 0, 0, -1)) + float(sec)
    return min((t - 86400, t, t + 86400), key=lambda x: abs(x - near))


def validity(run):
    """Whether the run counts. The validation's rule (director, 2026-12-01; `valid_window`): a
    run is dropped only for an xrun or an underrun inside the measured window (window()): a line
    of the session's PipeWire logs with "xrun" in it, or a copy's "Playout underflow" or
    "underrun"; pw-top's xrun counts (over each node's whole life) are not used.
    `valid_window_err` also drops a run whose pw-top count of a node rose between two samples
    both taken in the window; `valid` is the strict rule (anything at all, the counts
    included). Both kept for comparison."""
    v = dict(pw_err=0, pw_samples=0, pw_log_xruns=0, app_underruns=0,
             pw_err_rises_in_window=0, pw_log_xruns_in_window=0, app_underruns_in_window=0)
    start, end = window(run)
    v['window'] = [start, end]

    def inside(t):
        return start is not None and t >= start and (end is None or t <= end)

    p = run / 'pwtop.log'
    if p.exists():
        most, last, at, frame = {}, {}, None, 0
        for line in p.read_text().split('\n'):
            if line.startswith('== '):
                v['pw_samples'] += 1
                prev_at, at, frame = at, float(line.split()[1]), 0
                continue
            t = line.split()
            if t[:1] == ['S'] and t[1:2] == ['ID']:
                frame += 1  # pw-top -n 2: the second frame has each node's count so far (the first, 0)
                continue
            if len(t) > 9 and t[1].isdigit() and t[8].isdigit():
                key, n = (t[1], t[-1]), int(t[8])
                most[key] = max(most.get(key, 0), n)
                if frame == 2:
                    if key in last and n > last[key][0] and inside(last[key][1]) and inside(at):
                        v['pw_err_rises_in_window'] += n - last[key][0]
                    last[key] = (n, at)
        v['pw_err'] = sum(most.values())
    near = start or time.time()
    for log in list((run / 'session').glob('pipewire*.log')) + list(run.glob('session-pipewire*.log')):
        for line in log.read_text(errors='replace').split('\n'):
            if 'xrun' in line.lower():
                v['pw_log_xruns'] += 1
                m = re.match(r'\[\w\]\[(\d\d:\d\d:\d\d\.\d+)\]', line)
                if m and inside(clock(m.group(1), near)):
                    v['pw_log_xruns_in_window'] += 1
    for out in run.glob('[abc].out'):
        for line in out.read_text(errors='replace').split('\n'):
            if re.search(r'(?i)playout underflow|underrun', line):
                v['app_underruns'] += 1
                m = re.search(r'(\d\d:\d\d:\d\d\.\d+)', line)
                if m and inside(clock(m.group(1), near)):
                    v['app_underruns_in_window'] += 1
    v['valid'] = v['pw_err'] == 0 and v['pw_log_xruns'] == 0 and v['app_underruns'] == 0
    # The director's rule: pw-top's counts not used; xruns the server logged and underruns the
    # copies logged in the window. valid_window_err also counts pw-top's rises in the window.
    v['valid_window'] = (start is not None and v['pw_log_xruns_in_window'] == 0
                         and v['app_underruns_in_window'] == 0)
    v['valid_window_err'] = v['valid_window'] and v['pw_err_rises_in_window'] == 0
    return v


MEASURES = {'music-start': music_start, 'dt-start': dt_start, 'headset-start': headset_start,
            'restart-far': restart, 'restart-same': restart,
            'jump-plain': jump, 'jump-music': jump, 'jump-voice': jump,
            'srcmove': jump, 'sinkmove': jump}


def measure(run, scenario):
    m = {}
    if scenario in MEASURES:
        m = MEASURES[scenario](run)
    elif scenario.startswith('unmute-'):
        info = json.loads((run / 'series.json').read_text())
        m = dict(passed=1 if info['exit'] == 0 else 0)
    return m


if __name__ == '__main__':
    run = pathlib.Path(sys.argv[1])
    info = json.loads((run / 'series.json').read_text()) if (run / 'series.json').exists() else {}
    scenario = info.get('scenario', '')
    out = dict(info)
    try:
        out['metrics'] = measure(run, scenario)
    except Exception as e:  # a run that made no usable recording still counts as made
        out['metrics'] = {}
        out['error'] = f'{type(e).__name__}: {e}'
    out.update(validity(run))
    if '--print' not in sys.argv:
        (run / 'metrics.json').write_text(json.dumps(out, indent=1))
    print(json.dumps(out))
