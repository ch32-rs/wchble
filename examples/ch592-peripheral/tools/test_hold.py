"""Direct ATT hold client checks without a Bluetooth controller."""

import unittest
from unittest.mock import Mock, call, patch

from hold import exercise

MTU = bytes.fromhex("03 17 00")
ERROR = bytes.fromhex("01 0a 01 00 06")


class Hold(unittest.TestCase):
    def play(self, replies, timestamps):
        link = Mock()
        link.recv.side_effect = replies
        with patch("hold.time.monotonic", side_effect=timestamps), patch("builtins.print"):
            exercise(link, minimum=40, timeout=70)
        return link

    def test_hold_polls_until_remote_close(self):
        link = self.play(
            [MTU, ERROR, TimeoutError(), ERROR, TimeoutError(), ERROR, b""],
            [0, 0, 15, 15, 30, 30, 45],
        )
        self.assertEqual(
            link.sendall.call_args_list,
            [call(bytes.fromhex("02 f7 00"))] + [call(bytes.fromhex("0a 01 00"))] * 3,
        )

    def test_rejects_wrong_or_unsolicited_replies(self):
        for replies in ([b""], [MTU, bytes.fromhex("01 0a 02 00 06")], [MTU, ERROR, ERROR]):
            with self.subTest(replies=replies), self.assertRaises(RuntimeError):
                self.play(replies, [0, 0])

    def test_early_close_fails(self):
        for end in (b"", ConnectionResetError()):
            with self.subTest(end=end), self.assertRaisesRegex(RuntimeError, "early"):
                self.play([MTU, ERROR, end], [0, 0, 39])

    def test_missing_close_fails(self):
        with self.assertRaisesRegex(TimeoutError, "no disconnect"):
            self.play([MTU, ERROR, TimeoutError()], [0, 67, 70])


if __name__ == "__main__":
    unittest.main()
