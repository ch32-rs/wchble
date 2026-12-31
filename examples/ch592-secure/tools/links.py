"""Summarize Linux Central HCI events for the static CH592 test identity.

Start before reset with a single controller. Never save raw HCI traffic here.
Confirm pairing versus reconnect separately with the board and air traces.
"""

import argparse
import subprocess
from collections import namedtuple

FIELDS = """code le_meta_subevent connection_handle status le_con_interval
le_supv_timeout reason le_con_latency max_tx_octets max_tx_time max_rx_octets
max_rx_time le_tx_phy le_rx_phy encryption_enable bd_addr""".split()
Event = namedtuple("Event", FIELDS)
FILTER = (
    "bthci_evt.code in {0x05,0x08,0x59} || "
    "(bthci_evt.code == 0x3e && bthci_evt.le_meta_subevent in {0x01,0x03,0x07,0x0a,0x0c,0x29})"
)


def capture(seconds):
    cmd = ["tshark", "-n", "-i", "bluetooth-monitor", "-a", f"duration:{seconds}",
           "-Y", FILTER, "-T", "fields"]
    for field in FIELDS:
        cmd.extend(["-e", "bthci_evt." + field])
    return [Event(*line.split("\t"))
            for line in subprocess.check_output(cmd, text=True).splitlines()]


def parameters(event):
    return (f"{int(event.le_con_interval) * 1.25:g} ms, latency {int(event.le_con_latency)}, "
            f"timeout {int(event.le_supv_timeout) * 10} ms")


def report(events, address, expected=1, require_update=False):
    """Follow successful connections by handle, including reuse after disconnect."""
    handle = None
    count = 0
    for e in events:
        le = e.le_meta_subevent if e.code == "0x3e" else ""
        if le in ("0x01", "0x0a", "0x29"):
            if e.bd_addr.lower() != address.lower():
                if handle is not None and e.status == "0x00" and e.connection_handle == handle:
                    raise ValueError("handle reused without a disconnect")
                continue
            if handle is not None or e.status != "0x00" or not e.connection_handle:
                raise ValueError("failed or overlapping target connection")
            handle = e.connection_handle
            encrypted = lengths = updated = False
            count += 1
            print(f"Link {count} opened at {parameters(e)}")
            continue
        if handle is None or e.connection_handle != handle:
            continue
        if le == "0x07":
            lengths = True
            # The observer is the Central. Reverse the directions for the board.
            print(f"  Peripheral TX {int(e.max_rx_octets)} B / {int(e.max_rx_time)} us,"
                  f" RX {int(e.max_tx_octets)} B / {int(e.max_tx_time)} us")
        elif e.status != "0x00":
            raise ValueError("failed target HCI event")
        elif le == "0x03":
            updated = True
            print(f"  Updated to {parameters(e)}")
        elif le == "0x0c":
            print(f"  Peripheral PHY codes TX {e.le_rx_phy}, RX {e.le_tx_phy}")
        elif e.code in ("0x08", "0x59"):
            if e.encryption_enable != "0x01":
                raise ValueError("expected LE encryption enabled")
            if require_update and not updated:
                raise ValueError("missing parameter update before encryption")
            encrypted = True
            print("  Encryption enabled")
        elif e.code == "0x05":
            print(f"  Central disconnect reason {e.reason}")
            if not encrypted or not lengths or e.reason != "0x16":
                raise ValueError("expected encryption, length change and local Central close")
            handle = None
    if handle is not None or count != expected:
        raise ValueError("unexpected target count or incomplete connection")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--address", required=True, help="static random address in BlueZ order")
    parser.add_argument("--seconds", type=int, default=45)
    parser.add_argument("--count", type=int, default=1)
    parser.add_argument("--require-update", action="store_true",
                        help="require a connection parameter update before encryption on each link")
    args = parser.parse_args()
    if not args.address or args.seconds <= 0 or args.count <= 0:
        parser.error("supply the target address and positive duration and count")
    report(capture(args.seconds), args.address, args.count, args.require_update)
