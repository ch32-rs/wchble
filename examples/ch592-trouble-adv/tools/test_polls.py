"""Offline regression cases for nRF Sniffer poll accounting."""

import io
import unittest
from contextlib import redirect_stdout
from unittest.mock import patch

from polls import FIELDS, Frame, links, main, summarize


def frames(missing=()):
    rows = []
    for i in range(9):
        for reply in range(2):
            if reply and i in missing:
                continue
            n = len(rows)
            # Both event and sniffer counters wrap during the eight polls.
            rows.append(Frame(**{
                **dict.fromkeys(FIELDS, ""), "aa": "link", "crc": "True",
                "frame": str(n + 1), "packet": str((65530 + n) % 65536),
                "event": str((65532 + i) % 65536), "channel": str(10 + i),
                "time": str(i * 0.04875 + reply * 0.00023), "phy": "0", "gap": "150",
                "central": str(not reply), "length": "0", "llid": "0x01",
                "sn": str(int(i > 0)), "nesn": str(int(i > 0) ^ reply),
            }))
    return rows


class Polls(unittest.TestCase):
    def test_only_following_polls_give_evidence(self):
        counts, tail = summarize(frames({5}), 48750, 420000)
        self.assertEqual(len(tail), 8)
        self.assertIsNone(tail[4][1])
        self.assertEqual(counts[10, False], 1)
        self.assertEqual(sum(counts.values()), 7)
        self.assertEqual({ch for ch, same in counts if same}, {11, 12, 13, 14, 16, 17})

    def test_silent_control_and_short_capture(self):
        rows = frames(range(1, 9))
        counts, tail = summarize(rows, 48750, 420000)
        self.assertEqual(counts, {(10, False): 1})
        self.assertEqual(len(tail), 8)
        self.assertFalse(summarize(rows[:-1], 48750, 420000)[1])
        self.assertFalse(summarize(rows, 48750, 440000)[1])

    def test_reject_ambiguous_or_changed_exchanges(self):
        for change in (dict(crc="False"), dict(central="True"), dict(frame="42"),
                       dict(packet="42"), dict(event="42"), dict(phy="1"),
                       dict(sn="0"), dict(nesn="1"), dict(length="1"),
                       dict(channel="33"), dict(control="0x02")):
            with self.subTest(change=change):
                rows = frames()
                rows[7] = rows[7]._replace(**change)
                self.assertFalse(summarize(rows, 48750, 420000)[1])
        for change in (dict(control="0x00"), dict(time="1.0"), dict(sn="0")):
            rows = frames({3})
            rows[6] = rows[6]._replace(**change)
            self.assertFalse(summarize(rows, 48750, 420000)[1])

    def test_require_ack_before_tail(self):
        rows = frames()
        rows[0] = rows[0]._replace(nesn="1")
        rows[1] = rows[1]._replace(sn="1")
        counts, tail = summarize(rows, 48750, 420000)
        self.assertEqual(counts[10, True], 1)
        self.assertFalse(tail)

    def test_capture_to_report(self):
        data = frames({5})
        start = data[0]._replace(kind="0x05", advertiser="target", assigned="link",
                                 interval="39", timeout="42", aa="advertising")
        end = start._replace(kind="0x00", time="0.89023")
        capture = "\n".join("\t".join(row) for row in [start, *data, end])
        output = io.StringIO()
        with patch("sys.argv", ["polls", "file", "--address", "target"]), \
                patch("subprocess.check_output", return_value=capture), redirect_stdout(output):
            main()
        report = output.getvalue()
        self.assertIn("48750 us / 420000 us", report)
        self.assertIn("frozen polls 65533 through 4", report)
        self.assertIn("150, None, 150", report)
        self.assertIn("(ms) 500.0", report)
        self.assertIn("unchanged NESN / eligible: 6/7", report)
        self.assertNotIn("target", report)

    def test_other_advertiser_reuses_active_access_address(self):
        data = frames()
        first = data[0]._replace(kind="0x05", advertiser="target", assigned="link",
                                 interval="39", timeout="42", aa="advertising")
        other = first._replace(advertiser="other")
        # A missed return to advertising must not give the target a tail
        # made entirely of the other connection's valid empty exchanges.
        stream = [first, other._replace(crc="False"), other._replace(assigned="elsewhere"),
                  *data[:2], other, *data, first, *data[:4]]
        records = list(links(stream, "target"))
        self.assertEqual(records, [(first, data[:2], other), (first, data[:4], None)])
        self.assertTrue(summarize(data, 48750, 420000)[1])
        self.assertEqual(summarize(records[0][1], 48750, 420000), ({}, []))

    def test_address_crc_and_reused_access_address(self):
        data = frames()
        start = data[0]._replace(kind="0x05", advertiser="target", assigned="link",
                                 interval="39", timeout="42", aa="advertising")
        end = start._replace(kind="0x00")
        stream = [start._replace(crc="False"), *data, start._replace(advertiser="other"),
                  *data, start, *data, end, *data, start, data[0]]
        self.assertEqual(list(links(stream, "TARGET")),
                         [(start, data, end), (start, data[:1], None)])


if __name__ == "__main__":
    unittest.main()
