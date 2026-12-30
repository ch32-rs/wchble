//! Synthetic central for the actual CH573 executor, Host queues and GATT app.
//! Inject at the bridge, below Trouble. This does not test RF or LL timing.

use super::{Characteristic, Duration, Ordering, SoftRunner, Timer, GATTSTATS, P5STATS};
use core::sync::atomic::AtomicU32;
use wchble::hci::ConnectionInfo;
use wchble::ll::Role;

static HANDLES: AtomicU32 = AtomicU32::new(0);

pub fn set_handles(value: &Characteristic<u32>) {
    HANDLES.store(
        u32::from(value.handle) | (u32::from(value.cccd_handle.unwrap()) << 16),
        Ordering::Relaxed,
    );
}

async fn wait_until(soft: &mut SoftRunner, ready: impl Fn(&SoftRunner) -> bool) {
    for _ in 0..1000 {
        soft.pump_once();
        if ready(soft) {
            return;
        }
        Timer::after(Duration::from_millis(1)).await;
    }
    panic!("Host did not progress");
}

fn request(soft: &mut SoftRunner, att: &[u8]) {
    // All test PDUs fit in one L2CAP fragment on the fixed ATT channel.
    let mut pdu = [0u8; 11];
    pdu[0] = att.len() as u8;
    pdu[2] = 4;
    pdu[4..4 + att.len()].copy_from_slice(att);
    assert!(soft.bridge.receive_acl(2, &pdu[..4 + att.len()]).is_ok());
}

async fn expect(soft: &mut SoftRunner, att: &[u8]) {
    wait_until(soft, |s| s.bridge.has_tx_acl()).await;
    let tx = soft.bridge.take_tx_acl().unwrap();
    assert!(tx.llid == 2 && tx.len == att.len() + 4);
    assert!(tx.bytes[..4] == [att.len() as u8, 0, 4, 0]);
    assert!(&tx.bytes[4..tx.len] == att);
    assert!(soft.bridge.ack_tx(tx.tag));
}

/// Repeat with the same handle to exercise slot reuse. Leave the last link
/// live for the controller's unconfirmed-stop notification and flush loop.
pub async fn exercise(soft: &mut SoftRunner) {
    let [lo, hi, cfg_lo, cfg_hi] = HANDLES.load(Ordering::Relaxed).to_le_bytes();
    for (index, reason) in [0x08u8, 0x13, 0x16, 0x1f].into_iter().enumerate() {
        let count = index as u32 + 1;
        wait_until(soft, |s| {
            s.adv_enabled() && P5STATS[16].load(Ordering::Relaxed) == 2
        })
        .await;
        soft.ll.adv.enabled = false;
        assert!(soft
            .bridge
            .connected(ConnectionInfo {
                handle: 1,
                role: Role::Peripheral,
                peer_address_type: 1,
                peer_address: [1, 2, 3, 4, 5, 0xc6],
                interval: 24,
                latency: 0,
                supervision_timeout: 200,
                master_clock_accuracy: 0,
                peer_rpa: None,
                local_rpa: None,
                peer_identity: None,
            })
            .is_ok());
        wait_until(soft, |_| GATTSTATS[6].load(Ordering::Relaxed) == count).await;

        // The previous write must survive dropping and rebuilding GattConnection.
        request(soft, &[0x0a, lo, hi]);
        expect(soft, &[0x0b, index as u8, 0, 0, 0]).await;
        // A new unbonded connection must not inherit the subscription.
        // A write before subscribing gets a response but no notification.
        request(soft, &[0x12, lo, hi, 0xaa, 0xbb, 0xcc, 0xdd]);
        expect(soft, &[0x13]).await;
        assert!(GATTSTATS[2].load(Ordering::Relaxed) == count - 1);
        request(soft, &[0x12, cfg_lo, cfg_hi, 1, 0]);
        expect(soft, &[0x13]).await;
        request(soft, &[0x12, lo, hi, count as u8, 0, 0, 0]);
        expect(soft, &[0x13]).await;
        expect(soft, &[0x1b, lo, hi, count as u8, 0, 0, 0]).await;

        if reason == 0x1f {
            return;
        }
        soft.connection_closed(reason);
        wait_until(soft, |_| GATTSTATS[5].load(Ordering::Relaxed) == count).await;
        assert!(GATTSTATS[7].load(Ordering::Relaxed) as u8 == reason);
    }
}
