//! Phase 1 D1: HID-over-GATT central client (discovery, report map,
//! notifications) with its acceptance counters in `HOGP_STATS`.

use embassy_time::{with_timeout, Duration, Instant};
use trouble_host::prelude::*;
use wchble::hogp::report_map::{Report, ReportKind, ReportMap, MAX_FIELDS};

const HID_SERVICE: u16 = 0x1812;
const HID_INFORMATION: u16 = 0x2A4A;
const REPORT_MAP: u16 = 0x2A4B;
const REPORT: u16 = 0x2A4D;
const PROTOCOL_MODE: u16 = 0x2A4E;
const REPORT_REFERENCE: u16 = 0x2908;
/// HIDP report type for an Input report (Report Reference descriptor).
const REF_INPUT: u8 = 0x01;
/// Maximum HID characteristics discovered and Input Report handles tracked.
const MAX_CHARACTERISTICS: usize = 20;
const MAX_INPUT_REPORTS: usize = MAX_CHARACTERISTICS;

// Generic Desktop / Button usages decoded for the motion gate.
const PAGE_GENERIC: u16 = 0x01;
const PAGE_BUTTON: u16 = 0x09;
const USAGE_X: u16 = 0x30;
const USAGE_Y: u16 = 0x31;

const HOGP_WORDS: usize = 18;
pub const HOGP_MAGIC: u32 = 0x4847_5001;

pub const STAT_MAGIC: usize = 0;
pub const STAT_VERSION: usize = 1;
/// Input reports decoded from notifications.
pub const STAT_REPORTS: usize = 2;
/// Reports whose X or Y is nonzero.
pub const STAT_MOTION: usize = 3;
/// Reports with at least one button bit set.
pub const STAT_BUTTONS: usize = 4;
/// Input Report characteristics subscribed.
pub const STAT_SUBSCRIPTIONS: usize = 5;
pub const STAT_MAP_LEN: usize = 6;
pub const STAT_MAP_HASH: usize = 7;
/// Input report IDs declared by the Report Map.
pub const STAT_MAP_REPORTS: usize = 8;
/// Input Report Reference descriptors found and subscribed.
pub const STAT_REFERENCES: usize = 9;
pub const STAT_REQ_MIN: usize = 10;
pub const STAT_REQ_MAX: usize = 11;
/// Interval the link actually adopted, in 1.25 ms units.
pub const STAT_INTERVAL: usize = 12;
pub const STAT_PROTOCOL: usize = 13;
/// HID Information bCountryCode.
pub const STAT_HID_FLAGS: usize = 14;
pub const STAT_ERRORS: usize = 15;
pub const STAT_LAST_ERROR: usize = 16;

#[no_mangle]
static mut HOGP_STATS: [u32; HOGP_WORDS] = [0; HOGP_WORDS];

pub fn hogp_put(index: usize, value: u32) {
    // SAFETY: single-threaded example; only the Host poll writes these slots.
    unsafe {
        core::ptr::addr_of_mut!(HOGP_STATS)
            .cast::<u32>()
            .add(index)
            .write_volatile(value)
    }
}

pub fn hogp_get(index: usize) -> u32 {
    unsafe {
        core::ptr::addr_of!(HOGP_STATS)
            .cast::<u32>()
            .add(index)
            .read_volatile()
    }
}

fn hogp_inc(index: usize) {
    hogp_put(index, hogp_get(index).wrapping_add(1));
}

fn fail(stage: u32) -> () {
    hogp_inc(STAT_ERRORS);
    hogp_put(STAT_LAST_ERROR, stage);
}

pub fn init() {
    hogp_put(STAT_MAGIC, HOGP_MAGIC);
    hogp_put(STAT_VERSION, 1);
}

/// Record the peripheral's L2CAP interval request (1.25 ms units).
pub fn note_interval_request(min: Duration, max: Duration) {
    hogp_put(STAT_REQ_MIN, (min.as_micros() / 1_250) as u32);
    hogp_put(STAT_REQ_MAX, (max.as_micros() / 1_250) as u32);
}

/// Record the interval the controller actually applied.
pub fn note_interval_applied(interval: Duration) {
    hogp_put(STAT_INTERVAL, (interval.as_micros() / 1_250) as u32);
}

/// Run discovery and collect input reports for `budget`.
pub async fn cycle<C, P>(client: &GattClient<'_, C, P, 4>, budget: Duration) -> Result<(), ()>
where
    C: Controller,
    P: PacketPool,
{
    let services = client
        .services_by_uuid(&Uuid::new_short(HID_SERVICE))
        .await
        .map_err(|_| fail(0x30))?;
    let service = services.first().ok_or_else(|| fail(0x31))?.clone();

    let characteristics = client
        .characteristics::<MAX_CHARACTERISTICS>(&service)
        .await
        .map_err(|_| fail(0x32))?;

    if let Some(info) = find(&characteristics, HID_INFORMATION) {
        let mut value = [0u8; 4];
        if let Ok(4) = client.read_characteristic(info, &mut value).await {
            // Flags byte: bit0 remote wake, bit1 normally connectable.
            hogp_put(STAT_HID_FLAGS, u32::from(value[3]));
        }
    }

    let map_characteristic = find(&characteristics, REPORT_MAP).ok_or_else(|| fail(0x33))?;
    let mut map_bytes = [0u8; 512];
    let map_len = client
        .read_characteristic(map_characteristic, &mut map_bytes)
        .await
        .map_err(|_| fail(0x34))?;
    hogp_put(STAT_MAP_LEN, map_len as u32);
    hogp_put(STAT_MAP_HASH, fnv1a(&map_bytes[..map_len]));
    let map = ReportMap::parse(&map_bytes[..map_len]).ok_or_else(|| fail(0x35))?;
    hogp_put(STAT_MAP_REPORTS, map.input_ids().count() as u32);

    // The fixture reports in report protocol; switch back if it boots in
    // boot protocol. A refused write is fine: decoding still follows the map.
    if let Some(mode) = find(&characteristics, PROTOCOL_MODE) {
        let mut value = [0u8; 1];
        if let Ok(1) = client.read_characteristic(mode, &mut value).await {
            hogp_put(STAT_PROTOCOL, u32::from(value[0]));
            if value[0] == 0 && client.write_characteristic(mode, &[0x01]).await.is_ok() {
                hogp_put(STAT_PROTOCOL, 1);
            }
        }
    }

    let mut listener = client.listen_all().map_err(|_| fail(0x36))?;
    let mut handles = ReportHandles::new();
    for characteristic in characteristics.iter() {
        if characteristic.uuid != Uuid::new_short(REPORT) {
            continue;
        }
        let Ok(reference) = client
            .descriptor_by_uuid::<_, [u8]>(characteristic, &Uuid::new_short(REPORT_REFERENCE))
            .await
        else {
            continue;
        };
        let mut value = [0u8; 2];
        if !matches!(client.read_descriptor(&reference, &mut value).await, Ok(2)) {
            continue;
        }
        // Only subscribe and map Input reports that exist in the Report Map.
        if !register_input_report(&map, &mut handles, characteristic.handle, value) {
            continue;
        }
        let Some(cccd) = characteristic.cccd_handle else {
            continue;
        };
        hogp_inc(STAT_REFERENCES);
        // One `listen_all` subscriber covers every handle; `subscribe` would
        // take a second subscriber and hit MAX_SUBSCRIBERS=1.
        if client.write_handle(cccd, &[0x01, 0x00]).await.is_ok() {
            hogp_inc(STAT_SUBSCRIPTIONS);
        }
    }
    if handles.is_empty() {
        fail(0x38);
        return Err(());
    }
    if hogp_get(STAT_SUBSCRIPTIONS) == 0 {
        fail(0x37);
        return Err(());
    }

    let deadline = Instant::now() + budget;
    let mut values = [0i32; MAX_FIELDS];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining == Duration::from_micros(0) || hogp_get(STAT_REPORTS) >= 100 {
            break;
        }
        let Ok(notification) = with_timeout(remaining, listener.next()).await else {
            break;
        };
        decode_report(
            &map,
            &handles,
            notification.handle(),
            notification.as_ref(),
            &mut values,
        );
    }
    Ok(())
}

/// Maps subscribed Input Report value handles to their Report Reference IDs.
struct ReportHandles {
    entries: [(u16, u8); MAX_INPUT_REPORTS],
    len: usize,
}

impl ReportHandles {
    const fn new() -> Self {
        Self {
            entries: [(0, 0); MAX_INPUT_REPORTS],
            len: 0,
        }
    }

    fn insert(&mut self, handle: u16, report_id: u8) {
        if let Some(entry) = self.entries[..self.len]
            .iter_mut()
            .find(|(existing, _)| *existing == handle)
        {
            entry.1 = report_id;
            return;
        }
        if self.len < MAX_INPUT_REPORTS {
            self.entries[self.len] = (handle, report_id);
            self.len += 1;
        }
    }

    fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn report_id(&self, handle: u16) -> Option<u8> {
        self.entries[..self.len]
            .iter()
            .find_map(|&(existing, id)| (existing == handle).then_some(id))
    }
}

/// Validate a Report Reference (`[report_id, report_type]`) against `map`
/// and record `handle -> report_id` for Input reports.
fn register_input_report(
    map: &ReportMap,
    handles: &mut ReportHandles,
    handle: u16,
    reference: [u8; 2],
) -> bool {
    if reference[1] != REF_INPUT {
        return false;
    }
    if map.report(ReportKind::Input, reference[0]).is_none() {
        return false;
    }
    handles.insert(handle, reference[0]);
    true
}

fn find<'a, T: AsGatt + ?Sized>(
    list: &'a [Characteristic<T>],
    uuid: u16,
) -> Option<&'a Characteristic<T>> {
    list.iter().find(|c| c.uuid == Uuid::new_short(uuid))
}

fn decode_report(
    map: &ReportMap,
    handles: &ReportHandles,
    handle: u16,
    data: &[u8],
    values: &mut [i32; MAX_FIELDS],
) {
    let Some((has_motion, has_buttons)) = decode_payload(map, handles, handle, data, values) else {
        return;
    };
    hogp_inc(STAT_REPORTS);
    if has_motion {
        hogp_inc(STAT_MOTION);
    }
    if has_buttons {
        hogp_inc(STAT_BUTTONS);
    }
}

fn decode_payload(
    map: &ReportMap,
    handles: &ReportHandles,
    handle: u16,
    data: &[u8],
    values: &mut [i32; MAX_FIELDS],
) -> Option<(bool, bool)> {
    if data.is_empty() {
        return None;
    }
    let report = resolve_report(map, handles, handle)?;
    values.fill(0);
    report.decode(data, values);
    let has_motion = field_index(report, PAGE_GENERIC, USAGE_X)
        .is_some_and(|i| values[i] != 0 || field_value(report, values, PAGE_GENERIC, USAGE_Y) != 0);
    let has_buttons = report
        .fields()
        .iter()
        .enumerate()
        .any(|(i, f)| f.usage_page == PAGE_BUTTON && values.get(i).is_some_and(|v| *v != 0));
    Some((has_motion, has_buttons))
}

/// Over GATT, notifications carry only the report payload; the report ID comes
/// from the characteristic's Report Reference descriptor.
fn resolve_report<'a>(
    map: &'a ReportMap,
    handles: &ReportHandles,
    handle: u16,
) -> Option<&'a Report> {
    let id = handles.report_id(handle)?;
    map.report(ReportKind::Input, id)
}

fn field_index(report: &Report, page: u16, usage: u16) -> Option<usize> {
    report
        .fields()
        .iter()
        .position(|f| f.usage_page == page && f.usage == usage)
}

fn field_value(report: &Report, values: &[i32], page: u16, usage: u16) -> i32 {
    field_index(report, page, usage).map_or(0, |i| values[i])
}

/// FNV-1a: the runner recomputes it over the fixture's expected map.
fn fnv1a(bytes: &[u8]) -> u32 {
    let mut hash = 0x811C_9DC5u32;
    for byte in bytes {
        hash ^= u32::from(*byte);
        hash = hash.wrapping_mul(0x0100_0193);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;

    // Simplified multi-report descriptor shaped like a multi-ID mouse:
    // - Report ID 1: 8-bit consumer / system placeholder
    // - Report ID 21: 16 buttons + 16-bit X/Y + 8-bit wheel (7-byte payload)
    // - Report ID 17: 19-byte vendor-defined input report
    const MULTI_REPORT_MAP: &[u8] = &[
        0x05, 0x01, // Usage Page (Generic Desktop)
        0x09, 0x02, // Usage (Mouse)
        0xA1, 0x01, // Collection (Application)
        0x85, 0x01, //   Report ID (1)
        0x05, 0x0C, //   Usage Page (Consumer)
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 0x08, 0x81, 0x02, 0x85,
        21, //   Report ID (21)
        0x05, 0x09, //   Usage Page (Button)
        0x19, 0x01, 0x29, 0x10, // Usage Min/Max (1..16)
        0x15, 0x00, 0x25, 0x01, 0x75, 0x01, 0x95, 16, 0x81, 0x02, 0x05,
        0x01, //   Usage Page (Generic Desktop)
        0x09, 0x30, 0x09, 0x31, // Usage X, Y
        0x16, 0x01, 0x80, 0x26, 0xFF, 0x7F, // Logical Min/Max (-32767..32767)
        0x75, 16, 0x95, 2, 0x81, 0x06, 0x09, 0x38, //   Usage (Wheel)
        0x15, 0x81, 0x25, 0x7F, 0x75, 8, 0x95, 1, 0x81, 0x06, 0xC0, // End Collection
        0x06, 0x00, 0xFF, // Usage Page (Vendor Defined)
        0x09, 0x01, 0xA1, 0x01, 0x85, 17, //   Report ID (17)
        0x75, 8, 0x95, 19, 0x81, 0x02, 0xC0,
    ];

    // Exact Android fixture MOUSE_REPORT_MAP (Report ID 1: 3 buttons + 5-bit pad +
    // 16-bit X/Y + 8-bit wheel, 6-byte GATT payload).
    const FIXTURE_MOUSE_MAP: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x85, 0x01, 0x09, 0x01, 0xA1, 0x00, 0x05, 0x09, 0x19,
        0x01, 0x29, 0x03, 0x15, 0x00, 0x25, 0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01,
        0x75, 0x05, 0x81, 0x01, 0x05, 0x01, 0x09, 0x30, 0x09, 0x31, 0x16, 0x01, 0x80, 0x26, 0xFF,
        0x7F, 0x75, 0x10, 0x95, 0x02, 0x81, 0x06, 0x09, 0x38, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08,
        0x95, 0x01, 0x81, 0x06, 0xC0, 0xC0,
    ];

    // Single-report mouse descriptor without any Report ID item (report ID 0).
    const NO_ID_MAP: &[u8] = &[
        0x05, 0x01, 0x09, 0x02, 0xA1, 0x01, 0x05, 0x09, 0x19, 0x01, 0x29, 0x03, 0x15, 0x00, 0x25,
        0x01, 0x95, 0x03, 0x75, 0x01, 0x81, 0x02, 0x95, 0x01, 0x75, 0x05, 0x81, 0x01, 0x05, 0x01,
        0x09, 0x30, 0x09, 0x31, 0x15, 0x81, 0x25, 0x7F, 0x75, 0x08, 0x95, 0x02, 0x81, 0x06, 0xC0,
    ];

    #[test]
    fn android_fixture_six_byte_frames_decode_exact_dx_dy_and_buttons() {
        let map = ReportMap::parse(FIXTURE_MOUSE_MAP).unwrap();
        let mut handles = ReportHandles::new();
        assert!(register_input_report(
            &map,
            &mut handles,
            0x0015,
            [1, REF_INPUT]
        ));

        let mut values = [0i32; MAX_FIELDS];
        // Frame 0 from MainActivity.mouseReport(1, 3, -2): 6 bytes, no ID prefix.
        let button_frame = [0x01, 0x03, 0x00, 0xfe, 0xff, 0x00];
        assert_eq!(
            decode_payload(&map, &handles, 0x0015, &button_frame, &mut values),
            Some((true, true))
        );
        assert_eq!(&values[..6], &[1, 0, 0, 3, -2, 0]);

        // Frame 11 from MainActivity.mouseReport(0, 5, -4): 6 bytes.
        let move_frame = [0x00, 0x05, 0x00, 0xfc, 0xff, 0x00];
        assert_eq!(
            decode_payload(&map, &handles, 0x0015, &move_frame, &mut values),
            Some((true, false))
        );
        assert_eq!(&values[..6], &[0, 0, 0, 5, -4, 0]);

        // Y-only motion must still set has_motion.
        let y_only = [0x00, 0x00, 0x00, 0xfd, 0xff, 0x00];
        assert_eq!(
            decode_payload(&map, &handles, 0x0015, &y_only, &mut values),
            Some((true, false))
        );
        assert_eq!(&values[..6], &[0, 0, 0, 0, -3, 0]);

        // Short frame must clear prior decoded values rather than leaking them.
        assert_eq!(
            decode_payload(&map, &handles, 0x0015, &[0x00], &mut values),
            Some((false, false))
        );
        assert_eq!(&values[..6], &[0, 0, 0, 0, 0, 0]);

        // Empty notifications are ignored.
        assert_eq!(
            decode_payload(&map, &handles, 0x0015, &[], &mut values),
            None
        );
    }

    #[test]
    fn multi_report_notifications_route_by_handle_without_stripping_byte_zero() {
        let map = ReportMap::parse(MULTI_REPORT_MAP).unwrap();
        let mut handles = ReportHandles::new();
        assert!(register_input_report(
            &map,
            &mut handles,
            0x0021,
            [1, REF_INPUT]
        ));
        assert!(register_input_report(
            &map,
            &mut handles,
            0x0025,
            [21, REF_INPUT]
        ));
        assert!(register_input_report(
            &map,
            &mut handles,
            0x0029,
            [17, REF_INPUT]
        ));

        let mut values = [0i32; MAX_FIELDS];

        // Movement report on ID 21 with byte 0 == 0x00 (no buttons held, X=+5).
        // Previously dropped because 0x00 was treated as a report ID.
        let move_only = [0x00, 0x00, 0x05, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            decode_payload(&map, &handles, 0x0025, &move_only, &mut values),
            Some((true, false))
        );

        // Left button held (byte 0 == 0x01), zero motion on ID 21.
        // Previously misrouted to Report ID 1 because byte 0 == 0x01.
        let left_click = [0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00];
        assert_eq!(
            decode_payload(&map, &handles, 0x0025, &left_click, &mut values),
            Some((false, true))
        );

        // Vendor report on ID 17 decodes without incrementing motion/buttons.
        let vendor = [0xaa; 19];
        assert_eq!(
            decode_payload(&map, &handles, 0x0029, &vendor, &mut values),
            Some((false, false))
        );

        // Unknown handle is ignored.
        assert_eq!(
            decode_payload(&map, &handles, 0x0099, &move_only, &mut values),
            None
        );

        // Verify decode_report updates HOGP_STATS counters accurately.
        for i in 0..HOGP_WORDS {
            hogp_put(i, 0);
        }
        decode_report(&map, &handles, 0x0025, &move_only, &mut values);
        decode_report(&map, &handles, 0x0025, &left_click, &mut values);
        decode_report(&map, &handles, 0x0029, &vendor, &mut values);
        decode_report(&map, &handles, 0x0025, &[], &mut values);
        assert_eq!(hogp_get(STAT_REPORTS), 3);
        assert_eq!(hogp_get(STAT_MOTION), 1);
        assert_eq!(hogp_get(STAT_BUTTONS), 1);
    }

    #[test]
    fn single_report_without_report_id_keeps_full_payload() {
        let map = ReportMap::parse(NO_ID_MAP).unwrap();
        let mut handles = ReportHandles::new();
        assert!(register_input_report(
            &map,
            &mut handles,
            0x0030,
            [0, REF_INPUT]
        ));
        // Unknown report ID on a no-ID map is rejected rather than silently aliased.
        assert!(!register_input_report(
            &map,
            &mut handles,
            0x0031,
            [7, REF_INPUT]
        ));

        let mut values = [0i32; MAX_FIELDS];
        // Byte 0 is buttons (0x01), byte 1 is X (+4), byte 2 is Y (-2).
        let pkt = [0x01, 0x04, 0xfe];
        assert_eq!(
            decode_payload(&map, &handles, 0x0030, &pkt, &mut values),
            Some((true, true))
        );
        assert_eq!(
            decode_payload(&map, &handles, 0x0031, &pkt, &mut values),
            None
        );
    }

    #[test]
    fn register_input_report_rejects_non_input_and_unmapped_ids() {
        let map = ReportMap::parse(FIXTURE_MOUSE_MAP).unwrap();
        let mut handles = ReportHandles::new();
        assert!(handles.is_empty());
        assert!(!register_input_report(
            &map,
            &mut handles,
            0x0010,
            [1, 0x02]
        )); // Output
        assert!(!register_input_report(
            &map,
            &mut handles,
            0x0011,
            [0, REF_INPUT]
        )); // Unmapped ID
        assert!(!register_input_report(
            &map,
            &mut handles,
            0x0012,
            [9, REF_INPUT]
        )); // Unmapped ID
        assert!(handles.is_empty());
    }

    #[test]
    fn report_handles_updates_duplicates_and_respects_capacity() {
        let mut handles = ReportHandles::new();
        for i in 0..MAX_INPUT_REPORTS {
            handles.insert(0x0100 + i as u16, i as u8);
        }
        // Capacity reached: new handle is ignored, existing handle can be updated.
        handles.insert(0x0200, 99);
        assert_eq!(handles.report_id(0x0200), None);
        handles.insert(0x0100, 42);
        assert_eq!(handles.report_id(0x0100), Some(42));
    }
}
