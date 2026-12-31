"""Exercise the connect-only image on Linux. Verify the close reason on the board."""

import argparse
import socket
import time


def exchange(link, request, expected):
    link.sendall(request)
    reply = link.recv(512)
    if reply != expected:
        raise RuntimeError(f"unexpected ATT reply to {request.hex()}: {reply.hex()}")


def exercise(link, minimum, timeout):
    start = time.monotonic()
    link.settimeout(5)
    # Exchange MTU, then read an unsupported handle. There is no GATT server.
    exchange(link, bytes.fromhex("02 f7 00"), bytes.fromhex("03 17 00"))
    print("MTU 23", flush=True)
    reads = 0
    while True:
        exchange(link, bytes.fromhex("0a 01 00"), bytes.fromhex("01 0a 01 00 06"))
        reads += 1
        elapsed = time.monotonic() - start
        print(f"{elapsed:.2f}s  rejected reads {reads}", flush=True)
        left = timeout - elapsed
        if left <= 0:
            raise TimeoutError("no disconnect within timeout")
        link.settimeout(min(15, left))
        try:
            data = link.recv(512)
        except TimeoutError:
            if time.monotonic() - start >= timeout:
                raise TimeoutError("no disconnect within timeout") from None
            link.settimeout(5)
            continue
        except ConnectionResetError:
            data = b""
        if data:
            raise RuntimeError(f"unsolicited ATT data: {data.hex()}")
        elapsed = time.monotonic() - start
        print(f"disconnected after {elapsed:.2f}s, check board counters")
        if elapsed < minimum:
            raise RuntimeError("early disconnect")
        return


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("address", help="random-static address in BlueZ byte order")
    parser.add_argument("--long-run", action="store_true", help="360 s image")
    args = parser.parse_args()
    budget = 360 if args.long_run else 60
    # LE public local address, LE random peer, fixed ATT CID.
    with socket.socket(socket.AF_BLUETOOTH, socket.SOCK_SEQPACKET, socket.BTPROTO_L2CAP) as link:
        link.bind((bytes(6).hex(":"), 0, 4, 1))
        link.settimeout(10)
        link.connect((args.address, 0, 4, 2))
        exercise(link, budget - 20, budget + 10)


if __name__ == "__main__":
    main()
