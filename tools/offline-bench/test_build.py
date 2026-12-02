#!/usr/bin/env python3
"""Checks build.py's object cache: a changed source or header is compiled again, never taken
from the cache, also when the compiler writes the dependency file's paths relative to its
working folder (ccache with CCACHE_BASEDIR does: before the fix every object recorded no
dependencies, and a candidate's tree got main's objects back).

    python3 test_build.py

Needs clang++ (or CXX). Runs three ways: the compiler as it is; a wrapper that rewrites the
dependency file as ccache with a base folder does; and ccache itself with CCACHE_BASEDIR,
when ccache is installed.
"""
import json, os, pathlib, shutil, stat, sys, tempfile
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import build as B  # noqa: E402

# A compiler that writes its dependency file the way ccache with CCACHE_BASEDIR does: every
# path under REL_BASE relative to the working folder.
WRAPPER = '''#!/usr/bin/env python3
import os, subprocess, sys
args = sys.argv[1:]
rc = subprocess.run([os.environ['REAL_CXX']] + args).returncode
if rc == 0 and '-MF' in args:
    d = args[args.index('-MF') + 1]
    base = os.environ['REL_BASE']
    txt = open(d).read().replace('\\\\\\n', ' ')
    target, deps = txt.split(':', 1)
    rel = [os.path.relpath(x, os.getcwd()) if x.startswith(base + '/') else x for x in deps.split()]
    open(d, 'w').write(target + ': ' + ' '.join(rel) + '\\n')
sys.exit(rc)
'''

fails = 0


def check(cond, what):
    global fails
    print(('ok    ' if cond else 'FAIL  ') + what)
    fails += not cond


def tree(root):
    src, tp = root / 'src', root / 'tp'
    (src / 'mod').mkdir(parents=True)
    (tp / 'abseil-cpp').mkdir(parents=True)
    (src / 'mod/a.h').write_text('inline int value() { return 1; }\n')
    (src / 'mod/a.cc').write_text('#include "mod/a.h"\nint get() { return value(); }\n')
    return src, tp


def run(label, root, env):
    old = {k: os.environ.get(k) for k in env}
    os.environ.update(env)
    try:
        src, tp = tree(root)
        cache = root / 'cache'

        def builder():
            # a new Builder each time, as each build.py run (its file hashes are memoized)
            return B.Builder(src, tp, root / 'b', cache, 1)

        o1, e1 = builder().compile('S:mod/a.cc')
        check(o1 is not None, f'{label}: compiles ({e1})')
        deps = json.loads((o1.parent / 'index.json').read_text())[-1]['deps']
        check('S:mod/a.cc' in deps and 'S:mod/a.h' in deps, f'{label}: the source and its header recorded: {sorted(deps)}')
        b1 = o1.read_bytes()
        (src / 'mod/a.h').write_text('inline int value() { return 2; }\n')
        o2, _ = builder().compile('S:mod/a.cc')
        check(o2 != o1 and o2.read_bytes() != b1, f'{label}: a changed header compiles again')
        (src / 'mod/a.cc').write_text('#include "mod/a.h"\nint get() { return value() + 40; }\n')
        o3, _ = builder().compile('S:mod/a.cc')
        check(o3 not in (o1, o2), f'{label}: a changed source compiles again')
        (src / 'mod/a.h').write_text('inline int value() { return 1; }\n')
        (src / 'mod/a.cc').write_text('#include "mod/a.h"\nint get() { return value(); }\n')
        o4, _ = builder().compile('S:mod/a.cc')
        check(o4 == o1 and o4.read_bytes() == b1, f'{label}: the first tree again takes its own cached object')
        # an entry written before the fix (no dependencies) must never match
        idx = o1.parent / 'index.json'
        poisoned = dict(deps={}, obj=o3.name)
        idx.write_text(json.dumps([poisoned]))
        o5, _ = builder().compile('S:mod/a.cc')
        check(o5 != o3, f'{label}: an entry with no dependencies is not taken')
    finally:
        for k, v in old.items():
            if v is None:
                os.environ.pop(k, None)
            else:
                os.environ[k] = v


def main():
    cxx = os.environ.get('CXX') or shutil.which('clang++')
    cc = os.environ.get('CC') or shutil.which('clang')
    if not cxx or not cc:
        sys.exit('test_build: no clang++ (set CXX and CC)')
    with tempfile.TemporaryDirectory() as td:
        td = pathlib.Path(td).resolve()
        run('plain', td / 'plain', {'CXX': cxx, 'CC': cc})

        w = td / 'wrapper' / 'cxx'
        w.parent.mkdir()
        w.write_text(WRAPPER)
        w.chmod(w.stat().st_mode | stat.S_IEXEC)
        run('relative dependency paths', td / 'rel', {'CXX': str(w), 'CC': cc, 'REAL_CXX': cxx, 'REL_BASE': str(td / 'rel')})

        ccache = shutil.which('ccache')
        if ccache:
            m = td / 'ccbin'
            m.mkdir()
            (m / 'clang++').symlink_to(ccache)
            (m / 'clang').symlink_to(ccache)
            real_dir = str(pathlib.Path(shutil.which('clang++')).parent)
            run('ccache with CCACHE_BASEDIR', td / 'cc', {
                'CXX': str(m / 'clang++'), 'CC': str(m / 'clang'), 'CCACHE_DIR': str(td / 'ccdir'),
                'CCACHE_BASEDIR': str(td), 'CCACHE_NOHASHDIR': 'true', 'CCACHE_PATH': real_dir,
                'CCACHE_SLOPPINESS': 'time_macros,include_file_mtime,include_file_ctime'})
        else:
            print('skip  ccache with CCACHE_BASEDIR (no ccache)')
    print('test_build: ' + ('PASS' if not fails else f'{fails} FAILED'))
    sys.exit(1 if fails else 0)


if __name__ == '__main__':
    main()
