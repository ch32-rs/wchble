//! Single-radio, per-boot observations. The polling code supplies the exact
//! MMIO sample that decided the outcome. Never clear or reread status here.
use super::Ch592Radio;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

// Read only after the finite run parks. Keep data and advertising separate:
// an advertising response cannot be ACKed by a connection's NESN.
#[no_mangle]
static CH592_RADIO_AUDIT: [AtomicU32; 12] = [const { AtomicU32::new(0) }; 12];

pub(super) fn uncleared(channel: u8) {
    CH592_RADIO_AUDIT[usize::from(channel >= 37)].fetch_add(1, Relaxed);
}

pub(super) fn expired(radio: &Ch592Radio, frame: &[u8], irq: u32, elapsed: u32) {
    let words = &CH592_RADIO_AUDIT;
    if radio.channel >= 37 {
        words[3].fetch_add(1, Relaxed);
    } else if words[2].fetch_add(1, Relaxed) == 0 {
        words[4].store(irq, Relaxed);
        words[5].store(elapsed, Relaxed);
        words[6].store(radio.access_address, Relaxed);
        words[7].store(
            u32::from_le_bytes([frame[0], frame[1], radio.channel, radio.phy_tx as u8]),
            Relaxed,
        );
    }
}

pub(super) fn stopped() {
    CH592_RADIO_AUDIT[8].fetch_add(1, Relaxed);
}

pub(super) fn stop_timeout(cmd: u32, elapsed: u32, channel: u8) {
    CH592_RADIO_AUDIT[9].store(cmd, Relaxed);
    CH592_RADIO_AUDIT[10].store(elapsed, Relaxed);
    CH592_RADIO_AUDIT[11].store(u32::from(channel), Relaxed);
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use crate::rf::txrx::{DmaBuf, RX_DMA_MIN};
    use std::boxed::Box;

    #[test]
    fn distinguish_advertising_stale_and_expired_and_keep_first_data_sample() {
        let rx = Box::leak(Box::new(DmaBuf::<RX_DMA_MIN>::zeroed()));
        let mut radio = Ch592Radio::from_scratch(&mut rx.0);
        let words = &CH592_RADIO_AUDIT;
        uncleared(36);
        uncleared(37);
        radio.channel = 39;
        expired(&radio, &[4, 0], 0x10, 250);
        assert_eq!(words[2].load(Relaxed), 0);
        radio.channel = 12;
        radio.access_address = 0x1234_abcd;
        expired(&radio, &[0x0a, 1, 42], 0x04, 278);
        radio.channel = 4;
        expired(&radio, &[1, 0], 0, 270);
        stopped();
        stop_timeout(0x09, 101, 4);
        assert_eq!(
            words.each_ref().map(|v| v.load(Relaxed)),
            [1, 1, 2, 1, 4, 278, 0x1234_abcd, 0x010c_010a, 1, 9, 101, 4]
        );
    }
}
