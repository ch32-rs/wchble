//! Legacy advertising frames for RF probes.

/// Write Flags, optional manufacturer data and an optional Complete Local Name.
/// The caller supplies the header verbatim because the TX probe tests reserved bits.
pub fn build<'a>(
    out: &'a mut [u8],
    header: u8,
    address: [u8; 6],
    manufacturer: &[u8],
    name: &[u8],
) -> &'a [u8] {
    out[0] = header;
    out[2..8].copy_from_slice(&address);
    let mut end = 8;
    for (ad_type, data) in [(0x01, &[0x06][..]), (0xff, manufacturer), (0x09, name)] {
        if data.is_empty() {
            continue;
        }
        let next = end + 2 + data.len();
        assert!(next <= 39, "legacy advertising data exceeds 31 bytes");
        out[end] = (1 + data.len()) as u8;
        out[end + 1] = ad_type;
        out[end + 2..next].copy_from_slice(data);
        end = next;
    }
    out[1] = (end - 2) as u8;
    &out[..end]
}

#[cfg(test)]
mod tests {
    use super::build;
    use crate::ll::scan::Pdu;

    #[test]
    fn register_probe_names_end_at_the_pdu_boundary() {
        let mut out = [0; 64];
        let marker = [0xff, 0xff, 0xaf, 2];
        for name in [b"ch585-long", b"ch573-long"] {
            let frame = build(&mut out, 0x42, [0; 6], &marker, name);
            assert_eq!(frame.len(), 29);
            assert_eq!(&frame[8..17], &[2, 1, 6, 5, 0xff, 0xff, 0xff, 0xaf, 2]);
            assert_eq!(frame[1], 27);
            assert_eq!(&frame[17..19], &[0x0b, 0x09]);
            let pdu = Pdu::parse(frame, true).unwrap();
            assert_eq!(pdu.manufacturer_data(), Some(marker.as_slice()));
            assert_eq!(pdu.local_name(), Some(name.as_slice()));

            // A valid outer length and CRC do not guarantee a valid AD length.
            out[17] = 0x12;
            assert_eq!(Pdu::parse(&out[..29], true).unwrap().local_name(), None);
        }
        let short = build(&mut out, 0x42, [0; 6], &marker, b"");
        assert_eq!(short.len(), 17);
        assert_eq!(Pdu::parse(short, true).unwrap().local_name(), None);
    }

    #[test]
    fn central_probe_names_fit_legacy_advertising() {
        for (header, name) in [
            (0xc0, &b"wch585-p"[..]),
            (0x40, &b"wch585-tail-check-ABCDEFGH"[..]),
        ] {
            let mut out = [0; 39];
            let frame = build(&mut out, header, [3; 6], &[], name);
            assert_eq!(frame[0], header);
            assert_eq!(frame.len(), 13 + name.len());
            assert_eq!(frame[11] as usize, 1 + name.len());
            assert_eq!(Pdu::parse(frame, true).unwrap().local_name(), Some(name));
        }
    }
}
