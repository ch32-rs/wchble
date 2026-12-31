"""Offline checks for the full-length exchange and retained sequence."""

import asyncio
import unittest
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, patch

import load


class Load(unittest.IsolatedAsyncioTestCase):
    async def exchange(self, initial=4, notified=5, read_back=5):
        # One iteration then the board disconnects during the final wait.
        client = AsyncMock()
        client.__aenter__.return_value = client

        scanner = SimpleNamespace(find_device_by_filter=AsyncMock(return_value=object()))

        def connect(device, disconnected_callback):
            def write(uuid, value, response):
                self.assertTrue(response)
                self.assertEqual(value, load.pattern(5))
                client.start_notify.call_args.args[1](None, load.pattern(notified))

            async def read(uuid):
                if not client.write_gatt_char.await_count:
                    return load.pattern(initial)
                asyncio.get_running_loop().call_soon(disconnected_callback, client)
                return load.pattern(read_back)

            client.read_gatt_char.side_effect = read
            client.write_gatt_char.side_effect = write
            return client

        mock = SimpleNamespace(BleakClient=connect, BleakScanner=scanner, SERVICE="s", VALUE="v")
        clock = SimpleNamespace(monotonic=Mock(side_effect=[0, 0, 2]))
        with (patch.dict("sys.modules", {"reconnect": mock}),
              patch.object(load, "time", clock), patch.object(asyncio, "sleep", AsyncMock()),
              patch("builtins.print")):
            await load.run("test", 1, 4)
        client.write_gatt_char.assert_awaited_once()

    async def test_retained_sequence_and_full_length(self):
        self.assertEqual(load.pattern(0), bytes(244))
        self.assertEqual(len(load.pattern(5)), 244)
        self.assertNotEqual(load.pattern(5), load.pattern(261))
        await self.exchange()

    async def test_reject_stale_results(self):
        for field in ("initial", "notified", "read_back"):
            with self.subTest(field=field), self.assertRaises(RuntimeError):
                await self.exchange(**{field: 3})
