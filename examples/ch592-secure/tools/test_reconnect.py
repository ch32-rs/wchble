"""Exercise the BlueZ reconnect sequence without Bleak or a radio."""

import asyncio
import sys
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, patch

with patch.dict(sys.modules, bleak=MagicMock()):
    import reconnect


class Reconnect(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.props = dict(AddressType="random", Paired=True, Bonded=True, Connected=False)
        self.device = SimpleNamespace(address="fixture", details={"props": self.props})
        self.args = SimpleNamespace(count=1, pair=False, bonded_rpa="FIXTURE")
        self.scanner = MagicMock()
        self.scanner.find_device_by_filter = AsyncMock(return_value=self.device)
        self.client = MagicMock()
        self.gatt = AsyncMock()
        self.gatt.read_gatt_char.side_effect = [bytes(4), bytes([255] * 4)]
        self.started = asyncio.Event()
        self.order = []

        async def refresh():
            self.order.append("scan")
            self.started.set()

        async def stop(*args):
            self.order.append("stop")

        self.scanner.return_value.__aenter__.side_effect = refresh
        self.scanner.return_value.__aexit__.side_effect = stop
        self.enter = self.client.return_value.__aenter__
        for mock in (patch.object(reconnect, "BleakScanner", self.scanner),
                     patch.object(reconnect, "BleakClient", self.client),
                     patch.object(reconnect, "SCAN_DELAY", 0.001),
                     patch.object(asyncio, "sleep", AsyncMock())):
            mock.start()
            self.addCleanup(mock.stop)

    async def pending(self):
        self.order.append("connect")
        await asyncio.wait_for(self.started.wait(), 1)
        return self.gatt

    async def test_bonded_reconnect(self):
        self.enter.side_effect = self.pending

        async def write(*args, **kwargs):
            self.order.append("write")

        self.gatt.write_gatt_char.side_effect = write
        await reconnect.exercise(self.args)
        self.client.assert_called_once_with(self.device, timeout=10.0)
        self.assertEqual(self.order, ["connect", "scan", "stop", "write"])
        self.gatt.pair.assert_not_awaited()
        self.gatt.write_gatt_char.assert_awaited_once_with(
            reconnect.VALUE, bytes([255] * 4), response=True)
        self.assertEqual(self.gatt.read_gatt_char.await_count, 2)

    async def test_discovery_alone_is_insufficient(self):
        for props in (dict(AddressType="public"), dict(Paired=False),
                      dict(Bonded=False), dict(Connected=True)):
            with patch.dict(self.props, props), self.assertRaises(RuntimeError):
                await reconnect.exercise(self.args)
        self.args.bonded_rpa = ""
        with self.assertRaises(RuntimeError):
            await reconnect.exercise(self.args)
        self.args.bonded_rpa = "fixture"
        self.device.address = "different"
        with self.assertRaises(RuntimeError):
            await reconnect.exercise(self.args)
        self.client.assert_not_called()
        self.scanner.assert_not_called()

    async def test_immediate_connection_skips_refresh(self):
        self.enter.return_value = self.gatt
        await reconnect.exercise(self.args)
        self.scanner.assert_not_called()

    async def test_pairing_keeps_the_original_scan_path(self):
        self.props.update(Paired=False, Bonded=False)
        self.args.bonded_rpa = None
        self.args.pair = True
        self.enter.return_value = self.gatt
        await reconnect.exercise(self.args)
        self.gatt.pair.assert_awaited_once_with()
        self.scanner.assert_not_called()

    async def test_timeout_stops_scan(self):
        async def timeout():
            await self.pending()
            raise asyncio.TimeoutError

        self.enter.side_effect = timeout
        with self.assertRaises(asyncio.TimeoutError):
            await reconnect.exercise(self.args)
        self.assertEqual(self.order, ["connect", "scan", "stop"])
