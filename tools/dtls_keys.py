#!/usr/bin/env python3
"""The key exchange of the DTLS handshakes in a packet capture of the loopback interface, where
each copy's WebRTC engine talks TURN to its own media bridge (crates/fogata-media/src/bridge.rs):
every DTLS datagram the engine sends or gets is the payload of a TURN ChannelData message or
of a Send or Data indication there. DTLS 1.3 sends the ServerHello in the clear; the group of
its key share is what the two ends agreed on.

    python3 -I tools/dtls_keys.py <capture.pcap>
    python3 -I tools/dtls_keys.py --test

Prints one line per ServerHello seen (each crosses the loopback twice, as the engine of one
copy hands it to its bridge and the bridge of the other hands it to its engine), then
`groups: <group>=<count> ...` (the numbers in decimal: 4588 is X25519MLKEM768, 29 X25519),
nothing after `groups:` when it saw none. Exits 0, or 2 when the capture cannot be read.
Reads pcap files of Ethernet (tcpdump -i lo on Linux), Linux cooked (-i any) or raw IP.
"""

import struct
import sys

SERVER_HELLO = 2
HANDSHAKE = 22
RETRY_RANDOM = bytes.fromhex("cf21ad74e59a6111be1d8c021e65b891c2a211167abb8c5e079e09e2c8a8339c")
MAGIC_COOKIE = 0x2112A442
NAMES = {0x11EC: "X25519MLKEM768", 0x001D: "X25519", 0x0017: "P-256", 0x0018: "P-384"}


def u16(b, i):
    return int.from_bytes(b[i:i + 2], "big")


def server_hello_group(datagram):
    """The group of the key share of a ServerHello starting in a record in the clear of
    `datagram`, "dtls1.2" for a DTLS 1.2 one, or None."""
    i = 0
    while i + 13 <= len(datagram):
        ctype = datagram[i]
        if not 20 <= ctype <= 25 or datagram[i + 1] != 0xFE:
            return None
        length = u16(datagram, i + 11)
        frag = datagram[i + 13:i + 13 + length]
        i += 13 + length
        if ctype != HANDSHAKE or len(frag) < 12 or frag[0] != SERVER_HELLO:
            continue
        if int.from_bytes(frag[6:9], "big") != 0:
            continue
        body = frag[12:12 + int.from_bytes(frag[9:12], "big")]
        if len(body) < 35 or body[2:34] == RETRY_RANDOM:
            continue
        j = 35 + body[34] + 3
        if j + 2 > len(body):
            return "dtls1.2" if j == len(body) else None
        end = min(len(body), j + 2 + u16(body, j))
        j += 2
        group, dtls13 = None, False
        while j + 4 <= end:
            kind, n = u16(body, j), u16(body, j + 2)
            data = body[j + 4:j + 4 + n]
            if kind == 0x0033 and len(data) >= 2:
                group = u16(data, 0)
            elif kind == 0x002B and data == b"\xfe\xfc":
                dtls13 = True
            j += 4 + n
        if group is not None:
            return group
        return "dtls1.2" if not dtls13 else None
    return None


def turn_payload(udp):
    """The data a TURN message on the loopback carries: ChannelData, or the DATA attribute of
    a Send (0x0016) or Data (0x0017) indication."""
    if len(udp) >= 4 and 0x40 <= udp[0] <= 0x7F:
        n = u16(udp, 2)
        if 4 + n <= len(udp) <= 4 + n + 3:
            return udp[4:4 + n]
        return None
    if len(udp) >= 20 and struct.unpack(">I", udp[4:8])[0] == MAGIC_COOKIE and \
            u16(udp, 0) in (0x0016, 0x0017):
        i, end = 20, min(len(udp), 20 + u16(udp, 2))
        while i + 4 <= end:
            kind, n = u16(udp, i), u16(udp, i + 2)
            if kind == 0x0013:
                return udp[i + 4:i + 4 + n]
            i += 4 + n + (-n % 4)
    return None


def udp_payloads(path):
    with open(path, "rb") as f:
        data = f.read()
    if len(data) < 24:
        raise ValueError("too short for a pcap file")
    magic = data[:4]
    if magic in (b"\xd4\xc3\xb2\xa1", b"\x4d\x3c\xb2\xa1"):
        end = "<"
    elif magic in (b"\xa1\xb2\xc3\xd4", b"\xa1\xb2\x3c\x4d"):
        end = ">"
    else:
        raise ValueError("not a pcap file (pcapng is not read)")
    link = struct.unpack(end + "I", data[20:24])[0]
    offset = {1: 14, 113: 16, 101: 0, 228: 0, 0: 4}.get(link)
    if offset is None:
        raise ValueError(f"link type {link} is not read")
    i = 24
    while i + 16 <= len(data):
        incl = struct.unpack(end + "I", data[i + 8:i + 12])[0]
        frame = data[i + 16:i + 16 + incl]
        i += 16 + incl
        ip = frame[offset:]
        if link == 1 and frame[12:14] == b"\x81\x00":
            ip = frame[18:]
        if len(ip) < 20 or ip[0] >> 4 != 4 or ip[9] != 17:
            if len(ip) >= 40 and ip[0] >> 4 == 6 and ip[6] == 17:
                yield ip[48:]
            continue
        yield ip[(ip[0] & 15) * 4 + 8:]


def groups_in(path):
    found = []
    for udp in udp_payloads(path):
        payload = turn_payload(udp)
        if payload and payload[0] == HANDSHAKE:
            group = server_hello_group(payload)
            if group is not None:
                found.append(group)
    return found


def describe(group):
    return group if isinstance(group, str) else f"{group} ({NAMES.get(group, hex(group))})"


def test():
    import pathlib
    import tempfile
    root = pathlib.Path(__file__).resolve().parent.parent
    lines = [l for l in (root / "crates/fogata-media/src/dtls_captured.txt").read_text().splitlines()
             if not l.startswith("#")]
    pq, classical, client = (bytes.fromhex(l) for l in lines)
    assert server_hello_group(pq) == 0x11EC
    assert server_hello_group(classical) == 0x001D
    assert server_hello_group(client) is None

    def channel_data(payload):
        return struct.pack(">HH", 0x4001, len(payload)) + payload + b"\0" * (-len(payload) % 4)

    def data_indication(payload):
        attr = struct.pack(">HH", 0x0013, len(payload)) + payload + b"\0" * (-len(payload) % 4)
        peer = struct.pack(">HHHH", 0x0012, 8, 0x0001, 0x1234) + b"\x0a\0\0\x01"
        body = peer + attr
        return struct.pack(">HHI", 0x0017, len(body), MAGIC_COOKIE) + b"t" * 12 + body

    def frame(udp):
        ip = struct.pack(">BBHHHBBH4s4s", 0x45, 0, 20 + 8 + len(udp), 0, 0, 64, 17, 0,
                         b"\x7f\0\0\x01", b"\x7f\0\0\x01")
        return b"\0" * 12 + b"\x08\x00" + ip + struct.pack(">HHHH", 5000, 40000, 8 + len(udp), 0) + udp

    packets = [channel_data(pq), data_indication(pq), channel_data(client),
               channel_data(classical), b"\x41" + b"\x99" * 60, data_indication(b"\x80" * 50)]
    out = struct.pack("<IHHiIII", 0xA1B2C3D4, 2, 4, 0, 0, 65535, 1)
    for p in packets:
        f = frame(p)
        out += struct.pack("<IIII", 0, 0, len(f), len(f)) + f
    with tempfile.NamedTemporaryFile(suffix=".pcap") as tmp:
        tmp.write(out)
        tmp.flush()
        assert groups_in(tmp.name) == [0x11EC, 0x11EC, 0x001D], groups_in(tmp.name)
    print("dtls_keys: tests passed")


def main(argv):
    if argv[1:] == ["--test"]:
        test()
        return 0
    if len(argv) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    try:
        found = groups_in(argv[1])
    except (OSError, ValueError) as e:
        print(f"dtls_keys: cannot read {argv[1]}: {e}", file=sys.stderr)
        return 2
    counts = {}
    for group in found:
        print(f"ServerHello group={describe(group)}")
        counts[group] = counts.get(group, 0) + 1
    print("groups:" + "".join(f" {g}={n}" for g, n in counts.items()))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
