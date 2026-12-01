"""Watches what every process records from the sound server and appends "<time> <pid>:<source>
..." (as recording.py prints it) to the file given whenever that changes. The time is that of
the sound server's event (pactl subscribe: a source-output made, changed or removed), taken as
the event line arrives, not after the question that follows it; with no event for 1 s it asks
anyway. A burst of events counts from its first. Ends on SIGTERM, with its pactl.
Usage: recorder.py <recordings.log>"""
import os, select, signal, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
out = sys.argv[1]
sub = subprocess.Popen(["pactl", "subscribe"], stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, bufsize=0)
fd = sub.stdout.fileno()


def stop(*_):
    sub.terminate()
    sys.exit(0)


signal.signal(signal.SIGTERM, stop)
signal.signal(signal.SIGINT, stop)


def snapshot():
    return subprocess.run([sys.executable, "-I", os.path.join(HERE, "recording.py")],
                          capture_output=True, text=True, check=False).stdout.strip()


last = None


def record(t):
    global last
    now = snapshot()
    if now != last:
        with open(out, "a") as f:
            f.write(f"{t:.3f} {now}\n")
        last = now


record(time.time())
pending = b""
while True:
    ready, _, _ = select.select([fd], [], [], 1.0)
    if not ready:
        if sub.poll() is not None:  # pactl gone (the sound server ended): ask on a timer
            time.sleep(1.0)
        record(time.time())
        continue
    t = time.time()
    chunk = os.read(fd, 65536)
    if not chunk:  # pactl ended: ask on a timer from now on
        time.sleep(1.0)
        record(time.time())
        continue
    # The rest of a burst, already waiting: one question for all of it, at its first moment.
    while select.select([fd], [], [], 0)[0]:
        more = os.read(fd, 65536)
        if not more:
            break
        chunk += more
    pending += chunk
    lines = pending.split(b"\n")
    pending = lines[-1]
    if any(b"source-output" in l for l in lines[:-1]):
        record(t)
