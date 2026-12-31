"""Exercise full-size GATT responses on a finite CH592 DLE run."""

import argparse
import asyncio
import time


def pattern(n):
    if n == 0:
        return bytes(244)
    return n.to_bytes(4, "little") + bytes((n + i) & 255 for i in range(240))


async def run(address, seconds, previous):
    from reconnect import BleakClient, BleakScanner, SERVICE, VALUE

    device = await BleakScanner.find_device_by_filter(
        lambda dev, adv: dev.address.upper() == address.upper()
        and adv.local_name == "ch592-host" and SERVICE in adv.service_uuids,
        timeout=15,
    )
    if device is None:
        raise RuntimeError("missing active scan result")
    closed = asyncio.Event()
    queue = asyncio.Queue()
    async with BleakClient(device, disconnected_callback=lambda _: closed.set()) as client:
        await asyncio.sleep(0.65)
        if await client.read_gatt_char(VALUE) != pattern(previous):
            raise RuntimeError("unexpected initial value or failed retention")
        await client.start_notify(
            VALUE, lambda _, data: queue.put_nowait(bytes(data)),
            bluez={"use_start_notify": False},
        )
        start = time.monotonic()
        n = previous
        while time.monotonic() - start < seconds:
            if closed.is_set():
                raise RuntimeError(f"lost connection after write {n}")
            n += 1
            value = pattern(n)
            await client.write_gatt_char(VALUE, value, response=True)
            if await asyncio.wait_for(queue.get(), 3) != value:
                raise RuntimeError(f"notification mismatch at write {n}")
            if await client.read_gatt_char(VALUE) != value:
                raise RuntimeError(f"read-back mismatch at write {n}")
            if n % 50 == 0:
                print(f"verified through write {n}", flush=True)
        if closed.is_set() or n == previous:
            raise RuntimeError("load ended without a live connection")
        print(f"total {n - previous} exchanges passed", flush=True)
        # A short load may leave most of the 120 s budget for idle polls.
        await asyncio.wait_for(closed.wait(), 130)
        if not queue.empty():
            raise RuntimeError("extra notification")
        print("disconnected, verify counters and capture")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("address", help="example random-static address")
    parser.add_argument("--seconds", type=int, default=90)
    parser.add_argument("--previous", type=int, default=0,
                        help="last retained write number, zero on a fresh boot")
    args = parser.parse_args()
    if args.seconds < 1:
        parser.error("duration must be positive")
    if not 0 <= args.previous < 0xFFFFFFFF:
        parser.error("invalid retained write number")
    asyncio.run(run(args.address, args.seconds, args.previous))
