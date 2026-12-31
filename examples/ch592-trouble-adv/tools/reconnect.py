"""Check CH592 GATT retention, notifications and sustained connections on BlueZ."""

import argparse
import asyncio
import time

from bleak import BleakClient, BleakScanner

VALUE = "00001001-b0cd-11ec-871f-d45ddf138840"


async def exercise(args):
    # Start from a fresh firmware boot. The characteristic persists across links.
    previous = bytes(244) if args.dle else (42).to_bytes(4, "little")
    for cycle in range(1, args.cycles + 1):
        device = await BleakScanner.find_device_by_filter(
            lambda dev, adv: adv.local_name == "ch592-host"
            and dev.address.upper() == args.address.upper(),
            timeout=10,
        )
        if device is None:
            raise RuntimeError(f"cycle {cycle} did not find the peripheral")
        notifications = asyncio.Queue()
        closed = asyncio.Event()
        async with BleakClient(
            device, disconnected_callback=lambda _: closed.set(), timeout=15
        ) as client:
            # Let the PHY update instant pass on cached-service reconnects.
            await asyncio.sleep(0.65)
            if await client.read_gatt_char(VALUE) != previous:
                raise RuntimeError(f"cycle {cycle} initial value mismatch")
            await client.start_notify(
                VALUE, lambda _, data: notifications.put_nowait(bytes(data))
            )
            value = (
                bytes((cycle + i) & 255 for i in range(244))
                if args.dle
                else cycle.to_bytes(4, "little")
            )
            await client.write_gatt_char(VALUE, value, response=True)
            if await asyncio.wait_for(notifications.get(), 3) != value:
                raise RuntimeError(f"cycle {cycle} notification mismatch")
            if await client.read_gatt_char(VALUE) != value:
                raise RuntimeError(f"cycle {cycle} read-back mismatch")
            previous = value
            print(f"cycle {cycle} read/write/notify passed", flush=True)
            start = time.monotonic()
            elapsed = 0
            while elapsed < args.hold:
                elapsed = min(elapsed + 30, args.hold)
                timeout = max(0, start + elapsed - time.monotonic())
                try:
                    await asyncio.wait_for(closed.wait(), timeout)
                except asyncio.TimeoutError:
                    pass
                if closed.is_set() or not client.is_connected:
                    raise RuntimeError("connection lost during hold")
                if await client.read_gatt_char(VALUE) != value:
                    raise RuntimeError("read-back mismatch during hold")
                print(f"hold read passed at {time.monotonic() - start:.2f} s", flush=True)
            if args.wait_close:
                await asyncio.wait_for(closed.wait(), args.wait_close)
        await asyncio.wait_for(closed.wait(), 3)
        print(f"cycle {cycle} disconnected", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--address", required=True, help="example random-static address")
    parser.add_argument("--dle", action="store_true", help="expect the 244-byte test value")
    parser.add_argument("--cycles", type=int, default=1)
    parser.add_argument("--hold", type=int, default=0, metavar="SECONDS")
    parser.add_argument("--wait-close", type=int, default=0, metavar="SECONDS",
                        help="wait for a peripheral-initiated close after the last read")
    args = parser.parse_args()
    if not 1 <= args.cycles <= 0xFFFFFFFF or min(args.hold, args.wait_close) < 0:
        parser.error("use a positive cycle count and nonnegative timeouts")
    asyncio.run(exercise(args))
