import unittest
from types import SimpleNamespace
from unittest.mock import patch

import read_stats


class SymbolTests(unittest.TestCase):
    def test_gate_stats_does_not_shadow_main_stats(self):
        table = (
            '200043b0 g O .bss 0000000c GATE_STATS\n'
            '200043bc g O .bss 00000100 STATS\n'
            '200044bc l O .bss 00000004 '
            '_ZN6wchble3isr19LINK_DONE_LAG_TICKS17h0123456789abcdefE.0\n'
        )
        with patch.object(read_stats.subprocess, 'run',
                          return_value=SimpleNamespace(stdout=table)):
            self.assertEqual(read_stats.symbol_info('image', 'STATS'), (0x200043bc, 256))
            self.assertEqual(read_stats.symbol_info('image', 'GATE_STATS'), (0x200043b0, 12))
            self.assertEqual(read_stats.symbol('image', 'LINK_DONE_LAG_TICKS'), 0x200044bc)
            self.assertIsNone(read_stats.symbol('image', 'MISSING', required=False))


if __name__ == '__main__':
    unittest.main()
