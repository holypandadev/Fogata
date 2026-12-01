import subprocess, os, itertools, json, re, concurrent.futures as cf
# The PC's run (~/fogata-agents/wt3/jpsim) with its folders from the environment:
# JP_DIR holds p/<variant>/jp and gets res_*.json; the sounds are ci/sims/sounds (synthetic).
SND=os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), 'sounds')
S=os.environ['JP_DIR']; W=os.environ.get('JP_WORDS', os.path.join(SND, 'words16.raw'))
def run(v, nj, at, db, seed, extra):
    env=dict(os.environ, FAR=os.environ.get('JP_FAR', os.path.join(SND, 'speech16.raw')), WORDS=W, WORDS_AT=str(at), WORDS_DB=str(db), CYCLES='6', E100='1', NOJUMP=str(nj), **extra)
    out=subprocess.run([f'{S}/p/{v}/jp', str(seed)], env=env, capture_output=True, text=True, cwd=S).stdout
    res=[]; cur=None
    for l in out.splitlines():
        if l.startswith('J '):
            f=l.split(); d=f[2]; wi=[i for i,x in enumerate(f) if x.startswith('w') and x[1:2].isdigit()]
            cur={'c':int(f[1]),'dir':d,'w':float(f[wi[0]+1])}
            if 'v' in f: cur['v']=float(f[f.index('v')+1])
            res.append(cur)
        elif l.strip().startswith('E100'): cur['e']=[float(x) for x in l.split()[1:]]
        elif l.startswith('JUMPS '): res.append({'jumps': int(l.split()[1])})
    return res
def table(variants, extra={}):
    jobs={}
    with cf.ThreadPoolExecutor(int(os.environ.get('JOBS', 2))) as ex:
        for v,nj in variants:
            for at,db,seed in itertools.product([0.5,1.0,1.5],[-28,-34],[1,2,3]):
                jobs[(v,nj,at,db,seed)]=ex.submit(run,v,nj,at,db,seed,extra)
    return {k:j.result() for k,j in jobs.items()}
if __name__=='__main__':
    import sys
    REF=os.environ.get('JP_REF', 'main')
    extra=dict(a.split('=') for a in sys.argv[2:])
    vs=[(v,0) for v in sys.argv[1].split(',')]+[(REF,1),(REF,2)]
    r=table(vs, extra) if not os.environ.get('JP_LOAD') else {eval(k): v for k, v in json.load(open(os.environ['JP_LOAD'])).items()}
    json.dump({repr(k):v for k,v in r.items()}, open(f'{S}/res_{"_".join(sys.argv[2:]) or "base"}.json','w'))
    names=[v for v,_ in vs if _==0]+['ref']
    def get(name, at, db, d, key='w'):
        vals=[];es=[]
        for seed in [1,2,3]:
            if name=='ref':
                rr=r[(REF,1 if d=='up' else 2,at,db,seed)]
            else: rr=r[(name,0,at,db,seed)]
            for j in rr:
                if j.get('dir')==d and key in j: vals.append(j[key]); es.append(j['e'])
        return vals, es
    for v_, nj_ in vs:
        jumps = sum(j['jumps'] for k, rr in r.items() if k[0] == v_ and k[1] == nj_ for j in rr if 'jumps' in j)
        print(f'jumps logged: {v_} NOJUMP={nj_}: {jumps}')
    for d in ['up','dn']:
        print('dir',d)
        for db in [-28,-34]:
            for at in [0.5,1.0,1.5]:
                row=f'  {db} {at}:'
                for n in names:
                    v,_=get(n,at,db,d); row+=f' {n} {sum(v)/len(v):6.2f} (min {min(v):6.1f})'
                print(row)
                # (the V rows need the channel's debug hooks, g_words_in, not in these builds)
        # echo windows 0.2..1.0 per 100ms, mean over jumps (from db -28 at 0.5 runs)
        for n in names:
            _,es=get(n,0.5,-28,d); m=[sum(e[i] for e in es)/len(es) for i in range(len(es[0]))]
            mx=[max(e[i] for e in es) for i in range(len(es[0]))]
            print(f'  E100 {n:4s} mean', ' '.join(f'{x:6.1f}' for x in m), '| max', ' '.join(f'{x:6.1f}' for x in mx))
