"""Check the secure fixture's HCI report without a live controller."""

import io
import unittest
from unittest.mock import patch

from links import Event, FIELDS, capture, report


def event(code="0x3e", sub="", **kwargs):
    return Event(**{**dict.fromkeys(FIELDS, ""), "code": code, "le_meta_subevent": sub,
                    "connection_handle": "h", "status": "0x00", **kwargs})


OPEN = event(sub="0x0a", bd_addr="target", le_con_interval="39",
             le_con_latency="0", le_supv_timeout="42")
UPDATE = event(sub="0x03", le_con_interval="32", le_con_latency="0", le_supv_timeout="200")
LENGTH = event(sub="0x07", status="", max_tx_octets="124", max_rx_octets="251",
               max_rx_time="2120", max_tx_time="2120")
ENC = event("0x08", encryption_enable="0x01")
END = event("0x05", reason="0x16")


class Report(unittest.TestCase):
    def setUp(self):
        self.log = io.StringIO()
        stdout = patch("sys.stdout", self.log)
        stdout.start()
        self.addCleanup(stdout.stop)

    def test_enrollment(self):
        events = [OPEN, LENGTH, UPDATE, ENC, END]
        fields = "\n".join("\t".join(row) for row in events)
        with patch("subprocess.check_output", return_value=fields):
            report(capture(45), "TARGET", require_update=True)
        text = self.log.getvalue()
        self.assertIn("48.75 ms, latency 0, timeout 420 ms", text)
        self.assertIn("40 ms, latency 0, timeout 2000 ms", text)
        self.assertIn("Peripheral TX 251 B / 2120 us, RX 124 B / 2120 us", text)
        self.assertNotIn("target", text)

    def test_handles(self):
        phy = event(sub="0x0c", le_tx_phy="1", le_rx_phy="2")
        report([OPEN._replace(bd_addr="other"), ENC, END, OPEN, ENC, LENGTH,
                phy, END, OPEN, LENGTH, ENC, END], "target", 2)
        self.assertIn("Peripheral PHY codes TX 2, RX 1", self.log.getvalue())

    def test_bad_or_incomplete_link(self):
        for link in ([OPEN, ENC, LENGTH], [OPEN, LENGTH, END], [OPEN, ENC, END],
                     [OPEN, ENC._replace(connection_handle="other"), LENGTH, END],
                     [OPEN, ENC._replace(encryption_enable="0x00"), LENGTH, END],
                     [OPEN, ENC, LENGTH, END._replace(reason="0x08")],
                     [OPEN, ENC, LENGTH, OPEN, END]):
            with self.subTest(link=link), self.assertRaises(ValueError):
                report(link, "target")

    def test_missing_failed_or_late_update(self):
        for middle in ([ENC], [UPDATE._replace(status="0x01"), ENC], [ENC, UPDATE]):
            with self.assertRaises(ValueError):
                report([OPEN, LENGTH, *middle, END], "target", require_update=True)

    def test_no_cross_link_credit(self):
        with self.assertRaises(ValueError):
            report([OPEN, LENGTH, ENC, END, OPEN, LENGTH, END], "target", 2)
        with self.assertRaises(ValueError):
            report([OPEN, LENGTH, ENC, END], "target", 2)
