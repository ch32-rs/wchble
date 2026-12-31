"""Check CH592 GATT retention, notifications and sustained connections on BlueZ."""

import argparse
import asyncio
import time

from bleak import BleakClient, BleakScanner

VALUE = "00001001-b0cd-11ec-871f-d45ddf138840"


async def check_rejections(client, notifications, value):
    # At MTU 247 BlueZ uses Prepare Write for 245 bytes. Queued writes
    # are disabled, so the server rejects that procedure before execution.
    from bleak.exc import BleakGATTProtocolError, BleakGATTProtocolErrorCode as Code

    for data, expected in (
        (value[:3], Code.INVALID_ATTRIBUTE_VALUE_LENGTH),
        (value + b"\xff", Code.REQUEST_NOT_SUPPORTED),
    ):
        try:
            await client.write_gatt_char(VALUE, data, response=True)
        except BleakGATTProtocolError as err:
            if err.code != expected:
                raise
            print(f"{len(data)} B rejected with {err.code.name}", flush=True)
        else:
            raise RuntimeError(f"{len(data)} B write unexpectedly succeeded")
        if await client.read_gatt_char(VALUE) != value:
            raise RuntimeError("rejected write changed the value")
        try:
            await asyncio.wait_for(notifications.get(), 0.3)
        except asyncio.TimeoutError:
            continue
        raise RuntimeError("unexpected notification after rejected write")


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
                VALUE,
                lambda _, data: notifications.put_nowait(bytes(data)),
                # With StartNotify, BlueZ also echoes reads to the callback.
                bluez={"use_start_notify": not args.check_lengths},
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
            if args.check_lengths:
                await check_rejections(client, notifications, value)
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
    parser.add_argument("--check-lengths", action="store_true",
                        help="also check rejected 3- and 245-byte writes with --dle")
    parser.add_argument("--cycles", type=int, default=1)
    parser.add_argument("--hold", type=int, default=0, metavar="SECONDS")
    parser.add_argument("--wait-close", type=int, default=0, metavar="SECONDS",
                        help="wait for disconnect after the last read (reason unknown)")
    args = parser.parse_args()
    if args.check_lengths and not args.dle:
        parser.error("--check-lengths requires --dle")
    if not 1 <= args.cycles <= 0xFFFFFFFF or min(args.hold, args.wait_close) < 0:
        parser.error("use a positive cycle count and nonnegative timeouts")
    asyncio.run(exercise(args))
