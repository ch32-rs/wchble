#!/usr/bin/env python3
"""Offline gates for V208 HID privacy_run (no hardware)."""
import importlib.util
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[3]


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


runner = load('v208_privacy_run', Path(__file__).with_name('privacy_run.py'))
secure = runner.secure


def privacy(**values):
    words = [0] * 24
    words[0] = secure.PRIVACY_MAGIC
    words[1] = 1
    words[2] = secure.P_ADV_USES_RPA | secure.P_LOCAL_IRK | secure.P_STAMP_VALID
    words[3], words[4] = 10, 9
    words[5], words[6] = 2, 2
    words[10], words[11] = 3, 132
    words[13] = int.from_bytes(bytes([0x11, 0x22, 0x33, 0x44]), 'little')
    words[14] = int.from_bytes(bytes([0x55, 0x66, 0, 0]), 'little')
    words[16] = 0x00B7_7A90
    words[17], words[18], words[19] = 1, 1, 0
    words[20], words[21], words[22] = 6, 2, 5
    words[23] = 0
    for name, value in values.items():
        words[secure.PRIVACY_NAMES.index(name)] = value
    return words


def fal_privacy(policy=2, **values):
    settings = {'rejected_not_listed': 1}
    settings.update(values)
    words = privacy(**settings)
    words[2] |= secure.P_FAL_NONEMPTY
    words[secure.PRIVACY_NAMES.index('list_state')] = 1 | (policy << 8)
    return words


def fal_bonds(**values):
    bonds = {'pairs_complete': 0, 'pairs_without_bond': 0,
             'fal_builds': 1, 'fal_busy_retries': 0, 'fal_members_max': 1}
    bonds.update(values)
    return bonds


def fal_stats():
    stats = [0] * 64
    stats[14] = 1
    return stats


def secure_words(active=2):
    words = [0] * 16
    words[0] = secure.SEC_MAGIC
    words[1] = 1 | (1 << 8) | (1 << 9) | (1 << 10)
    for index in range(2, 10):
        words[index] = 2 if index >= 8 else 1
    words[10] = active
    return words


def host_words(security=3, connections=2):
    words = [0] * 16
    words[runner.hid.HOST_NAMES.index('connections')] = connections
    words[runner.hid.HOST_NAMES.index('disconnects')] = connections
    words[runner.hid.HOST_NAMES.index('security')] = security
    words[runner.hid.HOST_NAMES.index('advertise_attempts')] = 1
    return words


def finished_stats(run_seconds=60, connections=2):
    stats = [0] * 64
    stats[0], stats[1], stats[2] = runner.STATS_MAGIC, 1, 9
    stats[14] = connections
    stats[15] = connections
    stats[32] = run_seconds * 1_000_000
    stats[33] = 0
    stats[34] = 0
    return stats


class PrivacyEvaluateTests(unittest.TestCase):
    def test_valid_privacy_run_passes(self):
        stats = secure.decode_privacy(privacy())
        self.assertEqual(secure.evaluate_privacy(stats, pairings=stats['stage_pairings']), [])

    def test_security_uses_hid_host_layout(self):
        errors = runner.evaluate_security(
            secure_words(2), host_words(3, 2), finished_stats(60, 2), 60, 2)
        self.assertEqual(errors, [])

    def test_security_rejects_ch585_slot_fifteen(self):
        # CH585 puts security at index 15; a zero there must not pass V208.
        host = host_words(security=0, connections=2)
        host[15] = 3
        errors = runner.evaluate_security(
            secure_words(2), host, finished_stats(60, 2), 60, 2)
        self.assertTrue(any('security state' in error for error in errors))

    def test_finite_run_rejects_ch585_idle_mode(self):
        stats = finished_stats(60, 2)
        stats[34] = 0x30000
        errors = runner.evaluate_finite_run(stats, 60, 2)
        self.assertTrue(any('RF stop' in error for error in errors))

    def test_transcript_privacy_requires_rotation(self):
        rows = [
            {'event': 'scan_started'},
            {'event': 'found'},
            {'event': 'connecting'},
            {'event': 'connection_state'},
            {'event': 'services_discovered'},
            {'event': 'bond_requested'},
            {'event': 'bond_state', 'state': 12},
            {'event': 'encrypted_gatt_start'},
            {'event': 'read', 'status': 0, 'value': 0},
            {'event': 'write_requested'},
            {'event': 'write_ack', 'status': 0},
            {'event': 'read', 'status': 0, 'value': 43},
            {'event': 'rotation_begin'},
            {'event': 'rotation_disconnected'},
            {'event': 'rotation_rescan'},
            {'event': 'rotation_reconnected'},
            {'event': 'encrypted_gatt_start'},
            {'event': 'read', 'status': 0, 'value': 0},
            {'event': 'write_requested'},
            {'event': 'write_ack', 'status': 0},
            {'event': 'read', 'status': 0, 'value': 43},
            {'event': 'summary', 'pass': True, 'reason': 'privacy_rotation_ok',
             'bonded': True, 'connections': 2},
        ]
        self.assertEqual(secure.evaluate_transcript(rows, 'privacy'), [])

    def test_options_reject_oversized_timeout(self):
        with self.assertRaises(SystemExit):
            runner.options(['--out', '/tmp/x', '--timeout', '70', '--run-seconds', '60'])


class FalEvaluateTests(unittest.TestCase):
    def test_valid_fal_run_passes(self):
        stats = secure.decode_privacy(fal_privacy())
        self.assertEqual(secure.evaluate_fal(stats, fal_bonds(), {'connections': 1},
                                             fal_stats()), [])

    def test_probe_rejection_passes(self):
        report, errors = secure.evaluate_probe(
            [{'event': 'connecting'}, {'event': 'connect_rejected'}], 0)
        self.assertTrue(report['rejected'])
        self.assertEqual(errors, [])

    def test_fal_security_single_encryption(self):
        errors = runner.evaluate_security(
            secure_words(1), host_words(3, 1), finished_stats(60, 1), 60, 1)
        self.assertEqual(errors, [])


if __name__ == '__main__':
    unittest.main()
