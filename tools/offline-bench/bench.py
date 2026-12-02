#!/usr/bin/env python3
"""The offline bench: each variant's AEC3 on the synthetic corpus, against the first
variant (the reference, normally main), paired by seed.

    nice -n 19 python3 bench.py --variant main=origin/main --variant x=lab/BRANCH [--jobs 4]
        [--scenario NAME]... [--seeds 1-8] [--replicas 2] [--out DIR] [--item A8]

Variants: NAME=REF[,EXTRA.patch...] (REF's patches, EXTRA added or in place of the one of the
same name), NAME=upstream[@REF] (the WebRTC REF pins with no Fogata patch), NAME=REF:N (REF's
first N patches: bisecting the stack), NAME=exe:PATH (a driver already built).

The noise band: the reference runs the corpus again with the microphone's noise drawn
anew (--replicas, default 2; voice and echo identical). For each scenario and measure,
d_k = mean over seeds of (replica k - reference); band = 2 x max(RMS of the d_k, SD of
all per-seed differences / sqrt(seeds)), at least a floor (0.1 dB, 50 ms, 0.05 s). A
variant's paired mean difference counts only outside the band.

Verdict per variant ("never worse in anything"): WORSE if any judged measure of any
scenario is worse than the reference beyond its band (better words with more echo is
worse); else BETTER if something is better beyond its band; else SAME. Per item (A1...)
the same over its scenarios, with its goal measures named (corpus.py, `goal`).

Writes <out>/report.txt and report.json; results are cached per driver binary (sha256)
and call in <out>/results, so the reference's runs are reused by later comparisons.
"""
import argparse, concurrent.futures as cf, hashlib, json, os, pathlib, shutil, subprocess, sys, tempfile, time

HERE = pathlib.Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import build as B          # noqa: E402
import corpus as C         # noqa: E402
import metrics as M        # noqa: E402

FLOORS = {'words_': 0.1, 'echo_': 0.1, 'cn_': 0.1, 'leak_ms': 50.0, 'reconv_s': 0.05}


def floor_of(name):
    for k, v in FLOORS.items():
        if name.startswith(k):
            return v
    return 0.1


def run_call(exe, call, res_file, chain):
    """Runs the driver on one call and measures it; the result (JSON) is cached."""
    if res_file.exists():
        return json.loads(res_file.read_text())
    res_file.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=res_file.parent) as td:
        out, log = pathlib.Path(td) / 'out.wav', pathlib.Path(td) / 'log.txt'
        t0 = time.time()
        p = subprocess.run([str(exe), str(call / 'far.wav'), str(call / 'mic.wav'), str(call / 'events.txt'),
                            str(out), str(log), chain], capture_output=True, text=True)
        if p.returncode:
            raise RuntimeError(f'{exe} on {call}: exit {p.returncode} {p.stderr[-500:]}')
        r = M.measure(call, out, log)
        r['cpu_s'] = round(time.time() - t0, 2)
        lines = log.read_text(errors='replace').split('\n')
        # A4 (lab): the no-echo evidence the candidate logs, and the output's digest (is
        # a logging-only change bit for bit the reference?).
        r['out_sha'] = sha_file(out)[:16]
        a4 = a4ev_parse(lines)
        if a4:
            r['a4ev'] = a4
        keep = [l for l in lines if 'Delay changed' in l or 'bench:' in l or 'jumped' in l][:200]
        (res_file.with_suffix('.log')).write_text('\n'.join(keep) + '\n')
    res_file.write_text(json.dumps(r))
    return r


def a4ev_parse(lines):
    """A4 (lab): the "AEC3 A4ev:" lines of a call's log (patch 0025 of sims/a4-evidence-log):
    evidence blocks per 100 ms window, the totals, the transparent mode's and the initial
    state's changes, the first convergence; times in seconds of the call. Instances: each
    AEC3 made anew (a restart) starts its counts again ("Transparent Mode" lines, two per
    instance with Fogata's reference echo removal)."""
    ev, tm, init, conv, inst, sec = [], [], [], [], [], []
    for l in lines:
        t = l.split(' ', 1)[0]
        try:
            t = float(t)
        except ValueError:
            continue
        if 'AEC3 Transparent Mode:' in l:
            inst.append(t)
        i = l.find('A4ev: ')
        if i < 0:
            continue
        w = l[i + 6:].split()
        if w[0] == 'ev':
            ev.append([t, int(w[1])])
        elif w[0] == 'transparent':
            tm.append([t, int(w[1])])
        elif w[0] == 'initial':
            init.append([t, int(w[1])])
        elif w[0] == 'first' and w[1] == 'convergence':
            conv.append(t)
        elif w[0] == 'sec':
            # "sec ev N tot T ev6 N6 ev3 N3 testable K ...": the v2 logger's second
            kv = dict(zip(w[1::2], w[2::2]))
            sec.append([t, int(kv.get('ev', 0)), int(kv.get('ev6', kv.get('evb', -1))), int(kv.get('ev3', kv.get('eva', -1))),
                        int(kv.get('testable', -1)), int(kv.get('evk', -1))])
    if not (ev or tm or init or conv):
        return None
    return dict(ev=ev, tm=tm, init=init, conv=conv, inst=sorted(set(inst)), sec=sec)


def a4ev_report(res, variants, scen, seeds, croot):
    """A4 (lab): per scenario and seed, the evidence where there is no echo path and where
    there is one (must be none), how soon it builds, and when main's mechanisms let go."""
    out = []
    for n, _, _ in variants:
        if not any('a4ev' in res[n][s][0].get(sd, {}) for s in scen for sd in seeds):
            continue
        out.append(f'\n==== A4 no-echo evidence, {n} (blocks of 4 ms; times in s of the call)')
        out.append('  ev_no/ev_echo: evidence blocks while the call has no echo path / has one (must be 0);'
                   ' ev_at_change: in a 100 ms window across an echo path change (see the per-second counts);'
                   ' t1..t250: when the evidence without echo reached 1, 25, 50, 100, 250 blocks;'
                   ' tm: legacy transparent mode on (off); conv: first converged filter; init: initial state over')
        echo_total = 0
        for s in scen:
            out.append(f'\n-- {s}')
            for sd in seeds:
                r = res[n][s][0].get(sd, {})
                a = r.get('a4ev')
                case = json.loads((C.call_dir(croot, s, sd, 0) / 'case.json').read_text())
                on = case['echo_on']
                def echo_at(t):
                    st = False
                    for t0, e in on:
                        if t0 <= t + 1e-9:
                            st = e
                    return st
                if not a:
                    out.append(f'  s{sd}: no A4ev lines')
                    continue
                ev_no = ev_echo = 0
                cum, reach = 0, {}
                ev_edge = 0
                for t, k in a['ev']:
                    # a window's blocks are the 100 ms before t (25 blocks of 4 ms)
                    if echo_at(t) != echo_at(t - 0.1):
                        ev_edge += k
                    elif echo_at(t):
                        ev_echo += k
                    else:
                        ev_no += k
                        cum += k
                        for m in (1, 25, 50, 100, 250):
                            if cum >= m and m not in reach:
                                reach[m] = t
                echo_total += ev_echo
                tms = ' '.join(f'{"on" if v else "off"}@{t:.2f}' for t, v in a['tm']) or '-'
                ini = ' '.join(f'{"in" if v else "over"}@{t:.2f}' for t, v in a['init']) or '-'
                cv = ' '.join(f'{t:.2f}' for t in a['conv']) or '-'
                rc = ' '.join(f't{m}={reach[m]:.1f}' if m in reach else f't{m}=-' for m in (1, 25, 50, 100, 250))
                words = [(k[6:], v) for k, v in r.items() if k.startswith('words_w') and isinstance(v, (int, float))]
                ws = ' '.join(f'{k}:{v:.0f}' for k, v in words[:20])
                sec = a.get('sec', [])
                ps = ''
                if sec:
                    e6 = sum(x[2] for x in sec if x[2] >= 0)
                    e3 = sum(x[3] for x in sec if x[3] >= 0)
                    ek = sum(x[5] for x in sec if len(x) > 5 and x[5] >= 0)
                    v3 = any(len(x) > 5 and x[5] >= 0 for x in sec)
                    ps = (f'\n       per second ev: ' + ' '.join(str(x[1]) for x in sec[:30]) +
                          f'\n       per second testable: ' + ' '.join(str(x[4]) for x in sec[:30]) +
                          (f'\n       of which block by block {e6}, over the second {e3}, over the second in blocks without near words {ek}'
                           if v3 else f'\n       record only: ev with 6 dB margin {e6}, with 3 dB {e3}'))
                out.append(f'  s{sd}: ev_no {ev_no:5d} ev_echo {ev_echo:4d} ev_at_change {ev_edge:3d}  {rc}  tm {tms}  conv {cv}  init {ini}'
                           f'  instances {len(a["inst"])}' + (f'\n       words(dB) {ws}' if ws else '') + ps)
        out.append(f'\n  A4 evidence with an echo path, all scenarios and seeds: {echo_total} blocks'
                   + ('  (PASS)' if echo_total == 0 else '  (FAIL)'))
    # outputs bit for bit the reference's (a logging-only candidate must be)
    ref = variants[0][0]
    for n, _, _ in variants[1:]:
        same = tot = 0
        for s in scen:
            for sd in seeds:
                a, b = res[ref][s][0].get(sd, {}), res[n][s][0].get(sd, {})
                if 'out_sha' in a and 'out_sha' in b:
                    tot += 1
                    same += a['out_sha'] == b['out_sha']
        out.append(f'\n  outputs identical to {ref}: {n} {same}/{tot} calls')
    return out


def sha_file(p):
    return hashlib.sha256(pathlib.Path(p).read_bytes()).hexdigest()


def stats(ref, reps, var, seeds):
    """Per measure: reference mean, variant mean, paired mean difference, the band, counts."""
    out = {}
    names = sorted({k for s in seeds for k in ref[s] if isinstance(ref[s][k], (int, float))})
    for m in names:
        pairs = [(ref[s][m], var[s][m]) for s in seeds if m in ref[s] and m in var.get(s, {})]
        if not pairs:
            continue
        diffs_k, all_d = [], []
        for rep in reps:
            d = [rep[s][m] - ref[s][m] for s in seeds if m in rep.get(s, {}) and m in ref[s]]
            if d:
                diffs_k.append(sum(d) / len(d)); all_d += d
        n = len(pairs)
        if all_d:
            mu = sum(all_d) / len(all_d)
            sd = (sum((x - mu) ** 2 for x in all_d) / max(1, len(all_d) - 1)) ** 0.5
            rms = (sum(x * x for x in diffs_k) / len(diffs_k)) ** 0.5
            band = 2 * max(rms, sd / n ** 0.5)
        else:
            band = float('nan')
        band = max(band, floor_of(m)) if band == band else floor_of(m)
        d = [v - r for r, v in pairs]
        md = sum(d) / n
        dirn = M.direction(m)
        good = md * dirn
        verdict = '=' if dirn == 0 or abs(md) <= band else ('better' if good > 0 else 'worse')
        out[m] = dict(ref=sum(r for r, _ in pairs) / n, var=sum(v for _, v in pairs) / n, d=md, band=band,
                      n=n, verdict=verdict, dir=dirn,
                      worse_seeds=sum(1 for x in d if x * dirn < -band), better_seeds=sum(1 for x in d if x * dirn > band),
                      worst=(min(d, key=lambda x: x * dirn) if dirn else max(d, key=abs)))
    return out


def fmt(x, m):
    if m.startswith('leak_ms'):
        return f'{x:7.0f}'
    return f'{x:7.2f}'


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    B.common_args(ap)
    ap.add_argument('--variant', action='append', required=True)
    ap.add_argument('--scenario', action='append')
    ap.add_argument('--item', action='append', help='only the scenarios of these items (A1, A2, A6, A7, A8, A10b, A10c)')
    ap.add_argument('--seeds', default='1-8')
    ap.add_argument('--replicas', type=int, default=2)
    ap.add_argument('--corpus', default=os.environ.get('BENCH_CORPUS', '~/fogata-agents/bench-out/corpus'))
    ap.add_argument('--chain', default='aec3', choices=['aec3', 'app', 'ec3'])
    ap.add_argument('--no-check', action='store_true', help='do not check the corpus against corpus.sha256')
    ap.add_argument('--measuring-file', default=os.environ.get('BENCH_MEASURING_FILE', '~/fogata-agents/queue/MEASURING'),
                    help='while this file exists (a live series measuring on this computer), at most 2 jobs')
    args = ap.parse_args()
    if pathlib.Path(args.measuring_file).expanduser().exists() and args.jobs > 2:
        print(f'{args.measuring_file} exists: 2 jobs instead of {args.jobs}', flush=True)
        args.jobs = 2
    t_start = time.time()
    out = pathlib.Path(args.out).expanduser().resolve()
    cache = pathlib.Path(args.cache).expanduser().resolve()
    out.mkdir(parents=True, exist_ok=True)
    scen = list(args.scenario or [])
    for it in args.item or []:
        scen += C.ITEMS[it]
    scen = list(dict.fromkeys(scen)) or list(C.SCENARIOS)
    lo, _, hi = args.seeds.partition('-')
    seeds = list(range(int(lo), int(hi or lo) + 1))

    # the corpus (generated once, checked against the versioned digest)
    croot = pathlib.Path(args.corpus).expanduser().resolve()
    t0 = time.time()
    with cf.ProcessPoolExecutor(args.jobs) as ex:
        list(ex.map(C.generate, [croot] * len(scen), [[s] for s in scen], [seeds] * len(scen), [args.replicas] * len(scen)))
    dirs = C.generate(croot, scen, seeds, args.replicas)
    digest_file = HERE / 'corpus.sha256'
    if digest_file.exists() and not args.no_check:
        want = {l.split()[-1]: l.split()[0] for l in digest_file.read_text().split('\n') if l.strip()}
        got = C.digest(dirs, croot)
        bad = [l.split()[-1] for l in got.split('\n') if l.strip() and want.get(l.split()[-1]) not in (None, l.split()[0])]
        if bad:
            sys.exit('bench: the corpus differs from corpus.sha256: ' + ', '.join(bad[:10]))
    t_corpus = time.time() - t0

    # the variants
    variants, t_build = [], {}
    for v in args.variant:
        n, spec = v.split('=', 1)
        t0 = time.time()
        if spec.startswith('exe:'):
            exe, info = pathlib.Path(spec[4:]).expanduser().resolve(), dict(ref=spec, rev='?')
        else:
            exe, info = B.build_variant(args, n, spec, out, cache)
        info['exe_sha256'] = sha_file(exe)
        t_build[n] = round(time.time() - t0, 1)
        variants.append((n, exe, info))
    ref_name = variants[0][0]

    # the runs (reference with its noise replicas)
    res = {}
    jobs = []
    for n, exe, info in variants:
        reps = range(args.replicas + 1) if n == ref_name else [0]
        rdir = out / 'results' / (info['exe_sha256'][:16] + ('' if args.chain == 'aec3' else '-' + args.chain))
        for s in scen:
            for seed in seeds:
                for r in reps:
                    call = C.call_dir(croot, s, seed, r)
                    jobs.append(((n, s, seed, r), exe, call, rdir / s / (call.name + '.json')))
    t0 = time.time()
    with cf.ProcessPoolExecutor(args.jobs) as ex:
        futs = {ex.submit(run_call, exe, call, rf, args.chain): key for key, exe, call, rf in jobs}
        for f in cf.as_completed(futs):
            n, s, seed, r = futs[f]
            res.setdefault(n, {}).setdefault(s, {}).setdefault(r, {})[seed] = f.result()
    t_runs = time.time() - t0

    # the report
    lines = [f'offline bench: {len(scen)} scenarios x {len(seeds)} seeds; reference {ref_name} with {args.replicas} noise replicas; chain {args.chain}']
    for n, exe, info in variants:
        lines.append(f'  {n}: {info.get("ref")} {info.get("rev", "?")[:8]} patch set {info.get("patch_set", "?")} '
                     f'({len(info.get("patches", {}))} patches) manifest {info.get("manifest_name", "?")} '
                     f'{"(frozen)" if info.get("frozen") else ""} restarts {",".join(info.get("restart_api", [])) or "none"} '
                     f'exe {info["exe_sha256"][:12]}')
    lines.append(f'  time: corpus {t_corpus:.0f} s, builds ' + ', '.join(f'{k} {v:.0f} s' for k, v in t_build.items()) +
                 f', runs {t_runs:.0f} s ({len(jobs)} calls, {args.jobs} jobs)')
    report = dict(variants={n: info for n, _, info in variants}, scenarios={}, verdicts={})
    item_of = {s: it for it, ss in C.ITEMS.items() for s in ss}
    for n, exe, info in variants:
        if n == ref_name:
            continue
        worse_all, better_all = [], []
        lines.append(f'\n==== {n} vs {ref_name} (paired mean difference {n} - {ref_name} over {len(seeds)} seeds; band = 2x the reference\'s noise)')
        for s in scen:
            ref = res[ref_name][s][0]
            reps = [res[ref_name][s][r] for r in range(1, args.replicas + 1)]
            st = stats(ref, reps, res[n][s][0], seeds)
            report['scenarios'].setdefault(n, {})[s] = st
            goal = json.loads((C.call_dir(croot, s, seeds[0], 0) / 'case.json').read_text())['goal']
            lines.append(f'\n-- {s} [{item_of.get(s, "")}]  goal: ' + (', '.join(f'{k} {v}' for k, v in goal.items()) or 'none (a reference call)'))
            lines.append(f'   {"measure":28} {ref_name:>7} {n:>7} {"d":>7} {"band":>6} {"worst":>7}  verdict (seeds worse/better)')
            for m, x in st.items():
                if x['dir'] == 0 and not m.startswith('cn_far_db'):
                    continue
                flag = '' if x['verdict'] == '=' else ('  <-- WORSE' if x['verdict'] == 'worse' else '  better')
                lines.append(f'   {m:28} {fmt(x["ref"], m)} {fmt(x["var"], m)} {x["d"]:+7.2f} {x["band"]:6.2f} {x["worst"]:+7.2f}  '
                             f'{x["verdict"]:6} ({x["worse_seeds"]}/{x["better_seeds"]}){flag}')
                if x['verdict'] == 'worse':
                    worse_all.append(f'{s}:{m}')
                elif x['verdict'] == 'better':
                    better_all.append(f'{s}:{m}')
        lines.append(f'\nVERDICT {n} vs {ref_name}: ' + ('WORSE in ' + ', '.join(worse_all) if worse_all else
                     ('BETTER in ' + ', '.join(better_all) if better_all else 'SAME (nothing outside the band)')))
        items, detail = {}, {}
        for it, ss in C.ITEMS.items():
            ss = [s for s in ss if s in scen]
            if not ss:
                continue
            w = [f'{s}:{m}' for s in ss for m, x in report['scenarios'][n][s].items() if x['verdict'] == 'worse']
            g = []
            for s in ss:
                goal = json.loads((C.call_dir(croot, s, seeds[0], 0) / 'case.json').read_text())['goal']
                for gm in goal:
                    x = report['scenarios'][n][s].get(gm) or next((v for k, v in report['scenarios'][n][s].items() if k.startswith(gm)), None)
                    if x and x['verdict'] == 'better':
                        g.append(f'{s}:{gm}')
            items[it] = 'PASS' if g and not worse_all else ('FAIL (worse: ' + ', '.join(w) + ')' if w else
                                                          ('NO GAIN' if not g else 'FAIL (worse elsewhere)'))
            lines.append(f'  {it:5} {items[it]}' + (f'; goal better: {", ".join(g)}' if g else ''))
            detail[it] = dict(scenarios=ss, worse=w, goal_better=g)
        # items_detail: what each item's line is made of, so that reports of parts of the
        # scenarios (ci/sims, one job per group) can be put together into the same lines.
        report['verdicts'][n] = dict(worse=worse_all, better=better_all, items=items, items_detail=detail)
    # A8's jump cost: the words and echo after the drop against the same call with no drop
    if 'a8_drop' in scen and 'a8_drop_ref' in scen:
        lines.append('\n==== A8 jump cost (a8_drop minus a8_drop_ref, same seeds; mean over seeds, dB)')
        for n, _, _ in variants:
            a, b = res[n]['a8_drop'][0], res[n]['a8_drop_ref'][0]
            row = []
            for m in ('words_w0.5', 'words_w1.0', 'echo_0.2-1.0@jump'):
                d = [a[s_][m] - b[s_][m] for s_ in seeds if m in a[s_] and m in b[s_]]
                row.append(f'{m} {sum(d) / len(d):+6.2f}' if d else f'{m} ?')
            lines.append(f'  {n:12} ' + '   '.join(row))
    lines += a4ev_report(res, variants, scen, seeds, croot)
    # the noise band per scenario (reference vs its replicas)
    lines.append(f'\n==== noise band of {ref_name} (2x its spread under a new noise draw), per scenario')
    band = {}
    for s in scen:
        ref = res[ref_name][s][0]
        reps = [res[ref_name][s][r] for r in range(1, args.replicas + 1)]
        st = stats(ref, reps, reps[0] if reps else ref, seeds) if reps else {}
        band[s] = {m: round(x['band'], 3) for m, x in st.items() if x['dir'] != 0}
        lines.append(f'  {s:26} ' + ' '.join(f'{m}={v:g}' for m, v in band[s].items() if not m.startswith('words_w') and '.c' not in m)[:900])
    report['noise_band'] = band
    report['time_s'] = round(time.time() - t_start, 1)
    lines.append(f'\ntotal {report["time_s"]:.0f} s')
    (out / 'report.txt').write_text('\n'.join(lines) + '\n')
    (out / 'report.json').write_text(json.dumps(report, indent=1))
    print('\n'.join(lines))


if __name__ == '__main__':
    main()
