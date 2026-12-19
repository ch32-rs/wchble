#!/usr/bin/env python3
"""Offline gates for multi_link_run evaluate_host (no hardware)."""
import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location('multi_link_run', ROOT / 'multi_link_run.py')
ml = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ml)


def host(**kwargs):
    words = [0] * len(ml.HOST_NAMES)
    for name, value in kwargs.items():
        words[ml.HOST_NAMES.index(name)] = value
    return words


def stats(**kwargs):
    words = [0] * 64
    mapping = {
        'first_anchor': ml.FIRST_ANCHOR,
        'events': ml.EVENTS,
        'rx_done': ml.RX_DONE,
        'tx_late': ml.TX_LATE,
        'connect_fail': ml.CONNECT_FAIL,
    }
    for name, value in kwargs.items():
        words[mapping[name]] = value
    return words


class EvaluateHost(unittest.TestCase):
    def test_outbound_pass(self):
        errors = ml.evaluate_host(
            host(phase=3, connections=3, reads=6, writes=3, notifications=3,
                 subscribed=3),
            stats(first_anchor=1, events=10, rx_done=10),
            {'wch208-c1': [{'event': 'advertising'}, {'event': 'write'}],
             'wch208-c2': [{'event': 'advertising'}, {'event': 'subscribed'}],
             'wch208-c3': [{'event': 'advertising'}, {'event': 'write'}]},
            {},
            outbound_only=True,
        )
        self.assertEqual(errors, [])

    def test_connection_shortfall(self):
        errors = ml.evaluate_host(
            host(phase=2, connections=0),
            stats(first_anchor=0, events=0, rx_done=0),
            {'wch208-c1': [{'event': 'advertising'}],
             'wch208-c2': [{'event': 'advertising'}],
             'wch208-c3': [{'event': 'advertising'}]},
            {},
            outbound_only=True,
        )
        self.assertTrue(any('connections' in e for e in errors))


if __name__ == '__main__':
    unittest.main()
