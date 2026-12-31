"""Exercise scan filtering and the final-cycle wait without BlueZ."""

import asyncio
import unittest
from types import SimpleNamespace as NS
from unittest.mock import AsyncMock, Mock, patch

with patch.dict("sys.modules", {"bleak": Mock()}):
    import reconnect


class Reconnect(unittest.IsolatedAsyncioTestCase):
    async def test_active_scan_and_final_disconnect(self):
        args = NS(address="target", scan_rsp=True, cycles=2, dle=False,
                  check_lengths=False, hold=0, wait_close=0.2)
        value = (42).to_bytes(4, "little")
        links = []

        async def scan(match, timeout):
            dev = NS(address="TARGET")
            adv = NS(local_name="ch592-host", service_uuids=[])
            self.assertFalse(match(dev, adv))
            adv.service_uuids.append(reconnect.SERVICE)
            self.assertTrue(match(dev, adv))
            return dev

        class Client:
            def __init__(self, device, disconnected_callback, timeout):
                links.append(self)
                self.disconnected_callback = disconnected_callback
                self.disconnected = False
                self.services = Mock()
                char = self.services.get_service.return_value.get_characteristic.return_value
                char.properties = ["read", "write", "notify"]

            async def __aenter__(self):
                return self

            def disconnect(self):
                self.disconnected = True
                self.disconnected_callback(self)

            async def __aexit__(self, *exc):
                if len(links) == 2 and not self.disconnected:
                    raise AssertionError("client closed the last link before the peer")
                self.disconnect()

            async def start_notify(self, uuid, callback, bluez):
                self.notify = callback

            async def write_gatt_char(self, uuid, data, response):
                nonlocal value
                value = data
                self.notify(None, data)

            async def read_gatt_char(self, uuid):
                if len(links) == 2 and value == (2).to_bytes(4, "little"):
                    asyncio.get_running_loop().call_soon(self.disconnect)
                return value

        with (patch.object(reconnect, "BleakScanner", NS(find_device_by_filter=scan)),
              patch.object(reconnect, "BleakClient", Client),
              patch("asyncio.sleep", new_callable=AsyncMock), patch("builtins.print")):
            await reconnect.exercise(args)
        self.assertEqual(len(links), 2)
        for link in links:
            lookup = link.services.get_service
            lookup.assert_called_once_with(reconnect.SERVICE)
            lookup.return_value.get_characteristic.assert_called_once_with(reconnect.VALUE)
