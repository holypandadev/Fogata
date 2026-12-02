#!/usr/bin/env python3
"""Names a candidate's mechanism for the coverage gate: the log lines its WebRTC patches add
to the audio processing, which the bench's driver logs (INFO and up).

    markers.py <repo> <main commit> <candidate commit>

Prints a JSON list of markers: the first string literal (at least 8 characters) of every
RTC_LOG statement with LS_INFO, LS_WARNING or LS_ERROR that a patch of the candidate's
tools/webrtc/patches/webrtc adds under modules/audio_processing/ or api/audio/, and that no
patch of main already has. An empty list means the mechanism has no log line of its own:
the run's verdict is then NOT MEASURED until one is named (the workflow's input markers).
"""
import json, re, subprocess, sys

PATCHES = 'tools/webrtc/patches/webrtc'
AREAS = ('modules/audio_processing/', 'api/audio/')
LIT = re.compile(r'"((?:[^"\\]|\\.)*)"')


def git(repo, *a):
    return subprocess.run(['git', '-C', repo, *a], capture_output=True, text=True, check=True).stdout


def patch_texts(repo, commit):
    names = [l for l in git(repo, 'ls-tree', '--name-only', f'{commit}:{PATCHES}').split('\n') if l.endswith('.patch')]
    return {n: git(repo, 'show', f'{commit}:{PATCHES}/{n}') for n in names}


def logged(text):
    """(file, level, first literal) of each RTC_LOG statement a patch adds."""
    out, path, stmt = [], None, None
    for line in text.split('\n'):
        if line.startswith('diff --git '):
            path = line.split(' b/', 1)[-1]
            stmt = None
            continue
        if not line.startswith('+') or line.startswith('+++'):
            stmt = None
            continue
        code = line[1:]
        if 'RTC_LOG' in code:
            stmt = code
        elif stmt is not None:
            stmt += ' ' + code.strip()
        if stmt is not None and ';' in code:
            m = re.search(r'RTC_LOG(?:_F)?\s*\(\s*(LS_\w+)', stmt)
            lits = [l.replace('\\"', '"').strip(' :') for l in LIT.findall(stmt)]
            lits = [l for l in lits if len(l) >= 8]
            if m and lits:
                out.append((path or '?', m.group(1), lits[0]))
            stmt = None
    return out


def main():
    repo, main_c, cand_c = sys.argv[1:4]
    mains, cands = patch_texts(repo, main_c), patch_texts(repo, cand_c)
    main_all = '\n'.join(mains.values())
    markers = []
    for name, text in sorted(cands.items()):
        if mains.get(name) == text:
            continue
        for path, level, lit in logged(text):
            if not path.startswith(AREAS) or level not in ('LS_INFO', 'LS_WARNING', 'LS_ERROR'):
                continue
            if lit in main_all or lit in markers:
                continue
            markers.append(lit)
    print(json.dumps(markers))


if __name__ == '__main__':
    main()
