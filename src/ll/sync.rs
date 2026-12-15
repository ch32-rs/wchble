//! Periodic advertising sync: SyncInfo coding and train timing.
//!
//! Core 5.4 Vol 6 Part B §2.3.4.9 (SyncInfo) and §4.5.6 (periodic channel
//! selection). The train uses CSA #2 with the periodic event counter.

use crate::ll::conn::Csa2;

/// SyncInfo is always 18 octets.
pub const SYNC_INFO_LEN: usize = 18;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SyncInfo {
    /// 13-bit offset to the first periodic packet.
    pub offset: u16,
    /// false = 30 µs units, true = 300 µs.
    pub offset_units_300us: bool,
    /// Offset Adjust; must be 0 in advertising PDUs.
    pub offset_adjust: bool,
    /// Periodic interval in 1.25 ms units (0x0006..=0xffff).
    pub interval_slots: u16,
    /// Channel map, bits 0..36; bit 37+ stays clear.
    pub channel_map: [u8; 5],
    /// Sleep clock accuracy, 3 bits.
    pub sca: u8,
    pub access_addr: u32,
    /// 24-bit CRC init.
    pub crc_init: u32,
    /// Event counter of the first packet.
    pub event_counter: u16,
}

impl SyncInfo {
    pub fn parse(bytes: &[u8; SYNC_INFO_LEN]) -> Self {
        let offset = u16::from_le_bytes([bytes[0], bytes[1]]);
        let mut channel_map = [bytes[4], bytes[5], bytes[6], bytes[7], bytes[8]];
        let sca = channel_map[4] >> 5;
        channel_map[4] &= 0x1f;
        Self {
            offset: offset & 0x1fff,
            offset_units_300us: offset & 0x2000 != 0,
            offset_adjust: offset & 0x4000 != 0,
            interval_slots: u16::from_le_bytes([bytes[2], bytes[3]]),
            channel_map,
            sca,
            access_addr: u32::from_le_bytes([bytes[9], bytes[10], bytes[11], bytes[12]]),
            crc_init: u32::from_le_bytes([bytes[13], bytes[14], bytes[15], 0]) & 0x00ff_ffff,
            event_counter: u16::from_le_bytes([bytes[16], bytes[17]]),
        }
    }

    pub fn encode(&self) -> [u8; SYNC_INFO_LEN] {
        let mut out = [0u8; SYNC_INFO_LEN];
        let offset = (self.offset & 0x1fff)
            | (u16::from(self.offset_units_300us) << 13)
            | (u16::from(self.offset_adjust) << 14);
        out[0..2].copy_from_slice(&offset.to_le_bytes());
        out[2..4].copy_from_slice(&self.interval_slots.to_le_bytes());
        out[4..9].copy_from_slice(&self.channel_map);
        out[8] |= (self.sca & 0x07) << 5;
        out[9..13].copy_from_slice(&self.access_addr.to_le_bytes());
        out[13..16].copy_from_slice(&self.crc_init.to_le_bytes()[..3]);
        out[16..18].copy_from_slice(&self.event_counter.to_le_bytes());
        out
    }

    /// Offset in microseconds to the first AUX_SYNC_IND.
    ///
    /// When Offset Adjust is set (Core §2.3.4.6), add 2.4576 s. Advertising PDUs
    /// must clear that bit; receivers still honour it when present.
    pub fn offset_us(&self) -> u32 {
        let base = u32::from(self.offset) * if self.offset_units_300us { 300 } else { 30 };
        if self.offset_adjust {
            base.saturating_add(2_457_600)
        } else {
            base
        }
    }

    pub fn interval_us(&self) -> u32 {
        u32::from(self.interval_slots) * 1_250
    }

    /// Periodic channel for one event (CSA #2 with the event counter).
    pub fn channel(&self, event_counter: u16) -> Option<u8> {
        Csa2::new(self.channel_map, self.access_addr)
            .ok()
            .map(|csa| csa.next_channel(event_counter))
    }
}

/// Receive-side timing for one established periodic train.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SyncReceiver {
    pub info: SyncInfo,
    pub sync_handle: u16,
    /// Sync timeout in 10 ms units.
    pub timeout_10ms: u16,
    /// Start of the next periodic event, µs.
    next_us: u32,
    /// Event counter of the next event.
    next_counter: u16,
}

impl SyncReceiver {
    /// `anchor_us` is the capture time of the packet carrying SyncInfo.
    ///
    /// `grace_us` is how late after the nominal start the first event may still
    /// be attempted (same meaning as [`Self::catch_up`]). Pass the RX window so
    /// a just-due first event is not skipped at construction.
    pub fn new(
        info: SyncInfo,
        sync_handle: u16,
        anchor_us: u32,
        timeout_10ms: u16,
        now_us: u32,
        grace_us: u32,
    ) -> Option<Self> {
        if info.interval_slots < 0x0006 || info.channel(0).is_none() {
            return None;
        }
        let mut receiver = Self {
            info,
            sync_handle,
            timeout_10ms,
            next_us: anchor_us.wrapping_add(info.offset_us()),
            next_counter: info.event_counter,
        };
        receiver.catch_up(now_us, grace_us);
        Some(receiver)
    }

    /// Skip events whose receive window has already closed; each skipped event
    /// advances the counter (Core 5.4 Vol 6 Part B §4.5.6.2).
    ///
    /// `grace_us` is how late after the nominal start an event may still be
    /// attempted. Using `0` matches a pure schedule; the scanner passes its
    /// hardware window so a just-due event is not dropped before RX opens.
    pub fn catch_up(&mut self, now_us: u32, grace_us: u32) {
        let interval = self.info.interval_us();
        let mut guard = 0;
        while now_us.wrapping_sub(self.next_us) as i32 > grace_us as i32 && guard < 65_536 {
            self.next_us = self.next_us.wrapping_add(interval);
            self.next_counter = self.next_counter.wrapping_add(1);
            guard += 1;
        }
    }

    /// `(due_us, channel, event_counter)` for the next event.
    pub fn next_event(&self) -> Option<(u32, u8, u16)> {
        self.info
            .channel(self.next_counter)
            .map(|channel| (self.next_us, channel, self.next_counter))
    }

    /// Anchor `next_us` to the actual capture time of the current event before
    /// advancing, so clock skew between advertiser and receiver does not add up.
    pub fn resync(&mut self, captured_at_us: u32) {
        self.next_us = captured_at_us;
    }

    /// Record a completed event and schedule the following one.
    pub fn advance(&mut self) {
        self.next_us = self.next_us.wrapping_add(self.info.interval_us());
        self.next_counter = self.next_counter.wrapping_add(1);
    }

    /// True when nothing arrived for longer than the sync timeout.
    pub fn expired(&self, last_rx_us: u32, now_us: u32) -> bool {
        let timeout = u32::from(self.timeout_10ms) * 10_000;
        timeout != 0 && now_us.wrapping_sub(last_rx_us) >= timeout
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info() -> SyncInfo {
        SyncInfo {
            offset: 200,
            offset_units_300us: false,
            offset_adjust: false,
            interval_slots: 80,
            channel_map: [0xff, 0xff, 0xff, 0xff, 0x1f],
            sca: 5,
            access_addr: 0x8e89_bed6,
            crc_init: 0xab_cdef,
            event_counter: 0,
        }
    }

    #[test]
    fn sync_info_round_trips() {
        let info = info();
        let bytes = info.encode();
        assert_eq!(bytes.len(), 18);
        assert_eq!(bytes[8] >> 5, 5, "SCA sits in the top bits of ChM[4]");
        let parsed = SyncInfo::parse(&bytes);
        assert_eq!(parsed, info);
        assert_eq!(parsed.offset_us(), 6_000);
        assert_eq!(parsed.interval_us(), 100_000);
    }

    #[test]
    fn sync_info_300us_units_and_masks() {
        let mut info = info();
        info.offset = 0x1fff;
        info.offset_units_300us = true;
        info.offset_adjust = true;
        let parsed = SyncInfo::parse(&info.encode());
        assert_eq!(parsed.offset, 0x1fff);
        assert!(parsed.offset_units_300us);
        assert!(parsed.offset_adjust);
        assert_eq!(parsed.offset_us(), 0x1fff * 300 + 2_457_600);
        assert_eq!(parsed.channel_map, [0xff, 0xff, 0xff, 0xff, 0x1f]);
    }

    #[test]
    fn periodic_channel_matches_csa2_vectors() {
        // Same AA/map as the connection CSA #2 sample vectors.
        let info = info();
        for (event, channel) in [(0, 25), (1, 20), (2, 6), (3, 21)] {
            assert_eq!(info.channel(event), Some(channel));
        }
    }

    #[test]
    fn receiver_skips_past_events_and_advances() {
        // offset 6 ms, interval 100 ms
        let info = info();
        // Construction with grace keeps a just-due first event.
        let mut rx = SyncReceiver::new(info, 0x0041, 1_000, 30, 7_200, 500).unwrap();
        assert_eq!(rx.next_event(), Some((7_000, 25, 0)));
        // Exactly at the due time stays receivable when grace covers it.
        rx.catch_up(7_000, 500);
        assert_eq!(rx.next_event(), Some((7_000, 25, 0)));
        rx.catch_up(7_501, 500);
        assert_eq!(rx.next_event(), Some((107_000, 20, 1)));
        // Without grace the same late construction would already have skipped.
        let skipped = SyncReceiver::new(info, 0x0042, 1_000, 30, 7_200, 0).unwrap();
        assert_eq!(skipped.next_event(), Some((107_000, 20, 1)));
        rx.advance();
        assert_eq!(rx.next_event(), Some((207_000, 6, 2)));
        rx.resync(207_150);
        rx.advance();
        assert_eq!(rx.next_event(), Some((307_150, 21, 3)));
        assert!(!rx.expired(0, 299_999));
        assert!(rx.expired(0, 300_000));
    }
}
