"""Offline checks for the direct ATT client using non-default handles."""

import unittest
from unittest.mock import Mock

from att import SERVICE, VALUE, cycle

OLD = bytes.fromhex("2a000000")
NEW = bytes.fromhex("01000000")
NOTICE = bytes.fromhex("1b 42 00") + NEW


class AttCycle(unittest.TestCase):
    def play(self, responses, retained=OLD, readback=NEW):
        link = Mock()
        link.recv.side_effect = [
            bytes.fromhex("07 40 00 43 00"),
            bytes.fromhex("09 15 41 00 1a 42 00") + VALUE,
            bytes.fromhex("05 01 43 00 02 29"),
            b"\x0b" + retained,
            b"\x13",
            *responses,
            b"\x0b" + readback,
        ]
        cycle(link, OLD, NEW)
        return [args[0][0] for args in link.sendall.call_args_list]

    def test_discovered_handles_and_interleaved_notification(self):
        for replies in ([NOTICE, b"\x13"], [b"\x13", NOTICE]):
            with self.subTest(replies=replies):
                self.assertEqual(self.play(replies), [
                    bytes.fromhex("06 01 00 ff ff 00 28") + SERVICE,
                    bytes.fromhex("08 40 00 43 00 03 28"),
                    bytes.fromhex("04 43 00 43 00"),
                    bytes.fromhex("0a 42 00"),
                    bytes.fromhex("12 43 00 01 00"),
                    bytes.fromhex("12 42 00") + NEW,
                    bytes.fromhex("0a 42 00"),
                ])

    def test_reject_wrong_notification_or_missing_response(self):
        for wrong in (b"\x13", bytes.fromhex("1b 41 00") + NEW, NOTICE[:-1], NOTICE + b"\x00"):
            with self.subTest(wrong=wrong), self.assertRaises(RuntimeError):
                self.play([b"\x13", wrong])
        with self.assertRaises(RuntimeError):
            self.play([NOTICE, NOTICE])

    def test_retention_and_readback_are_independent(self):
        with self.assertRaisesRegex(RuntimeError, "retained"):
            self.play([], retained=NEW)
        with self.assertRaisesRegex(RuntimeError, "read-back"):
            self.play([NOTICE, b"\x13"], readback=OLD)


if __name__ == "__main__":
    unittest.main()
