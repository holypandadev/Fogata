#!/usr/bin/env python3
"""Builds the offline bench's driver (bench.cc) against one Fogata ref's WebRTC: the commit
tools/webrtc/pins.sh pins, with that ref's tools/webrtc/patches/webrtc applied, compiled
directly with clang (no gn): the audio processing, AEC3 and what they need (about 550
files; the linker keeps only what is used).

Sources are taken from git only (git archive), never from a work tree:
  --webrtc-git  a WebRTC src checkout that has the pinned commit (default ~/webrtc-work/webrtc/src);
                its third_party/ is a checkout of chromium/src/third_party that has the commit
                WebRTC's DEPS names (only abseil-cpp, pffft and rnnoise are taken).
Both are only read. The pristine trees go to <cache>/webrtc/<commit> and
<cache>/third_party/<commit>, each variant's patched tree to <out>/trees/<name>.

Objects are cached by content in <cache>/objects (like ccache's direct mode): an object is
reused when its source and every header it included are byte for byte the same, whatever
the tree, so a branch recompiles only what its patches touch.

The frozen sources: after linking, the files the driver was built from (each linked
object's source and headers, the driver's headers) are listed with their sha256 in
<out>/trees/<name>/manifest.txt, named by the WebRTC commit and the patch set. If
manifests/<that name> exists in this folder the build must match it byte for byte, or it
stops; --freeze writes it there.

    python3 build.py --repo DIR --variant NAME=REF[,EXTRA.patch...] [--out DIR] [--jobs N]
"""
import argparse, concurrent.futures as cf, hashlib, json, os, pathlib, re, shutil, subprocess, sys, tempfile, threading

HERE = pathlib.Path(__file__).resolve().parent
DEFAULT_GIT = '~/webrtc-work/webrtc/src'

SKIP = re.compile(r'(unittest|_test\.|_tests\.|/test/|/tests/|/test_[^/]*$|_testing|mock|fake|fuzz|benchmark|'
                  r'_win\.|/win/|_mac\.|/mac/|_ios|/ios/|android|fuchsia|_neon|_mips|_arm|openssl|boringssl|'
                  r'ssl_|/aec_dump/|debug_dump|/objc/|/linux/|_gtest|gmock|print_hash_of|_main\.|gcd|libevent|neural_|'
                  # never linked by the driver and do not compile outside gn (win32, json, peer connection)
                  r'/win32\.cc$|/json\.cc$|peer_?connection|/enable_media|/ice_|datagram_connection|'
                  r'create_audio_device_module|mac_ifaddrs|warn_current_thread_is_deadlocked|status_matchers|'
                  r'_test_common|any_invocable_test)')
PATTERNS = [('S', 'modules/audio_processing/**/*.c*'), ('S', 'common_audio/**/*.c*'),
            ('S', 'rtc_base/*.cc'), ('S', 'rtc_base/experiments/*.cc'), ('S', 'rtc_base/synchronization/*.cc'),
            ('S', 'rtc_base/system/*.cc'), ('S', 'rtc_base/memory/*.cc'), ('S', 'rtc_base/strings/*.cc'),
            ('S', 'rtc_base/containers/*.cc'), ('S', 'rtc_base/numerics/*.cc'), ('S', 'rtc_base/task_utils/*.cc'),
            ('S', 'system_wrappers/source/*.cc'), ('S', 'api/*.cc'), ('S', 'api/audio/**/*.cc'),
            ('S', 'api/environment/*.cc'), ('S', 'api/task_queue/*.cc'), ('S', 'api/units/*.cc'),
            ('S', 'api/numerics/*.cc'), ('S', 'api/rtc_event_log/*.cc'),
            ('S', 'modules/audio_coding/codecs/isac/main/source/*.c'), ('S', 'modules/third_party/fft/*.c'),
            ('T', 'abseil-cpp/absl/**/*.cc'), ('T', 'pffft/src/pffft.c'), ('T', 'rnnoise/src/*.cc')]
DEFS = ['-DNDEBUG', '-DWEBRTC_POSIX', '-DWEBRTC_LINUX', '-DWEBRTC_APM_DEBUG_DUMP=0', '-DRTC_DCHECK_IS_ON=0',
        '-DWEBRTC_ARCH_X86_FAMILY', '-DWEBRTC_ENABLE_PROTOBUF=0']
FLAGS = ['-O2', '-w', '-pthread', '-fno-strict-aliasing', '-ffp-contract=off']
FIELD_TRIALS_H = ('#pragma once\n#include "absl/strings/string_view.h"\nnamespace webrtc {\n'
                  'inline constexpr absl::string_view kRegisteredFieldTrials[] = {"offline-bench"};\n}\n')


def die(msg):
    sys.exit('build: ' + msg)


def say(msg):
    print(msg, flush=True)


def git(*a, cwd=None, text=True):
    return subprocess.run(['git'] + list(a), cwd=cwd, check=True, capture_output=True, text=text).stdout


def sha256(b):
    return hashlib.sha256(b).hexdigest()


# ------------------------------------------------------------------ sources

def resolve_ref(repo, ref):
    for r in (ref, 'origin/' + ref):
        if not subprocess.run(['git', '-C', str(repo), 'rev-parse', '-q', '--verify', r + '^{commit}'],
                              capture_output=True).returncode:
            return r, git('-C', str(repo), 'rev-parse', r).strip()
    die(f'{repo}: no commit {ref}')


def ref_patches(repo, ref):
    """{file name: bytes} of <ref>:tools/webrtc/patches/webrtc, and the pinned WebRTC commit."""
    pins = git('-C', str(repo), 'show', f'{ref}:tools/webrtc/pins.sh')
    m = re.search(r'^WEBRTC_COMMIT=(\w+)', pins, re.M) or die(f'{ref}: no WEBRTC_COMMIT in pins.sh')
    names = git('-C', str(repo), 'ls-tree', '--name-only', f'{ref}:tools/webrtc/patches/webrtc').split()
    out = {}
    for n in names:
        if n.endswith('.patch'):
            out[n] = subprocess.run(['git', '-C', str(repo), 'show', f'{ref}:tools/webrtc/patches/webrtc/{n}'],
                                    check=True, capture_output=True).stdout
    return m.group(1), out


def pristine(webrtc_git, commit, cache):
    """(src, third_party) of the commit, extracted once into the cache with git archive."""
    wg = pathlib.Path(webrtc_git).expanduser().resolve()
    src = cache / 'webrtc' / commit
    deps = None
    if not (src / '.done').exists():
        if subprocess.run(['git', '-C', str(wg), 'cat-file', '-e', commit + '^{commit}'], capture_output=True).returncode:
            die(f'{wg} has no commit {commit}')
        say(f'extracting WebRTC {commit[:12]} from {wg}')
        tmp = src.with_name(commit + '.tmp')
        shutil.rmtree(tmp, ignore_errors=True); tmp.mkdir(parents=True)
        subprocess.run(f'git -C "{wg}" archive {commit} | tar -x -C "{tmp}"', shell=True, check=True)
        shutil.rmtree(src, ignore_errors=True); tmp.rename(src)
        (src / '.done').write_text(commit + '\n')
    deps = (src / 'DEPS').read_text()
    m = re.search(r"'src/third_party':\s*'[^@']+@(\w+)'", deps) or die('no src/third_party in DEPS')
    tpc = m.group(1)
    tp = cache / 'third_party' / tpc
    if not (tp / '.done').exists():
        tg = wg / 'third_party'
        if subprocess.run(['git', '-C', str(tg), 'cat-file', '-e', tpc + '^{commit}'], capture_output=True).returncode:
            die(f'{tg} has no commit {tpc} (the third_party commit of WebRTC {commit[:12]})')
        say(f'extracting third_party {tpc[:12]} (abseil-cpp, pffft, rnnoise)')
        tmp = tp.with_name(tpc + '.tmp')
        shutil.rmtree(tmp, ignore_errors=True); tmp.mkdir(parents=True)
        for d in ('abseil-cpp', 'pffft', 'rnnoise'):
            # each folder's own tree: in a partial clone (fetch-webrtc.sh) git archive with a
            # path would fetch blobs of the whole repository one by one
            subprocess.run(f'git -C "{tg}" archive --prefix={d}/ {tpc}:{d} | tar -x -C "{tmp}"', shell=True, check=True)
        shutil.rmtree(tp, ignore_errors=True); tmp.rename(tp)
        (tp / '.done').write_text(tpc + '\n')
    return src, tp, tpc


def variant_tree(args, name, spec, out, cache):
    """Prepares <out>/trees/<name>/src: the pinned WebRTC with REF's patches (a PATCH given
    with the same file name as one of REF's takes its place, any other is added)."""
    repo = pathlib.Path(args.repo).expanduser().resolve()
    ref, *extra = spec.split(',')
    keep = None
    if ref == 'upstream' or ref.startswith('upstream@'):
        ref, keep = (ref.split('@', 1)[1] if '@' in ref else 'origin/main'), 0
    elif re.search(r':\d+$', ref):
        ref, n = ref.rsplit(':', 1)
        keep = int(n)
    ref, rev = resolve_ref(repo, ref)
    commit, patches = ref_patches(repo, ref)
    if keep is not None:  # the pinned WebRTC with only the first `keep` patches of the ref
        patches = {k: patches[k] for k in sorted(patches)[:keep]}
    for e in extra:
        p = pathlib.Path(e).expanduser().resolve()
        if not p.exists():
            die(f'{p} is missing')
        patches[p.name] = p.read_bytes()
    psha = {n: sha256(b) for n, b in sorted(patches.items())}
    set_id = sha256(''.join(f'{n} {s}\n' for n, s in psha.items()).encode())[:12]
    psrc, tp, tpc = pristine(args.webrtc_git, commit, cache)
    tdir = out / 'trees' / name
    src = tdir / 'src'
    stamp = json.dumps(dict(commit=commit, third_party=tpc, patches=psha), sort_keys=True)
    info = dict(name=name, ref=ref, rev=rev, commit=commit, third_party=tpc, patch_set=set_id,
                patches=psha, manifest_name=f'{commit[:12]}-{set_id}.txt')
    if (tdir / 'src.stamp').exists() and (tdir / 'src.stamp').read_text() == stamp and src.exists():
        return src, tp, info
    say(f'{name}: WebRTC {commit[:12]} + {len(patches)} patches of {ref} ({rev[:8]}), patch set {set_id}')
    shutil.rmtree(src, ignore_errors=True)
    (tdir / 'src.stamp').unlink(missing_ok=True)
    tdir.mkdir(parents=True, exist_ok=True)
    subprocess.run(['cp', '-a', '--reflink=auto', str(psrc), str(src)], check=True)
    pd = pathlib.Path(tempfile.mkdtemp(dir=tdir))
    try:
        for n in sorted(patches):
            (pd / n).write_bytes(patches[n])
            r = subprocess.run(['git', 'apply', '--whitespace=nowarn', str(pd / n)], cwd=src, capture_output=True, text=True,
                               env=dict(os.environ, GIT_CEILING_DIRECTORIES=str(src.parent)))
            if r.returncode:
                die(f'{n} does not apply on WebRTC {commit[:12]}: {r.stderr[-600:]}')
    finally:
        shutil.rmtree(pd)
    (tdir / 'src.stamp').write_text(stamp)
    return src, tp, info


def source_list(src, tp):
    roots = {'S': src, 'T': tp}
    out = []
    for r, p in PATTERNS:
        base = roots[r]
        for f in sorted(base.glob(p)):
            rel = f.relative_to(base).as_posix()
            if f.suffix not in ('.c', '.cc') or (SKIP.search('/' + rel) and f.name != 'null_aec_dump_factory.cc'):
                continue
            try:
                if re.search(r'\bint\s+main\s*\(', f.read_text(errors='ignore')):
                    continue
            except OSError:
                continue
            out.append((r, rel))
    return out


# ------------------------------------------------------------------ compile with a content cache

class Hasher:
    def __init__(self):
        self.memo, self.lock = {}, threading.Lock()

    def __call__(self, path):
        with self.lock:
            if path in self.memo:
                return self.memo[path]
        try:
            h = sha256(pathlib.Path(path).read_bytes())
        except OSError:
            h = 'missing'
        with self.lock:
            self.memo[path] = h
        return h


def toolchain():
    cxx = os.environ.get('CXX') or shutil.which('clang++') or die('no clang++ (set CXX)')
    cc = os.environ.get('CC') or shutil.which('clang') or die('no clang (set CC)')
    ver = subprocess.run([cxx, '--version'], capture_output=True, text=True).stdout.split('\n')[0]
    return cxx, cc, ver


class Builder:
    def __init__(self, src, tp, bdir, cache, jobs):
        self.src, self.tp, self.bdir, self.jobs = src, tp, bdir, jobs
        self.cache = cache / 'objects'
        self.cache.mkdir(parents=True, exist_ok=True)
        self.cxx, self.cc, self.ver = toolchain()
        self.gen = bdir / 'gen'
        (self.gen / 'experiments').mkdir(parents=True, exist_ok=True)
        fh = self.gen / 'experiments/registered_field_trials.h'
        if not fh.exists() or fh.read_text() != FIELD_TRIALS_H:
            fh.write_text(FIELD_TRIALS_H)
        if not (self.gen / 'isfinite.h').exists():
            (self.gen / 'isfinite.h').write_text('#include <cmath>\nusing std::isfinite;\n')
        inc = bdir / 'inc'
        inc.mkdir(exist_ok=True)
        tpl = inc / 'third_party'
        if tpl.is_symlink() or tpl.exists():
            tpl.unlink()
        tpl.symlink_to(tp, target_is_directory=True)
        self.inc = [f'-I{src}', f'-I{inc}', f'-I{tp / "abseil-cpp"}', f'-I{self.gen}']
        self.maps = [f'-ffile-prefix-map={src}=webrtc', f'-ffile-prefix-map={inc}/third_party=third_party',
                     f'-ffile-prefix-map={tp}=third_party', f'-ffile-prefix-map={self.gen}=gen']
        self.prefixes = [(str(src) + '/', 'S:'), (str(inc / 'third_party') + '/', 'T:'), (str(tp) + '/', 'T:'),
                         (str(self.gen) + '/', 'G:')]
        # the same folders as the file system names them (a symlink in a folder above, /tmp on macOS)
        self.prefixes += [(os.path.realpath(a[:-1]) + '/', b) for a, b in self.prefixes
                          if os.path.realpath(a[:-1]) + '/' != a]
        self.hash = Hasher()
        self.deps = {}  # object path -> {dep key: sha}

    def norm(self, p):
        p = os.path.normpath(p)
        for a, b in self.prefixes:
            if p.startswith(a):
                return b + p[len(a):]
        return None  # a system header: the compiler's version stands for it

    def dep_key(self, d, cwd):
        """The key of a path a dependency file names. A compiler behind ccache with
        CCACHE_BASEDIR writes the paths under that folder relative to the compiler's working
        folder: they are resolved from there (as given and as the file system names it)."""
        if os.path.isabs(d):
            return self.norm(d)
        for base in (cwd, os.path.realpath(cwd)):
            k = self.norm(os.path.join(base, d))
            if k:
                return k
        return None

    def deps_of(self, dfile, cwd):
        """{key: sha256} of the files a dependency file names (system headers left out)."""
        txt = pathlib.Path(dfile).read_text().replace('\\\n', ' ')
        deps = {}
        for d in txt.split(':', 1)[1].split():
            k = self.dep_key(d, cwd)
            if k:
                deps[k] = self.hash(self.real(k))
        return deps

    def real(self, key):
        r, rel = key.split(':', 1)
        return str({'S': self.src, 'T': self.tp, 'G': self.gen}[r] / rel)

    def cmd(self, path, lang_c, extra=()):
        c = ([self.cc, '-std=gnu11'] if lang_c else [self.cxx, '-std=c++20']) + FLAGS + DEFS + self.inc + self.maps
        if 'avx2' in pathlib.Path(path).name:
            c += ['-mavx2', '-mfma']
        return c + list(extra)

    def compile(self, key, extra=(), name=None):
        """(object path or None, error). key = 'S:rel' or 'T:rel' or an absolute driver path."""
        path = self.real(key) if ':' in key[:2] else key
        lang_c = path.endswith('.c')
        base = self.cmd(path, lang_c, extra)
        # the command without the tree's own paths, so that trees share objects
        ident = ' '.join(x for x in base if not x.startswith(('-I', '-ffile-prefix-map'))) + ' | ' + self.ver
        slot = self.cache / sha256(f'{key}|{ident}'.encode())[:20]
        slot.mkdir(exist_ok=True)
        idx = slot / 'index.json'
        try:
            entries = json.loads(idx.read_text())
        except (OSError, ValueError):
            entries = []
        for e in entries:
            # an entry that does not name its own source recorded no dependencies (a cache
            # written before dep_key, under CCACHE_BASEDIR): it would match any tree
            if ':' in key[:2] and key not in e['deps']:
                continue
            if all(self.hash(self.real(k)) == s for k, s in e['deps'].items()):
                if e.get('error'):
                    return None, e['error']
                self.deps[str(slot / e['obj'])] = e['deps']
                return slot / e['obj'], None
        dfile = tempfile.NamedTemporaryFile(dir=slot, suffix='.d', delete=False).name
        ofile = dfile[:-2] + '.o'
        # a fixed working folder, the one relative paths in the dependency file are read from
        cwd = str(self.bdir)
        p = subprocess.run(base + ['-MD', '-MF', dfile, '-c', path, '-o', ofile], capture_output=True, text=True, cwd=cwd)
        if p.returncode and 'isfinite' in p.stderr:
            p = subprocess.run(base + ['-include', str(self.gen / 'isfinite.h'), '-MD', '-MF', dfile, '-c', path, '-o', ofile],
                               capture_output=True, text=True, cwd=cwd)
        deps = {}
        if p.returncode:
            err = [l for l in p.stderr.split('\n') if 'error' in l][:2]
            err = f'{key}: ' + (' | '.join(err) or p.stderr[-300:])
            if ':' in key[:2]:
                deps = {key: self.hash(path)}
            rec = dict(deps=deps, error=err)
            os.unlink(ofile) if os.path.exists(ofile) else None
        else:
            deps = self.deps_of(dfile, cwd)
            if ':' in key[:2] and key not in deps:
                die(f'{key}: the dependency file does not name the source ({pathlib.Path(dfile).read_text()[:300]!r}); '
                    'an object cached without its dependencies would be taken for any tree')
            okey = sha256(json.dumps(deps, sort_keys=True).encode())[:20] + '.o'
            os.replace(ofile, slot / okey)
            rec = dict(deps=deps, obj=okey)
            self.deps[str(slot / okey)] = deps
        os.unlink(dfile) if os.path.exists(dfile) else None
        if ':' in key[:2]:
            try:
                entries = json.loads(idx.read_text())
            except (OSError, ValueError):
                entries = []
            entries = [e for e in entries if e['deps'] != rec['deps']] + [rec]
            tmp = idx.with_suffix(f'.tmp{os.getpid()}.{threading.get_ident()}')
            tmp.write_text(json.dumps(entries[-8:]))
            os.replace(tmp, idx)
        if p.returncode:
            return None, rec['error']
        return slot / rec['obj'], None

    def build(self, files, driver_cc, exe):
        def one(f):
            return self.compile(f'{f[0]}:{f[1]}')
        objs, fails = [], []
        say(f'compiling {len(files)} files ({self.jobs} at a time, cached by content in {self.cache})')
        with cf.ThreadPoolExecutor(self.jobs) as ex:
            for o, e in ex.map(one, files):
                (objs.append(o) if o else fails.append(e))
        (self.bdir / 'compile-failures.txt').write_text('\n'.join(sorted(fails)) + '\n')
        lib = self.bdir / 'libapm.a'
        lib.unlink(missing_ok=True)
        rsp = self.bdir / 'objs.rsp'
        rsp.write_text('\n'.join(str(o) for o in objs) + '\n')
        subprocess.run(['ar', 'rcsD', str(lib), f'@{rsp}'], check=True)
        drv = self.bdir / 'driver.cc'
        shutil.copy(driver_cc, drv)
        do = self.bdir / 'driver.o'
        # the restarts Fogata's patches add to AudioProcessing (none upstream, some in a
        # prefix of the patch stack): the driver uses what the tree has
        api = (self.src / 'api/audio/audio_processing.h').read_text()
        probes = [f'-DBENCH_HAS_{m.upper()}=1' for m in ('RestartEchoController', 'RestartEchoControllerForRecording',
                                                         'RestartEchoControllerForOtherDevices') if f' {m}()' in api]
        ec3h = (self.src / 'modules/audio_processing/aec3/echo_canceller3.h').read_text()
        probes += [f'-DBENCH_EC3_HAS_{m.upper()}=1' for m in ('RestartForRecording', 'RestartForOtherDevices')
                   if f' {m}() override' in ec3h]
        dev = (self.src / 'api/audio/audio_device.h').read_text()
        probes += [f'-DBENCH_HAS_{m.upper()}=1' for m in ('MarkAudioStreamMoved', 'MarkAudioDeviceRestarted') if f'void {m}()' in dev]
        probes += ['-DBENCH_EC3_HAS_RESTARTFORMOVEDSTREAM=1'] if ' RestartForMovedStream() override' in ec3h else []
        self.restart_api = [x.split('_HAS_')[1].split('=')[0] for x in probes if 'BENCH_HAS' in x]
        p = subprocess.run(self.cmd(str(drv), False) + probes + ['-MD', '-MF', str(self.bdir / 'driver.d'), '-c', str(drv), '-o', str(do)],
                           capture_output=True, text=True, cwd=str(self.bdir))
        if p.returncode:
            die('the driver does not compile against this tree:\n' + p.stderr[-3000:])
        ddeps = self.deps_of(self.bdir / 'driver.d', str(self.bdir))
        lmap = self.bdir / 'link.map'
        p = subprocess.run([self.cxx, '-o', str(exe), str(do), f'-Wl,-Map={lmap}', '-Wl,--start-group', str(lib), '-Wl,--end-group',
                            '-pthread', '-ldl', '-lm'], capture_output=True, text=True)
        if p.returncode:
            (self.bdir / 'link-errors.txt').write_text(p.stderr)
            und = sorted(set(re.findall(r"undefined reference to [`']([^']+)'", p.stderr)))
            die(f'linking failed: {len(und)} undefined, first: ' + ', '.join(und[:10]) +
                f' (failures to compile: {self.bdir / "compile-failures.txt"})')
        # the archive's members the linker took (the map's "Archive member included" lines)
        used = set(re.findall(r'libapm\.a\(([^()]+\.o)\)', lmap.read_text(errors='replace')))
        files = dict(ddeps)
        for o in objs:
            if o.name in used:
                files.update(self.deps.get(str(o), {}))
        say(f'linked {exe.name}: {len(objs)} objects compiled or cached, {len(fails)} failed, {len(used)} linked')
        return files


def manifest_text(info, files, ver):
    head = [f'# offline-bench frozen sources: WebRTC {info["commit"]} + patch set {info["patch_set"]}',
            f'webrtc {info["commit"]}', f'third_party {info["third_party"]}']
    head += [f'patch {s} {n}' for n, s in sorted(info['patches'].items())]
    body = []
    for k in sorted(files):
        r, rel = k.split(':', 1)
        if r == 'G':
            continue  # generated here (the field trial list), not a source
        body.append(f'{files[k]}  {"webrtc" if r == "S" else "third_party"}/{rel}')
    return '\n'.join(head + body) + '\n'


def build_variant(args, name, spec, out, cache, driver_cc=HERE / 'bench.cc', freeze=False):
    src, tp, info = variant_tree(args, name, spec, out, cache)
    tdir = out / 'trees' / name
    bdir = tdir / 'build'
    bdir.mkdir(parents=True, exist_ok=True)
    b = Builder(src, tp, bdir, cache, args.jobs)
    exe = bdir / 'bench'
    files = b.build(source_list(src, tp), driver_cc, exe)
    # the driver itself is ours, not WebRTC's: not part of the frozen sources
    files = {k: v for k, v in files.items() if not k.endswith('/driver.cc')}
    text = manifest_text(info, files, b.ver)
    (tdir / 'manifest.txt').write_text(text)
    info['manifest_sha256'] = sha256(text.encode())
    info['files'] = len(files)
    frozen = HERE / 'manifests' / info['manifest_name']
    if freeze:
        frozen.parent.mkdir(exist_ok=True)
        frozen.write_text(text)
        say(f'frozen: {frozen}')
    elif frozen.exists() and driver_cc == HERE / 'bench.cc':  # the manifest depends on the driver
        if frozen.read_text() != text:
            a, bb = set(frozen.read_text().split('\n')), set(text.split('\n'))
            diff = sorted(x.split()[-1] for x in (a ^ bb) if x and not x.startswith('#'))
            # BENCH_FROZEN=warn (ci/sims, another compiler than the PC's): the differing files
            # are listed in <tree>/manifest-diff.txt and the build goes on, marked not frozen.
            if os.environ.get('BENCH_FROZEN') == 'warn':
                (tdir / 'manifest-diff.txt').write_text(''.join(
                    f'{"only frozen" if x in a else "only here"}  {x}\n' for x in sorted(a ^ bb) if x and not x.startswith('#')))
                say(f'{name}: {len(diff)} files differ from the frozen {frozen.name} (manifest-diff.txt)')
            else:
                die(f'{name}: the sources differ from the frozen {frozen.name}: ' + '; '.join(diff)[:800])
        else:
            info['frozen'] = frozen.name
    info['compiler'] = b.ver
    info['restart_api'] = b.restart_api
    (tdir / 'info.json').write_text(json.dumps(info, indent=1))
    return exe, info


def common_args(ap):
    ap.add_argument('--repo', default=str(HERE.parent.parent), help='a Fogata checkout (only read, with git)')
    ap.add_argument('--webrtc-git', default=os.environ.get('WEBRTC_GIT', DEFAULT_GIT))
    ap.add_argument('--out', default='~/fogata-agents/bench-out/run')
    ap.add_argument('--cache', default=os.environ.get('BENCH_CACHE', '~/fogata-agents/bench-out/cache'))
    ap.add_argument('--jobs', type=int, default=4)


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n\n')[0])
    common_args(ap)
    ap.add_argument('--variant', action='append', required=True,
                    help='NAME=REF[,EXTRA.patch...] | NAME=upstream[@REF] (no patches) | NAME=REF:N (its first N patches)')
    ap.add_argument('--freeze', action='store_true', help='write the manifest into manifests/')
    args = ap.parse_args()
    out = pathlib.Path(args.out).expanduser().resolve()
    cache = pathlib.Path(args.cache).expanduser().resolve()
    for v in args.variant:
        n, spec = v.split('=', 1)
        exe, info = build_variant(args, n, spec, out, cache, freeze=args.freeze)
        say(f'{n}: {exe} ({info["ref"]} {info["rev"][:8]}, manifest {info["manifest_name"]} '
            f'sha256 {info["manifest_sha256"][:16]}, {info["files"]} files)')


if __name__ == '__main__':
    main()
