extern crate std;

use super::*;
use bt_hci::transport::PacketKind;

/// Global HCI channels are shared; serialize tests that touch them.
fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::hci::test_lock::lock()
}

fn inject_cmd(opcode: u16, params: &[u8]) {
    assert!(
        params.len() <= transport::HCI_PACKET_CAPACITY.saturating_sub(3),
        "HCI command exceeds packet capacity"
    );
    let mut bytes = [0u8; transport::HCI_PACKET_CAPACITY];
    bytes[0..2].copy_from_slice(&opcode.to_le_bytes());
    bytes[2] = params.len() as u8;
    bytes[3..3 + params.len()].copy_from_slice(params);
    let packet = Packet::from_bytes(PacketKind::Cmd, &bytes[..3 + params.len()]).unwrap();
    transport::try_send_host_packet(packet).unwrap();
}

fn expect_command_complete(opcode: u16, status: u8, return_data: &[u8]) {
    let packet = transport::try_receive_controller_packet().expect("missing CC");
    assert_eq!(packet.kind, PacketKind::Event);
    let payload = packet.payload();
    assert_eq!(payload[0], 0x0e);
    assert_eq!(payload[1] as usize, 4 + return_data.len());
    assert_eq!(payload[2], 1);
    assert_eq!(u16::from_le_bytes([payload[3], payload[4]]), opcode);
    assert_eq!(payload[5], status);
    assert_eq!(&payload[6..6 + return_data.len()], return_data);
}

#[test]
fn set_random_addr_survives_reset() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let addr = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];
    runner.set_random_addr(addr);

    pollster::block_on(async {
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
    });

    assert_eq!(runner.ll.adv.own_addr, addr);
    assert!(runner.ll.adv.random_addr);
}

#[test]
fn reset_and_read_bd_addr_roundtrip() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_bd_addr([1, 2, 3, 4, 5, 6]);

    pollster::block_on(async {
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);

        inject_cmd(0x1009, &[]);
        runner.serve_one().await;
        expect_command_complete(0x1009, HCI_SUCCESS, &[1, 2, 3, 4, 5, 6]);
    });
}

#[test]
fn reset_keeps_configured_advertising_chsel() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.ll.adv.chsel = true;
    runner.finish_reset();
    // The Host resets the controller before it advertises. ChSel is a
    // controller capability, so Reset must not silently select CSA #1.
    assert!(runner.ll.adv.chsel);
    transport::drain_channels_for_test();
}

#[test]
fn le_set_adv_data_builds_pdu() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        // Random address + params + AdvData + enable.
        inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01]);
        runner.serve_one().await;
        expect_command_complete(0x2005, HCI_SUCCESS, &[]);

        let mut params = [0u8; 15];
        params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes()); // 100 ms
        params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
        params[4] = 0; // ADV_IND
        params[5] = 1; // random own
        params[13] = 0x07; // 37/38/39
        inject_cmd(0x2006, &params);
        runner.serve_one().await;
        expect_command_complete(0x2006, HCI_SUCCESS, &[]);

        let mut adv = [0u8; 32];
        adv[0] = 3;
        adv[1..4].copy_from_slice(&[0x02, 0x01, 0x06]);
        inject_cmd(0x2008, &adv);
        runner.serve_one().await;
        expect_command_complete(0x2008, HCI_SUCCESS, &[]);

        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);

        assert!(runner.adv_enabled());
        let mut chs = [0u8; 3];
        let mut n = 0;
        for ch in runner.adv_channels() {
            chs[n] = ch;
            n += 1;
        }
        assert_eq!(&chs[..n], &[37, 38, 39]);
        let mut pdu = [0u8; 40];
        let n = runner.build_adv_pdu(&mut pdu).unwrap();
        assert_eq!(n, 2 + 6 + 3);
        assert_eq!(pdu[0], 0x40);
        assert_eq!(&pdu[2..8], &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01]);
        assert_eq!(&pdu[8..11], &[0x02, 0x01, 0x06]);
    });
}

/// Valid 0x2036 parameters: set 0, non-connectable, 1M primary, 2M AUX.
fn ext_adv_params_bytes(own_type: u8) -> [u8; 25] {
    let mut p = [0u8; 25];
    p[3..6].copy_from_slice(&[0x20, 0, 0]); // min interval (u24)
    p[6..9].copy_from_slice(&[0x30, 0, 0]); // max interval
    p[9] = 0x07; // channel map
    p[10] = own_type;
    p[19] = 0x7f; // tx power
    p[20] = 0x01; // primary 1M
    p[22] = 0x02; // secondary 2M
    p[23] = 0x01; // SID
    p
}

#[test]
fn ext_adv_params_validate_fields_and_echo_tx_power() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let params = ext_adv_params_bytes(0);

    pollster::block_on(async {
        let mut p = params;
        p[0] = 1;
        inject_cmd(0x2036, &p);
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2036, &params[..24]);
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_INVALID_PARAMETERS, &[]);

        for (index, value, status) in [
            (1, 0x01, HCI_INVALID_PARAMETERS),   // connectable property
            (3, 0x10, HCI_UNSUPPORTED_FEATURE),  // min below 0x20
            (9, 0x08, HCI_INVALID_PARAMETERS),   // bad channel map
            (10, 0x04, HCI_INVALID_PARAMETERS),  // own address type
            (11, 0x01, HCI_INVALID_PARAMETERS),  // directed peer type
            (18, 0x01, HCI_INVALID_PARAMETERS),  // filter policy
            (20, 0x03, HCI_UNSUPPORTED_FEATURE), // Coded primary
            (22, 0x03, HCI_UNSUPPORTED_FEATURE), // Coded secondary
            (23, 0x10, HCI_INVALID_PARAMETERS),  // SID range
            (24, 0x01, HCI_INVALID_PARAMETERS),  // scan notification
        ] {
            let mut p = params;
            p[index] = value;
            inject_cmd(0x2036, &p);
            runner.serve_one().await;
            expect_command_complete(0x2036, status, &[]);
        }
        let mut p = params;
        p[6..9].copy_from_slice(&[0x00, 0x50, 0x00]); // max 0x5000
        inject_cmd(0x2036, &p);
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_UNSUPPORTED_FEATURE, &[]);

        // Success echoes the requested tx power.
        inject_cmd(0x2036, &params);
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

        // Parameters are immutable while the set is enabled.
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        inject_cmd(0x2036, &params);
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn ext_adv_data_operations_overflow_and_did_rotation() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        // Before configuration the set does not exist.
        inject_cmd(0x2037, &[0, 3, 0, 2, 0xAA, 0xBB]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

        // Declared length must match the payload.
        inject_cmd(0x2037, &[0, 3, 0, 3, 0xAA, 0xBB]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

        // Unknown operation, and fragments without bytes.
        inject_cmd(0x2037, &[0, 5, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2037, &[0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

        // Complete stores the fragment and rolls the DID (4.4.2.11).
        let did_before = runner.ll.ext_adv.did;
        inject_cmd(0x2037, &[0, 3, 0, 2, 0xAA, 0xBB]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_SUCCESS, &[]);
        assert_eq!(runner.ll.ext_adv.data_len, 2);
        assert_ne!(runner.ll.ext_adv.did, did_before);

        // 240 + 6 exceeds the single-AUX limit of 245. Fragment when one
        // HCI command cannot carry 240 data octets.
        let max_chunk = transport::HCI_PACKET_CAPACITY.saturating_sub(7);
        if 240 <= max_chunk {
            let mut big = std::vec![0u8; 244];
            big[0] = 0;
            big[1] = 3;
            big[2] = 0;
            big[3] = 240;
            inject_cmd(0x2037, &big);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_SUCCESS, &[]);
        } else {
            let mut remaining = 240usize;
            let mut first = true;
            while remaining > 0 {
                let chunk = remaining.min(max_chunk);
                remaining -= chunk;
                let mut frag = std::vec![0u8; 4 + chunk];
                frag[0] = 0;
                frag[1] = if first {
                    0x01
                } else if remaining == 0 {
                    0x02
                } else {
                    0x00
                };
                frag[3] = chunk as u8;
                inject_cmd(0x2037, &frag);
                runner.serve_one().await;
                expect_command_complete(0x2037, HCI_SUCCESS, &[]);
                first = false;
            }
        }
        inject_cmd(0x2037, &[0, 0, 0, 6, 1, 2, 3, 4, 5, 6]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
        assert_eq!(runner.ll.ext_adv.data_len, 240);

        // Unchanged requires the set to be enabled.
        inject_cmd(0x2037, &[0, 4, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);

        // First/Intermediate/Last would change on-air content mid-flight.
        inject_cmd(0x2037, &[0, 1, 0, 1, 0xAA]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2037, &[0, 0, 0, 1, 0xAA]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2037, &[0, 2, 0, 1, 0xAA]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);

        // Unchanged keeps the data and only refreshes the DID.
        let data_len = runner.ll.ext_adv.data_len;
        let did = runner.ll.ext_adv.did;
        inject_cmd(0x2037, &[0, 4, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_SUCCESS, &[]);
        assert_eq!(runner.ll.ext_adv.data_len, data_len);
        assert_ne!(runner.ll.ext_adv.did, did);

        // An empty Complete is still new data: it clears and rolls the DID.
        let did = runner.ll.ext_adv.did;
        inject_cmd(0x2037, &[0, 3, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_SUCCESS, &[]);
        assert_eq!(runner.ll.ext_adv.data_len, 0);
        assert_ne!(runner.ll.ext_adv.did, did);
    });
}

#[test]
fn ext_adv_scan_rsp_data_accepts_only_empty() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x2038, &[0, 3, 0, 1, 0xAA]);
        runner.serve_one().await;
        expect_command_complete(0x2038, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

        inject_cmd(0x2038, &[0, 3, 0, 1, 0xAA]);
        runner.serve_one().await;
        expect_command_complete(0x2038, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x2038, &[0, 3, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2038, HCI_SUCCESS, &[]);

        inject_cmd(0x2038, &[0, 3]);
        runner.serve_one().await;
        expect_command_complete(0x2038, HCI_INVALID_PARAMETERS, &[]);
    });
}

#[test]
fn ext_adv_enable_guards_legacy_interlock_and_resolves_address() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let addr = [0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01];

    pollster::block_on(async {
        // Enable before configuration.
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        // A random own type cannot go on air without a seeded address.
        inject_cmd(0x2036, &ext_adv_params_bytes(1));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);

        // Random address: handle 0 only.
        let mut p = [1u8, 0, 0, 0, 0, 0, 0];
        p[0] = 1;
        inject_cmd(0x2035, &p);
        runner.serve_one().await;
        expect_command_complete(0x2035, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        let mut p = [0u8, 0, 0, 0, 0, 0, 0];
        p[1..7].copy_from_slice(&addr);
        inject_cmd(0x2035, &p);
        runner.serve_one().await;
        expect_command_complete(0x2035, HCI_SUCCESS, &[]);

        inject_cmd(0x2036, &ext_adv_params_bytes(1));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

        // One set only; enable form must be [enable, 1, handle, dur(2), max].
        inject_cmd(0x2039, &[1, 2, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2039, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2039, &[1, 1, 1, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        assert!(runner.ll.ext_adv.enabled);
        assert_eq!(runner.ll.ext_adv.own_addr, addr);
        assert!(runner.ll.ext_adv.random_addr);

        // Legacy and extended advertising are mutually exclusive.
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2039, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);

        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x200a, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
    });
}

#[test]
fn ext_adv_read_caps_remove_clear_and_reset_lifecycle() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x203a, &[]);
        runner.serve_one().await;
        expect_command_complete(0x203a, HCI_SUCCESS, &(245u16).to_le_bytes());
        inject_cmd(0x203b, &[]);
        runner.serve_one().await;
        expect_command_complete(0x203b, HCI_SUCCESS, &[1]);

        // Remove/Clear on an unconfigured set.
        inject_cmd(0x203c, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x203c, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

        inject_cmd(0x203c, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x203c, HCI_SUCCESS, &[]);
        assert!(!runner.ll.ext_adv.configured);

        // Remove also retires the unknown handle for later commands.
        inject_cmd(0x2037, &[0, 3, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);

        // Enabled sets refuse Remove and Clear (Core 7.8.57/7.8.60).
        inject_cmd(0x203c, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x203c, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x203d, &[]);
        runner.serve_one().await;
        expect_command_complete(0x203d, HCI_COMMAND_DISALLOWED, &[]);

        inject_cmd(0x2039, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        inject_cmd(0x203d, &[]);
        runner.serve_one().await;
        expect_command_complete(0x203d, HCI_SUCCESS, &[]);
        assert!(!runner.ll.ext_adv.configured);

        // Reset retires the set too (Core 7.8.60 note).
        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        inject_cmd(0x2037, &[0, 3, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
    });
}

#[test]
fn ext_adv_terminated_event_reports_duration_limit_and_cap() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // Subevent 0x12 rides the LE meta event: mask bit 17.
    runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 17));

    pollster::block_on(async {
        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        // Duration 1 x 10 ms, no event cap.
        inject_cmd(0x2039, &[1, 1, 0, 1, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
    });

    runner.ext_adv_started(1_000);
    assert!(!runner.ext_adv_round_done(1_000 + 9_999));
    assert!(transport::try_receive_controller_packet().is_none());
    assert!(runner.ext_adv_round_done(1_000 + 10_000));
    assert!(!runner.ll.ext_adv.enabled);
    // The Terminated event rides the bridge queue until a pump.
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(
        &event.payload()[..8],
        &[0x3e, 6, 0x12, HCI_ADVERTISING_TIMEOUT, 0, 0, 0, 0]
    );

    pollster::block_on(async {
        // Three-event cap, unlimited duration.
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 3]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
    });
    runner.ext_adv_started(0);
    assert!(!runner.ext_adv_round_done(1));
    assert!(!runner.ext_adv_round_done(1));
    assert!(runner.ext_adv_round_done(1));
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(
        &event.payload()[..8],
        &[0x3e, 6, 0x12, HCI_LIMIT_REACHED, 0, 0, 0, 3]
    );

    // The cap wins when both limits expire together.
    pollster::block_on(async {
        inject_cmd(0x2039, &[1, 1, 0, 1, 0, 1]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
    });
    runner.ext_adv_started(0);
    assert!(runner.ext_adv_round_done(0));
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(
        &event.payload()[..8],
        &[0x3e, 6, 0x12, HCI_LIMIT_REACHED, 0, 0, 0, 1]
    );

    // Without the LE meta mask bit the event is suppressed.
    runner.bridge.set_masks(u64::MAX, 0x1f);
    pollster::block_on(async {
        inject_cmd(0x2039, &[1, 1, 0, 1, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
    });
    runner.ext_adv_started(0);
    assert!(runner.ext_adv_round_done(10_000));
    assert!(!runner.pump_once());
    assert!(transport::try_receive_controller_packet().is_none());
}

fn connection_info() -> super::super::connection::ConnectionInfo {
    super::super::connection::ConnectionInfo {
        handle: 1,
        role: crate::ll::Role::Peripheral,
        peer_address_type: 1,
        peer_address: [1, 2, 3, 4, 5, 0xc6],
        interval: 24,
        latency: 0,
        supervision_timeout: 200,
        master_clock_accuracy: 0,
        peer_rpa: None,
        local_rpa: None,
        peer_identity: None,
    }
}

fn acl(handle: u16, pb: u16, data: &[u8]) -> Packet {
    assert!(4 + data.len() <= transport::HCI_PACKET_CAPACITY);
    let mut packet = Packet::empty(PacketKind::AclData);
    packet.bytes[..2].copy_from_slice(&(handle | (pb << 12)).to_le_bytes());
    packet.bytes[2..4].copy_from_slice(&(data.len() as u16).to_le_bytes());
    packet.bytes[4..4 + data.len()].copy_from_slice(data);
    packet.len = data.len() + 4;
    packet
}

fn open(runner: &mut SoftRunner) {
    runner.bridge.connected(connection_info()).unwrap();
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(&event.payload()[..3], &[0x3e, 19, 1]);
    assert_eq!(&event.payload()[4..8], &[1, 0, 1, 1]);
}

#[test]
fn full_width_acl_packets_recycle_every_credit() {
    const WIDTH: usize = ACL_DATA_PACKET_LENGTH as usize;
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    for cycle in 0..6 {
        for n in 0..ACL_CREDITS as u16 {
            runner
                .bridge
                .enqueue_tx(&acl(1, n % 2, &[cycle as u8; WIDTH]))
                .unwrap();
        }
        assert_eq!(
            runner.bridge.enqueue_tx(&acl(1, 0, &[0])),
            Err(BridgeError::Full)
        );
        let mut tags = [None; ACL_CREDITS as usize];
        for (n, tag) in tags.iter_mut().enumerate() {
            let tx = runner.bridge.take_tx_acl().unwrap();
            assert_eq!(tx.llid, if n % 2 == 0 { 2 } else { 1 });
            assert_eq!(tx.len, WIDTH);
            assert_eq!(&tx.bytes[..tx.len], &[cycle as u8; WIDTH]);
            *tag = Some(tx.tag);
        }
        assert!(runner.bridge.take_tx_acl().is_none());
        assert_eq!(
            runner.bridge.enqueue_tx(&acl(1, 0, &[0])),
            Err(BridgeError::Full)
        );
        assert!(transport::try_receive_controller_packet().is_none());
        for tag in tags.into_iter().flatten() {
            assert!(runner.bridge.ack_tx(tag));
            assert!(!runner.bridge.ack_tx(tag));
        }
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x13, 5, 1, 1, 0, ACL_CREDITS, 0]
        );
        assert!(!runner.pump_once());
    }
}

#[test]
fn acl_validates_handle_pb_bc_and_the_251_byte_limit() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    assert_eq!(
        runner.bridge.enqueue_tx(&acl(1, 0, &[1])),
        Err(BridgeError::NotConnected)
    );
    open(&mut runner);
    for packet in [
        acl(2, 0, &[1]),
        acl(1, 2, &[1]),
        acl(1, 3, &[1]),
        acl(0x4001, 0, &[1]),
    ] {
        assert_eq!(
            runner.bridge.enqueue_tx(&packet),
            Err(BridgeError::InvalidPacket)
        );
    }
    // A claimed payload one octet past the transport ceiling cannot fit.
    const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
    let mut oversized = acl(1, 0, &[1; MAX_PAYLOAD]);
    oversized.bytes[2..4].copy_from_slice(&((MAX_PAYLOAD as u16) + 1).to_le_bytes());
    assert_eq!(
        runner.bridge.enqueue_tx(&oversized),
        Err(BridgeError::InvalidPacket)
    );
    let mut truncated = acl(1, 0, &[1, 2]);
    truncated.len -= 1;
    assert_eq!(
        runner.bridge.enqueue_tx(&truncated),
        Err(BridgeError::InvalidPacket)
    );
    assert!(runner
        .bridge
        .enqueue_tx(&acl(1, 0, &[1; MAX_PAYLOAD]))
        .is_ok());
}

#[test]
fn refused_host_acl_is_counted_and_returns_its_credit() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    assert_eq!(runner.bridge.tx_rejected(), 0);

    // Data_Total_Length one past the advertised buffer: the Host still
    // spent a credit, so the controller must hand it back.
    const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
    let mut oversized = acl(1, 0, &[1; MAX_PAYLOAD]);
    oversized.bytes[2..4].copy_from_slice(&((MAX_PAYLOAD as u16) + 1).to_le_bytes());
    transport::try_send_host_packet(oversized).unwrap();
    for _ in 0..4 {
        runner.pump_once();
    }
    assert_eq!(runner.bridge.tx_rejected(), 1);
    assert!(runner.bridge.take_tx_acl().is_none());
    assert_eq!(
        transport::try_receive_controller_packet()
            .expect("refused ACL owes Number Of Completed Packets")
            .payload(),
        &[0x13, 5, 1, 1, 0, 1, 0]
    );

    // A malformed packet on the live handle gets the same treatment.
    transport::try_send_host_packet(acl(1, 3, &[1])).unwrap();
    for _ in 0..4 {
        runner.pump_once();
    }
    assert_eq!(runner.bridge.tx_rejected(), 2);
    assert_eq!(
        transport::try_receive_controller_packet()
            .expect("refused ACL owes Number Of Completed Packets")
            .payload(),
        &[0x13, 5, 1, 1, 0, 1, 0]
    );

    // The returned credit lets the Host keep sending.
    transport::try_send_host_packet(acl(1, 0, &[7; MAX_PAYLOAD])).unwrap();
    for _ in 0..4 {
        runner.pump_once();
    }
    let tx = runner.bridge.take_tx_acl().expect("legal ACL accepted");
    assert_eq!(tx.len, MAX_PAYLOAD);
    assert!(runner.bridge.ack_tx(tx.tag));
}

#[test]
fn rx_acl_longer_than_one_hci_packet_is_not_acknowledged() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
    // `can_receive_acl` gates the LL ACK, so it must refuse what
    // `receive_acl` would drop.
    assert!(!runner.bridge.can_receive_acl(2, MAX_PAYLOAD + 1));
    // The pre-fix bound (251) sat above the 128-byte transport's 124.
    assert_eq!(
        runner.bridge.can_receive_acl(2, 251),
        transport::HCI_PACKET_CAPACITY >= 4 + 251
    );
    assert_eq!(
        runner
            .bridge
            .receive_acl(2, &std::vec![0x5a; MAX_PAYLOAD + 1]),
        Err(BridgeError::InvalidPacket)
    );
    assert!(runner.bridge.can_receive_acl(2, MAX_PAYLOAD));
    runner
        .bridge
        .receive_acl(2, &std::vec![0x5a; MAX_PAYLOAD])
        .unwrap();
}

#[test]
fn host_reads_buffer_size_and_features() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_le_features([1, 0, 0, 0, 0, 0, 0, 0]);

    pollster::block_on(async {
        inject_cmd(0x2002, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2002,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                ACL_CREDITS,
            ],
        );

        inject_cmd(0x2003, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2003, HCI_SUCCESS, &[1, 0, 0, 0, 0, 0, 0, 0]);
    });
}

#[test]
fn dle_commands_report_the_maximum_and_store_the_suggestion() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x202f, &[]);
        runner.serve_one().await;
        let tx = if cfg!(feature = "ch573-legacy-ll") {
            27
        } else if cfg!(feature = "ll-packet-128") {
            124
        } else if cfg!(feature = "ch592") {
            251
        } else {
            247
        };
        let rx = if cfg!(hci_packet_128) {
            tx.min(124)
        } else {
            tx
        };
        expect_command_complete(0x202f, HCI_SUCCESS, &[tx, 0, 0x48, 0x08, rx, 0, 0x48, 0x08]);

        inject_cmd(0x2060, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2060,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                ACL_CREDITS,
                0,
                0,
                0,
            ],
        );

        inject_cmd(0x2023, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2023, HCI_SUCCESS, &[27, 0, 0x48, 0x01]);

        assert_eq!(runner.suggested_data_length_explicit(), None);
        inject_cmd(0x2024, &[0xf7, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2024, HCI_SUCCESS, &[]);
        assert_eq!(runner.suggested_data_length(), (247, 2120));
        assert_eq!(runner.suggested_data_length_explicit(), Some((247, 2120)));

        // Store the wire-valid suggestion. Each session clamps it to
        // the local TX limit when applying it.
        inject_cmd(0x2024, &[0xfb, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2024, HCI_SUCCESS, &[]);
        assert_eq!(runner.suggested_data_length_explicit(), Some((251, 2120)));
        assert_eq!(runner.suggested_data_length(), (251, 2120));
        // Outside the wire-valid range is still rejected.
        inject_cmd(0x2024, &[0x1a, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2024, HCI_INVALID_PARAMETERS, &[]);
        assert_eq!(runner.suggested_data_length(), (251, 2120));
        inject_cmd(0x2024, &[0xfb, 0, 0x47, 0x01]);
        runner.serve_one().await;
        expect_command_complete(0x2024, HCI_INVALID_PARAMETERS, &[]);
    });
}

#[test]
fn le_set_data_length_queues_a_request_for_a_live_handle() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    pollster::block_on(async {
        inject_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2022, HCI_SUCCESS, &[1, 0]);

        // A second command must not overwrite the queued request.
        inject_cmd(0x2022, &[1, 0, 0x40, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2022, HCI_COMMAND_DISALLOWED, &[1, 0]);

        assert_eq!(runner.take_data_length_request(), Some((247, 2120)));
        assert_eq!(runner.take_data_length_request(), None);

        // Unknown handle.
        inject_cmd(0x2022, &[0xfe, 0x0f, 0xf7, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2022, HCI_UNKNOWN_CONNECTION, &[0xfe, 0x0f]);

        // Out-of-range octets.
        inject_cmd(0x2022, &[1, 0, 0x1a, 0, 0x48, 0x08]);
        runner.serve_one().await;
        expect_command_complete(0x2022, HCI_INVALID_PARAMETERS, &[1, 0]);
        assert_eq!(runner.take_data_length_request(), None);
    });
}

#[test]
#[cfg(not(single_link))]
fn data_length_requests_are_taken_per_link() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);

    inject_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08]);
    assert!(runner.pump_once());
    expect_command_complete(0x2022, HCI_SUCCESS, &[1, 0]);
    inject_cmd(0x2022, &[2, 0, 0xfa, 0, 0x40, 0x06]);
    assert!(runner.pump_once());
    expect_command_complete(0x2022, HCI_SUCCESS, &[2, 0]);

    // Each link keeps its own request; the N=1 entry is slot 0 only.
    assert_eq!(runner.take_data_length_request_on(1), Some((250, 1600)));
    assert_eq!(runner.take_data_length_request(), Some((247, 2120)));
    assert_eq!(runner.take_data_length_request_on(1), None);
    assert_eq!(runner.take_data_length_request_on(5), None);
}

#[test]
fn resolving_list_commands_track_real_entries() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    let mut add = [0u8; 39];
    add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    add[7..23].fill(0x11);
    add[23..39].fill(0x22);

    pollster::block_on(async {
        inject_cmd(0x202a, &[]);
        runner.serve_one().await;
        expect_command_complete(0x202a, HCI_SUCCESS, &[MAX_RESOLVING_LIST as u8]);

        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        assert_eq!(runner.privacy_stats().list_len, 1);

        // Same four parameters: idempotent.
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        assert_eq!(runner.privacy_stats().list_len, 1);

        let mut mode = [0u8; 8];
        mode[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        mode[7] = 1;
        inject_cmd(0x204e, &mode);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_SUCCESS, &[]);
        mode[7] = 2;
        inject_cmd(0x204e, &mode);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_INVALID_PARAMETERS, &[]);
        mode[1] = 9;
        mode[7] = 0;
        inject_cmd(0x204e, &mode);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_UNKNOWN_CONNECTION, &[]);

        // RPA timeout is in seconds: 16 is the minimum, 0 is invalid.
        inject_cmd(0x202e, &[0x10, 0x00]);
        runner.serve_one().await;
        expect_command_complete(0x202e, HCI_SUCCESS, &[]);
        inject_cmd(0x202e, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x202e, HCI_INVALID_PARAMETERS, &[]);

        let mut remove = [0u8; 7];
        remove[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        inject_cmd(0x2028, &remove);
        runner.serve_one().await;
        expect_command_complete(0x2028, HCI_SUCCESS, &[]);
        inject_cmd(0x2028, &remove);
        runner.serve_one().await;
        expect_command_complete(0x2028, HCI_UNKNOWN_CONNECTION, &[]);

        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[2]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_INVALID_PARAMETERS, &[]);
    });
}

#[test]
fn resolving_list_sync_fits_local_irk_seed_and_max_bonds() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x202a, &[]);
        runner.serve_one().await;
        expect_command_complete(0x202a, HCI_SUCCESS, &[MAX_RESOLVING_LIST as u8]);

        // Trouble's full resolving-list sync installs a zero-peer seed for the
        // local IRK before adding up to MAX_BONDS bonded peers.
        let mut seed = [0u8; 39];
        seed[23..39].fill(0x22);
        inject_cmd(0x2027, &seed);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);

        for i in 0..crate::storage::bond::MAX_BONDS as u8 {
            let mut add = [0u8; 39];
            add[1..7].copy_from_slice(&[i + 1, 2, 3, 4, 5, 6]);
            add[7..23].fill(0x10 + i);
            add[23..39].fill(0x22);
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);

            let mut mode = [0u8; 8];
            mode[1..7].copy_from_slice(&[i + 1, 2, 3, 4, 5, 6]);
            mode[7] = 1;
            inject_cmd(0x204e, &mode);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_SUCCESS, &[]);
        }
        assert_eq!(
            runner.privacy_stats().list_len,
            (crate::storage::bond::MAX_BONDS + 1) as u8
        );

        let mut next = crate::storage::bond::MAX_BONDS + 1;
        while next < MAX_RESOLVING_LIST {
            let mut add = [0u8; 39];
            add[1..7].copy_from_slice(&[next as u8 + 1, 2, 3, 4, 5, 6]);
            add[7..23].fill(0x40 + next as u8);
            add[23..39].fill(0x22);
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            next += 1;
        }
        let mut overflow = [0u8; 39];
        overflow[1..7].copy_from_slice(&[0xff, 2, 3, 4, 5, 6]);
        overflow[7..23].fill(0x99);
        overflow[23..39].fill(0x22);
        inject_cmd(0x2027, &overflow);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
    });
}

#[test]
fn reset_clears_privacy_state() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    let mut add = [0u8; 39];
    add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    add[7..23].fill(0x11);
    add[23..39].fill(0x22);
    let fal = [0, 7, 8, 9, 10, 11, 12];

    pollster::block_on(async {
        for (opcode, params) in [(0x2027, &add[..]), (0x202d, &[1u8][..]), (0x2011, &fal[..])] {
            inject_cmd(opcode, params);
            runner.serve_one().await;
            expect_command_complete(opcode, HCI_SUCCESS, &[]);
        }
        let before = runner.privacy_stats();
        assert_eq!(before.list_len, 1);
        assert_ne!(
            before.flags & crate::ll::privacy::flags::RESOLUTION_ENABLED,
            0
        );
        assert_ne!(before.flags & crate::ll::privacy::flags::FAL_NONEMPTY, 0);

        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);

        let after = runner.privacy_stats();
        assert_eq!(after.list_len, 0);
        assert_eq!(
            after.flags
                & (crate::ll::privacy::flags::RESOLUTION_ENABLED
                    | crate::ll::privacy::flags::FAL_NONEMPTY),
            0
        );
    });
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn close_drops_link_state_but_reset_clears_global_configuration() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let fal = [0, 7, 8, 9, 10, 11, 12];

    pollster::block_on(async {
        inject_cmd(0x2011, &fal);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        open(&mut runner);
        let mut ltk = [0u8; 18];
        ltk[0..2].copy_from_slice(&1u16.to_le_bytes());
        ltk[2..].fill(0x33);
        inject_cmd(0x201a, &ltk);
        runner.serve_one().await;
        expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
        runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();

        runner.connection_closed(0x13);
        assert!(!runner.bridge.is_connected());
        assert!(runner.take_ltk_reply().is_none());
        // Global configuration survives a link close.
        assert_ne!(
            runner.privacy_stats().flags & crate::ll::privacy::flags::FAL_NONEMPTY,
            0
        );
        // The closed link's queued ACL must not reach a new link.
        runner.bridge.connected(connection_info()).unwrap();
        assert!(runner.bridge.take_tx_acl().is_none());
        runner.connection_closed(0x14);

        // Flush the close events before the reset reply.
        while runner.pump_once() {}
        while transport::try_receive_controller_packet().is_some() {}
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        assert_eq!(
            runner.privacy_stats().flags & crate::ll::privacy::flags::FAL_NONEMPTY,
            0
        );
    });
}

#[test]
fn resolving_list_edits_are_disallowed_while_active() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    pollster::block_on(async {
        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        runner.ll.adv.enabled = true;
        for (opcode, params) in [
            (0x2027, &[0u8; 39][..]),
            (0x2028, &[0u8; 7][..]),
            (0x2029, &[][..]),
            (0x202d, &[0u8][..]),
        ] {
            inject_cmd(opcode, params);
            runner.serve_one().await;
            expect_command_complete(opcode, HCI_COMMAND_DISALLOWED, &[]);
        }
    });
}

#[test]
fn resolving_list_edits_are_allowed_while_resolution_is_off() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.ll.adv.enabled = true;

    let mut add = [0u8; 39];
    add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    add[7..23].fill(0x11);
    add[23..39].fill(0x22);

    pollster::block_on(async {
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        assert_eq!(runner.privacy_stats().list_len, 1);

        inject_cmd(0x2029, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2029, HCI_SUCCESS, &[]);
        assert_eq!(runner.privacy_stats().list_len, 0);
    });
}

#[test]
fn scan_request_from_a_network_mode_identity_is_ignored() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    let mut add = [0u8; 39];
    add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    add[7..23].fill(0x11);
    add[23..39].fill(0x22);

    pollster::block_on(async {
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);

        assert!(!runner.scan_request_allowed([1, 2, 3, 4, 5, 6], false));
        assert!(runner.scan_request_allowed([9; 6], false));
        assert!(runner.scan_request_allowed([1, 2, 3, 4, 5, 0x46], true));
    });
}

#[test]
fn first_advertising_frame_is_the_local_rpa() {
    // Spec §16.2.11: the offline hard proof is the PDU the RF owner sends,
    // not a sniffer capture. Own type 2 must already advertise an RPA in
    // the very first frame, with no identity-address frame in between.
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    // The Host seeds the local IRK through the default resolving-list entry
    // (zero peer identity), exactly like Trouble's full sync.
    let mut add = [0u8; 39];
    add[23..39].fill(0x22);

    let mut params = [0u8; 15];
    params[0..4].copy_from_slice(&[0x20, 0x00, 0x20, 0x00]);
    params[5] = 2;
    params[13] = 0x07;
    let mut adv = [0u8; 32];
    adv[0] = 3;
    adv[1..4].copy_from_slice(&[0x02, 0x01, 0x06]);

    pollster::block_on(async {
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);

        inject_cmd(0x2006, &params);
        runner.serve_one().await;
        expect_command_complete(0x2006, HCI_SUCCESS, &[]);
        inject_cmd(0x2008, &adv);
        runner.serve_one().await;
        expect_command_complete(0x2008, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);

        let rpa = runner.local_rpa().expect("own type 2 needs a local RPA");
        let mut pdu = [0u8; 40];
        let n = runner.build_adv_pdu(&mut pdu).unwrap();
        assert_eq!(n, 2 + 6 + 3);
        assert_eq!(pdu[0], 0x40);
        assert_eq!(&pdu[2..8], &rpa);
        assert_eq!(rpa[5] & 0xc0, 0x40, "prand top bits must be 01");
        assert_eq!(&pdu[8..11], &[0x02, 0x01, 0x06]);

        let stats = runner.privacy_stats();
        assert_eq!(stats.generations, 1);
        assert!(stats.flags & crate::ll::privacy::flags::ADV_USES_RPA != 0);
        assert_eq!(
            stats.flags & crate::ll::privacy::flags::IDENTITY_FALLBACK,
            0
        );
    });
}

#[test]
fn filter_accept_list_commands_report_real_status() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let mut member = [0u8; 7];
    member[1..7].copy_from_slice(&[7, 7, 7, 7, 7, 7]);

    pollster::block_on(async {
        inject_cmd(0x200f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200f, HCI_SUCCESS, &[MAX_FILTER_ACCEPT_LIST as u8]);

        inject_cmd(0x2011, &member);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        // Adding an existing member is not an error.
        inject_cmd(0x2011, &member);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);

        inject_cmd(0x2012, &member);
        runner.serve_one().await;
        expect_command_complete(0x2012, HCI_SUCCESS, &[]);
        inject_cmd(0x2012, &member);
        runner.serve_one().await;
        expect_command_complete(0x2012, HCI_UNKNOWN_CONNECTION, &[]);

        inject_cmd(0x2011, &member);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        inject_cmd(0x2010, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2010, HCI_SUCCESS, &[]);
    });
}
#[test]
fn filter_accept_list_rejects_bad_lengths_identities_and_overflow() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        for (opcode, params) in [
            (0x200f, &[0u8][..]),
            (0x2010, &[0u8][..]),
            (0x2011, &[0u8; 6][..]),
            (0x2012, &[0u8; 8][..]),
        ] {
            inject_cmd(opcode, params);
            runner.serve_one().await;
            expect_command_complete(opcode, HCI_INVALID_PARAMETERS, &[]);
        }

        // §7.8.16: device addresses only (kinds 0 and 1). A resolvable
        // private address is accepted and matched raw until it rotates.
        inject_cmd(0x2011, &[2, 1, 2, 3, 4, 5, 6]);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2011, &[1, 1, 2, 3, 4, 5, 0x40]);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        inject_cmd(0x2012, &[1, 1, 2, 3, 4, 5, 0x40]);
        runner.serve_one().await;
        expect_command_complete(0x2012, HCI_SUCCESS, &[]);

        for n in 0..MAX_FILTER_ACCEPT_LIST as u8 {
            inject_cmd(0x2011, &[0, n, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        }
        inject_cmd(
            0x2011,
            &[0, MAX_FILTER_ACCEPT_LIST as u8 + 1, 0, 0, 0, 0, 0],
        );
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
    });
}

#[test]
fn advertising_filter_policy_accepts_only_zero_and_two() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let mut params = [0u8; 15];
    params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[13] = 0x07;

    pollster::block_on(async {
        for policy in [0u8, 2] {
            params[14] = policy;
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_SUCCESS, &[]);
            assert_eq!(runner.privacy.filter_policy(), policy);
        }
        for policy in [1u8, 3, 4] {
            params[14] = policy;
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_INVALID_PARAMETERS, &[]);
            // A rejected policy must not disturb the stored one.
            assert_eq!(runner.privacy.filter_policy(), 2);
        }
    });
}

#[test]
fn scan_only_empty_filter_allows_connections_and_rejects_scans() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.require_empty_scan_filter();
    let mut params = [0u8; 15];
    params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[13] = 0x07;
    let peer = [1, 2, 3, 4, 5, 6];
    let add_peer = [0, 1, 2, 3, 4, 5, 6];

    pollster::block_on(async {
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);

        for policy in [0, 2, 3] {
            params[14] = policy;
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_UNSUPPORTED_FEATURE, &[]);
        }

        params[14] = 1;
        inject_cmd(0x2006, &params);
        runner.serve_one().await;
        expect_command_complete(0x2006, HCI_SUCCESS, &[]);

        inject_cmd(0x2011, &add_peer);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
        assert!(!runner.adv_enabled());

        inject_cmd(0x2010, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2010, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        assert!(runner.adv_enabled());
        assert_eq!(runner.privacy.filter_policy(), 1);
        assert!(!runner.scan_request_allowed(peer, false));
        assert!(!runner.scan_request_allowed([1, 2, 3, 4, 5, 0x46], true));
        assert!(runner.admit_connection(peer, false));

        inject_cmd(0x2011, &add_peer);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);

        inject_cmd(0x200a, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn fal_edits_are_disallowed_only_during_filtered_advertising() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let member = [0, 1, 2, 3, 4, 5, 0];
    let mut params = [0u8; 15];
    params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
    params[13] = 0x07;

    pollster::block_on(async {
        params[14] = 0; // unfiltered advertising does not pin the list
        inject_cmd(0x2006, &params);
        runner.serve_one().await;
        expect_command_complete(0x2006, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        inject_cmd(0x2011, &member);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);

        params[14] = 2;
        inject_cmd(0x2006, &params);
        runner.serve_one().await;
        expect_command_complete(0x2006, HCI_SUCCESS, &[]);
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);

        for (opcode, bytes) in [
            (0x2010, &[][..]),
            (0x2011, &member[..]),
            (0x2012, &member[..]),
        ] {
            inject_cmd(opcode, bytes);
            runner.serve_one().await;
            expect_command_complete(opcode, HCI_COMMAND_DISALLOWED, &[]);
        }
        // The size is still readable while advertising.
        inject_cmd(0x200f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200f, HCI_SUCCESS, &[MAX_FILTER_ACCEPT_LIST as u8]);

        inject_cmd(0x200a, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        inject_cmd(0x2010, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2010, HCI_SUCCESS, &[]);
    });
}

#[test]
fn scan_filter_policies_zero_and_one_are_accepted() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let mut params = scan_params();

    pollster::block_on(async {
        for policy in 0u8..=1 {
            params[6] = policy;
            inject_cmd(0x200b, &params);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        }
        assert_eq!(runner.scan_state().filter_policy, 1);
        // Extended policies need feature bit 7; this build lacks it.
        for policy in 2u8..=3 {
            params[6] = policy;
            inject_cmd(0x200b, &params);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_INVALID_PARAMETERS, &[]);
        }
    });
}

#[test]
fn scan_filter_policy_one_uses_the_accept_list() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    let mut params = scan_params();
    params[6] = 1;
    let member = [0u8, 1, 2, 3, 4, 5, 6];

    pollster::block_on(async {
        inject_cmd(0x2011, &member);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        inject_cmd(0x200b, &params);
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);

        // A filtered scanner pins the list (§7.8.15–7.8.17).
        inject_cmd(0x2011, &[0u8, 7, 8, 9, 10, 11, 12]);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);
    });

    let mut dma = [0u8; 8];
    dma[0] = 0x00;
    dma[1] = 6;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Once scanning stops, the list is editable again.
    drain_controller(&mut runner);
    pollster::block_on(async {
        inject_cmd(0x200c, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x2011, &[0u8, 7, 8, 9, 10, 11, 12]);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_SUCCESS, &[]);
    });
}

#[test]
fn directed_adv_is_reported_only_when_targeted() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    // ADV_DIRECT_IND: AdvA public, TargetA = this scanner's random address.
    let mut dma = [0u8; 14];
    dma[0] = 0x01 | 0x80;
    dma[1] = 12;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8..14].copy_from_slice(&[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let payload = packet.payload();
    assert_eq!(payload[2], 0x02);
    assert_eq!(payload[4], 0x01); // ADV_DIRECT_IND
    assert_eq!(payload[12], 0, "directed reports carry no data");

    // Both addresses fit, but directed advertising cannot carry extra data.
    let mut oversized = [0; 15];
    oversized[..14].copy_from_slice(&dma);
    oversized[1] = 13;
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&oversized, true).unwrap(), -40));

    // Another target address is not this scanner.
    dma[13] = 0x22;
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    // Same bytes but a public TargetA does not match a random own address.
    dma[0] = 0x01;
    dma[13] = 0x21;
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
fn directed_adv_rpa_target_needs_local_resolution() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    // Seed the local IRK through the default resolving-list entry.
    let mut add = [0u8; 39];
    add[23..39].fill(0x22);
    let prand = crate::ll::privacy::prand_from([0x12, 0x34, 0x56]).unwrap();
    let rpa = crate::ll::privacy::rpa_from(&[0x22; 16], prand);
    let mut dma = [0u8; 14];
    dma[0] = 0x01 | 0x80;
    dma[1] = 12;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8..14].copy_from_slice(&rpa);

    pollster::block_on(async {
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // A public TargetA is never resolved, even with RPA-like bits.
    dma[0] = 0x01;
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Two unpaired RPAs cannot share a record (§4.7): the AdvA RPA does
    // not resolve, so the TargetA must not be accepted with a global key.
    dma[0] = 0x01 | 0x40 | 0x80;
    dma[2..8].copy_from_slice(&[0x44, 0x55, 0x66, 0x12, 0x34, 0x56]);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    dma[0] = 0x01 | 0x80;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);

    // Resolution off: an RPA TargetA is not this public scanner address.
    drain_controller(&mut runner);
    pollster::block_on(async {
        inject_cmd(0x200c, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
fn rx_backpressure_pb_mapping_and_empty_control_packets() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.bridge.connected(connection_info()).unwrap();
    assert!(!runner.bridge.can_receive_acl(3, 1));
    assert!(!runner.bridge.can_receive_acl(2, 252));
    assert_eq!(
        runner.bridge.receive_acl(3, &[0]),
        Err(BridgeError::InvalidPacket)
    );
    for n in 0..super::super::connection::RX_CAPACITY as u8 {
        assert!(runner.bridge.can_receive_acl(2, 27));
        runner
            .bridge
            .receive_acl(if n == 0 { 2 } else { 1 }, &[n; 27])
            .unwrap();
    }
    assert!(!runner.bridge.can_receive_acl(2, 1));
    assert_eq!(runner.bridge.receive_acl(2, &[9]), Err(BridgeError::Full));
    assert!(runner.bridge.can_receive_acl(1, 0));
    runner.bridge.receive_acl(1, &[]).unwrap();
    assert!(runner.pump_once());
    assert_eq!(
        &transport::try_receive_controller_packet()
            .unwrap()
            .payload()[..3],
        &[0x3e, 19, 1]
    );
    for n in 0..super::super::connection::RX_CAPACITY as u8 {
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        assert_eq!(packet.kind, PacketKind::AclData);
        assert_eq!(packet.bytes[1] >> 4, if n == 0 { 2 } else { 1 });
        assert_eq!(&packet.payload()[4..], &[n; 27]);
    }
    assert!(!runner.pump_once()); // No ACL/credits for empty or control.
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn transport_full_retains_lifecycle_acl_and_command_reply() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    for _ in 0..4 {
        transport::try_send_controller_packet(transport::command_complete_packet(0x1009, 0, &[]))
            .unwrap();
    }
    inject_cmd(0x2003, &[]);
    assert!(runner.pump_once());
    runner.bridge.connected(connection_info()).unwrap();
    runner.bridge.receive_acl(2, &[7]).unwrap();
    assert!(!runner.pump_once());
    for _ in 0..4 {
        transport::try_receive_controller_packet().unwrap();
    }
    assert!(runner.pump_once());
    expect_command_complete(0x2003, 0, &[0; 8]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet().unwrap().bytes[0],
        0x3e
    );
    assert_eq!(
        transport::try_receive_controller_packet().unwrap().kind,
        PacketKind::AclData
    );
}

#[test]
fn disconnect_status_precedes_completion_and_old_epoch_cannot_ack() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
    let old = runner.bridge.take_tx_acl().unwrap().tag;
    inject_cmd(0x0406, &[2, 0, 0x13]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 2, 1, 6, 4]
    );
    assert!(runner.bridge.take_radio_request().is_none());
    inject_cmd(0x0406, &[1, 0, 0x13]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 6, 4]
    );
    assert_eq!(
        runner.bridge.take_radio_request(),
        Some(super::super::connection::RadioRequest::Disconnect { reason: 0x13 })
    );
    assert!(!runner.pump_once()); // Completion waits for actual RF teardown.
    runner.bridge.disconnected(0x16);
    runner.bridge.connected(connection_info()).unwrap();
    assert!(!runner.bridge.ack_tx(old));
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[5, 4, 0, 1, 0, 0x16]
    );
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet().unwrap().bytes[0],
        0x3e
    );
    assert!(!runner.pump_once());
}

#[test]
fn connected_reset_waits_for_rf_and_preserves_next_command() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
    let old = runner.bridge.take_tx_acl().unwrap().tag;
    runner.bridge.receive_acl(2, &[9]).unwrap();
    // RX may be published first; Reset must remove it before reusing handle.
    assert!(runner.pump_once());
    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    assert_eq!(
        runner.bridge.take_radio_request(),
        Some(super::super::connection::RadioRequest::Reset)
    );
    inject_cmd(0x1009, &[]);
    assert!(!runner.pump_once());
    runner.bridge.reset_finished();
    assert!(transport::try_receive_controller_packet().is_none());
    // The same pump completes Reset and dispatches the command queued
    // behind it; both replies are now in the channel.
    assert!(runner.pump_once());
    expect_command_complete(0x0c03, 0, &[]);
    expect_command_complete(0x1009, 0, &DEFAULT_BD_ADDR);
    assert!(!runner.bridge.ack_tx(old));
    assert!(!runner.bridge.is_connected());
    open(&mut runner);
    assert!(!runner.pump_once());
}

#[test]
fn failed_reset_answers_the_host_and_keeps_the_link_reportable() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    // No pending Reset: nothing to fail.
    runner.reset_failed(0x03);
    assert!(!runner.host_event_pending());

    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    assert_eq!(
        runner.bridge.take_radio_request(),
        Some(super::super::connection::RadioRequest::Reset)
    );
    assert!(runner.reset_pending());

    // The RF owner could not stop the radio.
    runner.reset_failed(0x03);
    assert!(!runner.reset_pending());
    assert!(runner.host_event_pending());
    assert!(runner.pump_once());
    expect_command_complete(0x0c03, 0x03, &[]);
    assert!(!runner.host_event_pending());
    assert!(runner.bridge.is_connected(), "the link was left as it was");

    // The link end is still reported afterwards, not swallowed by `resetting`.
    runner.connection_closed(0x1f);
    assert!(runner.host_event_pending());
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[5, 4, 0, 1, 0, 0x1f]
    );
    assert!(!runner.host_event_pending());
}

#[test]
fn a_reset_accepted_as_the_link_closes_is_still_answered() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    assert!(runner.reset_pending());

    // The budget cap (or a supervision timeout) closes the link before the
    // LL collects the Reset request.
    runner.connection_closed(0x16);
    assert!(runner.pump_once());
    expect_command_complete(0x0c03, 0x00, &[]);
    assert!(!runner.reset_pending());
    assert!(!runner.bridge.is_connected());
    assert!(!runner.host_event_pending());
}

#[test]
fn a_host_disconnect_is_refused_once_the_terminate_reason_is_fixed() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    runner.bridge.terminate_committed();
    inject_cmd(0x0406, &[1, 0, 0x14]);
    assert!(runner.pump_once());
    expect_command_status(0x0406, 0x0c);
    assert_eq!(
        runner.bridge.take_disconnect_request(),
        None,
        "the refused request is not handed to the LL"
    );
}

#[test]
fn an_accepted_disconnect_can_be_collected_but_a_reset_cannot() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    inject_cmd(0x0406, &[1, 0, 0x14]);
    assert!(runner.pump_once());
    expect_command_status(0x0406, 0x00);
    assert_eq!(runner.bridge.take_disconnect_request(), Some(0x14));
    assert_eq!(runner.bridge.take_disconnect_request(), None);
}

#[test]
fn a_reset_request_stays_queued_when_the_ll_asks_for_a_disconnect() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    assert_eq!(runner.bridge.take_disconnect_request(), None);
    assert_eq!(
        runner.bridge.take_radio_request(),
        Some(super::super::connection::RadioRequest::Reset)
    );
}

#[test]
fn a_reset_after_an_unconfirmed_stop_fails_and_keeps_the_disconnect_event() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    // The radio stop is unconfirmed and the Host is not reading, so the
    // Disconnection Complete stays queued in the bridge.
    runner.unconfirmed_stop(0x1f, 0x03);
    while transport::try_send_controller_packet(transport::command_complete_packet(0x0000, 0, &[]))
        .is_ok()
    {}
    assert!(runner.host_event_pending());

    // A new Reset must not take the idle path: that would drop the event
    // and answer success while the radio may still run.
    inject_cmd(0x0c03, &[]);
    runner.pump_once();
    assert!(!runner.reset_pending());
    assert!(runner.host_event_pending(), "event and reply still queued");

    let mut packets = std::vec::Vec::new();
    for _ in 0..8 {
        while let Some(p) = transport::try_receive_controller_packet() {
            packets.push(p.payload().to_vec());
        }
        runner.pump_once();
    }
    assert!(!runner.host_event_pending());
    let fail = std::vec![0x0e, 4, 1, 0x03, 0x0c, 0x03];
    let disc = std::vec![5, 4, 0, 1, 0, 0x1f];
    assert!(
        packets.contains(&fail),
        "Reset answered with Hardware Failure"
    );
    assert!(packets.contains(&disc), "Disconnection Complete was kept");

    // Once the RF owner confirms the stop, Reset works again.
    runner.radio_stop_confirmed();
    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    expect_command_complete(0x0c03, 0x00, &[]);
}

#[test]
fn data_length_change_reports_the_negotiated_values() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    // The default mask enables subevents 1..=5; a Host that wants Data
    // Length Change sets bit 6.
    runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 6));
    runner
        .bridge
        .data_length_change(247, 2120, 132, 1120)
        .unwrap();
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x3e, 11, 7, 1, 0, 0xf7, 0, 0x48, 0x08, 0x84, 0, 0x60, 0x04]
    );
    // Masked-off subevent is dropped.
    runner.bridge.set_masks(u64::MAX, 0x1f & !(1 << 6));
    runner
        .bridge
        .data_length_change(247, 2120, 247, 2120)
        .unwrap();
    assert!(!runner.pump_once());
}

#[test]
fn le_set_phy_queues_one_procedure_and_reports_completion() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_le_features(crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_2M_PHY,
    ]));
    open(&mut runner);
    runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 11));
    // handle 1, all_phys 0, TX 2M, RX 2M, options 0.
    inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), Some((2, 2)));
    // A second command cannot overwrite the live procedure.
    inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0x0c, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), None);
    // The LL owner completes it; LE Read PHY reports the new codes.
    assert!(runner.phy_update_complete_on(1, 0, 2, 2));
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x3e, 6, 0x0c, 0, 1, 0, 2, 2]
    );
    inject_cmd(0x2030, &[1, 0]);
    assert!(runner.pump_once());
    expect_command_complete(0x2030, 0, &[1, 0, 2, 2]);
    // The procedure is done, so another request is accepted.
    inject_cmd(0x2032, &[1, 0, 0, 0x01, 0x01, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 0x32, 0x20]
    );
}

#[test]
fn le_set_phy_requires_the_2m_feature_bit() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0x11, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), None);
}

#[test]
fn le_phy_commands_validate_masks_and_the_handle() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_le_features(crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_2M_PHY,
    ]));
    open(&mut runner);
    runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 11));

    // Unknown handle: Read PHY echoes it, Set PHY reports 0x02.
    inject_cmd(0x2030, &[9, 0]);
    assert!(runner.pump_once());
    expect_command_complete(0x2030, 0x02, &[9, 0]);
    inject_cmd(0x2032, &[9, 0, 0, 0x02, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0x02, 1, 0x32, 0x20]
    );
    // Coded PHY in the mask is unsupported (Core 5.4 7.8.49: 0x11).
    inject_cmd(0x2032, &[1, 0, 0, 0x04, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0x11, 1, 0x32, 0x20]
    );
    // A Coded coding preference is legal even without Coded in the masks
    // (Core 5.4 7.8.49); reserved option bits are invalid parameters.
    inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0x01, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), Some((2, 2)));
    // End that procedure before the next command; its event is masked.
    runner.bridge.set_masks(u64::MAX, 0x7ff & !(1 << 11));
    runner.bridge.phy_update_complete(0, 2, 2).unwrap();
    inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0x04, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0x12, 1, 0x32, 0x20]
    );
    // Set Default PHY: a zero mask without "no preference" is unsupported.
    inject_cmd(0x2031, &[0, 0, 0x02]);
    assert!(runner.pump_once());
    expect_command_complete(0x2031, 0x11, &[]);
    // A 2M default must not leak into a Set PHY "no preference"
    // direction: that covers every PHY the controller supports.
    inject_cmd(0x2031, &[0, 0x02, 0x02]);
    assert!(runner.pump_once());
    expect_command_complete(0x2031, 0, &[]);
    inject_cmd(0x2032, &[1, 0, 0x01, 0, 0x02, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), Some((0x03, 0x02)));
    runner.bridge.set_masks(u64::MAX, 0x7ff & !(1 << 11));
    runner.bridge.phy_update_complete(0, 2, 2).unwrap();

    // Both directions "no preference": no procedure, current PHYs reported.
    inject_cmd(0x2032, &[1, 0, 0x03, 0, 0, 0, 0]);
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x0f, 4, 0, 1, 0x32, 0x20]
    );
    assert_eq!(runner.bridge.take_phy_request(), None);
    // The completion event was masked off, so it is not queued.
    assert!(!runner.pump_once());
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn update_mask_and_lifecycle_slots_remain_bounded() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    runner.bridge.connection_updated(0, 30, 1, 300).unwrap();
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x3e, 10, 3, 0, 1, 0, 30, 0, 1, 0, 44, 1]
    );
    inject_cmd(0x2001, &[0; 8]);
    assert!(runner.pump_once());
    expect_command_complete(0x2001, 0, &[]);
    runner.bridge.connection_updated(0, 32, 0, 300).unwrap();
    assert!(!runner.pump_once());
    runner.bridge.set_masks(u64::MAX, 0x1f);
    for _ in 0..15 {
        runner.bridge.connection_updated(0, 32, 0, 300).unwrap();
    }
    assert_eq!(
        runner.bridge.connection_updated(0, 32, 0, 300),
        Err(BridgeError::Full)
    );
    runner.bridge.disconnected(0x08); // Reserved slot, even with fifteen updates.
    assert!(!runner.bridge.is_connected());
    assert_eq!(
        runner.bridge.connected(connection_info()),
        Err(BridgeError::Full)
    );
    for _ in 0..15 {
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet().unwrap().bytes[0],
            0x3e
        );
    }
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet().unwrap().bytes[0],
        5
    );
}

#[test]
fn stale_full_input_cannot_cross_handle_reuse() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    for _ in 0..ACL_CREDITS {
        runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
    }
    transport::try_send_host_packet(acl(1, 0, &[99])).unwrap();
    assert!(!runner.pump_once());
    runner.bridge.disconnected(0x13);
    runner.bridge.connected(connection_info()).unwrap();
    for _ in 0..2 {
        assert!(runner.pump_once());
        transport::try_receive_controller_packet().unwrap();
    }
    runner.pump_once();
    assert!(runner.bridge.take_tx_acl().is_none());
}

fn scoped_cmd(opcode: u16, params: &[u8], key: transport::LinkKey) -> Packet {
    let mut bytes = [0u8; transport::HCI_PACKET_CAPACITY];
    bytes[0..2].copy_from_slice(&opcode.to_le_bytes());
    bytes[2] = params.len() as u8;
    bytes[3..3 + params.len()].copy_from_slice(params);
    let packet = Packet::from_bytes(PacketKind::Cmd, &bytes[..3 + params.len()]).unwrap();
    transport::try_send_host_packet_scoped(
        packet,
        transport::PacketScope::Connection { handle: 1, key },
    )
    .unwrap();
    packet
}

fn reopen_with_a_new_generation(runner: &mut SoftRunner) -> transport::LinkKey {
    let old = runner.bridge.link_key();
    runner.bridge.disconnected(0x13);
    assert!(runner.pump_once());
    transport::try_receive_controller_packet().unwrap();
    runner.bridge.connected(connection_info()).unwrap();
    assert!(runner.pump_once());
    transport::try_receive_controller_packet().unwrap();
    assert_ne!(old, runner.bridge.link_key());
    old
}

#[test]
fn stale_ltk_reply_is_answered_not_applied_after_handle_reuse() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    let old = reopen_with_a_new_generation(&mut runner);

    let mut params = [0u8; 18];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x5a; 16]);
    scoped_cmd(0x201a, &params, old);
    assert!(runner.pump_once());
    // §4.5: the handle follows Status even on an error response.
    expect_command_complete(0x201a, HCI_UNKNOWN_CONNECTION, &[1, 0]);
    assert!(runner.ltk_reply.iter().all(Option::is_none));
}

#[test]
fn stale_disconnect_and_set_data_length_keep_their_response_shape() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    let old = reopen_with_a_new_generation(&mut runner);

    scoped_cmd(0x0406, &[1, 0, 0x13], old);
    assert!(runner.pump_once());
    expect_command_status(0x0406, HCI_UNKNOWN_CONNECTION);
    assert!(runner.bridge.take_radio_request().is_none());

    scoped_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08], old);
    assert!(runner.pump_once());
    expect_command_complete(0x2022, HCI_UNKNOWN_CONNECTION, &[1, 0]);
    assert!(runner.bridge.take_data_length_request().is_none());
}

struct FlagWaker(core::sync::atomic::AtomicBool);

impl std::task::Wake for FlagWaker {
    fn wake(self: std::sync::Arc<Self>) {
        self.0.store(true, core::sync::atomic::Ordering::SeqCst);
    }

    fn wake_by_ref(self: &std::sync::Arc<Self>) {
        self.0.store(true, core::sync::atomic::Ordering::SeqCst);
    }
}

#[test]
fn backpressured_transport_disconnect_is_rejected_after_handle_reuse() {
    use bt_hci::transport::Transport as _;
    use core::future::Future;
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::task::{Context, Poll, Waker};
    use std::sync::Arc;

    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    let old = runner.bridge.link_key();

    // Fill the single-slot Host->Controller channel before polling Disconnect.
    inject_cmd(0x1009, &[]);

    let transport = transport::HciTransport::new();
    let cmd = bt_hci::cmd::link_control::Disconnect::new(
        bt_hci::param::ConnHandle::new(1),
        bt_hci::param::DisconnectReason::AuthenticationFailure,
    );
    let woken = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&woken));
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(transport.write(&cmd));
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
    assert!(!woken.0.load(Ordering::SeqCst));

    // Close the original link and reuse handle 1 with a new generation while
    // Disconnect is still waiting for channel capacity.
    runner.bridge.disconnected(0x13);
    runner.bridge.connected(connection_info()).unwrap();
    assert_ne!(old, runner.bridge.link_key());

    // Pump out the lifecycle events and queued Read_BD_ADDR to free the slot.
    let mut saw_read_bd_addr = false;
    while runner.pump_once() {
        while let Some(ev) = transport::try_receive_controller_packet() {
            let p = ev.payload();
            if p.len() >= 5 && p[0] == 0x0e && u16::from_le_bytes([p[3], p[4]]) == 0x1009 {
                saw_read_bd_addr = true;
            }
        }
    }
    assert!(saw_read_bd_addr);
    assert!(woken.0.load(Ordering::SeqCst));

    // The retried Disconnect still carries generation 1, so SoftRunner rejects
    // it with Unknown Connection Identifier and leaves the new link connected.
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    assert!(runner.pump_once());
    expect_command_status(0x0406, HCI_UNKNOWN_CONNECTION);
    assert!(runner.bridge.is_connected());
    assert!(runner.bridge.take_radio_request().is_none());
}

#[test]
fn backpressured_transport_acl_is_dropped_after_handle_reuse() {
    use bt_hci::data::{AclBroadcastFlag, AclPacket, AclPacketBoundary};
    use bt_hci::transport::Transport as _;
    use core::future::Future;
    use core::sync::atomic::{AtomicBool, Ordering};
    use core::task::{Context, Poll, Waker};
    use std::sync::Arc;

    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    let old = runner.bridge.link_key();

    // Fill the single-slot Host->Controller channel before polling ACL write.
    inject_cmd(0x1009, &[]);

    let transport = transport::HciTransport::new();
    let acl_pkt = AclPacket::new(
        bt_hci::param::ConnHandle::new(1),
        AclPacketBoundary::FirstNonFlushable,
        AclBroadcastFlag::PointToPoint,
        &[0xde, 0xad, 0xbe, 0xef],
    );
    let woken = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&woken));
    let mut cx = Context::from_waker(&waker);
    let mut fut = core::pin::pin!(transport.write(&acl_pkt));
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Pending);
    assert!(!woken.0.load(Ordering::SeqCst));

    // Close the original link and reuse handle 1 with a new generation while
    // the ACL write is still waiting for channel capacity.
    runner.bridge.disconnected(0x13);
    runner.bridge.connected(connection_info()).unwrap();
    assert_ne!(old, runner.bridge.link_key());

    while runner.pump_once() {
        while transport::try_receive_controller_packet().is_some() {}
    }
    assert!(woken.0.load(Ordering::SeqCst));

    // The retried ACL still carries generation 1, so SoftRunner drops it
    // instead of queueing it onto the replacement link.
    assert_eq!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(())));
    assert!(runner.pump_once());
    assert!(runner.bridge.is_connected());
    assert!(runner.bridge.take_tx_acl().is_none());
    assert_eq!(runner.bridge.tx_outstanding(), 0);
    assert!(transport::try_receive_controller_packet().is_none());
}

#[test]
fn le_read_buffer_size() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // The Host segments to this value, so the controller must accept it:
    // a 4-octet header plus the payload fits one HCI packet.
    assert!(4 + usize::from(ACL_DATA_PACKET_LENGTH) <= transport::HCI_PACKET_CAPACITY);
    assert!(usize::from(ACL_DATA_PACKET_LENGTH) <= 251);
    if transport::HCI_PACKET_CAPACITY == 128 {
        assert_eq!(ACL_DATA_PACKET_LENGTH, 124);
    } else {
        assert_eq!(ACL_DATA_PACKET_LENGTH, 251);
    }

    pollster::block_on(async {
        inject_cmd(0x2002, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2002,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                ACL_CREDITS,
            ],
        );
        inject_cmd(0x2060, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2060,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                ACL_CREDITS,
                0,
                0,
                0,
            ],
        );
    });
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn acl_credits_report_cap_rejects_values_above_the_pool() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // X3 decision A: a two-link owner halves the report; the pool itself
    // stays at `connection::ACL_CREDITS`, so a larger ask is refused.
    runner.set_acl_credits_report(2);

    pollster::block_on(async {
        inject_cmd(0x2002, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2002,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                2,
            ],
        );

        runner.set_acl_credits_report(super::super::connection::ACL_CREDITS as u8 + 1);
        inject_cmd(0x2002, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2002,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                2,
            ],
        );
    });
}

fn expect_command_status(opcode: u16, status: u8) {
    let packet = transport::try_receive_controller_packet().expect("missing CS");
    assert_eq!(packet.kind, PacketKind::Event);
    let payload = packet.payload();
    assert_eq!(payload[0], 0x0f);
    assert_eq!(payload[1], 4);
    assert_eq!(payload[2], status);
    assert_eq!(payload[3], 1);
    assert_eq!(u16::from_le_bytes([payload[4], payload[5]]), opcode);
}

fn scan_params() -> [u8; 7] {
    // Passive, 30 ms interval, 15 ms window, random own address, no filter.
    [0, 0x30, 0x00, 0x18, 0x00, 1, 0]
}

fn create_params(peer: [u8; 6]) -> [u8; 25] {
    let mut params = [0u8; 25];
    params[0..2].copy_from_slice(&0x0030u16.to_le_bytes());
    params[2..4].copy_from_slice(&0x0018u16.to_le_bytes());
    params[5] = 1;
    params[6..12].copy_from_slice(&peer);
    params[12] = 1;
    params[13..15].copy_from_slice(&24u16.to_le_bytes());
    params[15..17].copy_from_slice(&24u16.to_le_bytes());
    params[19..21].copy_from_slice(&200u16.to_le_bytes());
    params
}

#[test]
fn scan_reports_exclude_adv_a_and_encode_rssi() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);

        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.scan_state().enabled);

    // ADV_IND with AdvA 06:05:04:03:02:01 and one local-name AD field.
    let mut dma = [0u8; 2 + 6 + 11];
    dma[0] = 0x00; // ADV_IND, public TxAdd
    dma[1] = 17;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8] = 10;
    dma[9] = 0x09;
    dma[10..19].copy_from_slice(b"wch585-c1");
    let pdu = ll_scan::Pdu::parse(&dma, true).unwrap();
    assert!(runner.push_adv_report(&pdu, -42));

    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let payload = packet.payload();
    assert_eq!(payload[0], 0x3e);
    assert_eq!(payload[2], 0x02);
    assert_eq!(payload[3], 1);
    assert_eq!(payload[4], 0x00); // ADV_IND
    assert_eq!(payload[5], 0); // public address
    assert_eq!(&payload[6..12], &[1, 2, 3, 4, 5, 6]);
    assert_eq!(payload[12], 11); // AdvA removed
    assert_eq!(&payload[13..24], &dma[8..19]);
    assert_eq!(payload[24], (-42i8) as u8);
}

#[path = "../../../examples/ch58x-common/initiate.rs"]
mod ch585_initiate;

#[path = "../../../examples/ch585-trouble-gatt/src/reconnect.rs"]
mod ch585_reconnect;

#[test]
fn ch585_cp_directed_report_selects_only_a_known_bond_without_ad_data() {
    use crate::storage::bond::PersistedBond;
    use ch585_reconnect::directed_identity;

    let mut bond = PersistedBond::empty();
    let peer = [1, 2, 3, 4, 5, 0xc6];
    bond.address = [0xc6, 5, 4, 3, 2, 1];
    for kind in [0, 1] {
        bond.address_kind = kind;
        bond.is_bonded = false;
        assert_eq!(directed_identity(kind, peer, &[bond]), None);
        bond.is_bonded = true;
        for reported in [kind, kind + 2] {
            assert_eq!(
                directed_identity(reported, peer, &[bond]),
                Some((kind, peer))
            );
            assert_eq!(directed_identity(reported ^ 1, peer, &[bond]), None);
            assert_eq!(directed_identity(reported, [0xc3; 6], &[bond]), None);
        }
    }
}

#[test]
fn ch585_cp_directed_report_resolves_only_bonded_peer_irks() {
    use crate::ll::privacy::rpa_from;
    use crate::storage::bond::PersistedBond;
    use ch585_reconnect::directed_identity;

    let mut record = PersistedBond::empty();
    let irk = [0x37; 16];
    let rpa = rpa_from(&irk, [1, 2, 0x43]);
    record.address_kind = 1;
    record.address = [0xc1, 2, 3, 4, 5, 6];
    record.irk = Some(irk);
    assert_eq!(directed_identity(1, rpa, &[record]), None);
    record.is_bonded = true;
    assert_eq!(directed_identity(0, rpa, &[record]), None);
    assert_eq!(
        directed_identity(1, rpa, &[record]),
        Some((1, [6, 5, 4, 3, 2, 0xc1]))
    );
    record.irk = Some([0x38; 16]);
    assert_eq!(directed_identity(1, rpa, &[record]), None);
}

fn ch585_directed(header: u8, peer: [u8; 6], target: [u8; 6]) -> [u8; 14] {
    let mut frame = [0; 14];
    frame[0] = header | 0x01;
    frame[1] = 12;
    frame[2..8].copy_from_slice(&peer);
    frame[8..].copy_from_slice(&target);
    frame
}

#[test]
fn ch585_directed_wakeup_checks_both_addresses_before_patching_connect_ind() {
    let _guard = test_lock();
    let own = [0xc1; 6];
    let peer = [0xc2; 6];
    let other = [0xc3; 6];
    for policy in [0, 1] {
        for own_random in [false, true] {
            let mut soft = SoftRunner::new();
            soft.set_random_addr(own);
            soft.set_bd_addr(own);
            soft.privacy.fal_add(1, peer).unwrap();
            let mut cmd = create_params(if policy == 0 { peer } else { other });
            cmd[4] = policy;
            cmd[12] = u8::from(own_random);
            assert_eq!(soft.create_connection(&cmd), HCI_SUCCESS);
            let mut targets = ch585_initiate::Targets::new(&soft, &soft.pending_connect().unwrap());
            let mut params = crate::ll::link::tests::params();
            let mut ind = [0; 36];
            params.build_connect_ind(&mut ind, own, own_random).unwrap();
            let original = (ind, params);
            let header = 0x60 | (cmd[12] << 7);
            let valid = ch585_directed(header, peer, own);
            let mut malformed = valid;
            malformed[1] = 11;
            let mut oversized = [0; 15];
            oversized[..14].copy_from_slice(&valid);
            oversized[1] = 13;
            for bad in [
                &ch585_directed(header, other, own)[..],
                &ch585_directed(header, peer, other),
                &ch585_directed(header ^ 0x80, peer, own),
                &ch585_directed(header ^ 0x40, peer, own),
                &valid[..13],
                &malformed,
                &oversized,
            ] {
                targets.observe(&mut soft, bad, |_| None);
                assert!(!targets.select(bad, &mut ind, &mut params));
                assert_eq!((ind, params), original);
            }
            assert!(targets.select(&valid, &mut ind, &mut params));
            assert_eq!(ind[2..8], own);
            assert_eq!(ind[8..14], peer);
            assert_eq!(ind[0] & 0xe0, 0xa0 | (cmd[12] << 6));
            assert!(params.peer_random && params.chsel);
            assert_eq!(params.peer_addr, peer);
        }
    }
}

#[test]
fn ch585_directed_wakeup_pairs_local_rpa_with_the_accepted_advertiser() {
    use crate::ll::privacy::{rpa_from, ResolvingEntry};
    let _guard = test_lock();
    let mut soft = SoftRunner::new();
    let own = [0xc1; 6];
    let peer = [0xc2; 6];
    let other = [0xc3; 6];
    soft.set_random_addr(own);
    for (identity, irk, local) in [(peer, 0x11, 0x33), (other, 0x22, 0)] {
        soft.privacy
            .add(ResolvingEntry {
                peer_kind: 1,
                peer_address: identity,
                peer_irk: [irk; 16],
                local_irk: [local; 16],
                privacy_mode: 0,
            })
            .unwrap();
        soft.privacy.fal_add(1, identity).unwrap();
    }
    soft.privacy.set_enabled(true);
    let current = rpa_from(&[0x11; 16], [1, 2, 0x43]);
    let another = rpa_from(&[0x22; 16], [3, 4, 0x45]);
    let target = rpa_from(&[0x33; 16], [5, 6, 0x47]);
    let wrong = rpa_from(&[0x44; 16], [5, 6, 0x47]);
    let mut cmd = create_params(other);
    cmd[4] = 1;
    assert_eq!(soft.create_connection(&cmd), HCI_SUCCESS);
    let mut targets = ch585_initiate::Targets::new(&soft, &soft.pending_connect().unwrap());
    let mut params = crate::ll::link::tests::params();
    let mut ind = [0; 36];
    params.build_connect_ind(&mut ind, own, true).unwrap();
    let valid = ch585_directed(0xc0, current, target);
    assert!(!targets.select(&valid, &mut ind, &mut params));
    targets.observe(&mut soft, &valid, |_| None);
    for bad in [
        ch585_directed(0xc0, peer, target),
        ch585_directed(0xc0, current, wrong),
        ch585_directed(0x40, current, target),
        ch585_directed(0xc0, another, target),
        ch585_directed(0x80, current, target),
    ] {
        targets.observe(&mut soft, &bad, |_| None);
        assert!(!targets.select(&bad, &mut ind, &mut params));
    }
    assert!(targets.select(&valid, &mut ind, &mut params));
    assert_eq!(targets.resolved_identity(&params), Some((1, peer)));
    assert_eq!(ind[2..8], own);
    assert_eq!(ind[8..14], current);
    let rotated = rpa_from(&[0x11; 16], [7, 8, 0x49]);
    let next = ch585_directed(0xc0, rotated, target);
    assert!(!targets.select(&next, &mut ind, &mut params));
    targets.observe(&mut soft, &next, |_| None);
    assert!(!targets.select(&valid, &mut ind, &mut params));
    assert!(targets.select(&next, &mut ind, &mut params));
    assert_eq!(ind[8..14], rotated);
}

#[test]
fn ch585_standalone_and_cp_initiate_from_a_resolved_report_after_rpa_rotation() {
    use crate::ll::privacy::rpa_from;

    let _guard = test_lock();
    for kind in [0, 1] {
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let own = [0xc1; 6];
        runner.set_random_addr(own);
        let identity = [0xc2; 6];
        let irk = [0x23; 16];
        let before = rpa_from(&irk, [1, 2, 0x43]);
        let current = rpa_from(&irk, [4, 5, 0x46]);
        let other_irk = [0x31; 16];
        let other = rpa_from(&other_irk, [7, 8, 0x49]);
        let adv = |address: [u8; 6]| {
            let mut frame = [0x40, 6, 0, 0, 0, 0, 0, 0];
            frame[2..].copy_from_slice(&address);
            frame
        };

        let mut entry = [0; 39];
        entry[0] = kind;
        entry[1..7].copy_from_slice(&identity);
        entry[7..23].copy_from_slice(&irk);
        // Another known peer has the same address bytes but the opposite type.
        let mut unrelated = entry;
        unrelated[0] = kind ^ 1;
        unrelated[7..23].copy_from_slice(&other_irk);
        for (opcode, data) in [
            (0x2027, &entry[..]),
            (0x2027, &unrelated),
            (0x202d, &[1]),
            (0x200b, &scan_params()),
            (0x200c, &[1, 0]),
        ] {
            inject_cmd(opcode, data);
            pollster::block_on(runner.serve_one());
            expect_command_complete(opcode, HCI_SUCCESS, &[]);
        }

        assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&adv(before), true).unwrap(), -41));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let report = packet.payload();
        assert_eq!(report[2], 0x02);
        assert_eq!(report[5], kind + 2);
        assert_eq!(&report[6..12], &identity);
        inject_cmd(0x200c, &[0, 0]);
        pollster::block_on(runner.serve_one());
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);

        let mut command = create_params(report[6..12].try_into().unwrap());
        command[5] = report[5];
        inject_cmd(0x200d, &command);
        pollster::block_on(runner.serve_one());
        expect_command_status(0x200d, HCI_SUCCESS);
        let request = runner.pending_connect().unwrap();
        assert_eq!(request.peer_random, kind == 1);
        assert_eq!(request.peer_addr, identity);

        let mut targets = ch585_initiate::Targets::new(&runner, &request);
        let mut params = crate::ll::link::tests::params();
        params.peer_addr = request.peer_addr;
        params.peer_random = request.peer_random;
        let mut ind = [0; 36];
        params.build_connect_ind(&mut ind, own, true).unwrap();
        let mut raw = adv(identity);
        raw[0] = kind << 6;
        assert!(!targets.select(&raw, &mut ind, &mut params));
        for address in [current, other] {
            assert!(!targets.select(&adv(address), &mut ind, &mut params));
            targets.observe(&mut runner, &adv(address), |_| None);
        }
        let mut public = adv(current);
        public[0] = 0;
        assert!(!targets.select(&public, &mut ind, &mut params));
        assert!(!targets.select(&adv(other), &mut ind, &mut params));
        assert!(!targets.select(&adv(before), &mut ind, &mut params));
        assert!(targets.select(&adv(current), &mut ind, &mut params));
        assert_eq!(&ind[8..14], &current);
        assert_ne!(ind[0] & 0x80, 0);
        assert_eq!(params.peer_addr, current);
        assert_eq!(targets.resolved_identity(&params), Some((kind, identity)));
        assert!(params.peer_random);

        // A further rotation replaces the per-peer cache, even on a retry
        // that reuses the same CONNECT_IND buffer.
        let next = rpa_from(&irk, [10, 11, 0x4c]);
        targets.observe(&mut runner, &adv(next), |_| None);
        assert!(!targets.select(&adv(current), &mut ind, &mut params));
        assert!(targets.select(&adv(next), &mut ind, &mut params));
        assert_eq!(&ind[8..14], &next);

        // Device privacy mode allows raw identities again. No new request
        // is needed to observe a Host privacy-mode update between windows.
        runner.privacy.set_mode(kind, identity, 1).unwrap();
        targets.refresh_privacy(&runner);
        assert!(targets.select(&raw, &mut ind, &mut params));
        assert_eq!(&ind[8..14], &identity);
        assert_eq!(params.peer_random, kind == 1);
        assert_eq!(targets.resolved_identity(&params), None);
    }
}

#[test]
fn ch585_cp_bond_fallback_is_scoped_to_filtered_initiation() {
    let _guard = test_lock();
    let mut runner = SoftRunner::new();
    let own = [0xc1; 6];
    runner.set_random_addr(own);
    let identity = [0xc2; 6];
    runner.privacy.fal_add(1, identity).unwrap();
    let rpa = crate::ll::privacy::rpa_from(&[0x23; 16], [4, 5, 0x46]);
    let mut adv = [0x60, 6, 0, 0, 0, 0, 0, 0];
    adv[2..].copy_from_slice(&rpa);
    let mut params = crate::ll::link::tests::params();
    let mut ind = [0; 36];
    params.build_connect_ind(&mut ind, own, true).unwrap();

    // A boot bond cannot override disabled controller resolution for a
    // direct request, even when its identity is also on the accept list.
    let mut command = create_params(identity);
    command[5] = 3;
    assert_eq!(runner.create_connection(&command), HCI_SUCCESS);
    let mut direct = ch585_initiate::Targets::new(&runner, &runner.pending_connect().unwrap());
    direct.observe(&mut runner, &adv, |_| panic!("unexpected bond lookup"));
    assert!(!direct.select(&adv, &mut ind, &mut params));
    runner.clear_pending_connect();

    command[4] = 1;
    command[6..12].fill(0);
    assert_eq!(runner.create_connection(&command), HCI_SUCCESS);
    let mut filtered = ch585_initiate::Targets::new(&runner, &runner.pending_connect().unwrap());
    filtered.observe(&mut runner, &adv, |_| Some((0, identity)));
    assert!(!filtered.select(&adv, &mut ind, &mut params));
    filtered.observe(&mut runner, &adv, |addr| {
        assert_eq!(addr, rpa);
        Some((1, identity))
    });
    assert!(filtered.select(&adv, &mut ind, &mut params));
    assert_eq!(ind[0] & 0xa0, 0xa0);
    assert_eq!(ind[8..14], rpa);
    assert_eq!(filtered.resolved_identity(&params), Some((1, identity)));

    // A failed TX may reuse the same frame with a different ChSel bit.
    adv[0] = 0x40;
    assert!(filtered.select(&adv, &mut ind, &mut params));
    assert_eq!(ind[0] & 0xa0, 0x80);
    assert!(!params.chsel);
}

#[test]
fn ch585_standalone_initiator_selects_the_on_air_peer() {
    use crate::ll::conn::ConnectParams;

    let _guard = test_lock();
    let mut runner = SoftRunner::new();
    let own = [0xc1; 6];
    let ignored = [0xc2; 6];
    let public = [0x11; 6];
    let random = [0xc3; 6];
    runner.set_random_addr(own);
    let mut command = create_params(ignored);
    command[4] = 1;
    let adv = |header, addr: [u8; 6]| {
        let mut frame = [header, 6, 0, 0, 0, 0, 0, 0];
        frame[2..].copy_from_slice(&addr);
        frame
    };
    let mut params = ConnectParams {
        peer_addr: ignored,
        peer_random: true,
        chsel: false,
        access_addr: 0x1234_5678,
        crc_init: 0x0055_5555,
        win_size: 8,
        win_offset: 0,
        interval: 24,
        latency: 0,
        timeout: 200,
        channel_map: [0xff, 0xff, 0xff, 0xff, 0x1f],
        hop: 5,
        sca: 0,
    };
    let mut ind = [0; 36];
    assert_eq!(params.build_connect_ind(&mut ind, own, true), Some(36));
    let template = ind;
    let original = params;

    // With an empty list even an exact Peer_Address match must be ignored.
    assert_eq!(runner.create_connection(&command), HCI_SUCCESS);
    let targets = ch585_initiate::Targets::new(&runner, &runner.pending_connect().unwrap());
    assert!(!targets.select(&adv(0x40, ignored), &mut ind, &mut params));
    runner.clear_pending_connect();

    // Leave a gap before both members to exercise indexed list snapshots.
    runner.privacy.fal_add(1, ignored).unwrap();
    runner.privacy.fal_add(0, public).unwrap();
    runner.privacy.fal_add(1, random).unwrap();
    runner.privacy.fal_remove(1, ignored).unwrap();
    assert_eq!(runner.create_connection(&command), HCI_SUCCESS);
    let targets = ch585_initiate::Targets::new(&runner, &runner.pending_connect().unwrap());
    for frame in [
        adv(0x40, ignored),
        adv(0x40, public),
        adv(0, random),
        adv(0x42, random),
    ] {
        assert!(!targets.select(&frame, &mut ind, &mut params));
    }
    assert!(!targets.select(&adv(0x40, random)[..7], &mut ind, &mut params));
    assert_eq!(ind, template);
    assert_eq!(params, original);

    // Reuse the same DMA buffer after a missed TX, changing both address bits.
    for (header, addr, is_random) in [(0x60, random, true), (0, public, false)] {
        assert!(targets.select(&adv(header, addr), &mut ind, &mut params));
        assert_eq!(params.peer_addr, addr);
        assert_eq!(params.peer_random, is_random);
        assert_eq!(params.chsel, header & 0x20 != 0);
        let received = ConnectParams::parse(&ind, true, addr, is_random).unwrap();
        assert_eq!(received.peer_addr, own);
        assert!(received.peer_random);
        assert_eq!(received.chsel, params.chsel);
    }

    // Policy 0 still selects only the explicit peer, regardless of the list.
    runner.clear_pending_connect();
    command[4] = 0;
    assert_eq!(runner.create_connection(&command), HCI_SUCCESS);
    let targets = ch585_initiate::Targets::new(&runner, &runner.pending_connect().unwrap());
    assert!(!targets.select(&adv(0x40, random), &mut ind, &mut params));
    assert!(!targets.select(&adv(0, ignored), &mut ind, &mut params));
    assert!(targets.select(&adv(0x40, ignored), &mut ind, &mut params));
    assert_eq!(ind, template);
    assert_eq!(params, original);
}

#[test]
fn create_connection_status_and_cancel_failure_event() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    let peer = [1, 2, 3, 4, 5, 6];

    pollster::block_on(async {
        inject_cmd(0x200d, &create_params(peer));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
    });
    let request = runner.pending_connect().unwrap();
    assert_eq!(request.peer_addr, peer);
    assert!(request.peer_random && request.own_random);
    assert_eq!(
        runner.own_addr(),
        ([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21], true)
    );
    assert_eq!(
        runner.initiator_addr(&request),
        ([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21], true)
    );

    pollster::block_on(async {
        inject_cmd(0x200e, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200e, HCI_SUCCESS, &[]);
    });
    assert!(runner.pending_connect().is_none());
    // `serve_one` already flushed the failure event after the command reply.
    let event = transport::try_receive_controller_packet().unwrap();
    let payload = event.payload();
    assert_eq!(payload[0], 0x3e);
    assert_eq!(payload[2], 0x01); // LE Connection Complete
    assert_eq!(payload[3], 0x02); // Unknown Connection Identifier
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn filter_duplicates_suppresses_by_device_address() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    let mut dma = [0u8; 19];
    dma[0] = 0x00;
    dma[1] = 17;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8] = 10;
    dma[9] = 0x09;
    dma[10..19].copy_from_slice(b"wch585-c1");
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // §4.4.3.5: changed payload from the same address is still a duplicate.
    dma[18] = b'2';
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Same payload, another advertiser: a new report.
    dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
    dma[18] = b'1';
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Re-enabling while already scanning keeps the window.
    drain_controller(&mut runner);
    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Disabling leaves the Scanning state, so the window starts again.
    pollster::block_on(async {
        inject_cmd(0x200c, &[0, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    assert!(runner.scan_state().filter_duplicates);
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn filter_duplicates_retains_the_window_across_a_mode_change() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    let mut dma = [0u8; 19];
    dma[0] = 0x00;
    dma[1] = 17;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8] = 10;
    dma[9] = 0x09;
    dma[10..19].copy_from_slice(b"wch585-c1");
    // Filtering off: the report is delivered and still opens the window.
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    drain_controller(&mut runner);

    pollster::block_on(async {
        // §7.8.11: a redundant enable applies the new setting.
        inject_cmd(0x200c, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.scan_state().filter_duplicates);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    // Disable ignores Filter_Duplicates and leaves the Scanning state.
    pollster::block_on(async {
        inject_cmd(0x200c, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.scan_state().filter_duplicates);
    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
#[cfg(not(feature = "hci-compact"))]
fn filter_duplicates_keeps_one_slot_per_device() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    let mut dma = [0u8; 19];
    dma[0] = 0x00;
    dma[1] = 17;
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    dma[8] = 10;
    dma[9] = 0x09;
    dma[10..19].copy_from_slice(b"wch585-c1");
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    drain_controller(&mut runner);

    dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
    for _ in 0..4 {
        assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
        drain_controller(&mut runner);
    }

    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });
    // Repeats must not evict the first device from the window.
    dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
    dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
fn network_mode_identity_advertisement_is_not_reported() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    let identity = [1, 2, 3, 4, 5, 6];
    let mut add = [0u8; 39];
    add[1..7].copy_from_slice(&identity);
    add[7..23].fill(0x11); // non-zero peer IRK, network mode by default

    pollster::block_on(async {
        inject_cmd(0x2027, &add);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    let mut dma = [0u8; 19];
    dma[0] = 0x00;
    dma[1] = 17;
    dma[2..8].copy_from_slice(&identity);
    dma[8] = 10;
    dma[9] = 0x09;
    dma[10..19].copy_from_slice(b"wch585-c1");
    // §4.7: network mode accepts only an RPA from this peer.
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    let mut mode = [0u8; 8];
    mode[1..7].copy_from_slice(&identity);
    mode[7] = 1; // device privacy mode
    pollster::block_on(async {
        inject_cmd(0x204e, &mode);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_SUCCESS, &[]);
    });
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
fn directed_target_uses_the_record_paired_with_the_advertiser() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    let peer_a = [1, 2, 3, 4, 5, 6];
    let peer_b = [7, 8, 9, 10, 11, 12];
    let mut add_a = [0u8; 39];
    add_a[1..7].copy_from_slice(&peer_a);
    add_a[7..23].fill(0x11);
    let mut add_b = [0u8; 39];
    add_b[1..7].copy_from_slice(&peer_b);
    add_b[7..23].fill(0x33);
    add_b[23..39].fill(0x22);
    let prand = crate::ll::privacy::prand_from([0x12, 0x34, 0x56]).unwrap();
    let target = crate::ll::privacy::rpa_from(&[0x22; 16], prand);
    let mut mode_a = [0u8; 8];
    mode_a[1..7].copy_from_slice(&peer_a);
    mode_a[7] = 1;
    let mut mode_b = [0u8; 8];
    mode_b[1..7].copy_from_slice(&peer_b);
    mode_b[7] = 1;

    pollster::block_on(async {
        inject_cmd(0x2027, &add_a);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        inject_cmd(0x2027, &add_b);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_SUCCESS, &[]);
        // Device mode so the identity advertisements reach the target check.
        inject_cmd(0x204e, &mode_a);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_SUCCESS, &[]);
        inject_cmd(0x204e, &mode_b);
        runner.serve_one().await;
        expect_command_complete(0x204e, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    let mut dma = [0u8; 14];
    dma[0] = 0x01 | 0x80;
    dma[1] = 12;
    dma[2..8].copy_from_slice(&peer_a);
    dma[8..14].copy_from_slice(&target);
    // A's record has a zero local IRK: B's key must not resolve it.
    assert!(!runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));

    dma[2..8].copy_from_slice(&peer_b);
    // B's record pairs this local IRK with the TargetA.
    assert!(runner.push_adv_report(&ll_scan::Pdu::parse(&dma, true).unwrap(), -40));
}

#[test]
fn create_connection_only_validates_peer_type_for_direct_initiation() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xc1; 6]);
    let mut params = create_params([0xc2; 6]);
    for peer_type in [0x04, 0xff] {
        params[5] = peer_type;
        params[4] = 0;
        inject_cmd(0x200d, &params);
        pollster::block_on(runner.serve_one());
        expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
        assert!(runner.pending_connect().is_none());

        params[4] = 1;
        inject_cmd(0x200d, &params);
        pollster::block_on(runner.serve_one());
        expect_command_status(0x200d, HCI_SUCCESS);
        assert!(runner.pending_connect().unwrap().use_accept_list);
        runner.clear_pending_connect();
    }
}

#[test]
fn initiator_policy_one_uses_the_accept_list() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    let mut params = create_params([1, 2, 3, 4, 5, 6]);

    params[4] = 1;
    pollster::block_on(async {
        inject_cmd(0x200d, &params);
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
    });
    let request = runner.pending_connect().unwrap();
    assert!(request.use_accept_list);
    pollster::block_on(async {
        inject_cmd(0x2011, &[0, 1, 2, 3, 4, 5, 6]);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);
    });
    runner.clear_pending_connect();

    params[4] = 2;
    pollster::block_on(async {
        inject_cmd(0x200d, &params);
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
    });
    assert!(runner.pending_connect().is_none());
}

#[test]
#[cfg(not(single_link))]
fn cancel_with_a_live_link_reports_on_the_free_slot() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    assert!(runner.bridge.is_connected());
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
    });
    assert!(runner.pending_connect().is_some());

    pollster::block_on(async {
        inject_cmd(0x200e, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200e, HCI_SUCCESS, &[]);
    });
    assert!(runner.pending_connect().is_none());
    let event = transport::try_receive_controller_packet().unwrap();
    let payload = event.payload();
    assert_eq!(payload[0], 0x3e);
    assert_eq!(payload[2], 0x01); // LE Connection Complete
    assert_eq!(payload[3], 0x02); // Unknown Connection Identifier
    assert!(runner.bridge.is_connected());
    assert!(runner.bridge_slot_mut(1).handle().is_none());
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn acl_credit_ledger_spans_both_links_and_ncp_conserves() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_acl_credits_report(2);
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
    drain_controller(&mut runner);

    const TOTAL: u32 = 10_000;
    let mut ncp = [0u32; 2];
    let mut accepted = [0u32; 2];
    let mut sent = 0u32;
    let mut next = 0u32;
    let mut max_outstanding = 0usize;

    loop {
        while let Some(packet) = transport::try_receive_controller_packet() {
            let p = packet.payload();
            if p[0] == 0x13 {
                let handle = u16::from_le_bytes([p[3], p[4]]);
                let count = u32::from(u16::from_le_bytes([p[5], p[6]]));
                ncp[usize::from(handle - 1)] += count;
            }
        }
        if sent == TOTAL && ncp[0] + ncp[1] == TOTAL && runner.acl_outstanding() == 0 {
            break;
        }
        if sent < TOTAL {
            let slot = (next % 2) as u8;
            let handle = 1 + u16::from(slot);
            if runner.acl_outstanding() >= 2 {
                let tag = runner.bridge_slot_mut(slot).take_tx_acl().unwrap().tag;
                assert!(runner.bridge_slot_mut(slot).ack_tx(tag));
            }
            let packet = acl(handle, 0, &[next as u8; 27]);
            if transport::try_send_host_packet(packet).is_ok() {
                sent += 1;
                next += 1;
                accepted[usize::from(slot)] += 1;
            }
        } else {
            for slot in 0..2u8 {
                if let Some(tx) = runner.bridge_slot_mut(slot).take_tx_acl() {
                    assert!(runner.bridge_slot_mut(slot).ack_tx(tx.tag));
                }
            }
        }
        runner.pump_once();
        max_outstanding = max_outstanding.max(runner.acl_outstanding());
    }
    while let Some(packet) = transport::try_receive_controller_packet() {
        let p = packet.payload();
        if p[0] == 0x13 {
            let handle = u16::from_le_bytes([p[3], p[4]]);
            let count = u32::from(u16::from_le_bytes([p[5], p[6]]));
            ncp[usize::from(handle - 1)] += count;
        }
    }

    assert_eq!(sent, TOTAL);
    assert!(max_outstanding <= 2, "ledger exceeded the advertised 2");
    assert_eq!(ncp, accepted);
    assert_eq!(ncp[0] + ncp[1], TOTAL);
}

#[test]
fn cancel_without_pending_is_command_complete() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x200e, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200e, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn scan_enable_rejects_reserved_filter_duplicates() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 2]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_INVALID_PARAMETERS, &[]);
        assert!(!runner.scan_state().enabled);

        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        // §7.8.11: the ignored field must not block a disable.
        inject_cmd(0x200c, &[0, 2]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        assert!(!runner.scan_state().enabled);
    });
}

#[test]
#[cfg(not(single_link))]
fn one_connected_link_still_allows_scanning_and_initiating() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    runner.bridge.connected(connection_info()).unwrap();
    drain_controller(&mut runner);

    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        assert!(runner.scan_state().enabled);

        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
    });
    assert!(runner.pending_connect().is_some());
}

#[test]
#[cfg(not(single_link))]
fn a_full_link_set_refuses_scanning_and_initiating() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
    connect_all(&mut runner);

    pollster::block_on(async {
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);
        assert!(!runner.scan_state().enabled);

        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_COMMAND_DISALLOWED);
    });
    assert!(runner.pending_connect().is_none());
}

#[test]
fn scan_state_rejects_address_and_scan_parameter_changes() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0x21, 0x00, 0x00, 0xEE, 0xFF, 0xC1]);

    pollster::block_on(async {
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);

        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);

        // While scanning: neither the scan parameters nor the random
        // address may change (§7.8.4, §7.8.10).
        inject_cmd(0x200b, &scan_params());
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_COMMAND_DISALLOWED, &[]);

        inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
        runner.serve_one().await;
        expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn random_address_is_rejected_while_initiating() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0x21, 0x00, 0x00, 0xEE, 0xFF, 0xC1]);

    pollster::block_on(async {
        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);

        inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
        runner.serve_one().await;
        expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn public_own_address_survives_reset_and_selects_initiator_addr() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let public = [9, 8, 7, 6, 5, 4];
    runner.set_bd_addr(public);

    pollster::block_on(async {
        inject_cmd(0x0c03, &[]);
        runner.serve_one().await;
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
    });
    assert_eq!(runner.own_addr(), (public, false));

    let mut params = create_params([1, 2, 3, 4, 5, 6]);
    params[12] = 0; // Own_Address_Type = Public
    pollster::block_on(async {
        inject_cmd(0x200d, &params);
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
    });
    let request = runner.pending_connect().unwrap();
    assert!(!request.own_random);
    assert_eq!(runner.initiator_addr(&request), (public, false));
}

#[test]
fn random_own_address_requires_an_initialized_random_address() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        // `create_params` selects Own_Address_Type = Random (1).
        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_COMMAND_DISALLOWED);
    });
    assert!(runner.pending_connect().is_none());
}

#[test]
fn completed_packets_is_silent_unless_malformed() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    // Well-formed, but no connection exists: no event at all.
    inject_cmd(0x0c35, &[1, 0x01, 0x00, 0x00, 0x00]);
    assert!(runner.pump_once());
    assert!(transport::try_receive_controller_packet().is_none());

    // Connected, and the handle matches: still no event on success, so
    // the Host cannot mistake the reply for a completed command.
    runner.bridge.connected(connection_info()).unwrap();
    assert!(runner.pump_once()); // flush the queued LE Connection Complete
    transport::drain_channels_for_test();
    inject_cmd(0x0c35, &[1, 0x01, 0x00, 0x00, 0x00]);
    assert!(runner.pump_once());
    assert!(transport::try_receive_controller_packet().is_none());

    // An empty list is well-formed (Number_Of_Handles is 0…255).
    inject_cmd(0x0c35, &[0]);
    assert!(runner.pump_once());
    assert!(transport::try_receive_controller_packet().is_none());

    // A malformed parameter list still gets an error response.
    inject_cmd(0x0c35, &[2, 0x01, 0x00, 0x00, 0x00]);
    assert!(runner.pump_once());
    expect_command_complete(0x0c35, HCI_INVALID_PARAMETERS, &[]);
}

#[test]
fn create_connection_rejects_invalid_parameters() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        let mut params = create_params([1, 2, 3, 4, 5, 6]);
        params[4] = 2; // filter policy
        inject_cmd(0x200d, &params);
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
        assert!(runner.pending_connect().is_none());

        let mut params = create_params([1, 2, 3, 4, 5, 6]);
        params[19] = 0x06; // 60 ms is not above 2 x interval
        inject_cmd(0x200d, &params);
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
    });
}

fn le_rand_once(runner: &mut SoftRunner) -> [u8; 8] {
    transport::drain_channels_for_test();
    inject_cmd(0x2018, &[]);
    pollster::block_on(runner.serve_one());
    let packet = transport::try_receive_controller_packet().expect("missing LE Rand CC");
    let payload = packet.payload();
    assert_eq!(payload[0], 0x0e);
    assert_eq!(payload[2], 1);
    assert_eq!(u16::from_le_bytes([payload[3], payload[4]]), 0x2018);
    assert_eq!(payload[5], HCI_SUCCESS);
    let mut out = [0u8; 8];
    out.copy_from_slice(&payload[6..14]);
    out
}

#[test]
fn le_rand_advances_and_tracks_seed() {
    let _guard = test_lock();
    let mut runner = SoftRunner::new();
    assert!(!runner.entropy_seeded());

    let first = le_rand_once(&mut runner);
    let second = le_rand_once(&mut runner);
    assert_ne!(first, second);
    assert_ne!(first, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);

    let seed = [0x42u8; 32];
    assert!(runner.set_entropy_seed(&seed));
    assert!(runner.entropy_seeded());
    let seeded = le_rand_once(&mut runner);
    let expected = crate::rand::chacha20_block(&seed, 0, &[0u8; 12]);
    assert_eq!(seeded, expected[..8]);

    // Re-installing the same seed is rejected and does not rewind.
    assert!(!runner.set_entropy_seed(&seed));
    assert_ne!(le_rand_once(&mut runner), seeded);
}

#[test]
fn le_encrypt_matches_fips_197() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // HCI sends 128-bit values least-significant-octet first, so the FIPS
    // key 000102..0f and plaintext 001122..ff travel reversed.
    let mut params = [0u8; 32];
    for i in 0..16 {
        params[i] = 15 - i as u8;
        params[16 + i] = 0xff - (i as u8) * 0x11;
    }

    pollster::block_on(async {
        inject_cmd(0x2017, &params);
        runner.serve_one().await;
        // AES(000102..0f, 001122..ff) = 69c4e0d8..b4c55a, returned reversed.
        expect_command_complete(
            0x2017,
            HCI_SUCCESS,
            &[
                0x5a, 0xc5, 0xb4, 0x70, 0x80, 0xb7, 0xcd, 0xd8, 0x30, 0x04, 0x7b, 0x6a, 0xd8, 0xe0,
                0xc4, 0x69,
            ],
        );
    });
}

#[test]
fn le_encrypt_matches_the_core_session_key_sample() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // Core 5.4 Vol 6 Part C: SK = AES(LTK, SKD) with SKD = r ||
    // (diversifier || 0). Both inputs and the result are in HCI wire order.
    let mut params = [0u8; 32];
    params[..16].copy_from_slice(&[
        0xbf, 0x01, 0xfb, 0x9d, 0x4e, 0xf3, 0xbc, 0x36, 0xd8, 0x74, 0xf5, 0x39, 0x41, 0x38, 0x68,
        0x4c,
    ]);
    params[16..].copy_from_slice(&[
        0x13, 0x02, 0xf1, 0xe0, 0xdf, 0xce, 0xbd, 0xac, 0x79, 0x68, 0x57, 0x46, 0x35, 0x24, 0x13,
        0x02,
    ]);

    pollster::block_on(async {
        inject_cmd(0x2017, &params);
        runner.serve_one().await;
        expect_command_complete(
            0x2017,
            HCI_SUCCESS,
            &[
                0x66, 0xc6, 0xc2, 0x27, 0x8e, 0x3b, 0x8e, 0x05, 0x3e, 0x7e, 0xa3, 0x26, 0x52, 0x1b,
                0xad, 0x99,
            ],
        );
    });
}

#[test]
fn le_encrypt_rejects_a_wrong_parameter_length() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        inject_cmd(0x2017, &[0u8; 31]);
        runner.serve_one().await;
        expect_command_complete(0x2017, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2017, &[0u8; 33]);
        runner.serve_one().await;
        expect_command_complete(0x2017, HCI_INVALID_PARAMETERS, &[]);
    });
}

#[test]
fn enable_encryption_waits_for_radio_owner_and_validates_state() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    // Encryption is a Central procedure; the Peripheral path is LTK Request.
    let mut info = connection_info();
    info.role = crate::ll::Role::Central;
    runner.bridge.connected(info).unwrap();
    assert!(runner.pump_once());
    transport::try_receive_controller_packet().unwrap();

    let mut params = [0u8; 28];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..10].copy_from_slice(&[0xa0; 8]);
    params[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
    params[12..28].copy_from_slice(&[0x5a; 16]);

    pollster::block_on(async {
        inject_cmd(0x2019, &params);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_SUCCESS);

        // A second request before the RF owner consumes the first.
        inject_cmd(0x2019, &params);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_COMMAND_DISALLOWED);

        // Unknown handle.
        let mut bad = params;
        bad[0] = 2;
        inject_cmd(0x2019, &bad);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_UNKNOWN_CONNECTION);

        // Short and long parameters are rejected before any state changes.
        inject_cmd(0x2019, &params[..27]);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_INVALID_PARAMETERS);
        let mut long = [0u8; 29];
        long[..28].copy_from_slice(&params);
        inject_cmd(0x2019, &long);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_INVALID_PARAMETERS);
    });

    let request = runner.take_encryption_request().unwrap();
    assert_eq!(request.handle, 1);
    assert_eq!(request.rand, [0xa0; 8]);
    assert_eq!(request.ediv, 0x1234);
    assert_eq!(request.ltk, [0x5a; 16]);
    assert!(runner.take_encryption_request().is_none());
}

#[test]
fn connection_update_is_validated_and_queued_for_the_link_owner() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let mut info = connection_info();
    info.role = crate::ll::Role::Central;
    runner.bridge.connected(info).unwrap();
    assert!(runner.pump_once());
    transport::try_receive_controller_packet().unwrap();

    let mut params = [0u8; 14];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..4].copy_from_slice(&0x0018u16.to_le_bytes());
    params[4..6].copy_from_slice(&0x0028u16.to_le_bytes());
    params[6..8].copy_from_slice(&0u16.to_le_bytes());
    params[8..10].copy_from_slice(&0x0190u16.to_le_bytes());

    pollster::block_on(async {
        inject_cmd(0x2013, &params);
        runner.serve_one().await;
        expect_command_status(0x2013, HCI_SUCCESS);
        // One procedure at a time until the RF owner takes it.
        inject_cmd(0x2013, &params);
        runner.serve_one().await;
        expect_command_status(0x2013, HCI_COMMAND_DISALLOWED);
    });
    assert_eq!(
        runner.bridge.take_connection_update(),
        Some((0x0018, 0x0028, 0, 0x0190))
    );

    let reject = |runner: &mut SoftRunner, params: &[u8]| {
        pollster::block_on(async {
            inject_cmd(0x2013, params);
            runner.serve_one().await;
            expect_command_status(0x2013, HCI_INVALID_PARAMETERS);
        });
    };
    // Interval range reversed, below the 7.5 ms floor, latency over 499,
    // a supervision timeout under 100 ms, and one too short for the
    // latency: all invalid parameters.
    let mut bad = params;
    bad[2..4].copy_from_slice(&0x0030u16.to_le_bytes());
    reject(&mut runner, &bad);
    let mut bad = params;
    bad[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
    reject(&mut runner, &bad);
    let mut bad = params;
    bad[6..8].copy_from_slice(&500u16.to_le_bytes());
    reject(&mut runner, &bad);
    let mut bad = params;
    bad[8..10].copy_from_slice(&9u16.to_le_bytes());
    reject(&mut runner, &bad);
    let mut bad = params;
    bad[6..8].copy_from_slice(&4u16.to_le_bytes());
    bad[8..10].copy_from_slice(&0x000au16.to_le_bytes());
    reject(&mut runner, &bad);
    // CE lengths: reversed and past the §7.8.18 ceiling.
    let mut bad = params;
    bad[10..12].copy_from_slice(&0x000cu16.to_le_bytes());
    bad[12..14].copy_from_slice(&0x0008u16.to_le_bytes());
    reject(&mut runner, &bad);
    let mut bad = params;
    bad[12..14].copy_from_slice(&0x0c81u16.to_le_bytes());
    reject(&mut runner, &bad);
    reject(&mut runner, &params[..13]);

    // Unknown handle, then the Peripheral role.
    let mut bad = params;
    bad[0..2].copy_from_slice(&9u16.to_le_bytes());
    pollster::block_on(async {
        inject_cmd(0x2013, &bad);
        runner.serve_one().await;
        expect_command_status(0x2013, HCI_UNKNOWN_CONNECTION);
    });
    assert!(runner.bridge.take_connection_update().is_none());

    // Trouble's L2CAP accept path issues this from the Peripheral too; the
    // Peripheral engine turns it into LL_CONNECTION_UPDATE_IND.
    let mut runner = SoftRunner::new();
    open(&mut runner);
    pollster::block_on(async {
        inject_cmd(0x2013, &params);
        runner.serve_one().await;
        expect_command_status(0x2013, HCI_SUCCESS);
    });
    assert_eq!(
        runner.bridge.take_connection_update(),
        Some((0x0018, 0x0028, 0, 0x0190))
    );
}

#[test]
fn enable_encryption_is_disallowed_in_the_peripheral_role() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    let mut params = [0u8; 28];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());

    pollster::block_on(async {
        inject_cmd(0x2019, &params);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_COMMAND_DISALLOWED);
    });
    assert!(runner.take_encryption_request().is_none());
}

fn debug_formats(value: &impl core::fmt::Debug) -> [std::string::String; 2] {
    [std::format!("{value:?}"), std::format!("{value:#?}")]
}

fn encryption_request(ltk: [u8; 16]) -> EnableEncryption {
    EnableEncryption {
        handle: 42,
        rand: [0; 8],
        ediv: 0,
        ltk,
    }
}

#[test]
fn encryption_debug_redacts_keys_and_keeps_context() {
    let a = [0x55; 16];
    let b = [0xaa; 16];
    let requests = debug_formats(&encryption_request(a));
    assert_eq!(requests, debug_formats(&encryption_request(b)));
    for text in requests {
        assert!(text.contains("handle: 42"));
        assert!(text.contains("ltk: \"<redacted>\""));
    }

    let replies = debug_formats(&LtkReply::Key(a));
    assert_eq!(replies, debug_formats(&LtkReply::Key(b)));
    assert_eq!(replies, ["Key(<redacted>)"; 2]);
    assert_eq!(debug_formats(&LtkReply::Rejected), ["Rejected"; 2]);
}

#[test]
fn runner_debug_redacts_pending_encryption_and_ltk_reply() {
    let mut runner = SoftRunner::new();
    let link = LinkKey {
        slot: 0,
        generation: 1,
    };
    let mut render = |ltk| {
        runner.pending_encryption[0] = Some((link, encryption_request(ltk)));
        runner.ltk_reply[0] = Some((link, LtkReply::Key(ltk)));
        debug_formats(&runner)
    };
    let output = render([0x55; 16]);
    assert!(output == render([0xaa; 16]));
    for text in output {
        assert!(text.contains("ltk: \"<redacted>\""));
        assert!(text.contains("Key(<redacted>)"));
    }
}

#[test]
fn ltk_reply_commands_reach_the_radio_owner() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    let mut params = [0u8; 18];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x33; 16]);

    pollster::block_on(async {
        inject_cmd(0x201a, &params);
        runner.serve_one().await;
        // bt-hci parses the Command Complete return parameters as a
        // `ConnHandle`; empty parameters become
        // `Error::INVALID_HCI_PARAMETERS` even though the status is 0.
        let echoed = [1u8, 0];
        expect_command_complete(0x201a, HCI_SUCCESS, &echoed);
        use bt_hci::FromHciBytes as _;
        let (handle, rest) =
            bt_hci::param::ConnHandle::from_hci_bytes(&echoed).expect("conn handle");
        assert_eq!(handle.raw(), 1);
        assert!(rest.is_empty());
        assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Key([0x33; 16])));

        inject_cmd(0x201b, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x201b, HCI_SUCCESS, &echoed);
        assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Rejected));

        let mut bad = params;
        bad[0] = 2;
        inject_cmd(0x201a, &bad);
        runner.serve_one().await;
        expect_command_complete(0x201a, HCI_UNKNOWN_CONNECTION, &[2, 0]);

        inject_cmd(0x201b, &[2, 0]);
        runner.serve_one().await;
        expect_command_complete(0x201b, HCI_UNKNOWN_CONNECTION, &[2, 0]);
    });
}

/// Drain every queued controller event, including the lifecycle pair a
/// disconnect/reconnect produces, so the next command sees an idle channel.
fn drain_controller(runner: &mut SoftRunner) {
    while runner.pump_once() {
        while transport::try_receive_controller_packet().is_some() {}
    }
    while transport::try_receive_controller_packet().is_some() {}
}

#[test]
fn procedure_timeout_reports_disconnect_and_retires_pending_keys() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    let key = runner.bridge.link_key();
    runner.ltk_reply[0] = Some((key, LtkReply::Key([0x55; 16])));
    runner.connection_closed_on(
        key,
        crate::ll::sched::CloseCause::ProcedureTimeout.default_reason(),
    );
    assert!(runner.ltk_reply[0].is_none());
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(event.payload(), &[0x05, 4, 0, 1, 0, 0x22]);
    assert!(!runner.pump_once());
    open(&mut runner);
    assert_ne!(runner.bridge.link_key(), key);
    assert!(runner.take_ltk_reply().is_none());
}

#[test]
fn ltk_reply_does_not_survive_disconnect_and_reconnect() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    let mut params = [0u8; 18];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x33; 16]);

    pollster::block_on(async {
        inject_cmd(0x201a, &params);
        runner.serve_one().await;
        expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
    });

    // The reply was queued for the first link; every link uses handle 1, so
    // the epoch is the only thing that can reject it after a reconnect.
    runner.bridge.disconnected(0x13);
    runner.bridge.connected(connection_info()).unwrap();
    drain_controller(&mut runner);
    assert!(runner.take_ltk_reply().is_none());

    // A fresh reply on the new link still reaches the RF owner.
    pollster::block_on(async {
        inject_cmd(0x201a, &params);
        runner.serve_one().await;
        expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
    });
    assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Key([0x33; 16])));
}

#[test]
fn enable_encryption_does_not_survive_disconnect_and_reconnect() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    let mut info = connection_info();
    info.role = crate::ll::Role::Central;
    runner.bridge.connected(info).unwrap();
    drain_controller(&mut runner);

    let mut params = [0u8; 28];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[12..28].copy_from_slice(&[0x5a; 16]);

    pollster::block_on(async {
        inject_cmd(0x2019, &params);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_SUCCESS);
    });

    runner.bridge.disconnected(0x13);
    runner.bridge.connected(info).unwrap();
    drain_controller(&mut runner);
    assert!(runner.take_encryption_request().is_none());

    // A stale entry must not make the new link look busy.
    pollster::block_on(async {
        inject_cmd(0x2019, &params);
        runner.serve_one().await;
        expect_command_status(0x2019, HCI_SUCCESS);
    });
    assert_eq!(
        runner.take_encryption_request(),
        Some(EnableEncryption {
            handle: 1,
            rand: [0; 8],
            ediv: 0,
            ltk: [0x5a; 16],
        })
    );
}

#[test]
fn security_events_keep_the_disconnect_slot() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    // Fill the event queue down to the lifecycle reserve.
    while runner.bridge.connection_updated(0, 30, 1, 300).is_ok() {}
    // Only the reserved disconnect slot is left; security events must not
    // take it.
    assert_eq!(
        runner.bridge.encryption_change(1, 0, 1),
        Err(BridgeError::Full)
    );
    assert_eq!(
        runner.bridge.ltk_request(1, [0; 8], 0),
        Err(BridgeError::Full)
    );
    // Disconnection still finds its slot instead of panicking, and the
    // queued event survives the full queue intact.
    runner.bridge.disconnected(0x13);
    assert!(!runner.bridge.is_connected());
    let mut disconnect = None;
    while runner.pump_once() {
        while let Some(packet) = transport::try_receive_controller_packet() {
            let payload = packet.payload();
            if payload.first() == Some(&0x05) {
                disconnect = Some(payload[1..].to_vec());
            }
        }
    }
    while let Some(packet) = transport::try_receive_controller_packet() {
        let payload = packet.payload();
        if payload.first() == Some(&0x05) {
            disconnect = Some(payload[1..].to_vec());
        }
    }
    // [code 0x05][param len 4][status 0][handle 1][reason 0x13]
    assert_eq!(disconnect.as_deref(), Some(&[4, 0, 1, 0, 0x13][..]));
}

#[test]
fn ltk_request_and_encryption_change_events() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);

    assert!(runner.push_ltk_request([0xa5; 8], 0xbeef));
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    assert_eq!(
        event.payload(),
        &[0x3e, 13, 5, 1, 0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xef, 0xbe,]
    );

    assert!(runner.encryption_change(1, 0, 1));
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload(),
        &[0x08, 4, 0, 1, 0, 1]
    );
}

#[test]
fn ltk_request_is_refused_when_the_host_disabled_the_event() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    runner.bridge.set_masks(u64::MAX, 0);
    assert!(!runner.push_ltk_request([0; 8], 0));
    // Encryption Change is a normal event; a disabled mask is not an error.
    assert!(runner.encryption_change(1, 0, 1));
}

#[test]
fn connection_complete_reports_central_role_and_clock_accuracy() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let mut info = connection_info();
    info.role = crate::ll::Role::Central;
    info.master_clock_accuracy = 3;
    runner.bridge.connected(info).unwrap();
    assert!(runner.pump_once());
    let event = transport::try_receive_controller_packet().unwrap();
    let payload = event.payload();
    assert_eq!(payload[0], 0x3e);
    assert_eq!(payload[2], 0x01);
    assert_eq!(payload[6], 0); // Central (parameters[4])
    assert_eq!(payload[20], 3); // master clock accuracy (parameters[18])
}

fn info_h(handle: u16) -> super::super::connection::ConnectionInfo {
    super::super::connection::ConnectionInfo {
        handle,
        ..connection_info()
    }
}

#[cfg(not(single_link))]
fn connect_two(runner: &mut SoftRunner) {
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
    drain_controller(runner);
}

#[cfg(not(single_link))]
fn connect_all(runner: &mut SoftRunner) {
    for slot in 0..MAX_LINKS {
        runner
            .bridge_slot_mut(slot as u8)
            .connected(info_h(slot as u16 + 1))
            .unwrap();
    }
    drain_controller(runner);
}

#[test]
#[cfg(not(single_link))]
fn two_slots_share_the_handle_namespace_but_keep_separate_tags() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    assert_eq!(
        runner.bridge_slot_mut(1).connected(info_h(1)),
        Err(BridgeError::InvalidPacket)
    );
    runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
    drain_controller(&mut runner);

    runner
        .bridge_slot_mut(0)
        .enqueue_tx(&acl(1, 0, &[0x11]))
        .unwrap();
    runner
        .bridge_slot_mut(1)
        .enqueue_tx(&acl(2, 0, &[0x22]))
        .unwrap();
    let t0 = runner.bridge_slot_mut(0).take_tx_acl().unwrap().tag;
    let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;
    assert!(!runner.bridge_slot_mut(1).ack_tx(t0));
    assert!(!runner.bridge_slot_mut(0).ack_tx(t1));
    assert!(runner.bridge_slot_mut(0).ack_tx(t0));
    assert!(runner.bridge_slot_mut(1).ack_tx(t1));
}

#[test]
#[cfg(not(single_link))]
fn closing_one_link_keeps_the_other_links_state() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    runner
        .bridge_slot_mut(0)
        .enqueue_tx(&acl(1, 0, &[1]))
        .unwrap();
    runner
        .bridge_slot_mut(1)
        .enqueue_tx(&acl(2, 0, &[2]))
        .unwrap();
    let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;
    assert!(runner.push_ltk_request_on(2, [7; 8], 0));

    // Host answers slot 1's LTK request.
    let mut cmd = [0u8; 21];
    cmd[0..2].copy_from_slice(&0x201au16.to_le_bytes());
    cmd[2] = 18;
    cmd[3..5].copy_from_slice(&2u16.to_le_bytes());
    cmd[5..21].copy_from_slice(&[0x44; 16]);
    runner.handle_command(&cmd);

    let key0 = runner.bridge_slot(0).link_key();
    let key1 = runner.bridge_slot(1).link_key();
    runner.connection_closed_on(key0, 0x13);

    assert!(!runner.bridge_slot(0).is_connected());
    assert!(runner.bridge_slot(1).is_connected());
    assert!(runner.bridge_slot_mut(1).ack_tx(t1));
    assert_eq!(
        runner.take_ltk_reply_for(key1),
        Some(LtkReply::Key([0x44; 16]))
    );
}

#[test]
fn a_stale_close_does_not_touch_a_reused_handle() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    let old = runner.bridge_slot(0).link_key();
    runner.connection_closed_on(old, 0x13);

    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    runner
        .bridge_slot_mut(0)
        .enqueue_tx(&acl(1, 0, &[9]))
        .unwrap();
    runner.connection_closed_on(old, 0x13);

    assert!(runner.bridge_slot(0).is_connected());
    assert!(runner.bridge_slot_mut(0).take_tx_acl().is_some());
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn pump_alternates_between_filled_links() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    runner.bridge_slot_mut(0).receive_acl(2, &[0xaa]).unwrap();
    runner.bridge_slot_mut(1).receive_acl(2, &[0xbb]).unwrap();

    let mut seen = [0u16; 2];
    for entry in &mut seen {
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        *entry = u16::from_le_bytes([packet.payload()[0], packet.payload()[1]]) & 0x0fff;
    }
    seen.sort_unstable();
    assert_eq!(seen, [1, 2]);
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn a_blocked_link_does_not_block_the_other_links_output() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    for _ in 0..5 {
        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[1]))
            .unwrap();
    }
    transport::try_send_host_packet(acl(1, 0, &[9])).unwrap();
    // The sixth ACL cannot enter: it is held instead of being dropped.
    assert!(!runner.pump_once());
    assert!(runner.pending_input[0].is_some());

    // The blocked link must not stop the other link's queued response.
    runner.bridge_slot_mut(1).receive_acl(2, &[7]).unwrap();
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let handle = u16::from_le_bytes([packet.payload()[0], packet.payload()[1]]) & 0x0fff;
    assert_eq!(handle, 2);
    assert!(runner.pending_input[0].is_some());
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn a_full_link_does_not_starve_the_other() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    while runner
        .bridge_slot_mut(0)
        .connection_updated(0, 30, 1, 300)
        .is_ok()
    {}
    runner
        .bridge_slot_mut(1)
        .connection_updated(0, 30, 1, 300)
        .unwrap();

    let mut handles = [0u16; 4];
    for handle in &mut handles {
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        *handle = u16::from_le_bytes([packet.payload()[4], packet.payload()[5]]);
    }
    // Slot 1's single event reaches the Host after one slot-0 event, not
    // after slot 0's whole backlog.
    assert_eq!(handles[..2], [1, 2]);
}

#[test]
#[cfg(not(single_link))]
fn reset_is_global_across_both_slots() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    runner
        .bridge_slot_mut(0)
        .enqueue_tx(&acl(1, 0, &[1]))
        .unwrap();
    runner
        .bridge_slot_mut(1)
        .enqueue_tx(&acl(2, 0, &[2]))
        .unwrap();
    let t0 = runner.bridge_slot_mut(0).take_tx_acl().unwrap().tag;
    let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;

    inject_cmd(0x0c03, &[]);
    assert!(runner.pump_once());
    runner.bridge_slot_mut(0).reset_finished();
    // Slot 1 has not stopped yet, so no Command Complete is allowed.
    assert!(!runner.pump_once());
    assert!(transport::try_receive_controller_packet().is_none());
    runner.bridge_slot_mut(1).reset_finished();
    assert!(runner.pump_once());
    expect_command_complete(0x0c03, 0, &[]);

    assert!(!runner.bridge_slot(0).is_connected());
    assert!(!runner.bridge_slot(1).is_connected());
    assert!(!runner.bridge_slot_mut(0).ack_tx(t0));
    assert!(!runner.bridge_slot_mut(1).ack_tx(t1));
    assert!(transport::published_key(1).is_none());
    assert!(transport::published_key(2).is_none());
}

#[test]
#[cfg(not(single_link))]
fn a_handle_cannot_reopen_elsewhere_before_its_lifecycle_event_is_delivered() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    // Deliver the Connection Complete so only the disconnect is pending.
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload()[0],
        0x3e
    );

    runner.bridge_slot_mut(0).disconnected(0x13);
    // Slot rotation starts at slot 1: reusing the handle now would hand
    // the Host a second connect before the promised disconnect.
    runner.flush_slot = 1;
    assert_eq!(
        runner.bridge_slot_mut(1).connected(info_h(1)),
        Err(BridgeError::HandleRetiring)
    );
    assert!(runner.bridge_slot(1).handle().is_none());

    assert!(runner.pump_once());
    let disconnect = transport::try_receive_controller_packet().unwrap();
    assert_eq!(disconnect.payload()[0], 0x05);
    assert_eq!(&disconnect.payload()[3..5], &[1, 0]);

    runner.bridge_slot_mut(1).connected(info_h(1)).unwrap();
    assert!(runner.pump_once());
    let connect = transport::try_receive_controller_packet().unwrap();
    assert_eq!(connect.payload()[0], 0x3e);
    assert_eq!(&connect.payload()[4..6], &[1, 0]);
}

#[test]
#[cfg(not(single_link))]
fn a_handle_cannot_reopen_elsewhere_while_old_link_events_are_queued() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // No Disconnection Complete is promised, so only the DLE event remains
    // queued and it alone must delay the cross-slot reopen.
    runner
        .bridge_slot_mut(0)
        .set_masks(u64::MAX & !(1u64 << 4), 0x1f);
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    assert!(runner.pump_once());
    assert_eq!(
        transport::try_receive_controller_packet()
            .unwrap()
            .payload()[0],
        0x3e
    );

    runner
        .bridge_slot_mut(0)
        .set_masks(u64::MAX & !(1u64 << 4), 0x1f | (1 << 6));
    runner
        .bridge_slot_mut(0)
        .data_length_change(27, 328, 27, 328)
        .unwrap();
    runner.bridge_slot_mut(0).disconnected(0x13);
    assert_eq!(
        runner.bridge_slot_mut(1).connected(info_h(1)),
        Err(BridgeError::HandleRetiring)
    );

    assert!(runner.pump_once());
    let stale = transport::try_receive_controller_packet().unwrap();
    assert_eq!(stale.payload()[0], 0x3e, "the old DLE event is delivered");
    runner.bridge_slot_mut(1).connected(info_h(1)).unwrap();
}

#[test]
fn reconnecting_in_the_same_slot_keeps_its_events_in_order() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
    runner.bridge_slot_mut(0).disconnected(0x13);
    // Same-slot reuse is safe: one FIFO queue orders both events.
    runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();

    let mut kinds = std::vec::Vec::new();
    while runner.pump_once() {
        while let Some(packet) = transport::try_receive_controller_packet() {
            kinds.push(packet.payload()[0]);
        }
    }
    while let Some(packet) = transport::try_receive_controller_packet() {
        kinds.push(packet.payload()[0]);
    }
    assert_eq!(kinds, std::vec![0x3e, 0x05, 0x3e]);
}

#[test]
#[cfg(not(single_link))]
fn security_pending_is_per_link_and_survives_the_other_close() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    let k0 = runner.bridge_slot(0).link_key();
    let k1 = runner.bridge_slot(1).link_key();

    // The Host answers the LTK request on both links.
    let mut params = [0u8; 18];
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x11; 16]);
    inject_cmd(0x201a, &params);
    assert!(runner.pump_once());
    expect_command_complete(0x201a, 0, &[1, 0]);
    params[0..2].copy_from_slice(&2u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x22; 16]);
    inject_cmd(0x201a, &params);
    assert!(runner.pump_once());
    expect_command_complete(0x201a, 0, &[2, 0]);

    // Each accessor sees one link only, and exactly once.
    assert_eq!(
        runner.take_ltk_reply(),
        Some(LtkReply::Key([0x11; 16])),
        "slot-0 accessor"
    );
    assert_eq!(
        runner.take_ltk_reply_for(k1),
        Some(LtkReply::Key([0x22; 16]))
    );
    assert_eq!(runner.take_ltk_reply_for(k1), None);
    assert!(runner.take_ltk_reply().is_none());

    // Queue again, then close link 0: link 1's answer must survive.
    inject_cmd(0x201a, &params);
    assert!(runner.pump_once());
    params[0..2].copy_from_slice(&1u16.to_le_bytes());
    params[2..18].copy_from_slice(&[0x11; 16]);
    inject_cmd(0x201a, &params);
    assert!(runner.pump_once());
    runner.connection_closed_on(k0, 0x13);
    assert_eq!(
        runner.take_ltk_reply_for(k0),
        None,
        "closing link 0 clears it"
    );
    assert_eq!(
        runner.take_ltk_reply_for(k1),
        Some(LtkReply::Key([0x22; 16])),
        "link 1's answer survives"
    );
    assert!(runner.take_ltk_reply().is_none());
}

#[test]
#[cfg(not(single_link))]
fn the_n1_close_entry_cannot_retire_the_other_link() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    let k1 = runner.bridge_slot(1).link_key();

    // Both links queue an LTK answer through the real command path.
    let mut params = [0u8; 18];
    for (handle, byte) in [(1u16, 0x11u8), (2, 0x22)] {
        params[0..2].copy_from_slice(&handle.to_le_bytes());
        params[2..18].copy_from_slice(&[byte; 16]);
        inject_cmd(0x201a, &params);
        assert!(runner.pump_once());
        expect_command_complete(0x201a, 0, &[handle as u8, 0]);
    }

    // The N=1 entry acts on slot 0 only.
    runner.connection_closed(0x13);
    assert!(!runner.bridge_slot(0).is_connected());
    assert!(runner.bridge_slot(1).is_connected());
    assert_eq!(
        runner.take_ltk_reply_for(k1),
        Some(LtkReply::Key([0x22; 16])),
        "slot 1's answer survives the legacy close"
    );

    // Calling it again while slot 0 is idle is a no-op for slot 1.
    runner.connection_closed(0x13);
    assert!(runner.bridge_slot(1).is_connected());
}

#[test]
#[cfg(not(single_link))]
fn encryption_requests_are_queued_per_link() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    for (slot, handle) in [(0u8, 1u16), (1, 2)] {
        let info = super::super::connection::ConnectionInfo {
            role: crate::ll::Role::Central,
            ..info_h(handle)
        };
        runner.bridge_slot_mut(slot).connected(info).unwrap();
    }
    drain_controller(&mut runner);

    for handle in [1u16, 2] {
        let mut params = [0u8; 28];
        params[0..2].copy_from_slice(&handle.to_le_bytes());
        params[2..10].copy_from_slice(&[handle as u8; 8]);
        params[10..12].copy_from_slice(&0u16.to_le_bytes());
        params[12..28].copy_from_slice(&[handle as u8 + 0x30; 16]);
        inject_cmd(0x2019, &params);
        assert!(runner.pump_once());
        expect_command_status(0x2019, HCI_SUCCESS);
    }

    // Taking one link's request leaves the other in place.
    assert_eq!(
        runner
            .take_encryption_request_on(1)
            .map(|request| request.handle),
        Some(2)
    );
    assert!(runner.take_encryption_request_on(1).is_none());
    assert_eq!(
        runner
            .take_encryption_request()
            .map(|request| request.handle),
        Some(1),
        "slot-0 accessor"
    );
    assert!(runner.take_encryption_request_on(0).is_none());
}

#[test]
#[cfg(not(single_link))]
fn close_link_slot_retires_only_that_links_security_work() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    for (slot, handle) in [(0u8, 1u16), (1, 2)] {
        let info = super::super::connection::ConnectionInfo {
            role: crate::ll::Role::Central,
            ..info_h(handle)
        };
        runner.bridge_slot_mut(slot).connected(info).unwrap();
    }
    drain_controller(&mut runner);
    for handle in [1u16, 2] {
        let mut params = [0u8; 28];
        params[0..2].copy_from_slice(&handle.to_le_bytes());
        params[2..10].copy_from_slice(&[handle as u8; 8]);
        params[10..12].copy_from_slice(&0u16.to_le_bytes());
        params[12..28].copy_from_slice(&[handle as u8 + 0x30; 16]);
        inject_cmd(0x2019, &params);
        assert!(runner.pump_once());
        expect_command_status(0x2019, HCI_SUCCESS);
    }

    // The RF owner retires slot 1 after a scheduler-level close.
    runner.close_link_slot(1, 0x08);
    assert!(!runner.bridge_slot(1).is_connected());
    assert!(runner.take_encryption_request_on(1).is_none());
    assert!(runner.bridge_slot(0).is_connected());
    assert!(
        runner.take_encryption_request_on(0).is_some(),
        "the other link keeps its queued request"
    );
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn a_busy_output_does_not_starve_input() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    // Keep slot 0's output queue non-empty for the whole window.
    for _ in 0..8 {
        let _ = runner.bridge_slot_mut(0).connection_updated(0, 24, 0, 200);
    }
    inject_cmd(0x1009, &[]);

    let mut answered = false;
    for _ in 0..16 {
        runner.pump_once();
        while let Some(packet) = transport::try_receive_controller_packet() {
            let payload = packet.payload();
            if payload[0] == 0x0e && u16::from_le_bytes([payload[3], payload[4]]) == 0x1009 {
                answered = true;
            }
        }
    }
    assert!(answered, "input starved behind continuous output");
}

#[test]
#[cfg(not(any(single_link, feature = "hci-compact")))]
fn a_full_link_does_not_hold_the_shared_input() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    connect_two(&mut runner);
    for _ in 0..5 {
        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[1]))
            .unwrap();
    }
    transport::try_send_host_packet(acl(1, 0, &[9])).unwrap();
    assert!(!runner.pump_once());
    assert!(runner.pending_input[0].is_some());

    // A command queued behind the held ACL is still answered.
    inject_cmd(0x1009, &[]);
    let mut answered = false;
    for _ in 0..8 {
        runner.pump_once();
        while let Some(packet) = transport::try_receive_controller_packet() {
            let payload = packet.payload();
            if payload[0] == 0x0e && u16::from_le_bytes([payload[3], payload[4]]) == 0x1009 {
                answered = true;
            }
        }
    }
    assert!(answered, "the blocked link wedged the shared input");
    assert!(
        runner.pending_input[0].is_some(),
        "the held ACL is not dropped"
    );
}

#[test]
fn reset_while_only_a_background_role_runs_waits_for_the_radio() {
    let _guard = test_lock();
    for scanning in [false, true] {
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        if scanning {
            runner.scan.enabled = true;
        } else {
            runner.ll.adv.enabled = true;
        }
        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert_eq!(
            runner.bridge.take_radio_request(),
            Some(super::super::connection::RadioRequest::Reset),
            "the owner still gets the stop request"
        );

        // No Command Complete while the radio may still transmit.
        assert!(!runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());

        runner.reset_radio_stopped();
        assert!(!runner.pump_once(), "the slot must retire as well");
        runner.bridge.reset_finished();
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0, &[]);
        assert!(!runner.adv_enabled());
        assert!(!runner.scan.enabled);
    }
}

#[cfg(all(not(single_link), feature = "hci-compact"))]
#[test]
fn dual_in_place_runner_routes_full_packets_with_compact_queues() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut storage = core::mem::MaybeUninit::uninit();
    // SAFETY: exclusively owned, aligned storage, initialized before use.
    let runner = unsafe {
        SoftRunner::new_in_place(storage.as_mut_ptr());
        storage.assume_init_mut()
    };
    assert_eq!(MAX_LINKS, 2);
    open(runner);
    let mut central = info_h(2);
    central.role = crate::ll::Role::Central;
    runner.bridge_slot_mut(1).connected(central).unwrap();
    drain_controller(runner);

    for slot in [1u8, 0, 1] {
        let handle = u16::from(slot) + 1;
        let data = [slot; ACL_DATA_PACKET_LENGTH as usize];
        transport::try_send_host_packet(acl(handle, 0, &data)).unwrap();
        assert!(runner.pump_once());
        let tx = runner.bridge_slot_mut(slot).take_tx_acl().unwrap();
        assert_eq!(&tx.bytes[..tx.len], &data);
        assert!(!runner.bridge_slot_mut(1 - slot).ack_tx(tx.tag));
        assert_eq!(runner.acl_outstanding(), 1);
        assert!(runner.bridge_slot_mut(slot).ack_tx(tx.tag));
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(event.payload(), &[0x13, 5, 1, handle as u8, 0, 1, 0]);
        assert_eq!(runner.acl_outstanding(), 0);
    }
    runner.close_link_slot(1, 0x16);
    drain_controller(runner);
    assert_eq!(runner.bridge.handle(), Some(1));
    assert!(!runner.bridge_slot(1).is_connected());
}

#[cfg(single_link)]
#[test]
fn single_slot_is_reusable() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    assert_eq!(MAX_LINKS, 1);
    assert!(runner.link_bridge(0).is_some());
    assert!(runner.link_bridge(1).is_none());
    assert!(runner.any_link_connected());

    runner.bridge.disconnected(0x13);
    assert!(!runner.any_link_connected());
    runner.bridge.connected(connection_info()).unwrap();
    assert!(runner.any_link_connected());
}

#[cfg(feature = "hci-compact")]
#[test]
fn compact_event_queue_keeps_a_lifecycle_slot() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    open(&mut runner);
    runner.bridge.set_masks(u64::MAX, 0x1f);
    let mut queued = 0;
    while runner.bridge.connection_updated(0, 32, 0, 300).is_ok() {
        queued += 1;
        assert!(queued < 16);
    }
    // One slot stays reserved for Disconnection Complete.
    assert_eq!(queued + 1, super::super::connection::EVENT_CAPACITY);
    runner.bridge.disconnected(0x08);
    assert!(!runner.bridge.is_connected());
}

fn ext_primary(adi: u16, aux: [u8; 3]) -> [u8; 16] {
    let mut dma = [0u8; 16];
    dma[0] = 0x47; // ADV_EXT_IND, TxAdd random
    dma[1] = 7;
    dma[2] = 0x06; // AdvMode 00b, ExtHdrLen 6
    dma[3] = 0x18; // ADI | AuxPtr
    dma[4..6].copy_from_slice(&adi.to_le_bytes());
    dma[6..9].copy_from_slice(&aux);
    dma
}

fn ext_aux(adi: u16, adv_a: [u8; 6], data: &[u8]) -> std::vec::Vec<u8> {
    let mut pdu = std::vec![0u8; 2 + 10 + data.len()];
    pdu[0] = 0x47;
    pdu[1] = (10 + data.len()) as u8;
    pdu[2] = 0x09; // AdvMode 00b, ExtHdrLen 9
    pdu[3] = 0x09; // AdvA | ADI
    pdu[4..10].copy_from_slice(&adv_a);
    pdu[10..12].copy_from_slice(&adi.to_le_bytes());
    pdu[12..].copy_from_slice(data);
    pdu
}

fn enable_ext_scan(runner: &mut SoftRunner, duplicates: bool) {
    // One block for the only supported primary PHY: passive, 30 ms
    // interval, 15 ms window.
    let params = [
        0u8, 0, 0x01, // public, unfiltered, LE 1M
        0, 0x30, 0x00, 0x18, 0x00, // 1M
    ];
    pollster::block_on(async {
        // LE Set Event Mask: legacy reports plus extended reports.
        inject_cmd(0x2001, &[0x1f, 0x10, 0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, u8::from(duplicates), 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
}

fn ext_report<'a>(
    primary: &'a ll_scan::Pdu<'a>,
    secondary: &'a ll_scan::Pdu<'a>,
    data: &'a [u8],
) -> ll_scan::ExtReport<'a> {
    ll_scan::ExtReport {
        primary: primary.ext_header().unwrap(),
        secondary: Some(secondary.ext_header().unwrap()),
        data,
        primary_phy: 1,
        secondary_phy: 2,
        data_status: 0,
        rssi: -42,
    }
}

#[test]
fn ext_scan_params_accept_one_block_per_phy() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);
    let state = runner.ext_scan_state();
    assert!(state.enabled);
    assert_eq!(state.phys, 0x01);
    assert_eq!(state.interval_slots, 0x30);
    assert_eq!(state.window_slots, 0x18);
    assert_eq!(state.own_addr_type, 0);
    assert_eq!(state.scan_type, 0);
}

#[test]
fn extended_roles_gate_address_fal_rl_and_create_conn() {
    // Extended Scan/Adv must behave like legacy for Set Random Address,
    // FAL/RL edits, and Create Connection must stop Extended Scan.
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

    pollster::block_on(async {
        // Filtered Extended Scan pins the Filter Accept List.
        inject_cmd(0x2041, &[0, 1, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        assert!(runner.ext_scan_state().enabled);

        inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
        runner.serve_one().await;
        expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);

        // 0x2035 writes the same shared random address; refuse it too.
        inject_cmd(0x2035, &[0, 0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
        runner.serve_one().await;
        expect_command_complete(0x2035, HCI_COMMAND_DISALLOWED, &[]);

        let fal = [0u8, 1, 2, 3, 4, 5, 0];
        inject_cmd(0x2011, &fal);
        runner.serve_one().await;
        expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);

        // Resolution On + Extended Scan blocks RL edits / disable.
        inject_cmd(0x2042, &[0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        inject_cmd(0x202d, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &[0, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        inject_cmd(0x2027, &[0u8; 39]);
        runner.serve_one().await;
        expect_command_complete(0x2027, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x202d, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x202d, HCI_COMMAND_DISALLOWED, &[]);

        // Create Connection clears Extended Scan like legacy scanning.
        inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
        runner.serve_one().await;
        expect_command_status(0x200d, HCI_SUCCESS);
        assert!(!runner.ext_scan_state().enabled);
        assert!(runner.pending_connect().is_some());

        // 0x2035 is refused while initiating.
        inject_cmd(0x2035, &[0, 0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
        runner.serve_one().await;
        expect_command_complete(0x2035, HCI_COMMAND_DISALLOWED, &[]);

        // Extended Adv also refuses Set Random Address.
        inject_cmd(0x200e, &[]);
        runner.serve_one().await;
        expect_command_complete(0x200e, HCI_SUCCESS, &[]);
        let cancel_evt = transport::try_receive_controller_packet().unwrap();
        assert_eq!(cancel_evt.payload()[0], 0x3e);
        assert_eq!(cancel_evt.payload()[2], 0x01);
        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x33]);
        runner.serve_one().await;
        expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn ext_scan_params_validate_ranges_and_phys() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let ok = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];

    pollster::block_on(async {
        for (params, status) in [
            (&[0u8, 0][..], HCI_INVALID_PARAMETERS),
            (
                &[0u8, 0, 0x00, 0, 0x30, 0x00, 0x18, 0x00][..],
                HCI_INVALID_PARAMETERS,
            ),
            // Bit 2 is Coded; bits 1 and 3+ are reserved. No primary 2M.
            (
                &[0u8, 0, 0x04, 0, 0x30, 0x00, 0x18, 0x00][..],
                HCI_UNSUPPORTED_FEATURE,
            ),
            (
                &[0u8, 0, 0x02, 0, 0x30, 0x00, 0x18, 0x00][..],
                HCI_UNSUPPORTED_FEATURE,
            ),
            (
                &[0u8, 0, 0x08, 0, 0x30, 0x00, 0x18, 0x00][..],
                HCI_UNSUPPORTED_FEATURE,
            ),
            // One block only; the mask selects exactly one PHY.
            (
                &[
                    0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00, 0, 0x30, 0x00, 0x18, 0x00,
                ][..],
                HCI_INVALID_PARAMETERS,
            ),
            // Active scanning, interval/window bounds, window > interval.
            (
                &[0u8, 0, 0x01, 1, 0x30, 0x00, 0x18, 0x00][..],
                HCI_INVALID_PARAMETERS,
            ),
            (
                &[0u8, 0, 0x01, 0, 0x03, 0x00, 0x03, 0x00][..],
                HCI_INVALID_PARAMETERS,
            ),
            (
                &[0u8, 0, 0x01, 0, 0x30, 0x00, 0x31, 0x00][..],
                HCI_INVALID_PARAMETERS,
            ),
        ] {
            inject_cmd(0x2041, params);
            runner.serve_one().await;
            expect_command_complete(0x2041, status, &[]);
        }
        // The exact block for the mask is required.
        inject_cmd(0x2041, &ok);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
    });
    assert_eq!(runner.ext_scan_state().phys, 0x01);

    // Already-enabled scanning refuses a parameter change.
    enable_ext_scan(&mut runner, false);
    pollster::block_on(async {
        inject_cmd(0x2041, &ok);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn ext_scan_enable_validates_duration_and_period() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];

    pollster::block_on(async {
        inject_cmd(0x2041, &params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        for (bytes, status) in [
            ([2u8, 0, 0, 0, 0, 0], HCI_INVALID_PARAMETERS),
            ([1, 2, 0, 0, 0, 0], HCI_INVALID_PARAMETERS),
            // A period without a duration, and one shorter than it.
            ([1, 0, 0, 0, 1, 0], HCI_INVALID_PARAMETERS),
            ([1, 0, 200, 0, 1, 0], HCI_INVALID_PARAMETERS),
            ([0, 0xaa, 0xff, 0xff, 0xff, 0xff], HCI_SUCCESS),
        ] {
            inject_cmd(0x2042, &bytes);
            runner.serve_one().await;
            expect_command_complete(0x2042, status, &[]);
        }
    });
}

#[test]
fn legacy_and_extended_scan_are_mutually_exclusive() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    runner.set_random_addr([0xC1, 0xFF, 0xEE, 0, 0, 0x21]);
    let mut params = scan_params();

    pollster::block_on(async {
        inject_cmd(0x200b, &params);
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &[0, 0, 1, 0, 0x30, 0x00, 0x18, 0x00]);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x200c, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
    });

    enable_ext_scan(&mut runner, false);
    params[5] = 0;
    pollster::block_on(async {
        inject_cmd(0x200b, &params);
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);
    });
}

#[test]
fn ext_scan_report_encodes_the_event() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);
    let data = [0x02, 0x01, 0x06, 0x03, 0xff, 0x34, 0x12];
    let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];
    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x20]);
    let aux_dma = ext_aux(0x1123, adv_a, &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();

    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[0], 0x3e);
    assert_eq!(p[1], 33, "subevent + count + 24 fixed + 7 data");
    assert_eq!(p[2], 0x0d);
    assert_eq!(p[3], 1);
    assert_eq!(&p[4..6], &[0x00, 0x00], "complete, non-connectable");
    assert_eq!(p[6], 1, "random AdvA");
    assert_eq!(&p[7..13], &adv_a);
    assert_eq!(p[13], 1, "primary 1M");
    assert_eq!(p[14], 2, "secondary 2M");
    assert_eq!(p[15], 1, "SID from ADI");
    assert_eq!(p[16], 0x7f, "Tx power unavailable");
    assert_eq!(p[17], (-42i8) as u8);
    assert_eq!(&p[18..20], &[0, 0], "no periodic interval");
    assert_eq!(p[20], 0, "no direct address");
    assert_eq!(&p[21..27], &[0; 6]);
    assert_eq!(p[27], 7);
    assert_eq!(&p[28..35], &data);
}

#[test]
fn ext_scan_report_encodes_periodic_interval_from_sync_info() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);
    let mut sync_info = [0u8; crate::ll::sync::SYNC_INFO_LEN];
    sync_info[2..4].copy_from_slice(&128u16.to_le_bytes());
    let expected = crate::ll::sync::SyncInfo::parse(&sync_info).interval_slots;
    // ExtHdrLen = flags + ADI + SyncInfo = 1 + 2 + 18.
    let mut payload = [0u8; 1 + 21 + 3];
    payload[0] = 21;
    payload[1] = 0x28; // ADI | SyncInfo
    payload[2..4].copy_from_slice(&0x1123u16.to_le_bytes());
    payload[4..22].copy_from_slice(&sync_info);
    payload[22..].copy_from_slice(&[0x02, 0x01, 0x06]);
    let mut dma = std::vec![0u8; 2 + payload.len()];
    dma[0] = 0x47; // ADV_EXT_IND, TxAdd random
    dma[1] = payload.len() as u8;
    dma[2..].copy_from_slice(&payload);
    let primary = ll_scan::Pdu::parse(&dma, true).unwrap();
    let data = &[0x02, 0x01, 0x06];
    let report = ll_scan::ExtReport {
        primary: primary.ext_header().unwrap(),
        secondary: None,
        data,
        primary_phy: 1,
        secondary_phy: 0,
        data_status: 0,
        rssi: -42,
    };

    assert!(runner.push_ext_adv_report(&report));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[0], 0x3e);
    assert_eq!(p[2], 0x0d);
    assert_eq!(p[15], 1, "SID from ADI");
    assert_eq!(
        &p[18..20],
        &expected.to_le_bytes(),
        "Periodic_Advertising_Interval from SyncInfo"
    );
    assert_eq!(&p[28..31], data);
}

#[test]
fn ext_scan_duplicate_filter_uses_the_sid() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, true);
    let data = [0x02, 0x01, 0x06];
    let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];

    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x1123, adv_a, &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
    assert!(!runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));

    // A different advertising set (SID 2) is not a duplicate.
    let primary_dma = ext_primary(0x2123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x2123, adv_a, &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
}

#[test]
fn ext_scan_report_truncates_oversized_data() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);
    let data = [0xab; 240];
    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x1123, [1; 6], &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();

    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[1] as usize, 26 + EXT_REPORT_DATA_MAX);
    assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
    assert_eq!(p[4] & 0x60, 0x40, "data status = truncated");
    assert_eq!(p[27], EXT_REPORT_DATA_MAX as u8);
    assert!(p[28..].iter().all(|&b| b == 0xab));
    assert_eq!(p[28..].len(), EXT_REPORT_DATA_MAX);
}

#[test]
fn report_data_caps_follow_hci_packet_capacity() {
    assert_eq!(EXT_REPORT_DATA_MAX, transport::HCI_PACKET_CAPACITY - 28);
    assert_eq!(
        PERIODIC_REPORT_DATA_MAX,
        transport::HCI_PACKET_CAPACITY - 10
    );
    if transport::HCI_PACKET_CAPACITY == 128 {
        assert_eq!(EXT_REPORT_DATA_MAX, 100);
        assert_eq!(PERIODIC_REPORT_DATA_MAX, 118);
    }
}

#[test]
fn report_data_fits_or_truncates_at_packet_capacity() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);

    let fit = std::vec![0xcd; EXT_REPORT_DATA_MAX];
    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x1123, [1; 6], &fit);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &fit)));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
    assert_eq!(p[4] & 0x60, 0, "data status = complete");
    assert_eq!(p[27] as usize, EXT_REPORT_DATA_MAX);
    assert_eq!(&p[28..], fit.as_slice());

    transport::drain_channels_for_test();
    let over = std::vec![0xcd; EXT_REPORT_DATA_MAX + 1];
    let aux_dma = ext_aux(0x1123, [1; 6], &over);
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &over)));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
    assert_eq!(p[4] & 0x60, 0x40, "data status = truncated");
    assert_eq!(p[27] as usize, EXT_REPORT_DATA_MAX);

    transport::drain_channels_for_test();
    periodic_event_mask(&mut runner);
    let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
    let mut params = [0u8; 14];
    params[1] = 5;
    params[2] = 1;
    params[3..9].copy_from_slice(&addr);
    params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
    pollster::block_on(async {
        inject_cmd(0x2044, &params);
        runner.serve_one().await;
        expect_command_status(0x2044, HCI_SUCCESS);
    });
    let request = runner.pending_create_sync().unwrap();
    assert!(runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
    assert!(runner.pump_once());
    let _ = transport::try_receive_controller_packet().unwrap();

    let fit = std::vec![0x5a; PERIODIC_REPORT_DATA_MAX];
    assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &fit));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
    assert_eq!(p[8], 0, "data status = complete");
    assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
    assert_eq!(&p[10..], fit.as_slice());

    let over = std::vec![0x5a; PERIODIC_REPORT_DATA_MAX + 1];
    assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &over));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
    assert_eq!(p[8], 0x02, "data status = truncated");
    assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
}

#[test]
fn ext_scan_report_anonymous_uses_no_address() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    enable_ext_scan(&mut runner, false);
    let data = [0x02, 0x01, 0x06];
    // Primary: AuxPtr only, no AdvA/ADI. Secondary: no extended header.
    let primary_dma = [0x07, 5, 4, 0x10, 0x19, 0x14, 0x00];
    let aux_dma = [0x07, 4, 0x00, 0x02, 0x01, 0x06];
    let primary = ll_scan::Pdu::parse(&primary_dma, true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();

    assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[6], 0xff, "Address_Type 0xFF for anonymous advertising");
    assert_eq!(&p[7..13], &[0; 6]);
    assert_eq!(p[15], 0xff, "SID 0xFF without ADI");
}

#[test]
fn ext_scan_report_directed_uses_target_rx_add() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];
    let target = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];
    // Scan with the target address so the directed report is not filtered.
    runner.set_random_addr(target);
    pollster::block_on(async {
        inject_cmd(0x2001, &[0x1f, 0x10, 0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &[1, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    // Header: ADV_EXT_IND with TxAdd (random AdvA) and RxAdd (random
    // TargetA). ExtHdrLen 13: flags + AdvA + TargetA.
    let mut primary_dma = [0u8; 16];
    primary_dma[0] = 0x87;
    primary_dma[1] = 14;
    primary_dma[2] = 13;
    primary_dma[3] = 0x03;
    primary_dma[4..10].copy_from_slice(&adv_a);
    primary_dma[10..16].copy_from_slice(&target);
    let data = [0x02, 0x01, 0x06];
    let primary = ll_scan::Pdu::parse(&primary_dma, true).unwrap();
    let report = ll_scan::ExtReport {
        primary: primary.ext_header().unwrap(),
        secondary: None,
        data: &data,
        primary_phy: 1,
        secondary_phy: 0,
        data_status: 0,
        rssi: -42,
    };

    assert!(runner.push_ext_adv_report(&report));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[4] & 0x04, 0x04, "directed event type");
    assert_eq!(p[20], 1, "Direct_Address_Type follows RxAdd");
    assert_eq!(&p[21..27], &target);
}

#[test]
fn ext_scan_timeout_retries_when_the_queue_is_full() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
    pollster::block_on(async {
        // Extended reports (subevent 13) and Scan Timeout (subevent 17).
        inject_cmd(0x2001, &[0, 0x10, 0x01, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 1, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    let data = [0x02, 0x01, 0x06];
    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x1123, [1; 6], &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    let report = ext_report(&primary, &aux, &data);
    // Fill the bridge event queue, leaving only the lifecycle reserve.
    let mut queued = 0;
    while runner.push_ext_adv_report(&report) {
        queued += 1;
        assert!(queued < 32);
    }

    assert!(runner.poll_ext_scan(1_000));
    assert!(
        !runner.poll_ext_scan(11_000),
        "expiry must stop scanning even while the event waits for a slot"
    );
    assert!(!runner.ext_scan_state().enabled);
    assert!(runner.ext_scan_state().timeout_pending);
    assert!(!runner.push_ext_adv_report(&report));

    // Even a disable/enable command must not drop the already-expired timeout.
    let mut saw_timeout = false;
    pollster::block_on(async {
        inject_cmd(0x2042, &[0, 0, 0, 0, 0, 0]);
        for _ in 0..64 {
            while let Some(packet) = transport::try_receive_controller_packet() {
                if packet.payload() == [0x3e, 1, 0x11] {
                    saw_timeout = true;
                }
            }
            runner.pump_once();
        }
    });
    assert!(!runner.ext_scan_state().timeout_pending);
    assert!(saw_timeout, "LE Scan Timeout was never delivered");
}

#[test]
fn ext_scan_anonymous_reports_are_not_cross_deduplicated() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    pollster::block_on(async {
        inject_cmd(0x2001, &[0, 0x10, 0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &[0, 0, 0x01, 0, 0x30, 0, 0x18, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        // Duplicate filtering enabled.
        inject_cmd(0x2042, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    // Primary ADV_EXT_IND with no AdvA and no ADI (anonymous).
    let anon_a = [0x07u8, 4, 0, 0x02, 0x01, 0x06];
    let anon_b = [0x07u8, 4, 0, 0x02, 0x01, 0x04];
    let pdu_a = ll_scan::Pdu::parse(&anon_a, true).unwrap();
    let pdu_b = ll_scan::Pdu::parse(&anon_b, true).unwrap();
    let rep_a = ll_scan::ExtReport {
        primary: pdu_a.ext_header().unwrap(),
        secondary: None,
        data: &[0x02, 0x01, 0x06],
        primary_phy: 1,
        secondary_phy: 0,
        data_status: 0,
        rssi: -50,
    };
    let rep_b = ll_scan::ExtReport {
        primary: pdu_b.ext_header().unwrap(),
        secondary: None,
        data: &[0x02, 0x01, 0x04],
        primary_phy: 1,
        secondary_phy: 0,
        data_status: 0,
        rssi: -52,
    };
    assert!(runner.push_ext_adv_report(&rep_a));
    assert!(
        runner.push_ext_adv_report(&rep_b),
        "distinct anonymous advertisers must not suppress each other"
    );
}

#[test]
fn ext_scan_period_beyond_u32_microseconds() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
    pollster::block_on(async {
        inject_cmd(0x2041, &params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        // 10 ms duration, Period 65535 * 1.28 s (23.3 h).
        inject_cmd(0x2042, &[1, 0, 1, 0, 0xff, 0xff]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    let period = 0xffffu64 * 1_280_000;
    assert!(
        period > u64::from(u32::MAX),
        "test must cross the u32 range"
    );
    let duration = 10_000u64;
    let step_us = 1_000_000u32;
    let mut now = 1_000u32;
    let mut elapsed = 0u64;
    for _ in 0..=period / u64::from(step_us) {
        let in_window = runner.poll_ext_scan(now);
        assert_eq!(
            in_window,
            elapsed % period < duration,
            "phase drift at elapsed {elapsed} µs"
        );
        now = now.wrapping_add(step_us);
        elapsed += u64::from(step_us);
    }
    assert!(runner.ext_scan_state().enabled);
    // The first poll only latches the clock; the rest accumulate one step.
    assert_eq!(
        runner.ext_scan_state().elapsed_us,
        (period / u64::from(step_us)) * u64::from(step_us)
    );
}

#[test]
fn ext_scan_timeout_and_period() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
    pollster::block_on(async {
        // LE Set Event Mask: LE Scan Timeout (subevent 17).
        inject_cmd(0x2001, &[0, 0, 0x01, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 1, 0, 0, 0]); // 10 ms, one-shot
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    assert!(runner.poll_ext_scan(1_000));
    assert!(runner.poll_ext_scan(10_999));
    assert!(!runner.poll_ext_scan(11_000));
    assert!(!runner.ext_scan_state().enabled);
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    assert_eq!(packet.payload(), &[0x3e, 1, 0x11]);

    // A period restarts the same duration instead of timing out.
    pollster::block_on(async {
        inject_cmd(0x2042, &[1, 0, 1, 0, 1, 0]); // 10 ms each 1.28 s
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
    });
    assert!(runner.poll_ext_scan(20_000));
    assert!(!runner.poll_ext_scan(30_000));
    assert!(runner.poll_ext_scan(1_280_000 + 20_000));
    assert!(runner.ext_scan_state().enabled);
}

fn periodic_event_mask(runner: &mut SoftRunner) {
    pollster::block_on(async {
        // Sync Established (14), Report (15), Sync Lost (16).
        inject_cmd(0x2001, &[0, 0xe0, 0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
    });
}

#[test]
fn periodic_adv_commands_configure_and_enable() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    pollster::block_on(async {
        // No set yet: every handle is unknown.
        inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x203e, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        for (params, status) in [
            ([1u8, 0x50, 0, 0x50, 0, 0, 0], HCI_UNKNOWN_ADV_IDENTIFIER),
            ([0, 0x05, 0, 0x50, 0, 0, 0], HCI_INVALID_PARAMETERS),
            ([0, 0x60, 0, 0x50, 0, 0, 0], HCI_INVALID_PARAMETERS),
            ([0, 0x50, 0, 0x50, 0, 0x01, 0], HCI_INVALID_PARAMETERS), // bit0 RFU
        ] {
            inject_cmd(0x203e, &params);
            runner.serve_one().await;
            expect_command_complete(0x203e, status, &[]);
        }
        // Include TxPower is bit 6 (0x0040).
        inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0x40, 0]);
        runner.serve_one().await;
        expect_command_complete(0x203e, HCI_SUCCESS, &[]);
        // 0x203f layout: handle(1), op(1), data_len(1), data.
        inject_cmd(0x203f, &[1, 3, 1, 0xaa]);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        inject_cmd(0x203f, &[0, 3, 2, 0xaa]);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_INVALID_PARAMETERS, &[]);
        // Periodic advertising needs the extended set on air.
        inject_cmd(0x2040, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2040, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2040, &[2, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2040, HCI_INVALID_PARAMETERS, &[]);
        inject_cmd(0x2040, &[1, 1]);
        runner.serve_one().await;
        expect_command_complete(0x2040, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        inject_cmd(0x203f, &[0, 3, 2, 0xaa, 0xbb]);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_SUCCESS, &[]);
        let did = runner.ll.periodic.did;
        let initial_aa = runner.ll.periodic.access_addr;
        runner.ll.ext_adv.did = did ^ 1;
        // Enable with IncludeADI (bit 1).
        inject_cmd(0x2040, &[3, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2040, HCI_SUCCESS, &[]);
        let train = runner.ll.periodic;
        assert_eq!(train.did, did);
        assert_ne!(train.access_addr, initial_aa);
        assert!(crate::ll::conn::valid_access_address(train.access_addr));
        runner.ll.periodic.packet_sent();
        runner.set_periodic_adv_enable(&[3, 0]).unwrap();
        assert_eq!(runner.ll.periodic.event_counter, 1);
        assert_eq!(runner.ll.periodic.access_addr, train.access_addr);
        let ext_did = runner.ll.ext_adv.did;
        runner.set_periodic_adv_data(&[0, 3, 2, 9, 8]).unwrap();
        assert_eq!(runner.ll.ext_adv.did, ext_did);
        let next_did = runner.ll.periodic.did;
        assert_ne!(did, next_did);
        assert_eq!(runner.set_ext_adv_data(&[0, 3, 0, 1, 7]), HCI_SUCCESS);
        assert_eq!(runner.ll.periodic.did, next_did);
        runner.set_periodic_adv_enable(&[0, 0]).unwrap();
        runner.set_periodic_adv_enable(&[3, 0]).unwrap();
        assert_eq!(runner.ll.periodic.did, next_did);
        assert_eq!(runner.ll.periodic.event_counter, 0);
        assert_ne!(runner.ll.periodic.access_addr, train.access_addr);
        assert_ne!(runner.ll.periodic.crc_init, train.crc_init);
        assert!(crate::ll::conn::valid_access_address(
            runner.ll.periodic.access_addr
        ));
    });
    let periodic = runner.ll.periodic;
    assert!(periodic.enabled);
    assert!(periodic.include_adi);
    assert_eq!(periodic.interval_slots, 0x50);
    assert_eq!(periodic.properties, 0x0040);
    assert_eq!(periodic.data_len, 2);
    assert!(periodic.sync_info().is_some());
    // A parameter change while enabled is refused.
    pollster::block_on(async {
        inject_cmd(0x203e, &[0, 0x60, 0, 0x60, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x203e, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2040, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2040, HCI_SUCCESS, &[]);
    });
    assert!(!runner.ll.periodic.enabled);
}

#[test]
fn periodic_adv_data_operations_and_capacity() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    pollster::block_on(async {
        inject_cmd(0x2036, &ext_adv_params_bytes(0));
        runner.serve_one().await;
        expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
        inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x203e, HCI_SUCCESS, &[]);
        // Complete then Intermediate assemble; over-capacity is rejected.
        inject_cmd(0x203f, &[0, 3, 3, 1, 2, 3]);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_SUCCESS, &[]);
        inject_cmd(0x203f, &[0, 0, 2, 4, 5]);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_SUCCESS, &[]);
        let mut stored = 5usize;
        let max_chunk = transport::HCI_PACKET_CAPACITY.saturating_sub(6);
        while stored + max_chunk <= 250 {
            let mut fill = std::vec![0u8; 3 + max_chunk];
            fill[0] = 0;
            fill[1] = 0x00;
            fill[2] = max_chunk as u8;
            inject_cmd(0x203f, &fill);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_SUCCESS, &[]);
            stored += max_chunk;
        }
        let overflow = 250 - stored + 1;
        let mut big = std::vec![0u8; 3 + overflow];
        big[0] = 0;
        big[1] = 0x00;
        big[2] = overflow as u8;
        inject_cmd(0x203f, &big);
        runner.serve_one().await;
        expect_command_complete(0x203f, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
        assert_eq!(runner.ll.periodic.data_len, stored);
    });
    assert_eq!(&runner.ll.periodic.data[..5], &[1, 2, 3, 4, 5]);
}

#[test]
fn create_sync_validates_and_reports() {
    use bt_hci::event::le::{
        LePeriodicAdvertisingReport, LePeriodicAdvertisingSyncEstablished,
        LePeriodicAdvertisingSyncLost,
    };
    use bt_hci::FromHciBytes as _;

    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    periodic_event_mask(&mut runner);
    let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
    let mut params = [0u8; 14];
    params[0] = 0x00;
    params[1] = 5; // SID
    params[2] = 1; // random
    params[3..9].copy_from_slice(&addr);
    params[9..11].copy_from_slice(&0u16.to_le_bytes()); // skip
    params[11..13].copy_from_slice(&0x0064u16.to_le_bytes()); // 1 s
    pollster::block_on(async {
        for (bytes, status) in [
            (
                [0x08, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [0x04, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0],
                HCI_UNSUPPORTED_FEATURE,
            ),
            (
                [
                    0x00, 0x10, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0,
                ],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [
                    0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0xf4, 0x01, 0x64, 0, 0,
                ],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x09, 0, 0],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [
                    0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x01, 0x40, 0,
                ],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [
                    0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0x20,
                ],
                HCI_INVALID_PARAMETERS,
            ),
            (
                [0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 1],
                HCI_UNSUPPORTED_FEATURE,
            ),
            (
                [0x01, 5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x64, 0, 0],
                HCI_UNKNOWN_ADV_IDENTIFIER,
            ),
        ] {
            inject_cmd(0x2044, &bytes);
            runner.serve_one().await;
            expect_command_status(0x2044, status);
        }
        inject_cmd(0x2044, &params);
        runner.serve_one().await;
        expect_command_status(0x2044, HCI_SUCCESS);
        inject_cmd(0x2044, &params);
        runner.serve_one().await;
        expect_command_status(0x2044, HCI_COMMAND_DISALLOWED);
    });
    let request = runner.pending_create_sync().unwrap();
    assert_eq!(request.addr, addr);
    assert_eq!(request.timeout_10ms, 0x64);
    assert!(runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
    assert!(runner.sync_state().is_some());
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[0], 0x3e);
    assert_eq!(p[2], 0x0e);
    let expected_handle = bt_hci::param::SyncHandle::from_hci_bytes_complete(&[0x41, 0]).unwrap();
    let est = LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(&p[3..])
        .expect("bt-hci decode 0x0e");
    assert_eq!(est.sync_handle, expected_handle);
    assert_eq!(est.adv_sid, 5);
    assert_eq!(est.adv_addr.raw(), addr);
    assert_eq!(est.adv_phy, bt_hci::param::PhyKind::Le2M);
    assert_eq!(
        est.periodic_adv_interval,
        bt_hci::param::Duration::from_u16(80)
    );

    // Reports carry Data_Length + Data and decode through bt-hci.
    assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &[1, 2, 3]));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[2], 0x0f);
    let rep =
        LePeriodicAdvertisingReport::from_hci_bytes_complete(&p[3..]).expect("bt-hci decode 0x0f");
    assert_eq!(rep.sync_handle, expected_handle);
    assert_eq!(rep.tx_power, -4);
    assert_eq!(rep.rssi, -50);
    assert_eq!(rep.data, &[1, 2, 3]);

    // Oversized periodic data is truncated to one HCI event packet.
    let oversized = [0x5a; 250];
    assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &oversized));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p[2], 0x0f);
    assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
    assert_eq!(p[8], 0x02, "data status = truncated");
    assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
    assert!(p[10..].iter().all(|&b| b == 0x5a));

    pollster::block_on(async {
        inject_cmd(0x2059, &[0x41, 0, 0x02]);
        runner.serve_one().await;
        expect_command_complete(0x2059, HCI_UNSUPPORTED_FEATURE, &[]);
        inject_cmd(0x2059, &[0x41, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2059, HCI_SUCCESS, &[]);
    });
    assert!(!runner.push_periodic_report(0, 0, 0xff, 0, &[1]));
    assert!(runner.sync_lost(0x0041));
    assert!(runner.pump_once());
    let packet = transport::try_receive_controller_packet().unwrap();
    let p = packet.payload();
    assert_eq!(p, &[0x3e, 3, 0x10, 0x41, 0]);
    let lost = LePeriodicAdvertisingSyncLost::from_hci_bytes_complete(&p[3..])
        .expect("bt-hci decode 0x10");
    assert_eq!(lost.sync_handle, expected_handle);
    assert!(runner.sync_state().is_none());
}

#[test]
fn periodic_list_commands() {
    use bt_hci::event::le::LePeriodicAdvertisingSyncEstablished;
    use bt_hci::FromHciBytes as _;
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    periodic_event_mask(&mut runner);
    let entry = [1u8, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 7];
    pollster::block_on(async {
        inject_cmd(0x204a, &[]);
        runner.serve_one().await;
        expect_command_complete(0x204a, HCI_SUCCESS, &[PERIODIC_LIST_MAX as u8]);
        inject_cmd(0x2047, &entry);
        runner.serve_one().await;
        expect_command_complete(0x2047, HCI_SUCCESS, &[]);
        // Duplicates are invalid; a missing remove is unknown.
        inject_cmd(0x2047, &entry);
        runner.serve_one().await;
        expect_command_complete(0x2047, HCI_INVALID_PARAMETERS, &[]);
        let mut other = entry;
        other[7] = 8;
        inject_cmd(0x2048, &other);
        runner.serve_one().await;
        expect_command_complete(0x2048, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
    });
    assert_eq!(runner.periodic_advertiser_list().count(), 1);
    assert!(runner.pending_create_sync().is_none());
    // With a list entry, options bit0 is accepted and locks the list until cancelled.
    let mut params = [0u8; 14];
    params[0] = 0x01;
    params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
    pollster::block_on(async {
        inject_cmd(0x2044, &params);
        runner.serve_one().await;
        expect_command_status(0x2044, HCI_SUCCESS);
        inject_cmd(0x2049, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2049, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2045, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2045, HCI_SUCCESS, &[]);
        // Cancel also emits Sync Established with Operation Cancelled by Host (0x44).
        runner.pump_once();
        let cancel_ev = transport::try_receive_controller_packet().expect("cancel event");
        assert_eq!(cancel_ev.payload()[2], 0x0e);
        assert_eq!(cancel_ev.payload()[3], HCI_OPERATION_CANCELLED_BY_HOST);
        // Failed events keep a valid PhyKind so bt-hci Host parsers accept them.
        let cancel = LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(
            &cancel_ev.payload()[3..],
        )
        .expect("bt-hci decode cancelled 0x0e");
        assert_eq!(u8::from(cancel.status), HCI_OPERATION_CANCELLED_BY_HOST);
        assert_eq!(cancel.adv_phy, bt_hci::param::PhyKind::Le1M);
        inject_cmd(0x2045, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2045, HCI_COMMAND_DISALLOWED, &[]);
        inject_cmd(0x2048, &entry);
        runner.serve_one().await;
        expect_command_complete(0x2048, HCI_SUCCESS, &[]);
        inject_cmd(0x2049, &[]);
        runner.serve_one().await;
        expect_command_complete(0x2049, HCI_SUCCESS, &[]);
    });
    assert_eq!(runner.periodic_advertiser_list().count(), 0);
}

#[test]
fn sync_lifecycle_events_queue_in_order_under_backpressure() {
    use bt_hci::FromHciBytes as _;
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
    let mut params = [0u8; 14];
    params[0] = 0x00;
    params[1] = 5;
    params[2] = 1;
    params[3..9].copy_from_slice(&addr);
    params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
    let scan_params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
    pollster::block_on(async {
        // Extended report (13) + Sync Established (14) + Sync Lost (16).
        inject_cmd(0x2001, &[0, 0xb0, 0, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        inject_cmd(0x2041, &scan_params);
        runner.serve_one().await;
        expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        inject_cmd(0x2044, &params);
        runner.serve_one().await;
        expect_command_status(0x2044, HCI_SUCCESS);
    });
    let request = runner.pending_create_sync().unwrap();

    // Fill the bridge so lifecycle events must park in pending_sync_meta.
    let data = [0x02, 0x01, 0x06];
    let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
    let aux_dma = ext_aux(0x1123, [1; 6], &data);
    let primary = ll_scan::Pdu::parse(&primary_dma[..9], true).unwrap();
    let aux = ll_scan::Pdu::parse(&aux_dma, true).unwrap();
    let report = ext_report(&primary, &aux, &data);
    let mut queued = 0;
    while runner.push_ext_adv_report(&report) {
        queued += 1;
        assert!(queued < 32);
    }

    assert!(!runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
    assert!(runner.sync_state().is_some());
    assert!(!runner.sync_lost(0x0041));
    assert!(runner.sync_state().is_none());
    // Do not call serve_one while the bridge is full: has_output would wait
    // forever. Drive pump_once + Host drains instead (same as scan timeout).
    assert_eq!(
        runner.create_sync(&params),
        HCI_COMMAND_DISALLOWED,
        "Create Sync must wait until pending lifecycle events drain"
    );

    let mut saw_established = false;
    let mut saw_lost = false;
    let mut lost_before_established = false;
    for _ in 0..64 {
        while let Some(packet) = transport::try_receive_controller_packet() {
            let p = packet.payload();
            if p.len() >= 3 && p[0] == 0x3e {
                if p[2] == 0x0e {
                    saw_established = true;
                    let _ = bt_hci::event::le::LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(
                        &p[3..],
                    )
                    .expect("bt-hci decode pending 0x0e");
                } else if p[2] == 0x10 {
                    if !saw_established {
                        lost_before_established = true;
                    }
                    saw_lost = true;
                }
            }
        }
        runner.pump_once();
        if saw_established && saw_lost {
            break;
        }
    }
    assert!(saw_established, "Sync Established never drained");
    assert!(saw_lost, "Sync Lost never drained");
    assert!(
        !lost_before_established,
        "Sync Lost must not overtake a pending Established"
    );
}

#[cfg(feature = "hci-compact")]
#[test]
fn compact_rings_report_physical_tx_capacity() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();
    // An oversized request must leave the advertised credit window intact.
    runner.set_acl_credits_report(5);
    assert_eq!(runner.acl_credits_report, ACL_CREDITS);
    pollster::block_on(async {
        inject_cmd(0x2002, &[]);
        runner.serve_one().await;
        expect_command_complete(
            0x2002,
            HCI_SUCCESS,
            &[
                ACL_DATA_PACKET_LENGTH as u8,
                (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                ACL_CREDITS,
            ],
        );
    });
}

#[path = "../../../examples/ch58x-common/dtm_rx.rs"]
mod dtm_rx;

#[test]
fn dtm_classic_rx_tx_end_and_bounds() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        // Test End outside a running test is Command Disallowed (§7.8.30).
        inject_cmd(0x201f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x201f, HCI_COMMAND_DISALLOWED, &[]);

        inject_cmd(0x201d, &[40]);
        runner.serve_one().await;
        expect_command_complete(0x201d, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x201d, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x201d, HCI_SUCCESS, &[]);
        assert!(runner.dtm_active());
        assert_eq!(runner.dtm_config().unwrap().ble_channel, 37);
        assert_eq!(runner.dtm_config().unwrap().phy, 1);

        // Second start while active is refused.
        inject_cmd(0x201e, &[0, 37, 0]);
        runner.serve_one().await;
        expect_command_complete(0x201e, HCI_COMMAND_DISALLOWED, &[]);

        let mut stats = [0; 12];
        for crc in [
            None,
            Some(false),
            Some(true),
            Some(false),
            Some(true),
            Some(false),
        ] {
            dtm_rx::record(&mut runner, crc, |slot| stats[slot] += 1);
        }
        assert_eq!(stats[10..], [2, 3]);
        inject_cmd(0x201f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x201f, HCI_SUCCESS, &[2, 0]);
        assert!(runner.dtm_active());
        assert!(runner.dtm_stop_requested());
        // Enable Adv stays refused until the RF owner acks the stop.
        inject_cmd(0x200a, &[1]);
        runner.serve_one().await;
        expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
        runner.dtm_ack_stopped();
        assert!(!runner.dtm_active());

        // Classic Length_Of_Test_Data max is 0x25.
        inject_cmd(0x201e, &[0, 0x26, 0]);
        runner.serve_one().await;
        expect_command_complete(0x201e, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x201e, &[0, 37, 8]);
        runner.serve_one().await;
        expect_command_complete(0x201e, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x201e, &[12, 10, 1]);
        runner.serve_one().await;
        expect_command_complete(0x201e, HCI_SUCCESS, &[]);
        let cfg = runner.dtm_config().unwrap();
        assert_eq!(cfg.mode, crate::ll::dtm::DtmMode::Tx);
        assert_eq!(cfg.ble_channel, 38);
        assert_eq!(cfg.length, 10);
        assert_eq!(cfg.payload_type, 1);

        // TX Test End reports 0x0000 (Core §7.8.30), not the TX count.
        runner.dtm_note_packet();
        runner.dtm_note_packet();
        runner.dtm_note_packet();
        inject_cmd(0x201f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x201f, HCI_SUCCESS, &[0, 0]);
        runner.dtm_ack_stopped();
        assert!(!runner.dtm_active());
    });
}

#[test]
fn dtm_v2_phy_gate_and_busy_roles() {
    let _guard = test_lock();
    transport::drain_channels_for_test();
    let mut runner = SoftRunner::new();

    pollster::block_on(async {
        // Coded PHY is unsupported (no silent 1M).
        inject_cmd(0x2033, &[0, 3, 0]);
        runner.serve_one().await;
        expect_command_complete(0x2033, HCI_UNSUPPORTED_FEATURE, &[]);

        // Modulation_Index outside 0/1 is Invalid Parameters.
        inject_cmd(0x2033, &[0, 1, 2]);
        runner.serve_one().await;
        expect_command_complete(0x2033, HCI_INVALID_PARAMETERS, &[]);

        inject_cmd(0x2034, &[0, 20, 0, 4]);
        runner.serve_one().await;
        expect_command_complete(0x2034, HCI_UNSUPPORTED_FEATURE, &[]);

        if cfg!(feature = "ch573") {
            // Unsupported commands must leave the radio free for a 1M test.
            for (opcode, params) in [
                (0x2033, &[19, 2, 0][..]),
                (0x2034, &[19, 37, 0, 2][..]),
                (0x2034, &[19, 37, 0, 3][..]),
            ] {
                inject_cmd(opcode, params);
                runner.serve_one().await;
                expect_command_complete(opcode, HCI_UNSUPPORTED_FEATURE, &[]);
                assert!(!runner.dtm_active());
            }
        }

        let phy = if cfg!(feature = "ch573") { 1 } else { 2 };
        inject_cmd(0x2034, &[0, 20, 0, phy]);
        runner.serve_one().await;
        expect_command_complete(0x2034, HCI_SUCCESS, &[]);
        assert_eq!(runner.dtm_config().unwrap().phy, phy);

        // While DTM is live, legacy scan enable is refused.
        inject_cmd(0x200b, &[0, 0x10, 0, 0x10, 0, 0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200b, HCI_SUCCESS, &[]);
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);

        inject_cmd(0x201f, &[]);
        runner.serve_one().await;
        expect_command_complete(0x201f, HCI_SUCCESS, &[0, 0]);
        runner.dtm_ack_stopped();

        // With scan enabled, DTM start is refused.
        inject_cmd(0x200c, &[1, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x201d, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x201d, HCI_COMMAND_DISALLOWED, &[]);

        // Clear scan, start DTM, then Reset must wait for RF ack.
        inject_cmd(0x200c, &[0, 0]);
        runner.serve_one().await;
        expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        inject_cmd(0x201d, &[0]);
        runner.serve_one().await;
        expect_command_complete(0x201d, HCI_SUCCESS, &[]);
        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert!(runner.reset_pending());
        assert!(runner.dtm_stop_requested());
        assert!(transport::try_receive_controller_packet().is_none());
        runner.dtm_ack_stopped();
        // Radio ack is not enough; the Reset request slot must retire too.
        assert!(!runner.pump_once());
        runner.bridge.reset_finished();
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        assert!(!runner.dtm_active());
        assert!(!runner.reset_pending());
    });
}
