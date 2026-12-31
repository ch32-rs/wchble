//! Classify a completed DTM receive before updating HCI Test End.
#[cfg(test)]
use crate as wchble;

pub const RX_OK: usize = 10;
pub const RX_CRC_ERR: usize = 11;

pub fn record(soft: &mut wchble::hci::SoftRunner, crc: Option<bool>, inc: impl FnOnce(usize)) {
    match crc {
        Some(true) => {
            soft.dtm_note_packet();
            inc(RX_OK);
        }
        Some(false) => inc(RX_CRC_ERR),
        None => {}
    }
}
