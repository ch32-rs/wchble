"""Exercise the CH592 secure peripheral with Bleak on Linux BlueZ."""

import argparse
import asyncio

from bleak import BleakClient, BleakScanner

NAME = "ch592-secure"
VALUE = "00001001-b0cd-11ec-871f-d45ddf138840"


async def exercise(args):
    for index in range(args.count):
        # Re-scan on every iteration. A cached address may be an expired RPA.
        device = await BleakScanner.find_device_by_filter(
            lambda _, adv: adv.local_name == NAME, timeout=10.0
        )
        if device is None:
            raise RuntimeError("No CH592 secure advertisement")
        async with BleakClient(device, timeout=10.0) as client:
            if args.pair and index == 0:
                # Allow the supervision timeout update to take effect before ECDH.
                await asyncio.sleep(2)
                await client.pair()
            await asyncio.sleep(0.5)
            old = await client.read_gatt_char(VALUE)
            if len(old) != 4:
                raise RuntimeError("Unexpected characteristic length")
            pattern = bytes(byte ^ 0xFF for byte in old)
            await client.write_gatt_char(VALUE, pattern, response=True)
            if await client.read_gatt_char(VALUE) != pattern:
                raise RuntimeError("GATT read-back mismatch")
            await asyncio.sleep(0.4)
        print(f"Connection {index + 1}/{args.count} passed", flush=True)
        await asyncio.sleep(0.8)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pair", action="store_true", help="Pair on the first connection")
    parser.add_argument("--count", type=int, default=1)
    options = parser.parse_args()
    if options.count < 1:
        parser.error("--count must be positive")
    asyncio.run(exercise(options))
