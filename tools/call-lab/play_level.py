"""Writes how loud a sound is, as parec gives it on standard input (16-bit mono, at the
rate named), every 100 ms: one line "<ms since the epoch> <dBFS RMS>", the moment being
when that tenth of a second was read (parec's latency later than it played). mic.sh rejoin
runs it on each copy's output (lab.sh, lab_play_levels), for mic_check.py to tell what the
copy played after each rejoin.

Usage: parec ... | play_level.py <rate> <out file>
"""

import math
import struct
import sys
import time

rate = int(sys.argv[1])
block = rate // 10
with open(sys.argv[2], "a", buffering=1) as out:
    while True:
        data = sys.stdin.buffer.read(block * 2)
        if len(data) < block * 2:
            break
        samples = struct.unpack(f"<{block}h", data)
        power = sum(s * s for s in samples) / block / (32768.0 * 32768.0)
        db = 10 * math.log10(power) if power > 0 else -120.0
        out.write(f"{int(time.time() * 1000)} {db:.1f}\n")
