//! LE Direct Test Mode helpers (Core Vol 6 Part F / WCH EVT RF_dtm).
//!
//! Whitening is left to the RF owner: Phase 4 matches WCH EVT (`WHITE_OFF`).
//! Core Part F leaves whitening on; document that difference at the example.

/// DTM access address (Core Vol 6 Part F / EVT `DTM_AA_VAL`).
pub const DTM_AA: u32 = 0x7176_4129;
/// DTM CRC init (24-bit).
pub const DTM_CRC_INIT: u32 = 0x0055_5555;

/// HCI RF_Channel N (`0..=39`) → BLE channel index (EVT `Choose_CH`).
pub fn rf_channel_to_ble(cch: u8) -> Option<u8> {
    if cch > 39 {
        return None;
    }
    Some(match cch {
        0 => 37,
        12 => 38,
        39 => 39,
        n if n < 12 => n - 1,
        n => n - 2,
    })
}

/// Enhanced DTM PHY gate. CH573 only implements LE 1M. Reject a 2M
/// request before it can reach the radio or reserve the test slot.
pub fn phy_supported(phy: u8) -> bool {
    phy == 1 || (phy == 2 && !cfg!(feature = "ch573"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum DtmMode {
    Rx,
    Tx,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DtmConfig {
    pub mode: DtmMode,
    /// HCI RF_Channel parameter (`0..=39`).
    pub rf_channel: u8,
    /// Mapped BLE channel index (`0..=39`).
    pub ble_channel: u8,
    pub length: u8,
    pub payload_type: u8,
    /// 1 = LE 1M, 2 = LE 2M.
    pub phy: u8,
}

/// PRBS9 as in EVT `PRBS9_Get` (seed `0x01FF`, tap x^9+x^5+1).
pub fn fill_prbs9(out: &mut [u8]) {
    let mut state: u16 = 0x01ff;
    for byte in out.iter_mut() {
        let mut out_data = 0u8;
        for i in 0..8 {
            out_data |= ((state & 1) as u8) << i;
            let bit = (state ^ (state >> 4)) & 1;
            state = (state >> 1) | (bit << 8);
        }
        *byte = out_data;
    }
}

/// PRBS15 as in EVT `PRBS15_Get` (seed `0x7FFF`, tap x^15+x^14+1).
pub fn fill_prbs15(out: &mut [u8]) {
    let mut state: u16 = 0x7fff;
    for byte in out.iter_mut() {
        let mut out_data = 0u8;
        for i in 0..8 {
            out_data |= ((state & 1) as u8) << i;
            let bit = (state ^ (state >> 1)) & 1;
            state = (state >> 1) | (bit << 14);
        }
        *byte = out_data;
    }
}

/// Fill `out` with the Packet_Payload pattern (`0..=7`). Returns false if type is invalid.
pub fn fill_payload(payload_type: u8, out: &mut [u8]) -> bool {
    match payload_type {
        0 => fill_prbs9(out),
        1 => out.fill(0xf0),
        2 => out.fill(0xaa),
        3 => fill_prbs15(out),
        4 => out.fill(0xff),
        5 => out.fill(0x00),
        6 => out.fill(0x0f),
        7 => out.fill(0x55),
        _ => return false,
    }
    true
}

/// Build an EVT-style DTM TX DMA frame: `[payload_type, length, payload…]`.
///
/// `buf` must hold at least `2 + length` bytes. Returns the used length, or
/// `None` if the payload type is invalid or `buf` is too small.
pub fn build_tx_frame(buf: &mut [u8], payload_type: u8, length: u8) -> Option<usize> {
    let need = 2usize + usize::from(length);
    if buf.len() < need || payload_type > 7 {
        return None;
    }
    buf[0] = payload_type;
    buf[1] = length;
    if !fill_payload(payload_type, &mut buf[2..need]) {
        return None;
    }
    Some(need)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choose_ch_matches_evt() {
        assert_eq!(rf_channel_to_ble(0), Some(37));
        assert_eq!(rf_channel_to_ble(12), Some(38));
        assert_eq!(rf_channel_to_ble(39), Some(39));
        assert_eq!(rf_channel_to_ble(1), Some(0));
        assert_eq!(rf_channel_to_ble(11), Some(10));
        assert_eq!(rf_channel_to_ble(13), Some(11));
        assert_eq!(rf_channel_to_ble(38), Some(36));
        assert_eq!(rf_channel_to_ble(40), None);
    }

    #[test]
    fn prbs9_first_bytes_stable() {
        // Fresh seed each call; first octets are deterministic.
        let mut a = [0u8; 16];
        let mut b = [0u8; 16];
        fill_prbs9(&mut a);
        fill_prbs9(&mut b);
        assert_eq!(a, b);
        // Seed 0x01FF, LSB-first: first byte is 0xFF.
        assert_eq!(a[0], 0xff);
    }

    #[test]
    fn prbs15_first_byte() {
        let mut a = [0u8; 4];
        fill_prbs15(&mut a);
        assert_eq!(a[0], 0xff);
    }

    #[test]
    fn payload_types_and_frame() {
        let mut buf = [0u8; 40];
        assert_eq!(build_tx_frame(&mut buf, 1, 8), Some(10));
        assert_eq!(buf[0], 1);
        assert_eq!(buf[1], 8);
        assert_eq!(&buf[2..10], &[0xf0; 8]);

        assert_eq!(build_tx_frame(&mut buf, 5, 3), Some(5));
        assert_eq!(&buf[2..5], &[0x00; 3]);

        assert!(build_tx_frame(&mut buf, 8, 1).is_none());
        assert!(fill_payload(9, &mut buf[..4]) == false);
    }

    #[test]
    fn phy_gate() {
        assert!(phy_supported(1));
        assert_eq!(phy_supported(2), !cfg!(feature = "ch573"));
        assert!(!phy_supported(0));
        assert!(!phy_supported(3));
        assert!(!phy_supported(4));
    }
}
