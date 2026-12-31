"""Linux fixed-CID ATT check for the four-byte CH592 Trouble example."""

import argparse
import socket
import struct
import time
import uuid

SERVICE = uuid.UUID("00001000-b0cd-11ec-871f-d45ddf138840").bytes[::-1]
VALUE = uuid.UUID("00001001-b0cd-11ec-871f-d45ddf138840").bytes[::-1]


def request(link, data, opcode):
    link.sendall(data)
    reply = link.recv(512)
    if reply[:1] != bytes([opcode]):
        raise RuntimeError(f"unexpected reply to {data.hex()}: {reply.hex()}")
    return reply[1:]


def discover(link):
    # Find By Type Value, Read By Type, then Find Information. The example
    # has exactly one vendor service, one characteristic in it and one CCCD.
    group = request(link, struct.pack("<BHHH", 6, 1, 65535, 0x2800) + SERVICE, 7)
    start, end = struct.unpack("<HH", group)
    char = request(link, struct.pack("<BHHH", 8, start, end, 0x2803), 9)
    size, decl, props, value, kind = struct.unpack("<BHBH16s", char)
    if size != 21 or kind != VALUE or props & 0x1A != 0x1A or not 0 < start < decl < value < end:
        raise RuntimeError("unexpected vendor characteristic")
    info = request(link, struct.pack("<BHH", 4, value + 1, end), 5)
    fmt, cccd, kind = struct.unpack("<BHH", info)
    if fmt != 1 or kind != 0x2902 or not value < cccd <= end:
        raise RuntimeError("unexpected descriptor")
    return value, cccd


def cycle(link, previous, new):
    value, cccd = discover(link)
    read = struct.pack("<BH", 0x0A, value)
    if request(link, read, 0x0B) != previous:
        raise RuntimeError("initial or retained value mismatch")
    if request(link, struct.pack("<BHH", 0x12, cccd, 1), 0x13):
        raise RuntimeError("invalid CCCD write response")
    link.sendall(struct.pack("<BH", 0x12, value) + new)
    # Notifications can arrive before the Write Response.
    replies = [link.recv(512), link.recv(512)]
    if sorted(replies) != [b"\x13", struct.pack("<BH", 0x1B, value) + new]:
        raise RuntimeError("write response or notification mismatch")
    if request(link, read, 0x0B) != new:
        raise RuntimeError("read-back mismatch")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("address", help="random-static address in BlueZ byte order")
    parser.add_argument("--cycles", type=int, default=3)
    parser.add_argument("--wait-close", type=int, default=135, metavar="SECONDS")
    parser.add_argument("--previous", type=int, default=42,
                        help="expected first read, e.g. 1 after an interrupted Bleak hold")
    args = parser.parse_args()
    if not 1 <= args.cycles <= 0xFFFFFFFF or args.wait_close < 1:
        parser.error("expected positive cycles and timeout")
    if not 0 <= args.previous <= 0xFFFFFFFF:
        parser.error("expected an unsigned 32-bit starting value")
    previous = struct.pack("<I", args.previous)
    next_value = 2 if args.previous == 1 else 1
    for n in range(1, args.cycles + 1):
        with socket.socket(socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, socket.BTPROTO_L2CAP) as link:
            link.bind((bytes(6).hex(":"), 0, 4, 1))
            link.settimeout(10)
            link.connect((args.address, 0, 4, 2))
            new = struct.pack("<I", next_value)
            next_value = (next_value + 1) & 0xFFFFFFFF
            cycle(link, previous, new)
            previous = new
            print(f"cycle {n} discovery/read/write/notify/read-back passed", flush=True)
            if n == args.cycles:
                link.settimeout(args.wait_close)
                try:
                    if link.recv(512):
                        raise RuntimeError("unexpected data while waiting for close")
                except ConnectionResetError:
                    pass
                print("disconnected, verify reason and ACK on the board")
                return
        # Linux can retain the ACL after the last socket closes. Allow
        # idle teardown, then check distinct links in the parked counters.
        time.sleep(8)


if __name__ == "__main__":
    main()
