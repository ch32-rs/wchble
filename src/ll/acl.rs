//! Fixed-size legacy data PDUs and one-outstanding-packet SN/NESN handling.

/// Direction of an ACL fragment relative to the controller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum AclDir {
    ToHost,
    FromHost,
}

/// Minimal ACL fragment descriptor (no ownership of bytes yet).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AclFragment {
    pub handle: u16,
    pub dir: AclDir,
    pub len: u16,
}

/// Storage limit including the MIC (255 octets on CH592, 251 by default, 128 with
/// `ll-packet-128`, 31 with
/// `ch573-legacy-ll`). [`LinkSequence::set_max_payloads`] applies the
/// negotiated per-link limits within this bound.
pub const MAX_LEGACY_PAYLOAD: usize = crate::ll::enc::MAX_ENCRYPTED;

use super::dle::{LL_DEFAULT_RX_PAYLOAD, LL_LEGACY_PAYLOAD, LL_MAX_PAYLOAD};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TxError {
    Busy,
    Length,
    Llid,
}

/// Two-byte data-channel header followed by the legacy payload, no CRC.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C, align(4))]
pub struct DataPdu {
    bytes: [u8; MAX_LEGACY_PAYLOAD + 2],
}

impl DataPdu {
    pub fn new(llid: u8, payload: &[u8]) -> Result<Self, TxError> {
        if payload.len() > MAX_LEGACY_PAYLOAD {
            return Err(TxError::Length);
        }
        if !(1..=3).contains(&llid) || (llid != 1 && payload.is_empty()) {
            return Err(TxError::Llid);
        }
        let mut pdu = Self {
            bytes: [0; MAX_LEGACY_PAYLOAD + 2],
        };
        pdu.bytes[0] = llid;
        pdu.bytes[1] = payload.len() as u8;
        pdu.bytes[2..payload.len() + 2].copy_from_slice(payload);
        Ok(pdu)
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..usize::from(self.bytes[1]) + 2]
    }

    pub fn payload(&self) -> &[u8] {
        &self.as_bytes()[2..]
    }
    pub fn llid(&self) -> u8 {
        self.bytes[0] & 3
    }
    pub fn header(&self) -> u8 {
        self.bytes[0]
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RxStatus {
    Invalid,
    Duplicate,
    Backpressure,
    Accepted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RxOutcome {
    pub status: RxStatus,
    pub tx_acked: bool,
}

/// Reliable transport for data and controls alike. A queued PDU, including an
/// empty PDU, remains outstanding until a CRC-valid peer NESN acknowledges it.
#[derive(Debug, Clone)]
pub struct LinkSequence {
    expected_rx_sn: bool,
    tx_sn: bool,
    // Reuse the PDU storage across acknowledgements. Clearing a maximum-size
    // frame for every empty reply consumes a substantial part of the IFS.
    outstanding: DataPdu,
    outstanding_valid: bool,
    tx_attempted: bool,
    tx_max_payload: u16,
    rx_max_payload: u16,
    more_data: bool,
}

impl Default for LinkSequence {
    fn default() -> Self {
        Self::new()
    }
}

impl LinkSequence {
    pub const fn new() -> Self {
        Self {
            expected_rx_sn: false,
            tx_sn: false,
            outstanding: DataPdu {
                bytes: [0; MAX_LEGACY_PAYLOAD + 2],
            },
            outstanding_valid: false,
            tx_attempted: false,
            tx_max_payload: LL_LEGACY_PAYLOAD,
            rx_max_payload: LL_DEFAULT_RX_PAYLOAD,
            more_data: false,
        }
    }

    /// MD for the next transmissions: more data follows the PDU in this
    /// event, so the Central keeps the event open (Vol 6 Part B §4.5.6).
    pub fn set_more_data(&mut self, more: bool) {
        self.more_data = more;
    }

    /// Apply the negotiated on-air limits (MIC included). Values are clamped
    /// to the legacy minimum and the DLE maximum.
    pub fn set_max_payloads(&mut self, tx: u16, rx: u16) {
        self.tx_max_payload = tx.clamp(LL_LEGACY_PAYLOAD, LL_MAX_PAYLOAD);
        self.rx_max_payload = rx.clamp(LL_LEGACY_PAYLOAD, LL_MAX_PAYLOAD);
    }

    pub fn tx_max_payload(&self) -> u16 {
        self.tx_max_payload
    }

    pub fn rx_max_payload(&self) -> u16 {
        self.rx_max_payload
    }

    pub fn expected_rx_sn(&self) -> bool {
        self.expected_rx_sn
    }
    pub fn tx_sn(&self) -> bool {
        self.tx_sn
    }
    pub fn has_outstanding(&self) -> bool {
        self.outstanding_valid
    }

    pub(super) fn outstanding_len(&self) -> u16 {
        if self.outstanding_valid {
            u16::from(self.outstanding.bytes[1])
        } else {
            0
        }
    }

    #[inline(always)]
    pub fn queue(&mut self, llid: u8, payload: &[u8]) -> Result<(), TxError> {
        self.queue_with_limit(llid, payload, self.tx_max_payload)
    }

    /// A ciphertext already committed to a packet counter was sized at
    /// prefetch. A later DLE reduction applies only to new PDUs (Core 5.4,
    /// Vol 6 Part B §4.5.10). Still enforce the physical buffer bound.
    #[inline(always)]
    pub(super) fn queue_prefetched(&mut self, llid: u8, payload: &[u8]) -> Result<(), TxError> {
        self.queue_with_limit(llid, payload, LL_MAX_PAYLOAD)
    }

    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    fn queue_with_limit(&mut self, llid: u8, payload: &[u8], limit: u16) -> Result<(), TxError> {
        if self.outstanding_valid {
            return Err(TxError::Busy);
        }
        if payload.len() > usize::from(limit) {
            return Err(TxError::Length);
        }
        if !(1..=3).contains(&llid) || (llid != 1 && payload.is_empty()) {
            return Err(TxError::Llid);
        }
        self.outstanding.bytes[0] = llid;
        self.outstanding.bytes[1] = payload.len() as u8;
        self.outstanding.bytes[2..payload.len() + 2].copy_from_slice(payload);
        self.outstanding_valid = true;
        self.tx_attempted = false;
        Ok(())
    }

    /// Prepare a transmission, automatically creating an empty continuation
    /// when idle. Invoke only when committing this PDU to a radio transmission:
    /// this marks it as sent. The SN and payload survive all retries; NESN is
    /// refreshed to acknowledge the newest accepted peer packet.
    pub fn tx_pdu(&mut self) -> DataPdu {
        // Preserve the value-returning API's zeroed unused bytes even when
        // the retained backing store previously held a longer packet.
        let mut result = DataPdu {
            bytes: [0; MAX_LEGACY_PAYLOAD + 2],
        };
        self.write_tx_pdu(&mut result.bytes);
        result
    }

    /// Prepare the outstanding PDU directly in the radio buffer.
    /// Only the on-air bytes are copied, including for empty retransmissions.
    /// The returned length and the PDU length octet delimit the valid bytes;
    /// the retained backing store may contain stale bytes after that boundary.
    pub fn write_tx_pdu(&mut self, out: &mut [u8]) -> usize {
        let len = self.prepare_tx_pdu(out);
        self.note_tx_attempt();
        len
    }

    /// Stage a PDU without making a first attempt eligible for peer ACK.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    #[inline(never)]
    pub(crate) fn prepare_tx_pdu(&mut self, out: &mut [u8]) -> usize {
        if !self.outstanding_valid {
            self.outstanding.bytes[0] = 1;
            self.outstanding.bytes[1] = 0;
            self.outstanding_valid = true;
        }
        let pdu = &mut self.outstanding;
        pdu.bytes[0] = (pdu.bytes[0] & 3)
            | (u8::from(self.expected_rx_sn) << 2)
            | (u8::from(self.tx_sn) << 3)
            | (u8::from(self.more_data) << 4);
        let frame = pdu.as_bytes();
        out[..frame.len()].copy_from_slice(frame);
        frame.len()
    }

    /// The radio may have sent this PDU. Keep it eligible for a peer ACK
    /// across retries, including a retry rejected before transmission.
    pub(crate) fn note_tx_attempt(&mut self) {
        self.tx_attempted = true;
    }

    /// Process only a fully received PDU whose declared length matches
    /// `payload.len()`. `accept` means storage/handler capacity was reserved.
    /// On backpressure the peer's packet is not acknowledged, but its NESN
    /// can still acknowledge our outstanding packet. Duplicates are never
    /// delivered twice. The caller delivers payload only on `Accepted`.
    /// Header RFU bits 6 and 7 are ignored. CP=1 (a third CTEInfo header byte)
    /// is not supported by this two-byte-header legacy path.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    #[cfg_attr(small_ram_highcode, inline(never))]
    pub fn on_rx(&mut self, header: u8, payload: &[u8], crc_ok: bool, accept: bool) -> RxOutcome {
        let llid = header & 3;
        if !crc_ok
            || header & 0x20 != 0 // CP=1 requires a third header byte; not supported.
            || llid == 0
            || (llid != 1 && payload.is_empty())
            || payload.len() > MAX_LEGACY_PAYLOAD
            || payload.len() > usize::from(self.rx_max_payload)
        {
            return RxOutcome {
                status: RxStatus::Invalid,
                tx_acked: false,
            };
        }
        let peer_nesn = header & 4 != 0;
        let tx_acked = self.outstanding_valid && self.tx_attempted && peer_nesn != self.tx_sn;
        if tx_acked {
            self.outstanding_valid = false;
            self.tx_attempted = false;
            self.tx_sn = !self.tx_sn;
        }
        let status = if (header & 8 != 0) != self.expected_rx_sn {
            RxStatus::Duplicate
        } else if !accept {
            RxStatus::Backpressure
        } else {
            self.expected_rx_sn = !self.expected_rx_sn;
            RxStatus::Accepted
        };
        RxOutcome { status, tx_acked }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn empty_continuation_acknowledges_but_empty_control_is_invalid() {
        let mut link = super::LinkSequence::new();
        link.queue(2, &[0xaa]).unwrap();
        link.tx_pdu();
        let invalid = link.on_rx(0x07, &[], true, true);
        assert_eq!(invalid.status, super::RxStatus::Invalid);
        assert!(!invalid.tx_acked);
        assert!(link.has_outstanding());
        let valid = link.on_rx(0x05, &[], true, true);
        assert_eq!(valid.status, super::RxStatus::Accepted);
        assert!(valid.tx_acked);
        assert!(!link.has_outstanding());
    }

    #[test]
    fn direct_tx_preserves_empty_retransmission_and_payload() {
        let mut link = super::LinkSequence::new();
        let mut out = [0u8; super::MAX_LEGACY_PAYLOAD + 2];
        let len = link.write_tx_pdu(&mut out);
        assert_eq!(&out[..len], &[1, 0]);
        assert_eq!(link.write_tx_pdu(&mut out), len);
        assert_eq!(&out[..len], &[1, 0]);
        let _ = link.on_rx(0x05, &[], true, true);
        link.queue(2, &[0xaa, 0xbb]).unwrap();
        let len = link.write_tx_pdu(&mut out);
        assert_eq!(&out[2..len], &[0xaa, 0xbb]);
    }

    #[test]
    fn acknowledged_payload_is_not_reused_by_empty_packet() {
        let mut link = super::LinkSequence::new();
        let mut out = [0u8; super::MAX_LEGACY_PAYLOAD + 2];
        link.queue(2, &[0xaa, 0xbb, 0xcc]).unwrap();
        assert_eq!(link.write_tx_pdu(&mut out), 5);
        assert!(link.on_rx(0x05, &[], true, true).tx_acked);
        let len = link.write_tx_pdu(&mut out);
        assert_eq!(len, 2);
        assert_eq!(out[0] & 3, 1);
        assert_eq!(out[1], 0);
        let value = link.tx_pdu();
        assert_eq!(value.bytes[2], 0);
    }
    use super::*;

    #[test]
    fn md_bit_follows_the_more_data_flag() {
        let mut link = LinkSequence::new();
        assert_eq!(link.tx_pdu().header() & 0x10, 0, "MD clear by default");

        let mut link = LinkSequence::new();
        link.queue(2, &[1, 2, 3]).unwrap();
        link.set_more_data(true);
        let pdu = link.tx_pdu();
        assert_eq!(
            pdu.header() & 0x10,
            0x10,
            "MD set while more data is queued"
        );
        assert_eq!(pdu.llid(), 2, "LLID unchanged");
        assert_eq!(pdu.payload(), &[1, 2, 3]);

        // A retransmission of the same PDU reflects the current flag; SN and
        // payload stay identical.
        link.set_more_data(false);
        let retry = link.tx_pdu();
        assert_eq!(retry.header() & 0x10, 0);
        assert_eq!(retry.header() & 0x0f, pdu.header() & 0x0f);
        assert_eq!(retry.payload(), pdu.payload());
    }

    #[test]
    fn pdu_bounds_and_llid() {
        // One header + length octet and the largest payload, rounded up to
        // the four-octet alignment the radio DMA expects.
        assert_eq!(
            core::mem::size_of::<DataPdu>(),
            (MAX_LEGACY_PAYLOAD + 2 + 3) / 4 * 4
        );
        assert_eq!(core::mem::align_of::<DataPdu>(), 4);
        assert_eq!(DataPdu::new(1, &[]).unwrap().as_bytes(), &[1, 0]);
        assert_eq!(
            DataPdu::new(2, &[1; MAX_LEGACY_PAYLOAD])
                .unwrap()
                .as_bytes()
                .len(),
            MAX_LEGACY_PAYLOAD + 2
        );
        assert_eq!(
            DataPdu::new(2, &[1; MAX_LEGACY_PAYLOAD + 1]),
            Err(TxError::Length)
        );
        assert_eq!(DataPdu::new(0, &[1]), Err(TxError::Llid));
        assert_eq!(DataPdu::new(3, &[]), Err(TxError::Llid));
        assert_eq!(DataPdu::new(2, &[]), Err(TxError::Llid));
    }

    #[test]
    fn one_acl_fragment_of_encrypted_plaintext_is_accepted() {
        // 24 plaintext octets plus the MIC is the on-air size an Android
        // Central uses for L2CAP fragments without DLE; refusing it stalls
        // the link because the peer retransmits an unacknowledged PDU.
        let encrypted = 24 + crate::crypto::BLE_MIC_LEN;
        assert!(encrypted > 27, "the legacy limit would have refused this");
        let mut link = LinkSequence::new();
        assert_eq!(
            link.on_rx(0x02, &[1; 24 + crate::crypto::BLE_MIC_LEN][..], true, true)
                .status,
            RxStatus::Accepted
        );
        let mut link = LinkSequence::new();
        assert_eq!(
            link.on_rx(0x02, &[1; MAX_LEGACY_PAYLOAD + 1][..], true, true)
                .status,
            RxStatus::Invalid
        );
    }

    #[test]
    fn negotiated_limits_gate_tx_storage_and_rx_acceptance() {
        let mut link = LinkSequence::new();
        assert_eq!(link.tx_max_payload(), 27);
        assert_eq!(link.rx_max_payload(), 31);
        assert_eq!(link.queue(2, &[1; 28]), Err(TxError::Length));
        assert_eq!(
            link.on_rx(2, &[1; 32], true, true).status,
            RxStatus::Invalid
        );

        const LIMIT: usize = MAX_LEGACY_PAYLOAD;
        link.set_max_payloads(LL_MAX_PAYLOAD, LL_MAX_PAYLOAD);
        assert_eq!(link.tx_max_payload(), LIMIT as u16);
        assert_eq!(
            link.on_rx(2, &[1; LIMIT], true, true).status,
            RxStatus::Accepted
        );
        assert_eq!(
            link.on_rx(2, &[1; LIMIT + 1], true, true).status,
            RxStatus::Invalid
        );
        assert_eq!(link.queue(2, &[1; LIMIT + 1]), Err(TxError::Length));
        assert_eq!(
            link.queue_prefetched(2, &[1; LIMIT + 1]),
            Err(TxError::Length)
        );
        assert!(link.queue(2, &[1; LIMIT]).is_ok());
        assert_eq!(link.queue_prefetched(2, &[1; 28]), Err(TxError::Busy));
        // Clamping protects the buffers from caller mistakes.
        link.set_max_payloads(0, u16::MAX);
        assert_eq!(link.tx_max_payload(), 27);
        assert_eq!(link.rx_max_payload(), LIMIT as u16);
    }

    #[test]
    fn retry_preserves_payload_sn_and_updates_nesn() {
        let mut link = LinkSequence::new();
        link.queue(2, &[1, 2, 3]).unwrap();
        let first = link.tx_pdu();
        assert_eq!(first.header(), 2);
        assert_eq!(link.tx_pdu(), first);
        let rx = link.on_rx(1, &[], true, true);
        assert_eq!(
            rx,
            RxOutcome {
                status: RxStatus::Accepted,
                tx_acked: false
            }
        );
        let retry = link.tx_pdu();
        assert_eq!(retry.header(), 6);
        assert_eq!(retry.payload(), first.payload());
        assert!(!link.tx_sn());
        assert_eq!(link.queue(3, &[0x07, 0x14]), Err(TxError::Busy));
        let rx = link.on_rx(0x0d, &[], true, true);
        assert_eq!(
            rx,
            RxOutcome {
                status: RxStatus::Accepted,
                tx_acked: true
            }
        );
        assert!(link.tx_sn());
        assert!(!link.has_outstanding());
        link.queue(3, &[0x07, 0x14]).unwrap();
        assert_eq!(link.tx_pdu().header(), 0x0b);
    }

    #[test]
    fn duplicate_can_ack_without_redelivery() {
        let mut link = LinkSequence::new();
        assert_eq!(link.on_rx(1, &[7], true, true).status, RxStatus::Accepted);
        link.queue(2, &[8]).unwrap();
        link.tx_pdu();
        let duplicate = link.on_rx(5, &[7], true, true);
        assert_eq!(
            duplicate,
            RxOutcome {
                status: RxStatus::Duplicate,
                tx_acked: true
            }
        );
        assert!(link.expected_rx_sn());
        assert!(link.tx_sn());
        assert_eq!(link.on_rx(5, &[7], true, true).status, RxStatus::Duplicate);
        assert!(link.tx_sn());
    }

    #[test]
    fn full_rx_buffer_does_not_ack_new_payload_but_processes_peer_ack() {
        let mut link = LinkSequence::new();
        link.tx_pdu();
        let full = link.on_rx(5, &[7], true, false);
        assert_eq!(
            full,
            RxOutcome {
                status: RxStatus::Backpressure,
                tx_acked: true
            }
        );
        assert!(!link.expected_rx_sn());
        assert!(link.tx_sn());
        assert_eq!(link.on_rx(5, &[7], true, true).status, RxStatus::Accepted);
        assert!(link.expected_rx_sn());
    }

    #[test]
    fn empty_packets_are_outstanding_and_retried() {
        let mut link = LinkSequence::new();
        let empty = link.tx_pdu();
        assert_eq!(empty.as_bytes(), &[1, 0]);
        assert!(link.has_outstanding());
        assert_eq!(link.queue(3, &[2, 0x13]), Err(TxError::Busy));
        assert_eq!(link.tx_pdu(), empty);
        assert!(link.on_rx(5, &[], true, true).tx_acked);
        link.queue(3, &[2, 0x13]).unwrap();
        assert_eq!(link.tx_pdu().payload(), &[2, 0x13]);
    }

    #[test]
    fn received_header_rfu_bits_are_ignored() {
        let mut link = LinkSequence::new();
        assert_eq!(link.on_rx(0xc1, &[], true, true).status, RxStatus::Accepted);
        assert_eq!(link.tx_pdu().header(), 5);
        assert_eq!(
            link.on_rx(0xcd, &[], true, true),
            RxOutcome {
                status: RxStatus::Accepted,
                tx_acked: true,
            }
        );
        assert!(link.tx_sn());
        assert!(!link.expected_rx_sn());
    }

    #[test]
    fn corrupt_invalid_and_unsent_packets_do_not_change_sequence() {
        let mut link = LinkSequence::new();
        link.queue(2, &[8]).unwrap();
        assert!(!link.on_rx(5, &[], true, true).tx_acked); // Queued, not sent.
        assert!(!link.tx_sn());
        link.tx_pdu();
        for (header, payload, crc) in [
            (5, &[][..], false),
            (4, &[1][..], true),
            (0x25, &[1][..], true),
            (7, &[][..], true),
            (5, &[1; MAX_LEGACY_PAYLOAD + 1][..], true),
        ] {
            assert_eq!(
                link.on_rx(header, payload, crc, true),
                RxOutcome {
                    status: RxStatus::Invalid,
                    tx_acked: false
                }
            );
        }
        assert!(link.has_outstanding());
        assert!(!link.tx_sn());
        assert!(link.expected_rx_sn()); // Only the first valid incoming empty was accepted.
    }
}
