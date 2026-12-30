"""Exercise the CH573 P5 GATT service across connections in one boot."""

import argparse
import asyncio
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


async def exercise(args):
    previous = bytes(4)
    for cycle in range(1, args.cycles + 1):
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
            value = cycle.to_bytes(4, "little")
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
                await asyncio.sleep(args.hold)
                if await client.read_gatt_char(char) != value:
                    raise RuntimeError("read after idle failed")
            if not args.wait_close and not client.is_connected:
                raise RuntimeError("link lost before local disconnect")
        await asyncio.wait_for(disconnected.wait(), timeout=3)
        print(f"cycle {cycle}: disconnected at {time.monotonic() - start:.2f}s", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--address", default="C2:FF:EE:00:00:75")
    parser.add_argument("--cycles", type=int, default=3)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--hold", type=float, default=0, help="idle seconds before one more read")
    mode.add_argument("--wait-close", type=int, help="seconds to wait for remote disconnect")
    args = parser.parse_args()
    if not 1 <= args.cycles <= 0xFFFFFFFF or args.hold < 0:
        parser.error("use a positive cycle count and a nonnegative hold time")
    if args.wait_close is not None and args.wait_close <= 0:
        parser.error("--wait-close must be positive")
    asyncio.run(exercise(args))
