"""Exercise the CH573 P5 GATT service across connections in one boot."""

import argparse
import asyncio
import math
import time
from functools import partial

from bleak import BleakClient, BleakScanner
from bleak.uuids import normalize_uuid_16

SERVICE = normalize_uuid_16(0xFFF0)
VALUE = normalize_uuid_16(0xFFF1)


def signal_disconnect(event, _client):
    event.set()


def on_notify(queue, _characteristic, data):
    queue.put_nowait(bytes(data))


async def hold_link(client, char, value, disconnected, seconds, interval):
    # Set absolute checkpoints so ATT latency does not accumulate over a long run.
    start = time.monotonic()
    step = interval or seconds
    target = min(step, seconds)
    while True:
        delay = max(0, start + target - time.monotonic())
        if not disconnected.is_set():
            try:
                await asyncio.wait_for(disconnected.wait(), timeout=delay)
            except asyncio.TimeoutError:
                pass
        if disconnected.is_set() or not client.is_connected:
            raise RuntimeError(f"link lost after {time.monotonic() - start:.2f}s of hold")
        if await client.read_gatt_char(char) != value:
            raise RuntimeError(f"read-back mismatch at {target:g}s of hold")
        elapsed = time.monotonic() - start
        print(f"hold: read-back passed at {elapsed:.2f}s", flush=True)
        if target == seconds:
            return
        target = min(seconds, target + step)


async def find_private(previous=None):
    # Requires a single test peripheral with this name in range. Check the
    # prand tag and a change of address without printing either address.
    return await BleakScanner.find_device_by_filter(
        lambda dev, adv: adv.local_name == "ch573-p5"
        and dev.address != previous
        and int(dev.address[:2], 16) >> 6 == 1,
        timeout=16,
    )


async def exercise(args):
    previous = bytes(117 if args.dle else 4)
    for cycle in range(1, args.cycles + 1):
        if args.privacy:
            device = await find_private()
            if device is not None and cycle == 1:
                device = await find_private(previous=device.address)
                if device is None:
                    raise RuntimeError("no RPA rotation")
                print("observed RPA rotation", flush=True)
        else:
            device = await BleakScanner.find_device_by_filter(
                lambda dev, adv: adv.local_name == "ch573-p5"
                and dev.address.upper() == args.address.upper(),
                timeout=10,
            )
        if device is None:
            raise RuntimeError(f"cycle {cycle}: no matching advertisement")
        disconnected = asyncio.Event()
        notifications = asyncio.Queue()
        start = time.monotonic()
        print(f"cycle {cycle}: advertising", flush=True)
        async with BleakClient(
            device, disconnected_callback=partial(signal_disconnect, disconnected), timeout=25
        ) as client:
            service = client.services.get_service(SERVICE)
            if service is None or (char := service.get_characteristic(VALUE)) is None:
                raise RuntimeError("P5 service or characteristic missing")
            initial = await client.read_gatt_char(char)
            if initial != previous:
                raise RuntimeError(f"expected {previous.hex()}, read {initial.hex()}")
            await client.start_notify(char, partial(on_notify, notifications))
            value = (
                bytes((cycle + i) & 0xff for i in range(117))
                if args.dle else cycle.to_bytes(4, "little")
            )
            await client.write_gatt_char(char, value, response=True)
            received = await asyncio.wait_for(notifications.get(), timeout=3)
            if received != value or await client.read_gatt_char(char) != value:
                raise RuntimeError("notification or read-back mismatch")
            previous = value
            print(f"cycle {cycle}: GATT passed at {time.monotonic() - start:.2f}s", flush=True)
            if args.wait_close:
                # Only a snapshot or HCI trace identifies the reason.
                await asyncio.wait_for(disconnected.wait(), timeout=args.wait_close)
            elif args.hold:
                await hold_link(client, char, value, disconnected, args.hold, args.check_every)
            if not args.wait_close and not client.is_connected:
                raise RuntimeError("link lost before local disconnect")
        await asyncio.wait_for(disconnected.wait(), timeout=3)
        print(f"cycle {cycle}: disconnected at {time.monotonic() - start:.2f}s", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--address", default="C2:FF:EE:00:00:75")
    parser.add_argument("--cycles", type=int, default=3)
    image = parser.add_mutually_exclusive_group()
    image.add_argument("--dle", action="store_true", help="verify the 117-byte DLE build")
    image.add_argument("--privacy", action="store_true", help="scan by name for changing RPAs")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--hold", type=float, default=0, help="idle seconds before one more read")
    mode.add_argument("--wait-close", type=int, help="seconds to wait for remote disconnect")
    parser.add_argument(
        "--check-every", type=int, metavar="SECONDS", help="also read periodically during --hold"
    )
    args = parser.parse_args()
    if args.check_every is not None and (args.check_every <= 0 or not args.hold):
        parser.error("--check-every requires a positive interval and --hold")
    if not 1 <= args.cycles <= 0xFFFFFFFF or not math.isfinite(args.hold) or args.hold < 0:
        parser.error("use a positive cycle count and a nonnegative hold time")
    if args.wait_close is not None and args.wait_close <= 0:
        parser.error("--wait-close must be positive")
    asyncio.run(exercise(args))
