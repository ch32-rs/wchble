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


def mac_ok(name='wch208-c1'):
    return [
        {'event': 'advertising', 'name': name},
        {'event': 'subscribed'},
        {'event': 'write', 'value': 43},
    ]


def android_ok():
    return [
        {'event': 'advertising', 'name': 'wch208-c2'},
        {'event': 'connected'},
        {'event': 'cccd_write'},
        {'event': 'write'},
    ]


def ch585_ok():
    return [{'event': 'advertising', 'source': 'ch585', 'name': 'wch208-c3'}]


def passing_host(**overrides):
    values = dict(phase=3, connections=3, reads=6, writes=3, notifications=3,
                  subscribed=3)
    values.update(overrides)
    return host(**values)


def passing_stats(**overrides):
    values = dict(first_anchor=1, events=10, rx_done=10)
    values.update(overrides)
    return stats(**values)


def passing_fixtures():
    return {
        'wch208-c1': mac_ok('wch208-c1'),
        'wch208-c2': mac_ok('wch208-c2'),
        'wch208-c3': mac_ok('wch208-c3'),
    }


class EvaluateHost(unittest.TestCase):
    def test_outbound_pass(self):
        errors = ml.evaluate_host(
            passing_host(),
            passing_stats(),
            passing_fixtures(),
            {},
            outbound_only=True,
        )
        self.assertEqual(errors, [])

    def test_android_and_ch585_pass(self):
        errors = ml.evaluate_host(
            passing_host(),
            passing_stats(),
            {
                'wch208-c1': mac_ok('wch208-c1'),
                'wch208-c2': android_ok(),
                'wch208-c3': ch585_ok(),
            },
            {},
            outbound_only=True,
        )
        self.assertEqual(errors, [])

    def test_inbound_pass(self):
        errors = ml.evaluate_host(
            passing_host(connections=4, disconnects=1, reads=8, writes=5,
                         notifications=5, subscribed=5),
            passing_stats(),
            passing_fixtures(),
            {'event': 'summary', 'exit_code': 0, 'cycles_completed': 1},
            outbound_only=False,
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

    def test_tx_late(self):
        errors = ml.evaluate_host(
            passing_host(),
            passing_stats(tx_late=1),
            passing_fixtures(),
            {},
            outbound_only=True,
        )
        self.assertTrue(any('TX_LATE' in e for e in errors))

    def test_connect_fail(self):
        errors = ml.evaluate_host(
            passing_host(),
            passing_stats(connect_fail=2),
            passing_fixtures(),
            {},
            outbound_only=True,
        )
        self.assertTrue(any('CONNECT_FAIL' in e for e in errors))

    def test_missing_fixture_traffic(self):
        fixtures = passing_fixtures()
        fixtures['wch208-c2'] = [{'event': 'advertising', 'name': 'wch208-c2'}]
        errors = ml.evaluate_host(
            passing_host(),
            passing_stats(),
            fixtures,
            {},
            outbound_only=True,
        )
        self.assertTrue(any('wch208-c2' in e and 'write' in e for e in errors))
        self.assertTrue(any('wch208-c2' in e and 'subscription' in e for e in errors))

    def test_inbound_never_disconnected(self):
        errors = ml.evaluate_host(
            passing_host(connections=4, disconnects=0, reads=8, writes=5,
                         notifications=5, subscribed=5),
            passing_stats(),
            passing_fixtures(),
            {'event': 'summary', 'exit_code': 0, 'cycles_completed': 1},
            outbound_only=False,
        )
        self.assertTrue(any('never disconnected' in e for e in errors))


if __name__ == '__main__':
    unittest.main()
