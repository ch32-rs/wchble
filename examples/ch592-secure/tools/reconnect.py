"""Exercise the CH592 secure peripheral with Bleak on Linux BlueZ."""

import argparse
import asyncio
from contextlib import asynccontextmanager

from bleak import BleakClient, BleakScanner

SCAN_DELAY = 2.0
NAME = "ch592-secure"
VALUE = "00001001-b0cd-11ec-871f-d45ddf138840"


def check_bond(device, identity):
    # BlueZ exposes a resolved advertiser under its stored Device1 identity.
    # A name match by itself does not establish this mapping.
    props = device.details["props"]
    if (device.address.upper() != identity.upper()
            or props.get("AddressType") != "random"
            or not props.get("Paired") or not props.get("Bonded")
            or props.get("Connected") is not False):
        raise RuntimeError("expected the disconnected, bonded BlueZ identity")


async def refresh_scan(done):
    # Give BlueZ a chance to initiate normally. If it is still waiting in
    # passive scanning, request a fresh active report for the pending connect.
    try:
        await asyncio.wait_for(done.wait(), SCAN_DELAY)
        return
    except asyncio.TimeoutError:
        pass
    async with BleakScanner():
        print("Active scan during pending connect", flush=True)
        try:
            await asyncio.wait_for(done.wait(), 3)
        except asyncio.TimeoutError:
            pass


@asynccontextmanager
async def connect(device, identity):
    done = asyncio.Event()
    scan = None
    if identity is not None:
        check_bond(device, identity)
        print("BlueZ matched the bonded identity", flush=True)
        scan = asyncio.create_task(refresh_scan(done))
    try:
        async with BleakClient(device, timeout=10.0) as client:
            done.set()
            if scan:
                pending, scan = scan, None
                await pending
            yield client
    finally:
        done.set()
        if scan:
            await scan


async def exercise(args):
    for index in range(args.count):
        # Re-scan on every iteration. A cached address may be an expired RPA.
        device = await BleakScanner.find_device_by_filter(
            lambda _, adv: adv.local_name == NAME, timeout=10.0
        )
        if device is None:
            raise RuntimeError("No CH592 secure advertisement")
        async with connect(device, args.bonded_rpa) as client:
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
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--bonded-rpa", metavar="IDENTITY",
                      help="connect using the stored BlueZ identity and refresh active scanning")
    mode.add_argument("--pair", action="store_true", help="Pair on the first connection")
    parser.add_argument("--count", type=int, default=1)
    options = parser.parse_args()
    if options.count < 1:
        parser.error("--count must be positive")
    asyncio.run(exercise(options))
