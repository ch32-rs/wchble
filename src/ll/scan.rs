//! Passive-scan receive helpers: legacy advertising PDU and AD parsing.
//!
//! Everything here is pure and allocation-free. It expects the raw LLE DMA
//! layout used by the examples: `[header, length, payload..]`, with the access
//! address and CRC already stripped by the radio backend.

/// Maximum payload of a legacy advertising-channel PDU (Core Vol 6 Part B).
pub const MAX_LEGACY_ADV_PAYLOAD: usize = 37;

/// Maximum payload of an extended advertising PDU (Length is one octet).
pub const MAX_EXT_ADV_PAYLOAD: usize = 255;

/// Legacy advertising-channel PDU types (`header[3:0]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub enum PduType {
    AdvInd,
    AdvDirectInd,
    AdvNonconnInd,
    ScanReq,
    ScanRsp,
    ConnectInd,
    AdvScanInd,
    AdvExtInd,
    /// RFU / extended types not decoded here; carries the low nibble.
    Unknown(u8),
}

impl PduType {
    /// Decode the PDU type from the first header byte.
    pub const fn from_header(header: u8) -> Self {
        match header & 0x0f {
            0x00 => Self::AdvInd,
            0x01 => Self::AdvDirectInd,
            0x02 => Self::AdvNonconnInd,
            0x03 => Self::ScanReq,
            0x04 => Self::ScanRsp,
            0x05 => Self::ConnectInd,
            0x06 => Self::AdvScanInd,
            0x07 => Self::AdvExtInd,
            other => Self::Unknown(other),
        }
    }

    /// Header low nibble for this type.
    pub const fn code(self) -> u8 {
        match self {
            Self::AdvInd => 0x00,
            Self::AdvDirectInd => 0x01,
            Self::AdvNonconnInd => 0x02,
            Self::ScanReq => 0x03,
            Self::ScanRsp => 0x04,
            Self::ConnectInd => 0x05,
            Self::AdvScanInd => 0x06,
            Self::AdvExtInd => 0x07,
            Self::Unknown(code) => code,
        }
    }

    /// Legacy types a scanner may answer with `SCAN_REQ`.
    ///
    /// Exactly `ADV_IND` and `ADV_SCAN_IND`; `ADV_DIRECT_IND`,
    /// `ADV_NONCONN_IND`, `SCAN_RSP`, `CONNECT_IND` and extended types are
    /// not scannable.
    pub const fn is_scannable(self) -> bool {
        matches!(self, Self::AdvInd | Self::AdvScanInd)
    }

    /// Types that carry an AdvA at the start of the payload.
    pub const fn has_adv_a(self) -> bool {
        matches!(
            self,
            Self::AdvInd
                | Self::AdvDirectInd
                | Self::AdvNonconnInd
                | Self::AdvScanInd
                | Self::ScanRsp
        )
    }
}

/// One received legacy advertising PDU.
#[derive(Debug, Clone, Copy)]
pub struct Pdu<'a> {
    header: u8,
    payload: &'a [u8],
}

impl<'a> Pdu<'a> {
    /// Parse the DMA buffer after a completed RX.
    ///
    /// `dma` is `[header, length, payload..]`. Returns `None` on CRC failure,
    /// a length above the PDU maximum, or a truncated buffer. Extended PDUs
    /// (type `0b0111`) may carry up to 255 payload octets.
    pub fn parse(dma: &'a [u8], crc_ok: bool) -> Option<Self> {
        if !crc_ok || dma.len() < 2 {
            return None;
        }
        let len = usize::from(dma[1]);
        let max = if dma[0] & 0x0f == 0x07 {
            MAX_EXT_ADV_PAYLOAD
        } else {
            MAX_LEGACY_ADV_PAYLOAD
        };
        if len > max || len + 2 > dma.len() {
            return None;
        }
        Some(Self {
            header: dma[0],
            payload: &dma[2..2 + len],
        })
    }

    pub fn header(&self) -> u8 {
        self.header
    }

    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    pub fn pdu_type(&self) -> PduType {
        PduType::from_header(self.header)
    }

    /// TxAdd: transmitter address is random.
    pub fn tx_add(&self) -> bool {
        self.header & 0x40 != 0
    }

    /// RxAdd: the addressed receiver uses a random address.
    pub fn rx_add(&self) -> bool {
        self.header & 0x80 != 0
    }

    /// ChSel bit (legacy: RFU, kept for reporting only).
    pub fn chsel(&self) -> bool {
        self.header & 0x20 != 0
    }

    /// Advertiser address for types that begin with AdvA.
    pub fn adv_a(&self) -> Option<&'a [u8; 6]> {
        if !self.pdu_type().has_adv_a() {
            return None;
        }
        self.payload
            .get(..6)
            .and_then(|bytes| bytes.try_into().ok())
    }

    /// Addressed peer address: TargetA for ADV_DIRECT_IND, AdvA for SCAN_REQ
    /// and CONNECT_IND (the advertiser being addressed).
    pub fn target_a(&self) -> Option<&'a [u8; 6]> {
        let start = match self.pdu_type() {
            PduType::AdvDirectInd | PduType::ScanReq | PduType::ConnectInd => 6,
            _ => return None,
        };
        self.payload
            .get(start..start + 6)
            .and_then(|bytes| bytes.try_into().ok())
    }

    /// AD structures carried by this PDU, if any.
    pub fn ad_structures(&self) -> AdStructures<'a> {
        let start = match self.pdu_type() {
            PduType::AdvInd | PduType::AdvNonconnInd | PduType::AdvScanInd => 6,
            PduType::ScanRsp => 6,
            _ => return AdStructures { remaining: &[] },
        };
        AdStructures {
            remaining: self.payload.get(start..).unwrap_or(&[]),
        }
    }

    /// First complete (`0x09`) or shortened (`0x08`) local name.
    pub fn local_name(&self) -> Option<&'a [u8]> {
        self.ad_structures()
            .find(|ad| ad.ad_type == 0x08 || ad.ad_type == 0x09)
            .map(|ad| ad.data)
    }

    /// First manufacturer-specific data element, including the company ID.
    pub fn manufacturer_data(&self) -> Option<&'a [u8]> {
        self.ad_structures()
            .find(|ad| ad.ad_type == 0xff)
            .map(|ad| ad.data)
    }

    /// Decode the extended header of an `ADV_EXT_IND`/AUX PDU.
    ///
    /// Returns `None` for a legacy type or a truncated/inconsistent extended
    /// header. The helper is channel-agnostic: primary `ADV_EXT_IND` and
    /// secondary `AUX_ADV_IND`/`AUX_CHAIN_IND` share PDU type `0b0111`.
    pub fn ext_header(&self) -> Option<ExtHeader<'a>> {
        if self.pdu_type() != PduType::AdvExtInd {
            return None;
        }
        let payload = self.payload;
        let first = *payload.first()?;
        let ext_len = usize::from(first & 0x3f);
        if payload.len() < 1 + ext_len {
            return None;
        }
        let data = &payload[1 + ext_len..];
        // The Extended Header exists only when ExtHdrLen is non-zero
        // (Core 5.4 Vol 6 Part B §2.3.4); with no header there are no flags.
        let (flags, mut rest) = if ext_len == 0 {
            (0u8, &[][..])
        } else {
            let mut rest = &payload[1..1 + ext_len];
            let flags = *split(&mut rest, 1)?.first()?;
            // Bit 7 is RFU; ACAD is the unflagged remainder.
            if flags & 0x80 != 0 {
                return None;
            }
            (flags, rest)
        };

        let adv_a = if flags & 0x01 != 0 {
            Some(array6(split(&mut rest, 6)?)?)
        } else {
            None
        };
        let target_a = if flags & 0x02 != 0 {
            Some(array6(split(&mut rest, 6)?)?)
        } else {
            None
        };
        if flags & 0x04 != 0 {
            // CTEInfo is one octet and not decoded here.
            split(&mut rest, 1)?;
        }
        let adi = if flags & 0x08 != 0 {
            let field = split(&mut rest, 2)?;
            Some(u16::from_le_bytes([field[0], field[1]]))
        } else {
            None
        };
        let aux_ptr = if flags & 0x10 != 0 {
            let field = split(&mut rest, 3)?;
            Some(AuxPtr::parse([field[0], field[1], field[2]]))
        } else {
            None
        };
        let sync_info = if flags & 0x20 != 0 {
            Some(split(&mut rest, 18)?.try_into().ok()?)
        } else {
            None
        };
        let tx_power = if flags & 0x40 != 0 {
            Some(*split(&mut rest, 1)?.first()? as i8)
        } else {
            None
        };
        // Whatever follows the flagged fields is ACAD (Core 5.4 §2.3.4.8).
        let acad = rest;
        Some(ExtHeader {
            adv_mode: first >> 6,
            tx_add: self.tx_add(),
            rx_add: self.rx_add(),
            adv_a,
            target_a,
            adi,
            aux_ptr,
            sync_info,
            tx_power,
            acad,
            data,
        })
    }
}

/// Split `n` octets off the front of `rest`, advancing it.
fn split<'b>(rest: &mut &'b [u8], n: usize) -> Option<&'b [u8]> {
    if rest.len() < n {
        return None;
    }
    let (head, tail) = rest.split_at(n);
    *rest = tail;
    Some(head)
}

fn array6(bytes: &[u8]) -> Option<[u8; 6]> {
    bytes.try_into().ok()
}

/// AuxPtr field (Core Vol 6 Part B §2.3.4.5): 24-bit little-endian.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct AuxPtr {
    /// Auxiliary channel index (0–36).
    pub channel: u8,
    /// CA: 0 = 51–500 ppm, 1 = 0–50 ppm.
    pub clock_accuracy: bool,
    /// Offset unit: `false` = 30 µs, `true` = 300 µs.
    pub offset_units_300us: bool,
    /// Unit count to the auxiliary packet start.
    pub offset: u16,
    /// Aux PHY per Table 2.16: 0 = 1M, 1 = 2M, 2 = Coded.
    pub phy: u8,
}

impl AuxPtr {
    pub const fn parse(bytes: [u8; 3]) -> Self {
        let raw = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]);
        Self {
            channel: (raw & 0x3f) as u8,
            clock_accuracy: (raw >> 6) & 1 != 0,
            offset_units_300us: (raw >> 7) & 1 != 0,
            offset: ((raw >> 8) & 0x1fff) as u16,
            phy: ((raw >> 21) & 0x07) as u8,
        }
    }

    pub const fn unit_us(&self) -> u32 {
        if self.offset_units_300us {
            300
        } else {
            30
        }
    }

    pub const fn offset_us(&self) -> u32 {
        self.offset as u32 * self.unit_us()
    }
}

/// Decoded extended header fields of an extended advertising PDU.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExtHeader<'a> {
    /// 0 = non-connectable/non-scannable, 1 = connectable, 2 = scannable.
    pub adv_mode: u8,
    pub tx_add: bool,
    pub rx_add: bool,
    pub adv_a: Option<[u8; 6]>,
    pub target_a: Option<[u8; 6]>,
    /// Advertising Data Info: SID in the high nibble, DID in the low 12 bits.
    pub adi: Option<u16>,
    pub aux_ptr: Option<AuxPtr>,
    pub sync_info: Option<&'a [u8; 18]>,
    pub tx_power: Option<i8>,
    pub acad: &'a [u8],
    /// AdvData after the extended header.
    pub data: &'a [u8],
}

impl<'a> ExtHeader<'a> {
    pub fn adv_sid(&self) -> Option<u8> {
        self.adi.map(|adi| (adi >> 12) as u8)
    }

    pub fn did(&self) -> Option<u16> {
        self.adi.map(|adi| adi & 0x0fff)
    }

    pub fn ad_structures(&self) -> AdStructures<'a> {
        AdStructures {
            remaining: self.data,
        }
    }

    pub fn local_name(&self) -> Option<&'a [u8]> {
        self.ad_structures()
            .find(|ad| ad.ad_type == 0x08 || ad.ad_type == 0x09)
            .map(|ad| ad.data)
    }

    pub fn manufacturer_data(&self) -> Option<&'a [u8]> {
        self.ad_structures()
            .find(|ad| ad.ad_type == 0xff)
            .map(|ad| ad.data)
    }
}

/// One assembled extended advertising report for the HCI encoder.
///
/// The RF owner follows AuxPtr and concatenates any AUX_CHAIN_IND data into
/// `data`; the HCI layer only validates identity and encodes the event.
#[derive(Debug, Clone, Copy)]
pub struct ExtReport<'a> {
    pub primary: ExtHeader<'a>,
    pub secondary: Option<ExtHeader<'a>>,
    pub data: &'a [u8],
    /// HCI PhyKind of the primary packet (1 = LE 1M).
    pub primary_phy: u8,
    /// HCI PhyKind of the AUX packet (0 = no auxiliary packet).
    pub secondary_phy: u8,
    /// 0 = complete, 1 = more data to come, 2 = truncated.
    pub data_status: u8,
    pub rssi: i8,
}

/// Build a legacy `SCAN_REQ` addressed to one advertiser.
///
/// Layout: `[header, 12, ScanA[6], AdvA[6]]`. `scan_random` sets TxAdd (the
/// scanner address type). `adv_random` must be the TxAdd bit of the received
/// advertisement, i.e. the AdvA address type, which becomes this PDU's RxAdd;
/// it is **not** the advertisement's own RxAdd bit.
///
/// Returns the 14-byte PDU length, or `None` if `out` is too small. No bytes
/// are written on failure.
pub fn build_scan_req(
    out: &mut [u8],
    scan_addr: &[u8; 6],
    scan_random: bool,
    adv_addr: &[u8; 6],
    adv_random: bool,
) -> Option<usize> {
    const LEN: usize = 14;
    if out.len() < LEN {
        return None;
    }
    out[0] = 0x03 | if scan_random { 0x40 } else { 0 } | if adv_random { 0x80 } else { 0 };
    out[1] = 12;
    out[2..8].copy_from_slice(scan_addr);
    out[8..14].copy_from_slice(adv_addr);
    Some(LEN)
}

/// One AD structure: `[length, type, data..]` with `length = 1 + data.len()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdStructure<'a> {
    pub ad_type: u8,
    pub data: &'a [u8],
}

/// Iterator over AD structures that stops safely at a zero terminator or a
/// truncated element.
#[derive(Debug, Clone, Copy)]
pub struct AdStructures<'a> {
    remaining: &'a [u8],
}

impl<'a> Iterator for AdStructures<'a> {
    type Item = AdStructure<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let len = *self.remaining.first()? as usize;
        if len == 0 {
            // Zero-length element terminates the AD data.
            self.remaining = &[];
            return None;
        }
        if self.remaining.len() < 1 + len {
            // Truncated element: stop without yielding partial data.
            self.remaining = &[];
            return None;
        }
        let ad_type = self.remaining[1];
        let data = &self.remaining[2..1 + len];
        self.remaining = &self.remaining[1 + len..];
        Some(AdStructure { ad_type, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adv_ind(payload: &[u8]) -> [u8; 64] {
        let mut dma = [0u8; 64];
        dma[0] = 0x00;
        dma[1] = payload.len() as u8;
        dma[2..2 + payload.len()].copy_from_slice(payload);
        dma
    }

    fn with_header(header: u8, payload: &[u8]) -> [u8; 64] {
        let mut dma = adv_ind(payload);
        dma[0] = header;
        dma
    }

    #[test]
    fn pdu_types_decode_low_nibble_and_preserve_unknown() {
        for (header, expected) in [
            (0x00, PduType::AdvInd),
            (0x01, PduType::AdvDirectInd),
            (0x02, PduType::AdvNonconnInd),
            (0x03, PduType::ScanReq),
            (0x04, PduType::ScanRsp),
            (0x05, PduType::ConnectInd),
            (0x06, PduType::AdvScanInd),
            (0x07, PduType::AdvExtInd),
            (0x08, PduType::Unknown(0x08)),
            (0x0f, PduType::Unknown(0x0f)),
            (0xff, PduType::Unknown(0x0f)),
        ] {
            assert_eq!(PduType::from_header(header), expected);
            assert_eq!(PduType::from_header(header).code(), header & 0x0f);
        }
    }

    #[test]
    fn adv_a_types() {
        for ty in [
            PduType::AdvInd,
            PduType::AdvDirectInd,
            PduType::AdvNonconnInd,
            PduType::AdvScanInd,
            PduType::ScanRsp,
        ] {
            assert!(ty.has_adv_a(), "{ty:?}");
        }
        for ty in [
            PduType::ScanReq,
            PduType::ConnectInd,
            PduType::AdvExtInd,
            PduType::Unknown(0x0a),
        ] {
            assert!(!ty.has_adv_a(), "{ty:?}");
        }
    }

    #[test]
    fn parse_validates_crc_length_and_bounds() {
        let dma = adv_ind(&[0xaa; 10]);
        assert!(Pdu::parse(&dma, true).is_some());
        assert!(Pdu::parse(&dma, false).is_none());
        assert!(Pdu::parse(&dma[..1], true).is_none());

        let mut bad = dma;
        bad[1] = 38;
        assert!(Pdu::parse(&bad, true).is_none());

        let mut bad = dma;
        bad[1] = 10;
        assert!(Pdu::parse(&bad[..11], true).is_none());
        assert!(Pdu::parse(&bad[..12], true).is_some());
    }

    #[test]
    fn adv_ind_payload_address_and_ad_fields() {
        let payload = [
            0x11, 0x22, 0x33, 0x44, 0x55, 0x66, // AdvA
            0x02, 0x01, 0x06, // flags (len 2: type + 1 byte)
            0x05, 0xff, 0xff, 0xff, 0x4f, 0x01, // manufacturer (len 5 = type + 4)
            0x05, 0x09, b'h', b'e', b'l', b'l', // name (len 5 = type + 4)
        ];
        let dma = adv_ind(&payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.pdu_type(), PduType::AdvInd);
        assert_eq!(pdu.adv_a(), Some(&[0x11, 0x22, 0x33, 0x44, 0x55, 0x66]));
        assert_eq!(pdu.target_a(), None);
        assert_eq!(pdu.local_name(), Some(&b"hell"[..]));
        assert_eq!(pdu.manufacturer_data(), Some(&[0xff, 0xff, 0x4f, 0x01][..]));
        let mut ads = [AdStructure {
            ad_type: 0,
            data: &[],
        }; 3];
        for (slot, ad) in ads.iter_mut().zip(pdu.ad_structures()) {
            *slot = ad;
        }
        assert_eq!(ads[0].ad_type, 0x01);
        assert_eq!(ads[0].data, &[0x06]);
        assert_eq!(ads[1].ad_type, 0xff);
        assert_eq!(ads[2].ad_type, 0x09);
    }

    #[test]
    fn truncated_and_zero_terminated_ad_data_stops_safely() {
        // Zero-length terminator ends the list.
        let mut payload = [0u8; 6 + 6];
        payload[6] = 0x02;
        payload[7] = 0x01;
        payload[8] = 0x06;
        payload[9] = 0x00;
        payload[10] = 0x02;
        payload[11] = 0x01;
        let dma = adv_ind(&payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.ad_structures().count(), 1);

        // A length that runs past the payload yields nothing partial.
        let mut payload = [0u8; 6 + 4];
        payload[6] = 0x09;
        payload[7] = 0x09;
        payload[8] = b'a';
        payload[9] = b'b';
        let dma = adv_ind(&payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.local_name(), None);
        assert_eq!(pdu.ad_structures().count(), 0);
    }

    #[test]
    fn scan_req_and_connect_ind_addresses() {
        let mut payload = [0u8; 34];
        payload[..6].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        payload[6..12].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        let dma = with_header(0x05, &payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.pdu_type(), PduType::ConnectInd);
        assert_eq!(pdu.adv_a(), None);
        assert_eq!(pdu.target_a(), Some(&[7, 8, 9, 10, 11, 12]));
        assert_eq!(pdu.ad_structures().count(), 0);

        let mut payload = [0u8; 12];
        payload[..6].copy_from_slice(&[9, 9, 9, 9, 9, 9]);
        payload[6..12].copy_from_slice(&[0x15, 0, 0, 0xee, 0xff, 0xc1]);
        let dma = with_header(0x43, &payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.pdu_type(), PduType::ScanReq);
        assert!(pdu.tx_add());
        assert_eq!(pdu.target_a(), Some(&[0x15, 0, 0, 0xee, 0xff, 0xc1]));
    }

    #[test]
    fn scan_rsp_and_adv_scan_ind_carry_ad_after_adv_a() {
        for ty in [0x04u8, 0x06] {
            let mut payload = [0u8; 6 + 11];
            payload[..6].copy_from_slice(&[0xc1, 0xff, 0xee, 0, 1, 2]);
            payload[6] = 0x0a;
            payload[7] = 0x09;
            payload[8..17].copy_from_slice(b"wch585-ob");
            let dma = with_header(ty, &payload);
            let pdu = Pdu::parse(&dma, true).unwrap();
            assert_eq!(pdu.adv_a(), Some(&[0xc1, 0xff, 0xee, 0, 1, 2]));
            assert_eq!(pdu.local_name(), Some(&b"wch585-ob"[..]));
        }
    }

    #[test]
    fn header_flag_bits() {
        let dma = with_header(0xe0, &[0u8; 6]);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert!(pdu.tx_add());
        assert!(pdu.rx_add());
        assert!(pdu.chsel());
        let dma = with_header(0x10, &[0u8; 6]);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert!(!pdu.tx_add());
        assert!(!pdu.rx_add());
        assert!(!pdu.chsel());
    }

    #[test]
    fn scannable_types_are_exactly_adv_ind_and_adv_scan_ind() {
        for ty in [PduType::AdvInd, PduType::AdvScanInd] {
            assert!(ty.is_scannable(), "{ty:?}");
        }
        for ty in [
            PduType::AdvDirectInd,
            PduType::AdvNonconnInd,
            PduType::ScanReq,
            PduType::ScanRsp,
            PduType::ConnectInd,
            PduType::AdvExtInd,
            PduType::Unknown(0x0a),
        ] {
            assert!(!ty.is_scannable(), "{ty:?}");
        }
    }

    #[test]
    fn build_scan_req_layout_and_validation() {
        let scan = [0x31, 0, 0, 0xee, 0xff, 0xc1];
        let adv = [0xb5, 0x45, 0xb0, 0xf3, 0x89, 0xc8];
        let mut out = [0xaa; 16];
        let len = build_scan_req(&mut out, &scan, true, &adv, false).unwrap();
        assert_eq!(len, 14);
        assert_eq!(
            &out[..len],
            &[
                0x43, 12, // header: SCAN_REQ, ScanA random
                0x31, 0, 0, 0xee, 0xff, 0xc1, // ScanA
                0xb5, 0x45, 0xb0, 0xf3, 0x89, 0xc8, // AdvA
            ]
        );

        // Same PDU read by the advertiser-side validator.
        let mut adv_state = crate::ll::adv::AdvState {
            enabled: true,
            own_addr: adv,
            random_addr: false,
            ..Default::default()
        };
        assert!(adv_state.validate_scan_req(&out[..len], true));
        assert!(!adv_state.validate_scan_req(&out[..len], false));
        adv_state.random_addr = true;
        assert!(!adv_state.validate_scan_req(&out[..len], true));

        // Public scanner / random advertiser flips both header bits.
        let len = build_scan_req(&mut out, &scan, false, &adv, true).unwrap();
        assert_eq!(out[0], 0x83);
    }

    #[test]
    fn build_scan_req_rejects_short_buffer_without_writing() {
        let mut out = [0xaa; 13];
        assert_eq!(build_scan_req(&mut out, &[0; 6], true, &[0; 6], true), None);
        assert_eq!(out, [0xaa; 13]);
    }

    #[test]
    fn direct_ind_has_no_ad_data() {
        let mut payload = [0u8; 12];
        payload[..6].copy_from_slice(&[1, 1, 1, 1, 1, 1]);
        payload[6..].copy_from_slice(&[2, 2, 2, 2, 2, 2]);
        let dma = with_header(0x01, &payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.adv_a(), Some(&[1, 1, 1, 1, 1, 1]));
        assert_eq!(pdu.target_a(), Some(&[2, 2, 2, 2, 2, 2]));
        assert_eq!(pdu.ad_structures().count(), 0);
        assert_eq!(pdu.local_name(), None);
    }

    fn ext_pdu(header: u8, payload: &[u8]) -> [u8; 260] {
        let mut dma = [0u8; 260];
        dma[0] = header;
        dma[1] = payload.len() as u8;
        dma[2..2 + payload.len()].copy_from_slice(payload);
        dma
    }

    #[test]
    fn adv_ext_ind_decodes_adi_and_aux_ptr() {
        // X2a primary: AdvMode 00b, ExtHdrLen 6, ADI|AuxPtr, no AdvA.
        let payload = [0x06, 0x18, 0x23, 0x11, 0x19, 0x14, 0x00];
        let dma = ext_pdu(0x47, &payload);
        let pdu = Pdu::parse(&dma, true).unwrap();
        assert_eq!(pdu.pdu_type(), PduType::AdvExtInd);
        assert!(pdu.tx_add());
        assert_eq!(pdu.adv_a(), None, "extended AdvA lives in the ext header");
        assert_eq!(pdu.ad_structures().count(), 0);
        let header = pdu.ext_header().unwrap();
        assert_eq!(header.adv_mode, 0);
        assert_eq!(header.adv_a, None);
        assert_eq!(header.target_a, None);
        assert_eq!(header.adi, Some(0x1123));
        assert_eq!(header.adv_sid(), Some(1));
        assert_eq!(header.did(), Some(0x123));
        assert_eq!(header.data, &[]);
        let aux = header.aux_ptr.unwrap();
        assert_eq!(aux.channel, 25);
        assert!(!aux.clock_accuracy);
        assert!(!aux.offset_units_300us);
        assert_eq!(aux.offset, 20);
        assert_eq!(aux.unit_us(), 30);
        assert_eq!(aux.offset_us(), 600);
        assert_eq!(aux.phy, 0);
    }

    #[test]
    fn aux_adv_ind_carries_adv_a_adi_and_data() {
        let mut payload = [0u8; 2 + 9 + 12];
        payload[0] = 0x09; // ExtHdrLen 9
        payload[1] = 0x09; // AdvA | ADI
        payload[2..8].copy_from_slice(&[0xC1, 0xFF, 0xEE, 0, 0, 0x2A]);
        payload[8..10].copy_from_slice(&[0x23, 0x11]);
        payload[10] = 0x0b;
        payload[11] = 0x09;
        payload[12..22].copy_from_slice(b"wch585-ext");
        let dma = ext_pdu(0x47, &payload[..22]);
        let pdu = Pdu::parse(&dma, true).unwrap();
        let header = pdu.ext_header().unwrap();
        assert_eq!(header.adv_a, Some([0xC1, 0xFF, 0xEE, 0, 0, 0x2A]));
        assert_eq!(header.adi, Some(0x1123));
        assert_eq!(header.local_name(), Some(&b"wch585-ext"[..]));
        assert_eq!(header.aux_ptr, None);
        assert_eq!(header.data.len(), 12);
    }

    #[test]
    fn extended_payloads_may_exceed_the_legacy_limit() {
        // Length 200 is legal for type 0x07 and still rejected for legacy
        // types, which keeps a corrupt legacy header from parsing as data.
        let mut dma = [0u8; 260];
        dma[0] = 0x07;
        dma[1] = 200;
        dma[2] = 0x00; // ExtHdrLen 0: no flags octet, all bytes are AdvData.
        let header = Pdu::parse(&dma, true).unwrap().ext_header().unwrap();
        assert_eq!(header.data.len(), 199);
        dma[2] = 0x01;
        dma[3] = 0x00; // flags only
        assert!(Pdu::parse(&dma, true).is_some());
        dma[0] = 0x00;
        assert!(Pdu::parse(&dma, true).is_none());
    }

    #[test]
    fn ext_header_rejects_truncated_and_rfu_bytes() {
        let mut dma = ext_pdu(0x07, &[0x06, 0x18, 0x23, 0x11, 0x19, 0x14, 0x00]);
        // ExtHdrLen larger than the payload.
        dma[2] = 0x07;
        assert!(Pdu::parse(&dma, true).unwrap().ext_header().is_none());
        // Flags promise fields the header does not contain.
        dma[2] = 0x01;
        assert!(Pdu::parse(&dma, true).unwrap().ext_header().is_none());
        // Trailing octets after the flagged fields are ACAD, not an error.
        dma[2] = 0x02;
        dma[3] = 0x00;
        dma[4] = 0xaa;
        dma[1] = 6;
        let header = Pdu::parse(&dma, true).unwrap().ext_header().unwrap();
        assert_eq!(header.acad, &[0xaa]);
        // Bit 7 of the flags octet is RFU and makes the PDU invalid.
        dma[3] = 0x80;
        assert!(Pdu::parse(&dma, true).unwrap().ext_header().is_none());
    }

    #[test]
    fn ext_header_field_order_and_optional_fields() {
        let mut payload = [0u8; 2 + 33 + 2];
        payload[0] = 33; // ExtHdrLen
        payload[1] = 0x79; // AdvA|ADI|AuxPtr|SyncInfo|TxPower; ACAD is unflagged
        payload[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        payload[8..10].copy_from_slice(&[0xff, 0x1f]); // SID 1, DID 0xfff
        payload[10..13].copy_from_slice(&[0x24, 0x14, 0x20]); // ch 36, 20*30, 2M
        payload[13..31].copy_from_slice(&[0x55; 18]);
        payload[31] = 0xf4; // -12 dBm
        payload[32..34].copy_from_slice(&[0x4d, 0x01]); // ACAD
        payload[34] = 0x02;
        payload[35] = 0x01;
        let dma = ext_pdu(0x07, &payload[..36]);
        let header = Pdu::parse(&dma, true).unwrap().ext_header().unwrap();
        assert_eq!(header.adv_a, Some([1, 2, 3, 4, 5, 6]));
        assert_eq!(header.adv_sid(), Some(1));
        assert_eq!(header.did(), Some(0xfff));
        let aux = header.aux_ptr.unwrap();
        assert_eq!(aux.channel, 36);
        assert_eq!(aux.offset, 20);
        assert_eq!(aux.phy, 1);
        assert_eq!(header.sync_info, Some(&[0x55; 18]));
        assert_eq!(header.tx_power, Some(-12));
        assert_eq!(header.acad, &[0x4d, 0x01]);
        assert_eq!(header.data, &[0x02, 0x01]);
    }

    #[test]
    fn aux_ptr_decodes_units_channel_and_phy() {
        for (bytes, channel, units, offset, phy) in [
            ([0x00, 0x00, 0x00], 0, false, 0, 0),
            ([0x24, 0x14, 0x20], 36, false, 20, 1),
            ([0xA4, 0x14, 0x40], 36, true, 20, 2),
            ([0xA4, 0xFF, 0x40], 36, true, 255, 2),
        ] {
            let aux = AuxPtr::parse(bytes);
            assert_eq!(aux.channel, channel);
            assert_eq!(aux.offset_units_300us, units);
            assert_eq!(aux.offset, offset);
            assert_eq!(aux.phy, phy);
            assert_eq!(aux.unit_us(), if units { 300 } else { 30 });
            assert_eq!(
                aux.offset_us(),
                u32::from(offset) * if units { 300 } else { 30 }
            );
        }
    }

    #[test]
    fn legacy_types_do_not_expose_an_extended_header() {
        let dma = with_header(0x00, &[1, 2, 3, 4, 5, 6]);
        assert!(Pdu::parse(&dma, true).unwrap().ext_header().is_none());
    }
}
