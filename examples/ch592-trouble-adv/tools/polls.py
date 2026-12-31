"""Summarize empty LE 1M exchanges in a single nRF Sniffer capture.

Reports observations, never a disconnect diagnosis. Compare with controller
events and the parked counters. Use the unfiltered capture, one sniffer.
"""

import argparse
import subprocess
from collections import Counter, namedtuple
from itertools import groupby

FIELDS = {
    "frame": "frame.number",
    "time": "frame.time_epoch",
    "packet": "nordic_ble.packet_counter",
    "event": "nordic_ble.event_counter",
    "central": "nordic_ble.direction",
    "channel": "nordic_ble.channel",
    "crc": "nordic_ble.crcok",
    "gap": "nordic_ble.delta_time",
    "phy": "nordic_ble.phy",
    "advertiser": "btle.advertising_address",
    "kind": "btle.advertising_header.pdu_type",
    "assigned": "btle.link_layer_data.access_address",
    "interval": "btle.link_layer_data.interval",
    "timeout": "btle.link_layer_data.timeout",
    "aa": "btle.access_address",
    "control": "btle.control_opcode",
    "llid": "btle.data_header.llid",
    "length": "btle.length",
    "sn": "btle.data_header.sequence_number",
    "nesn": "btle.data_header.next_expected_sequence_number",
}
Frame = namedtuple("Frame", FIELDS)


def read(path):
    cmd = ["tshark", "-n", "-r", path, "-T", "fields"]
    for field in FIELDS.values():
        cmd.extend(["-e", field])
    for line in subprocess.check_output(cmd, text=True).splitlines():
        yield Frame(*line.split("\t"))


def links(rows, target):
    start, data = None, []
    for row in rows:
        addressed = row.advertiser.lower() == target.lower() and row.crc == "True"
        # A different advertiser can reuse the AA before we see the target
        # advertise again. Subsequent data no longer identifies this link.
        if (start and not addressed and row.crc == "True" and row.kind == "0x05"
                and row.assigned == start.assigned):
            yield start, data, row
            start, data = None, []
            continue
        if addressed and row.kind in ("0x00", "0x05"):
            if start:
                yield start, data, row
                start = None
            if (row.kind == "0x05" and row.assigned and row.interval and row.timeout
                    and int(row.interval) > 0 and int(row.timeout) > 0):
                start, data = row, []
        elif start and row.aa == start.assigned:
            data.append(row)
    if start:
        yield start, data, None


def adjacent(a, b):
    return (int(b.frame) == int(a.frame) + 1
            and (int(b.packet) - int(a.packet)) % 65536 == 1)


def empty(row, direction):
    return (row.central == direction and row.crc == "True" and row.phy == "0"
            and row.packet.isdecimal() and row.event.isdecimal()
            and row.channel.isdecimal() and int(row.channel) <= 36
            and row.llid == "0x01" and row.length == "0"
            and row.sn in ("0", "1") and row.nesn in ("0", "1"))


def exchange(rows):
    """One empty poll, with an optional immediately adjacent empty response."""
    poll = rows[0]
    if not empty(poll, "True"):
        return None
    if len(rows) == 1:
        return poll, None
    reply = rows[1]
    if (len(rows) == 2 and empty(reply, "False") and reply.gap.isdecimal()
            and adjacent(poll, reply)
            and reply.channel == poll.channel and reply.sn == poll.nesn
            and reply.nesn != poll.sn):
        return poll, reply
    return None


def consecutive(first, second, interval_us):
    if not first or not second:
        return False
    a, b = first[0], second[0]
    elapsed = (float(b.time) - float(a.time)) * 1e6
    return (adjacent(first[1] or a, b)
            and (int(b.event) - int(a.event)) % 65536 == 1
            and abs(elapsed - interval_us) < 100)


def summarize(data, interval_us, timeout_us):
    # Limit the model to the observed fixed-parameter, unencrypted fixture.
    if any(r.control in ("0x00", "0x03", "0x18") for r in data):
        return Counter(), []
    events = [exchange(list(group)) for _, group in groupby(data, lambda r: r.event)]
    counts = Counter()
    for prev, curr in zip(events, events[1:]):
        if consecutive(prev, curr, interval_us) and prev[1]:
            counts[int(prev[0].channel), prev[1].sn == curr[0].nesn] += 1

    # Demand a preceding observed ACK transition and an entire terminal run
    # of identical SN/NESN polls. No ACK can be inferred for the final reply.
    n = (timeout_us - 1) // interval_us
    if n < 2 or len(events) <= n or any(r.control == "0x02" for r in data):
        return counts, []
    before, *tail = events[-(n + 1):]
    if (not all(consecutive(a, b, interval_us) for a, b in zip([before] + tail, tail))
            or not before[1] or tail[0][0].nesn == before[1].sn
            or tail[0][0].sn != before[1].nesn
            or len({(poll.sn, poll.nesn) for poll, _ in tail}) != 1):
        return counts, []
    return counts, tail


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("capture")
    parser.add_argument("--address", required=True)
    args = parser.parse_args()
    if not args.address:
        parser.error("missing target address")
    total = Counter()
    for start, data, end in links(read(args.capture), args.address):
        interval, timeout = int(start.interval) * 1250, int(start.timeout) * 10000
        counts, tail = summarize(data, interval, timeout)
        total.update(counts)
        print(f"CONNECT_IND frame {start.frame}, {interval} us / {timeout} us,"
              f" eligible {counts.total()}")
        if tail:
            print("  frozen polls", tail[0][0].event, "through", tail[-1][0].event,
                  "channels", [int(p.channel) for p, _ in tail])
            print("  reply gaps (us)", [int(r.gap) if r else None for _, r in tail])
            if end and end.kind == "0x00":
                print("  next ADV_IND after last observed packet (ms)",
                      round(1000 * (float(end.time) - float(data[-1].time)), 1))
    if not total:
        print("No eligible exchanges in the target capture")
        return
    unchanged = sum(n for (_, same), n in total.items() if same)
    print(f"unchanged NESN / eligible: {unchanged}/{total.total()}")
    print("by response channel")
    for ch in sorted({key[0] for key in total}):
        print(f"{ch}: {total[ch, True]}/{total[ch, True] + total[ch, False]}")


if __name__ == "__main__":
    main()
