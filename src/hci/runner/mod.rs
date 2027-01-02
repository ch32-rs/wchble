//! Soft HCI command/ACL pump and its fixed connection-bridge slots.
//!
//! A cooperative RF owner calls [`SoftRunner::pump_once`] only while idle and
//! synchronizes connection lifecycle through [`SoftRunner::bridge`] (slot 0)
//! and [`SoftRunner::link_bridge`]. LL radio timing, retransmission and
//! sequence numbers remain outside this module.

use bt_hci::transport::PacketKind;

use crate::crypto::Aes128;
use crate::ll::adv::DataOp;
use crate::ll::dle::{DataLength, LL_LEGACY_PAYLOAD, LL_LEGACY_TIME_US};
use crate::ll::dtm::{self as ll_dtm, DtmConfig, DtmMode};
use crate::ll::privacy::{
    is_resolvable, Poll, Privacy, PrivacyStats, ResolvingEntry, MAX_FILTER_ACCEPT_LIST,
    MAX_RESOLVING_LIST,
};
use crate::ll::{scan as ll_scan, LinkLayer};
use crate::rand::ChaCha20Drbg;

use super::connection::{event_packet, BridgeError, ConnectionBridge};
use super::transport::{self, HostPacket, LinkKey, Packet, PacketScope, MAX_LINKS};

/// HCI success.
const HCI_SUCCESS: u8 = 0x00;
/// Unknown HCI command.
const HCI_UNKNOWN_COMMAND: u8 = 0x01;
/// Invalid HCI command parameters.
const HCI_INVALID_PARAMETERS: u8 = 0x12;
/// Command disallowed.
const HCI_COMMAND_DISALLOWED: u8 = 0x0c;
/// Unknown connection identifier.
const HCI_UNKNOWN_CONNECTION: u8 = 0x02;
/// `LE Read Periodic Advertiser List Size` return value.
const PERIODIC_LIST_SIZE: [u8; 1] = [PERIODIC_LIST_MAX as u8];
/// Periodic report data cap: the HCI packet minus the 10-byte header
/// (event code, length, subevent, handle[2], tx_power, rssi, cte, status, data_len).
const PERIODIC_REPORT_DATA_MAX: usize = transport::HCI_PACKET_CAPACITY - 10;
/// Memory capacity exceeded (resolving or filter accept list full).
const HCI_MEMORY_CAPACITY_EXCEEDED: u8 = 0x07;
/// Unsupported Feature or Parameter Value.
const HCI_UNSUPPORTED_FEATURE: u8 = 0x11;
const HCI_HARDWARE_FAILURE: u8 = 0x03;
/// Unknown advertising identifier.
const HCI_UNKNOWN_ADV_IDENTIFIER: u8 = 0x42;
/// Advertising timeout (`LE Advertising Set Terminated` for duration).
const HCI_ADVERTISING_TIMEOUT: u8 = 0x3c;
/// Limit reached (`LE Advertising Set Terminated` for the event cap).
const HCI_LIMIT_REACHED: u8 = 0x43;
/// Operation cancelled by host (`LE Periodic Advertising Create Sync Cancel`).
const HCI_OPERATION_CANCELLED_BY_HOST: u8 = 0x44;

/// ACL data packet length reported by `LE Read Buffer Size`: the DLE maximum,
/// capped so one ACL packet fits `HCI_PACKET_CAPACITY`.
const ACL_DATA_PACKET_LENGTH: u16 = super::connection::ACL_HOST_PACKET_LENGTH as u16;
/// Number of ACL credits advertised to the Host.
const ACL_CREDITS: u8 = super::connection::ACL_CREDITS as u8;

/// Wire-valid ranges for the TX_Octets/TX_Time fields of `LE Set Data Length`
/// and `LE Write Suggested Default Data Length` (Core HCI §7.8.33/§7.8.35):
/// the Host may ask for 27..=251 octets and 328..=17040 us regardless of what
/// this controller implements; the LL negotiation then applies our own limit.
const HCI_MIN_TX_OCTETS: u16 = 27;
const HCI_MAX_TX_OCTETS: u16 = 251;
const HCI_MIN_TX_TIME: u16 = 328;
const HCI_MAX_TX_TIME: u16 = 17040;

/// `adv_own_addr_type` before `LE Set Advertising Parameters` sets it.
const OWN_ADDR_UNSET: u8 = 0xff;

/// Default public BD_ADDR placeholder (HAL / OTP can override later).
const DEFAULT_BD_ADDR: [u8; 6] = [0x00, 0x00, 0x00, 0xc1, 0xff, 0xee];

/// Passive-scan configuration accepted from `LE Set Scan Parameters`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanState {
    pub enabled: bool,
    pub active: bool,
    /// HCI units of 0.625 ms.
    pub interval_slots: u16,
    pub window_slots: u16,
    /// Own_Address_Type of the scanning PDU (0 = public, 1 = random).
    pub own_addr_type: u8,
    /// Basic scanner filter policy: 0 unfiltered, 1 Filter Accept List.
    pub filter_policy: u8,
    pub filter_duplicates: bool,
}

/// Extended-scan configuration accepted from `LE Set Extended Scan Parameters`
/// and `LE Set Extended Scan Enable`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExtScanState {
    pub enabled: bool,
    pub filter_duplicates: bool,
    pub own_addr_type: u8,
    pub filter_policy: u8,
    /// Scanning_PHYs mask: bit0 LE 1M, bit2 LE Coded (only 1M is supported;
    /// a 2M AUX is chosen by AuxPtr, not by this mask).
    pub phys: u8,
    /// Scan_Type of the accepted parameters (0 = passive).
    pub scan_type: u8,
    /// HCI units of 0.625 ms.
    pub interval_slots: u16,
    pub window_slots: u16,
    /// Scan duration in 10 ms units; 0 disables the timeout.
    pub duration_10ms: u16,
    /// Scan period in 1.28 s units; 0 means a single run.
    pub period_1280ms: u16,
    /// Time accumulated between polls since enable. A Period can exceed the
    /// 71-minute u32 microsecond range, so elapsed time is kept in u64.
    pub elapsed_us: u64,
    /// The duration expired but `LE Scan Timeout` could not be queued yet.
    pub timeout_pending: bool,
}

/// Periodic advertiser list capacity (HCI 0x2047/0x204a).
pub const PERIODIC_LIST_MAX: usize = 4;

/// `LE Periodic Advertising Create Sync` request for the RF owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct CreateSyncRequest {
    /// Options bit0 = use the periodic advertiser list, bit1 = report
    /// initially disabled, bit2 = duplicate filtering initially enabled.
    pub options: u8,
    pub adv_sid: u8,
    pub addr_kind: u8,
    pub addr: [u8; 6],
    pub skip: u16,
    /// Sync timeout in 10 ms units.
    pub timeout_10ms: u16,
}

/// Established periodic advertising train (one Sync_Handle).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct SyncHandleState {
    pub handle: u16,
    pub adv_sid: u8,
    pub addr_kind: u8,
    pub addr: [u8; 6],
    pub phy: u8,
    /// Periodic interval in 1.25 ms units.
    pub interval_slots: u16,
    pub clock_accuracy: u8,
}

/// SoftRunner-owned Direct Test Mode session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(feature = "defmt", derive(defmt::Format))]
pub struct DtmActive {
    pub config: DtmConfig,
    /// Packets counted for `LE Test End` (TX finishes or RX CRC-OK).
    pub count: u16,
    /// RF owner must stop continuous TX/RX after Test End or Reset.
    pub stop_requested: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PeriodicListEntry {
    used: bool,
    addr_kind: u8,
    addr: [u8; 6],
    adv_sid: u8,
}

/// `LE Set Scan Enable` duplicate window: a legacy report repeats when its
/// device address matches one already reported (§4.4.3.5; payload ignored).
const DEDUP_SLOTS: usize = 4;

/// AdvData octets one extended report can carry: the packet holds
/// `HCI_PACKET_CAPACITY` octets, the event header takes 2 and the fixed
/// report prefix 26.
const EXT_REPORT_DATA_MAX: usize = transport::HCI_PACKET_CAPACITY - 2 - 26;

/// Legacy reports use `sid = NO_ADI`; extended reports use the ADI's SID.
const NO_ADI: u8 = 0xff;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DedupEntry {
    used: bool,
    kind: u8,
    sid: u8,
    addr: [u8; 6],
}

impl DedupEntry {
    const EMPTY: Self = Self {
        used: false,
        kind: 0,
        sid: NO_ADI,
        addr: [0; 6],
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DedupCache {
    entries: [DedupEntry; DEDUP_SLOTS],
    next: u8,
}

impl DedupCache {
    const fn new() -> Self {
        Self {
            entries: [DedupEntry::EMPTY; DEDUP_SLOTS],
            next: 0,
        }
    }

    fn clear(&mut self) {
        self.entries = [DedupEntry::EMPTY; DEDUP_SLOTS];
        self.next = 0;
    }

    fn contains(&self, kind: u8, sid: u8, addr: [u8; 6]) -> bool {
        self.entries
            .iter()
            .any(|entry| entry.used && entry.kind == kind && entry.sid == sid && entry.addr == addr)
    }

    fn remember(&mut self, kind: u8, sid: u8, addr: [u8; 6]) {
        // Keep one slot per distinct device; repeats must not evict others.
        if self.contains(kind, sid, addr) {
            return;
        }
        let slot = usize::from(self.next) % DEDUP_SLOTS;
        self.entries[slot] = DedupEntry {
            used: true,
            kind,
            sid,
            addr,
        };
        self.next = ((slot + 1) % DEDUP_SLOTS) as u8;
    }
}

/// Pending `LE Create Connection` request, consumed by the RF owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CreateConnRequest {
    pub peer_addr: [u8; 6],
    pub peer_random: bool,
    pub own_random: bool,
    /// Initiator filter policy 1: ignore `peer_addr` and match the Filter
    /// Accept List at scan time.
    pub use_accept_list: bool,
    /// HCI units of 0.625 ms.
    pub scan_interval_slots: u16,
    pub scan_window_slots: u16,
    /// HCI units of 1.25 ms.
    pub interval_min: u16,
    pub interval_max: u16,
    pub latency: u16,
    /// HCI units of 10 ms.
    pub timeout: u16,
    pub min_ce: u16,
    pub max_ce: u16,
}

/// `LE Enable Encryption` request waiting for the RF owner to run the LL
/// start-encryption procedure.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct EnableEncryption {
    pub handle: u16,
    /// Random number from the Host (zeros for LE Secure Connections).
    pub rand: [u8; 8],
    /// Encrypted diversifier (zero for LE Secure Connections).
    pub ediv: u16,
    pub ltk: [u8; 16],
}

impl core::fmt::Debug for EnableEncryption {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("EnableEncryption")
            .field("handle", &self.handle)
            .field("rand", &self.rand)
            .field("ediv", &self.ediv)
            .field("ltk", &"<redacted>")
            .finish()
    }
}

/// Host answer to an `LE LTK Request` event.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LtkReply {
    Key([u8; 16]),
    Rejected,
}

impl core::fmt::Debug for LtkReply {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Key(_) => f.write_str("Key(<redacted>)"),
            Self::Rejected => f.write_str("Rejected"),
        }
    }
}

/// Drains Host→Controller packets and emits Command Complete / Status.
#[derive(Debug)]
pub struct SoftRunner {
    pub ll: LinkLayer,
    /// Slot 0. Kept as a named field so existing N=1 callers keep their wiring.
    pub bridge: ConnectionBridge,
    /// Additional slots after slot zero. Empty for single-link configurations.
    bridges: [ConnectionBridge; MAX_LINKS - 1],
    /// Next slot to poll for output, so neither link starves the other.
    flush_slot: u8,
    scan: ScanState,
    /// Monotonic counter incremented on every legacy scan disabled -> enabled
    /// transition so an RF owner resets per-session scan timing even when
    /// disable + re-enable happen within one idle slice or between finite runs.
    scan_enable_gen: u32,
    /// Extended-scan configuration; mutually exclusive with `scan`.
    ext_scan: ExtScanState,
    /// Previous poll instant; the first poll after enable only latches it.
    ext_scan_last_us: Option<u32>,
    /// Periodic advertiser list (HCI 0x2047-0x2049).
    periodic_list: [PeriodicListEntry; PERIODIC_LIST_MAX],
    /// Create Sync request waiting for the RF owner.
    create_sync: Option<CreateSyncRequest>,
    /// Established periodic train, if any.
    sync: Option<SyncHandleState>,
    /// Active LE Direct Test Mode, if any. Exclusive of other radio roles.
    test_mode: Option<DtmActive>,
    /// Report delivery for the established train (0x2059), default enabled.
    sync_receive_enabled: bool,
    /// Sync Established (0x0e) / Sync Lost (0x10) waiting for queue space.
    /// Two slots keep Established→Lost ordered under backpressure.
    pending_sync_meta: [Option<([u8; 16], u8)>; 2],
    /// Filter_Duplicates window; cleared with every scan-enable transition.
    dedup: DedupCache,
    pending_connect: Option<CreateConnRequest>,
    /// Monotonic counter incremented on every accepted `LE Create Connection`
    /// so an RF owner can tell apart a cancel + identical-parameter retry.
    pending_connect_gen: u32,
    adv_reports_dropped: u32,
    pending_reply: Option<Packet>,
    /// Input held under backpressure per slot, with the scope stamped at the
    /// producer so a blocked link cannot occupy the shared input path.
    pending_input: [Option<HostPacket>; MAX_LINKS],
    reset_pending: bool,
    /// The RF owner confirmed the radio is physically idle for a Reset that
    /// had only advertising/scanning (no link to stop).
    reset_radio_ack: bool,
    /// The RF owner could not confirm the radio stopped after a link end; a
    /// Reset must not report success or drop the queued events until it does.
    radio_stop_unconfirmed: bool,
    /// Count of HCI Resets that completed successfully, so an RF owner can
    /// tell whether a successful Reset superseded its deferred link hooks.
    reset_generation: u32,
    /// Bitmask of slots holding an establishing link (after `CONNECT_IND` and
    /// before the first data-channel reply publishes the connection). Keeps
    /// those links visible to HCI Reset and slot-capacity checks.
    establishing_mask: u8,
    event_mask: u64,
    le_event_mask: u64,
    bd_addr: [u8; 6],
    /// Address from `LE Set Random Address` / HAL seed; `None` = public BD_ADDR.
    random_addr: Option<[u8; 6]>,
    /// Legacy advertiser can receive connection requests but cannot answer scans.
    empty_scan_filter_required: bool,
    /// Own address type selected by `LE Set Advertising Parameters`.
    adv_own_addr_type: u8,
    /// Local RPA, peer resolution and filter accept list.
    privacy: Privacy,
    /// DRBG backing `HCI_LE_Rand` and LL random values.
    drbg: ChaCha20Drbg,
    /// True once a HAL supplied a measured entropy seed.
    entropy_seeded: bool,
    /// Pending `LE Enable Encryption` per slot (Central role), tagged with the
    /// link identity that created it.
    pending_encryption: [Option<(LinkKey, EnableEncryption)>; MAX_LINKS],
    /// Host answer per slot (Peripheral role), tagged with the link identity
    /// that requested it.
    ltk_reply: [Option<(LinkKey, LtkReply)>; MAX_LINKS],
    /// LE features advertised both through HCI and LL_FEATURE_RSP.
    le_features: [u8; 8],
    /// `LE Set Default PHY` preferences for future connections (masks).
    default_phy: (u8, u8),
    /// Own address type stored by `LE Set Extended Advertising Parameters`.
    ext_own_addr_type: u8,
    /// Host's `LE Write Suggested Default Data Length` values.
    suggested_tx_octets: u16,
    suggested_tx_time: u16,
    /// True once the Host explicitly set the suggestion; until then the
    /// controller keeps its own larger default for new connections.
    suggested_tx_explicit: bool,
    /// Most recent command that answered with a non-success status:
    /// `(opcode << 8) | status`, for firmware-side diagnostics.
    last_command_failure: Option<u32>,
    /// ACL credits advertised to the Host. Capped by the RF owner (X3
    /// decision A: two-link builds report 2; the physical pool stays
    /// `connection::ACL_CREDITS`).
    acl_credits_report: u8,
    /// Newest eight commands, each `(opcode << 8) | status`; the firmware
    /// dumps this to explain a Host that stopped on an HCI error.
    command_log: [u32; 8],
    command_log_len: u32,
    /// Newest eight command responses actually handed to the Host, packed as
    /// `0xE0_0000 | opcode << 8 | status` (Complete) or
    /// `0xF0_0000 | opcode << 8 | status` (Status), with a separate counter so
    /// a dropped or overwritten reply can be told apart from a logged one.
    sent_log: [u32; 8],
    sent_log_len: u32,
}

impl Default for SoftRunner {
    fn default() -> Self {
        Self::new()
    }
}

impl SoftRunner {
    /// Construct the runner directly in `dst`, without a full-size stack copy.
    ///
    /// The runner is several KiB on `small-ram` targets, where a temporary of
    /// that size can exceed the whole stack.
    ///
    /// # Safety
    /// `dst` must be uninitialized, writable and properly aligned.
    pub unsafe fn new_in_place(dst: *mut Self) {
        // SAFETY: the caller guarantees `dst` is uninitialized and writable.
        unsafe {
            core::ptr::addr_of_mut!((*dst).ll).write(LinkLayer::new());
            core::ptr::addr_of_mut!((*dst).bridge).write(ConnectionBridge::new());
            let bridges = core::ptr::addr_of_mut!((*dst).bridges).cast::<ConnectionBridge>();
            for slot in 1..MAX_LINKS {
                bridges
                    .add(slot - 1)
                    .write(ConnectionBridge::for_slot(slot as u8));
            }
            core::ptr::addr_of_mut!((*dst).flush_slot).write(0);
            core::ptr::addr_of_mut!((*dst).scan).write(ScanState::default());
            core::ptr::addr_of_mut!((*dst).scan_enable_gen).write(0);
            core::ptr::addr_of_mut!((*dst).ext_scan).write(ExtScanState::default());
            core::ptr::addr_of_mut!((*dst).ext_scan_last_us).write(None);
            core::ptr::addr_of_mut!((*dst).periodic_list)
                .write([PeriodicListEntry::default(); PERIODIC_LIST_MAX]);
            core::ptr::addr_of_mut!((*dst).create_sync).write(None);
            core::ptr::addr_of_mut!((*dst).sync).write(None);
            core::ptr::addr_of_mut!((*dst).test_mode).write(None);
            core::ptr::addr_of_mut!((*dst).sync_receive_enabled).write(true);
            core::ptr::addr_of_mut!((*dst).pending_sync_meta).write([None; 2]);
            core::ptr::addr_of_mut!((*dst).dedup).write(DedupCache::new());
            core::ptr::addr_of_mut!((*dst).pending_connect).write(None);
            core::ptr::addr_of_mut!((*dst).pending_connect_gen).write(0);
            core::ptr::addr_of_mut!((*dst).adv_reports_dropped).write(0);
            core::ptr::addr_of_mut!((*dst).pending_reply).write(None);
            core::ptr::addr_of_mut!((*dst).pending_input).write([None; MAX_LINKS]);
            core::ptr::addr_of_mut!((*dst).reset_pending).write(false);
            core::ptr::addr_of_mut!((*dst).reset_radio_ack).write(true);
            core::ptr::addr_of_mut!((*dst).radio_stop_unconfirmed).write(false);
            core::ptr::addr_of_mut!((*dst).reset_generation).write(0);
            core::ptr::addr_of_mut!((*dst).establishing_mask).write(0);
            core::ptr::addr_of_mut!((*dst).event_mask).write(u64::MAX);
            core::ptr::addr_of_mut!((*dst).le_event_mask).write(0x1f);
            core::ptr::addr_of_mut!((*dst).bd_addr).write(DEFAULT_BD_ADDR);
            core::ptr::addr_of_mut!((*dst).random_addr).write(None);
            core::ptr::addr_of_mut!((*dst).empty_scan_filter_required).write(false);
            core::ptr::addr_of_mut!((*dst).adv_own_addr_type).write(OWN_ADDR_UNSET);
            core::ptr::addr_of_mut!((*dst).ext_own_addr_type).write(OWN_ADDR_UNSET);
            core::ptr::addr_of_mut!((*dst).privacy).write(Privacy::new());
            core::ptr::addr_of_mut!((*dst).drbg).write(ChaCha20Drbg::from_seed(&[0u8; 32]));
            core::ptr::addr_of_mut!((*dst).entropy_seeded).write(false);
            core::ptr::addr_of_mut!((*dst).pending_encryption).write([None; MAX_LINKS]);
            core::ptr::addr_of_mut!((*dst).ltk_reply).write([None; MAX_LINKS]);
            core::ptr::addr_of_mut!((*dst).le_features).write([0; 8]);
            core::ptr::addr_of_mut!((*dst).default_phy).write((0x03, 0x03));
            core::ptr::addr_of_mut!((*dst).suggested_tx_octets).write(LL_LEGACY_PAYLOAD);
            core::ptr::addr_of_mut!((*dst).suggested_tx_time).write(LL_LEGACY_TIME_US);
            core::ptr::addr_of_mut!((*dst).suggested_tx_explicit).write(false);
            core::ptr::addr_of_mut!((*dst).last_command_failure).write(None);
            core::ptr::addr_of_mut!((*dst).acl_credits_report).write(ACL_CREDITS);
            core::ptr::addr_of_mut!((*dst).command_log).write([0; 8]);
            core::ptr::addr_of_mut!((*dst).command_log_len).write(0);
            core::ptr::addr_of_mut!((*dst).sent_log).write([0; 8]);
            core::ptr::addr_of_mut!((*dst).sent_log_len).write(0);
        }
    }

    pub fn new() -> Self {
        let mut out = core::mem::MaybeUninit::<Self>::uninit();
        // SAFETY: `out` is uninitialized, writable memory owned by this frame.
        unsafe {
            Self::new_in_place(out.as_mut_ptr());
            out.assume_init()
        }
    }

    /// Require legacy advertising to use a scan-only filter with an empty
    /// Filter Accept List. Call during initialization if the RF owner cannot
    /// send scan responses. Connection requests are still unfiltered.
    pub fn require_empty_scan_filter(&mut self) {
        self.empty_scan_filter_required = true;
    }

    /// Cap the ACL credits reported by `LE Read Buffer Size`. Values above
    /// the physical pool are refused; the pool itself is unchanged.
    pub fn set_acl_credits_report(&mut self, credits: u8) {
        if usize::from(credits) <= super::connection::ACL_CREDITS {
            self.acl_credits_report = credits;
        }
    }

    /// Bridge for `slot`, or `None` when the slot is out of range. Slots are
    /// fixed; only their links come and go.
    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    pub fn link_bridge(&self, slot: u8) -> Option<&ConnectionBridge> {
        match slot {
            0 => Some(&self.bridge),
            slot => self.bridges.get(usize::from(slot) - 1),
        }
    }

    /// True while any slot has an established link; the A3 poll budget only
    /// covers polls that a live link is waiting on.
    pub fn any_link_connected(&self) -> bool {
        (0..MAX_LINKS as u8).any(|slot| {
            self.link_bridge(slot)
                .map_or(false, ConnectionBridge::is_connected)
        })
    }

    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    pub fn link_bridge_mut(&mut self, slot: u8) -> Option<&mut ConnectionBridge> {
        match slot {
            0 => Some(&mut self.bridge),
            slot => self.bridges.get_mut(usize::from(slot) - 1),
        }
    }

    /// Internal accessors: callers only pass slots from a `LinkKey`.
    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    pub(crate) fn bridge_slot(&self, slot: u8) -> &ConnectionBridge {
        self.link_bridge(slot).unwrap_or(&self.bridge)
    }

    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    pub(crate) fn bridge_slot_mut(&mut self, slot: u8) -> &mut ConnectionBridge {
        if slot == 0 {
            &mut self.bridge
        } else {
            &mut self.bridges[usize::from(slot) - 1]
        }
    }

    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    fn links(&self) -> [&ConnectionBridge; MAX_LINKS] {
        core::array::from_fn(|i| {
            if i == 0 {
                &self.bridge
            } else {
                &self.bridges[i - 1]
            }
        })
    }

    /// Apply `f` to every slot without borrowing the whole runner for the
    /// lifetime of an array of `&mut` references.
    fn for_each_link_mut(&mut self, mut f: impl FnMut(&mut ConnectionBridge)) {
        f(&mut self.bridge);
        for bridge in &mut self.bridges {
            f(bridge);
        }
    }

    /// Live link for `handle`, if any. Handles are shared by all slots.
    #[cfg_attr(highcode_non_ch573, link_section = ".highcode")]
    pub(crate) fn live_key(&self, handle: u16) -> Option<LinkKey> {
        self.links()
            .into_iter()
            .find(|bridge| bridge.handle() == Some(handle))
            .map(ConnectionBridge::link_key)
    }

    /// True while `key` still names a connected link.
    fn link_live(&self, key: LinkKey) -> bool {
        self.links()
            .into_iter()
            .any(|bridge| bridge.is_connected() && bridge.link_key() == key)
    }

    fn link_key_mut(&mut self, key: LinkKey) -> Option<&mut ConnectionBridge> {
        if self.bridge.is_connected() && self.bridge.link_key() == key {
            return Some(&mut self.bridge);
        }
        self.bridges
            .iter_mut()
            .find(|bridge| bridge.is_connected() && bridge.link_key() == key)
    }

    fn any_connected(&self) -> bool {
        self.links().into_iter().any(ConnectionBridge::is_connected)
    }

    /// Mark or clear `slot` as holding an establishing link (after `CONNECT_IND`
    /// and before the first data-channel reply publishes the connection).
    pub fn set_link_establishing(&mut self, slot: u8, establishing: bool) {
        if usize::from(slot) < MAX_LINKS {
            let bit = 1u8 << slot;
            if establishing {
                self.establishing_mask |= bit;
            } else {
                self.establishing_mask &= !bit;
            }
        }
    }

    /// Clear all establishing-link markers (e.g. during a radio Reset).
    pub fn clear_links_establishing(&mut self) {
        self.establishing_mask = 0;
    }

    pub(super) fn is_slot_establishing(&self, slot: u8) -> bool {
        usize::from(slot) < MAX_LINKS && (self.establishing_mask & (1u8 << slot)) != 0
    }

    pub(super) fn any_establishing(&self) -> bool {
        self.establishing_mask != 0
    }

    /// Every slot already holds a connected or establishing link. A single live
    /// link must not block the other role's scanning or initiating (X3.5 CP),
    /// so those commands ask this instead of [`any_connected`].
    fn all_links_connected(&self) -> bool {
        (0..MAX_LINKS as u8)
            .all(|slot| self.bridge_slot(slot).is_connected() || self.is_slot_establishing(slot))
    }

    /// Acknowledge Reset only when every slot has finished retiring its link
    /// and the RF owner has confirmed the physical stop when one was needed.
    fn take_reset_done(&mut self) -> bool {
        // Do not consume the bridges' completion flags until the RF owner has
        // confirmed the stop, or the one-shot flag would be lost.
        if !self.reset_radio_ack {
            return false;
        }
        let mut done = false;
        let mut pending = false;
        self.for_each_link_mut(|bridge| {
            done |= bridge.take_reset_done();
            pending |= bridge.is_resetting();
        });
        done && !pending
    }

    /// Opcode and status of the most recent failed HCI command, packed as
    /// `(opcode << 8) | status`.
    pub fn last_command_failure(&self) -> Option<u32> {
        self.last_command_failure
    }

    /// The newest eight commands as `(opcode << 8) | status`, oldest first.
    pub fn command_log(&self) -> [u32; 8] {
        let mut out = [0u32; 8];
        if self.command_log_len < 8 {
            out[..self.command_log_len as usize]
                .copy_from_slice(&self.command_log[..self.command_log_len as usize]);
        } else {
            let start = (self.command_log_len % 8) as usize;
            for i in 0..8 {
                out[i] = self.command_log[(start + i) % 8];
            }
        }
        out
    }

    /// The newest eight command responses handed to the Host, oldest first.
    /// Each is `0xE000_0000 | opcode << 8 | status` for Command Complete and
    /// `0xF000_0000 | opcode << 8 | status` for Command Status.
    pub fn sent_log(&self) -> [u32; 8] {
        let mut out = [0u32; 8];
        if self.sent_log_len < 8 {
            out[..self.sent_log_len as usize]
                .copy_from_slice(&self.sent_log[..self.sent_log_len as usize]);
        } else {
            let start = (self.sent_log_len % 8) as usize;
            for i in 0..8 {
                out[i] = self.sent_log[(start + i) % 8];
            }
        }
        out
    }

    /// Number of commands the runner has answered so far.
    pub fn command_log_len(&self) -> u32 {
        self.command_log_len
    }

    /// Number of command responses handed to the Host so far.
    pub fn sent_log_len(&self) -> u32 {
        self.sent_log_len
    }

    fn log_sent(&mut self, packet: &transport::Packet) {
        let (tag, opcode, status) = match packet.bytes[0] {
            0x0e if packet.len >= 6 => (
                0xE000_0000,
                u16::from_le_bytes([packet.bytes[3], packet.bytes[4]]),
                packet.bytes[5],
            ),
            0x0f if packet.len >= 5 => (
                0xF000_0000,
                u16::from_le_bytes([packet.bytes[3], packet.bytes[4]]),
                packet.bytes[2],
            ),
            _ => return,
        };
        let index = (self.sent_log_len % 8) as usize;
        self.sent_log[index] = tag | (u32::from(opcode) << 8) | u32::from(status);
        self.sent_log_len = self.sent_log_len.wrapping_add(1);
    }

    fn log_command(&mut self, opcode: u16, status: u8) {
        let index = (self.command_log_len % 8) as usize;
        self.command_log[index] = (u32::from(opcode) << 8) | u32::from(status);
        self.command_log_len = self.command_log_len.wrapping_add(1);
        if status != HCI_SUCCESS {
            self.last_command_failure = Some(self.command_log[index]);
        }
    }

    /// Install a 32-byte entropy seed collected by the HAL / series code.
    ///
    /// Returns `false` if `seed` equals the current key (a HAL that failed to
    /// collect fresh entropy must not silently "reseed"). The controller still
    /// answers `HCI_LE_Rand` before this is called, but with a publicly
    /// deterministic stream; [`Self::entropy_seeded`] lets firmware refuse to
    /// claim a secure connection in that state.
    pub fn set_entropy_seed(&mut self, seed: &[u8; 32]) -> bool {
        let installed = self.drbg.reseed(seed);
        if installed {
            self.entropy_seeded = true;
        }
        installed
    }

    /// Whether a measured entropy seed has been installed.
    pub fn entropy_seeded(&self) -> bool {
        self.entropy_seeded
    }

    /// Advertise the LE feature set implemented by this controller build.
    ///
    /// Both `LE Read Local Supported Features` and the LL feature response use
    /// this value. The default is all zero (P3/P4); a build that drives the
    /// start-encryption procedure must set bit 0.
    pub fn set_le_features(&mut self, features: [u8; 8]) {
        self.le_features = features;
    }

    pub fn le_features(&self) -> [u8; 8] {
        self.le_features
    }

    /// `LE Set Default PHY` preferences (TX/RX masks) stored for later links.
    pub fn default_phy(&self) -> (u8, u8) {
        self.default_phy
    }

    /// A 32-bit random value for LL use (access address / CRCInit).
    pub fn rand_u32(&mut self) -> u32 {
        self.drbg.next_u32()
    }

    /// Fill `out` from the DRBG for LL_ENC_REQ SKDm/IVm and similar values.
    pub fn fill_random(&mut self, out: &mut [u8]) {
        self.drbg.fill(out);
    }

    /// Override the public address returned by `Read BD_ADDR`.
    pub fn set_bd_addr(&mut self, addr: [u8; 6]) {
        self.bd_addr = addr;
        if !self.ll.adv.random_addr {
            self.ll.adv.own_addr = addr;
        }
    }

    /// Seed the LE random address used as AdvA when advertising with
    /// Own_Address_Type = Random.
    ///
    /// This is a HAL fallback, not a substitute for HCI: the pinned Trouble
    /// (`ControlRunner::run`) sends `Reset` followed by `LE Set Random Address`
    /// whenever `StackBuilder::set_random_address` was used. Hosts that omit
    /// 0x2005 (or HALs that want an address before Host init) can seed here;
    /// the value is re-applied when `Reset` rebuilds the link layer.
    pub fn set_random_addr(&mut self, addr: [u8; 6]) {
        self.random_addr = Some(addr);
        self.sync_adv_addr(false);
    }

    /// Selects the local address for the requested own address type
    /// (Core 5.4 Vol 4 Part E §7.8.5).
    fn resolve_own_addr(&mut self, own_type: u8) -> ([u8; 6], bool, bool, bool) {
        let mut fallback = false;
        let mut uses_rpa = false;
        let (address, random) = match own_type {
            0 => (self.bd_addr, false),
            1 => (self.random_addr.unwrap_or([0; 6]), true),
            2 | 3 => match self.ensure_local_rpa(own_type) {
                Some(rpa) => {
                    uses_rpa = true;
                    (rpa, true)
                }
                None => {
                    fallback = true;
                    if own_type == 2 || self.random_addr.is_none() {
                        (self.bd_addr, false)
                    } else {
                        (self.random_addr.unwrap_or([0; 6]), true)
                    }
                }
            },
            // Before the Host sets parameters: random if one was seeded.
            _ => match self.random_addr {
                Some(addr) => (addr, true),
                None => (self.bd_addr, false),
            },
        };
        (address, random, uses_rpa, fallback)
    }

    fn sync_adv_addr(&mut self, for_adv: bool) {
        let (address, random, uses_rpa, fallback) = self.resolve_own_addr(self.adv_own_addr_type);
        self.ll.adv.own_addr = address;
        self.ll.adv.random_addr = random;
        if for_adv {
            self.privacy.note_adv_address(uses_rpa, fallback);
        }
    }

    /// Resolve AdvA for the extended advertising set before use.
    fn sync_ext_adv_addr(&mut self) {
        let (address, random, _, _) = self.resolve_own_addr(self.ext_own_addr_type);
        self.ll.ext_adv.own_addr = address;
        self.ll.ext_adv.random_addr = random;
    }

    /// Generates the first local RPA if the selected own type needs one.
    fn ensure_local_rpa(&mut self, own_type: u8) -> Option<[u8; 6]> {
        if !matches!(own_type, 2 | 3) {
            return None;
        }
        for _ in 0..4 {
            let mut random = [0u8; 3];
            self.drbg.fill(&mut random);
            if let Some(rpa) = self.privacy.ensure_rpa(random) {
                return Some(rpa);
            }
        }
        None
    }

    /// True when `LE Set Advertising Enable` can resolve an address.
    fn adv_address_available(&mut self) -> bool {
        match self.adv_own_addr_type {
            0 | 2 => true,
            1 => self.random_addr.is_some(),
            3 => self.random_addr.is_some() || self.ensure_local_rpa(3).is_some(),
            _ => true,
        }
    }

    /// Same readiness check for the extended set's own address.
    fn ext_adv_address_available(&mut self) -> bool {
        match self.ext_own_addr_type {
            0 | 2 => true,
            1 => self.random_addr.is_some(),
            3 => self.random_addr.is_some() || self.ensure_local_rpa(3).is_some(),
            _ => true,
        }
    }

    /// Confirm the RF owner physically stopped advertising/scanning after a
    /// Reset. Without it a Reset issued with no live link would complete while
    /// the radio still transmits.
    pub fn reset_radio_stopped(&mut self) {
        if self.reset_pending {
            self.reset_radio_ack = true;
        }
    }

    /// Advertising, scanning or initiating (legacy and extended).
    fn roles_active(&self) -> bool {
        self.ll.adv.enabled
            || self.ll.ext_adv.enabled
            || self.scan.enabled
            || self.ext_scan.enabled
            || self.pending_connect.is_some()
    }

    /// True while an HCI Reset is waiting for the RF owner and its slots.
    pub fn reset_pending(&self) -> bool {
        self.reset_pending
    }

    /// True while a lifecycle event (Disconnection Complete, for one) or a
    /// command reply is still queued for the Host. An RF owner that retires a
    /// link itself keeps pumping until this clears.
    pub fn host_event_pending(&self) -> bool {
        self.pending_reply.is_some()
            || self
                .links()
                .into_iter()
                .any(ConnectionBridge::has_pending_events)
    }

    /// The RF owner could not stop the radio for a pending HCI Reset: answer
    /// it with `status` (Core Vol 4 Part E §7.3.2) and leave every link
    /// as it was, so a following `connection_closed` still reports it. No
    /// radio or DMA state is touched. No-op without a pending Reset.
    pub fn reset_failed(&mut self, status: u8) {
        if !self.reset_pending {
            return;
        }
        debug_assert_ne!(status, HCI_SUCCESS);
        self.reset_pending = false;
        self.reset_radio_ack = true;
        self.for_each_link_mut(ConnectionBridge::reset_failed);
        self.log_command(0x0c03, status);
        self.pending_reply = Some(transport::command_complete_packet(0x0c03, status, &[]));
    }

    /// The RF owner could not confirm the radio stopped for slot 0's link:
    /// answer a pending Reset with `status`, report the link end with
    /// `reason`, and refuse every later Reset with `status` until
    /// [`Self::radio_stop_confirmed`], so the queued Disconnection Complete
    /// stays reportable while the radio may still be running.
    pub fn unconfirmed_stop(&mut self, reason: u8, status: u8) {
        self.reset_failed(status);
        self.connection_closed(reason);
        self.radio_stop_unconfirmed = true;
    }

    /// Record that the RF owner could not confirm the radio stopped without
    /// assuming a single-link slot layout: fail any pending Reset with `status`
    /// and refuse later Resets until [`Self::radio_stop_confirmed`].
    pub fn mark_radio_stop_unconfirmed(&mut self, status: u8) {
        self.reset_failed(status);
        self.radio_stop_unconfirmed = true;
    }

    /// The RF owner has since confirmed the radio idle.
    pub fn radio_stop_confirmed(&mut self) {
        self.radio_stop_unconfirmed = false;
    }

    /// Count of HCI Resets that completed successfully since initialization.
    pub fn reset_generation(&self) -> u32 {
        self.reset_generation
    }

    /// Legacy/ext/periodic/sync/DTM roles that need an RF-owner Reset ack.
    fn radio_needs_reset_ack(&self) -> bool {
        self.roles_active()
            || self.test_mode.is_some()
            || self.ll.periodic.enabled
            || self.create_sync.is_some()
            || self.sync.is_some()
    }

    /// RL edits are only blocked while resolution is enabled (HCI §7.8.38–40).
    fn resolving_edits_blocked(&self) -> bool {
        self.privacy.enabled() && self.roles_active()
    }

    fn add_resolving_entry(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.resolving_edits_blocked() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let mut address = [0u8; 6];
        address.copy_from_slice(&params[1..7]);
        let mut peer_irk = [0u8; 16];
        peer_irk.copy_from_slice(&params[7..23]);
        let mut local_irk = [0u8; 16];
        local_irk.copy_from_slice(&params[23..39]);
        let privacy_mode = self
            .privacy
            .entry(params[0], address)
            .map_or(0, |entry| entry.privacy_mode);
        let entry = ResolvingEntry {
            peer_kind: params[0],
            peer_address: address,
            peer_irk,
            local_irk,
            privacy_mode,
        };
        match self.privacy.add(entry) {
            Ok(()) => {
                self.sync_adv_addr(false);
                Ok(&[][..])
            }
            Err(crate::ll::privacy::PrivacyError::NoSpace) => Err(HCI_MEMORY_CAPACITY_EXCEEDED),
            Err(_) => Err(HCI_INVALID_PARAMETERS),
        }
    }

    fn remove_resolving_entry(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.resolving_edits_blocked() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let mut address = [0u8; 6];
        address.copy_from_slice(&params[1..7]);
        match self.privacy.remove(params[0], address) {
            Ok(()) => {
                self.sync_adv_addr(false);
                Ok(&[][..])
            }
            Err(crate::ll::privacy::PrivacyError::NotFound) => Err(HCI_UNKNOWN_CONNECTION),
            Err(_) => Err(HCI_INVALID_PARAMETERS),
        }
    }

    fn clear_resolving_list(&mut self) -> Result<&'static [u8], u8> {
        if self.resolving_edits_blocked() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.privacy.clear();
        self.sync_adv_addr(false);
        Ok(&[][..])
    }

    fn set_resolution_enable(&mut self, enable: bool) -> Result<&'static [u8], u8> {
        if self.roles_active() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.privacy.set_enabled(enable);
        Ok(&[][..])
    }

    fn set_rpa_timeout(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        // Units are seconds, 1..=0x0E10 (Core 5.4 Vol 4 Part E §7.8.45).
        let seconds = u16::from_le_bytes([params[0], params[1]]);
        if !(1..=0x0e10).contains(&seconds) {
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.privacy.set_timeout_us(u32::from(seconds) * 1_000_000);
        Ok(&[][..])
    }

    fn set_privacy_mode(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        let mut address = [0u8; 6];
        address.copy_from_slice(&params[1..7]);
        match self.privacy.set_mode(params[0], address, params[7]) {
            Ok(()) => Ok(&[][..]),
            Err(crate::ll::privacy::PrivacyError::NotFound) => Err(HCI_UNKNOWN_CONNECTION),
            Err(_) => Err(HCI_INVALID_PARAMETERS),
        }
    }

    /// Filter Accept List commands are disallowed while a filtered role is
    /// active (Core 5.4 Vol 4 Part E §7.8.15–7.8.17).
    fn fal_busy(&self) -> bool {
        (self.ll.adv.enabled && self.privacy.filter_policy() != 0)
            || (self.scan.enabled && self.scan.filter_policy == 1)
            || (self.ext_scan.enabled && self.ext_scan.filter_policy == 1)
            || self
                .pending_connect
                .as_ref()
                .is_some_and(|request| request.use_accept_list)
    }

    fn clear_filter_accept_list(&mut self) -> Result<&'static [u8], u8> {
        if self.fal_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.privacy.fal_clear();
        Ok(&[][..])
    }

    fn add_filter_accept(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.fal_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let mut address = [0u8; 6];
        address.copy_from_slice(&params[1..7]);
        match self.privacy.fal_add(params[0], address) {
            Ok(_) => Ok(&[][..]),
            Err(crate::ll::privacy::PrivacyError::NoSpace) => Err(HCI_MEMORY_CAPACITY_EXCEEDED),
            Err(_) => Err(HCI_INVALID_PARAMETERS),
        }
    }

    fn remove_filter_accept(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.fal_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let mut address = [0u8; 6];
        address.copy_from_slice(&params[1..7]);
        match self.privacy.fal_remove(params[0], address) {
            Ok(_) => Ok(&[][..]),
            Err(crate::ll::privacy::PrivacyError::NotFound) => Err(HCI_UNKNOWN_CONNECTION),
            Err(_) => Err(HCI_INVALID_PARAMETERS),
        }
    }

    /// RF event boundary: stamp the first RPA and rotate when due.
    pub fn poll_privacy(&mut self, now_us: u32) -> bool {
        let mut generated = false;
        for _ in 0..4 {
            let mut random = [0u8; 3];
            self.drbg.fill(&mut random);
            match self.privacy.poll(now_us, random) {
                Poll::Generated => {
                    generated = true;
                    break;
                }
                Poll::Idle => break,
                Poll::InvalidRandom => {}
            }
        }
        if generated {
            self.sync_adv_addr(self.ll.adv.enabled);
        }
        generated
    }

    pub fn local_rpa(&self) -> Option<[u8; 6]> {
        self.privacy.local_rpa()
    }

    /// One CONNECT_IND: policies 0 and 1 accept and defer, policy 2 decides here.
    pub fn admit_connection(&mut self, address: [u8; 6], random: bool) -> bool {
        self.privacy.admit(address, random)
    }

    /// SCAN_REQ gate for legacy advertising, including Network Privacy Mode
    /// and scan-only filtering. Policy 1 is supported on air only with an
    /// empty Filter Accept List, enforced by LE Set Advertising Enable.
    pub fn scan_request_allowed(&self, address: [u8; 6], random: bool) -> bool {
        if self.privacy.filter_policy() == 1 {
            return false;
        }
        if random && is_resolvable(address) {
            return true;
        }
        !self.privacy.blocks_identity(u8::from(random), address)
    }

    /// Idle path: resolve the address recorded by `admit_connection`.
    pub fn resolve_pending_peer(&mut self) -> Option<(u8, [u8; 6])> {
        self.privacy.resolve_pending()
    }

    pub fn clear_pending_peer(&mut self) {
        self.privacy.clear_pending();
    }

    /// Diagnostic resolution that also counts against `PrivacyStats`.
    pub fn resolve_peer(&mut self, address: [u8; 6], random: bool) -> Option<(u8, [u8; 6])> {
        self.privacy.resolve_peer(address, random)
    }

    pub fn privacy_stats(&self) -> PrivacyStats {
        self.privacy.stats()
    }

    /// True when this identity and peer IRK are loaded in the controller.
    pub fn privacy_has_peer(&self, kind: u8, address: [u8; 6], peer_irk: &[u8; 16]) -> bool {
        self.privacy.has_peer(kind, address, peer_irk)
    }

    pub fn privacy_list_generation(&self) -> u32 {
        self.privacy.list_generation()
    }

    /// Bounded, non-blocking idle-time pump. It never borrows the RF owner
    /// across an await, and retains owned input/output packets under backpressure.
    ///
    /// Each call moves at most one output and one input, so an always-busy
    /// link cannot starve the other one's input or output.
    pub fn pump_once(&mut self) -> bool {
        let mut progressed = false;
        if self.reset_pending && self.take_reset_done() {
            self.finish_reset();
            progressed = true;
        }
        if let Some(reply) = self.pending_reply {
            if transport::try_send_controller_packet(reply).is_err() {
                return progressed;
            }
            self.log_sent(&reply);
            self.pending_reply = None;
            progressed = true;
        }
        if self.reset_pending {
            return progressed;
        }
        // One output at most, alternating slots so neither link starves.
        for offset in 0..MAX_LINKS {
            let slot = (self.flush_slot as usize + offset) % MAX_LINKS;
            if self.bridge_slot_mut(slot as u8).flush_one() {
                self.flush_slot = ((slot + 1) % MAX_LINKS) as u8;
                progressed = true;
                break;
            }
        }
        if self.flush_pending_scan_timeout() {
            progressed = true;
        }
        if self.flush_pending_sync_meta() {
            progressed = true;
        }
        if self.dispatch_input() {
            progressed = true;
        }
        if let Some(reply) = self.pending_reply {
            if transport::try_send_controller_packet(reply).is_ok() {
                self.log_sent(&reply);
                self.pending_reply = None;
                progressed = true;
            }
        }
        progressed
    }

    /// Move one Host packet in, retrying held packets before taking new ones.
    /// A full link keeps its packet in `pending_input` without blocking the
    /// other slot.
    fn dispatch_input(&mut self) -> bool {
        for slot in 0..MAX_LINKS {
            let Some(host) = self.pending_input[slot].take() else {
                continue;
            };
            if !self.scope_current(host.scope) {
                if host.packet.kind == PacketKind::Cmd {
                    self.reject_stale_command(&host.packet);
                }
                return true;
            }
            match self.try_dispatch(host) {
                Ok(()) => return true,
                Err(host) => {
                    self.pending_input[slot] = Some(host);
                }
            }
        }
        let Some(host) = transport::try_receive_host_packet() else {
            return false;
        };
        // Keep producer order: with one channel slot, pushing the packet back
        // is lossless and the held ACL is retried on the next pump.
        if let PacketScope::Connection { key, .. } = host.scope {
            if self
                .pending_input
                .get(usize::from(key.slot))
                .is_some_and(Option::is_some)
            {
                let _ = transport::try_send_host_packet_scoped(host.packet, host.scope);
                return false;
            }
        }
        if !self.scope_current(host.scope) {
            // The producer-time link no longer exists. ACL is dropped; a
            // command the Host is awaiting still gets its unknown-connection
            // response so its command credit is not lost.
            if host.packet.kind == PacketKind::Cmd {
                self.reject_stale_command(&host.packet);
            }
            return true;
        }
        match self.try_dispatch(host) {
            Ok(()) => true,
            Err(host) => {
                let slot = match host.scope {
                    PacketScope::Connection { key, .. } => usize::from(key.slot),
                    PacketScope::Global => 0,
                };
                self.pending_input[slot] = Some(host);
                false
            }
        }
    }

    /// Apply one Host packet. `Err` means the link's TX queue is full and the
    /// caller must hold the packet.
    fn try_dispatch(&mut self, host: HostPacket) -> Result<(), HostPacket> {
        match host.packet.kind {
            PacketKind::Cmd => {
                self.handle_command(host.packet.payload());
                Ok(())
            }
            PacketKind::AclData => {
                let slot = match host.scope {
                    PacketScope::Connection { key, .. } => key.slot,
                    PacketScope::Global => 0,
                };
                // The Host owns one buffer pool; per-bridge pools of five
                // would let two links overcommit the advertised count.
                if self.acl_outstanding() >= usize::from(self.acl_credits_report) {
                    return Err(host);
                }
                match self.bridge_slot_mut(slot).enqueue_tx(&host.packet) {
                    Ok(()) => Ok(()),
                    // The Host spent a buffer on a packet we will not send;
                    // count it and hand the credit back or Host TX stalls.
                    Err(BridgeError::InvalidPacket) => {
                        self.bridge_slot_mut(slot).reject_tx();
                        Ok(())
                    }
                    // A disconnecting link: Disconnection Complete ends it.
                    Err(BridgeError::NotConnected) => Ok(()),
                    Err(BridgeError::Full) => Err(host),
                    Err(_) => Ok(()),
                }
            }
            _ => Ok(()),
        }
    }

    /// Host ACL packets accepted across all links and not yet completed.
    fn acl_outstanding(&self) -> usize {
        self.links()
            .into_iter()
            .map(ConnectionBridge::tx_outstanding)
            .sum()
    }

    /// True while `scope` still names the live connection. A global command
    /// is never invalidated by a link change.
    fn scope_current(&self, scope: PacketScope) -> bool {
        match scope {
            PacketScope::Global => true,
            PacketScope::Connection { handle, key } => {
                key.generation != 0 && self.live_key(handle) == Some(key)
            }
        }
    }

    /// Answer a command whose producer-time link is gone. The response class
    /// follows the command: status events for asynchronous commands.
    fn reject_stale_command(&mut self, packet: &Packet) {
        let payload = packet.payload();
        if payload.len() < 2 {
            return;
        }
        let opcode = u16::from_le_bytes([payload[0], payload[1]]);
        let reply = match opcode {
            0x0406 | 0x2019 | 0x2032 => {
                transport::command_status_packet(opcode, HCI_UNKNOWN_CONNECTION)
            }
            0x201a | 0x201b | 0x2022 | 0x2030 => error_command_complete(
                opcode,
                HCI_UNKNOWN_CONNECTION,
                payload.get(3..).unwrap_or(&[]),
            ),
            _ => return,
        };
        self.log_command(opcode, HCI_UNKNOWN_CONNECTION);
        self.pending_reply = Some(reply);
    }

    /// Compatibility entry point for existing cooperative async callers.
    pub async fn poll_once(&mut self) -> bool {
        self.pump_once()
    }

    /// Legacy advertising-only async service. Connected RF applications use
    /// pump_once at idle boundaries instead of holding this future across RF.
    pub async fn serve_one(&mut self) {
        loop {
            let progressed = self.pump_once();
            let has_output = self.links().into_iter().any(ConnectionBridge::has_output);
            if self.pending_reply.is_some() || has_output {
                transport::wait_for_output_space().await;
            } else if progressed {
                return;
            } else {
                transport::wait_for_host_packet().await;
            }
        }
    }

    pub async fn run(&mut self) -> ! {
        loop {
            self.serve_one().await;
        }
    }

    fn finish_reset(&mut self) {
        self.reset_pending = false;
        self.reset_radio_ack = true;
        self.reset_generation = self.reset_generation.wrapping_add(1);
        self.pending_input = [None; MAX_LINKS];
        self.flush_slot = 0;
        self.event_mask = u64::MAX;
        self.le_event_mask = 0x1f;
        let (event_mask, le_event_mask) = (self.event_mask, self.le_event_mask);
        self.for_each_link_mut(|bridge| bridge.set_masks(event_mask, le_event_mask));
        // ChSel is a controller capability configured by the RF owner, not
        // HCI state. The Host sends Reset before advertising; losing it here
        // silently downgrades every link to CSA #1.
        let adv_chsel = self.ll.adv.chsel;
        self.ll = LinkLayer::new();
        self.ll.adv.chsel = adv_chsel;
        self.scan = ScanState::default();
        self.ext_scan = ExtScanState::default();
        self.ext_scan_last_us = None;
        self.dedup.clear();
        self.pending_connect = None;
        self.establishing_mask = 0;
        self.clear_encryption();
        self.suggested_tx_octets = LL_LEGACY_PAYLOAD;
        self.suggested_tx_time = LL_LEGACY_TIME_US;
        self.suggested_tx_explicit = false;
        self.default_phy = (0x03, 0x03);
        // Revert to the documented defaults: empty resolving and filter accept
        // lists, resolution disabled, 900 s timeout.
        self.adv_own_addr_type = OWN_ADDR_UNSET;
        // All advertising sets are cleared on HCI reset (Core 7.8.60 note).
        self.ext_own_addr_type = OWN_ADDR_UNSET;
        self.ll.ext_adv = crate::ll::adv::ExtAdvState::default();
        self.ll.periodic = crate::ll::adv::PeriodicAdvState::default();
        self.periodic_list = [PeriodicListEntry::default(); PERIODIC_LIST_MAX];
        self.create_sync = None;
        self.sync = None;
        self.test_mode = None;
        self.sync_receive_enabled = true;
        self.pending_sync_meta = [None; 2];
        self.privacy = Privacy::new();
        // `LinkLayer::new` resets AdvA to a zero random address; restore the
        // selected own address even when only a public BD_ADDR is known.
        self.sync_adv_addr(false);
        self.pending_reply = Some(transport::command_complete_packet(0x0c03, HCI_SUCCESS, &[]));
    }

    fn handle_command(&mut self, bytes: &[u8]) {
        if bytes.len() < 3 || bytes.len() != 3 + usize::from(bytes[2]) {
            return;
        }
        let opcode = u16::from_le_bytes([bytes[0], bytes[1]]);
        let params = &bytes[3..];

        // Async commands answer with Command Status, not Complete.
        match opcode {
            0x0406 => {
                let status = if params.len() != 3
                    || !matches!(params[2], 0x05 | 0x13 | 0x14 | 0x15 | 0x1a | 0x29 | 0x3b)
                {
                    HCI_INVALID_PARAMETERS
                } else {
                    let handle = u16::from_le_bytes([params[0], params[1]]);
                    self.live_key(handle)
                        .map(|key| {
                            self.bridge_slot_mut(key.slot)
                                .request_disconnect(handle, params[2])
                        })
                        .unwrap_or(HCI_UNKNOWN_CONNECTION)
                };
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            0x200d => {
                let status = self.create_connection(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            0x2013 => {
                let status = self.connection_update_command(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            0x2019 => {
                let status = self.enable_encryption(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            // LE Set PHY: async; the LL procedure answers with
            // LE PHY Update Complete.
            0x2032 => {
                let status = if params.len() == 7 {
                    self.set_phy_command(params)
                } else {
                    HCI_INVALID_PARAMETERS
                };
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            // LE Set Extended Advertising Parameters (X2a: set 0 only).
            0x2036 => {
                let (status, selected) = self.set_ext_adv_params(params);
                self.log_command(opcode, status);
                let data: &[u8] = if status == HCI_SUCCESS {
                    &[selected]
                } else {
                    &[]
                };
                self.pending_reply =
                    Some(transport::command_complete_packet(opcode, status, &data));
                return;
            }
            // LE Set Extended Advertising Data.
            0x2037 => {
                let status = self.set_ext_adv_data(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Set Extended Scan Response Data.
            0x2038 => {
                let status = self.set_ext_scan_rsp_data(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Set Extended Advertising Enable.
            0x2039 => {
                let status = self.set_ext_adv_enable(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Read Maximum Advertising Data Length: one AUX_ADV_IND.
            0x203a => {
                self.log_command(opcode, HCI_SUCCESS);
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &(crate::ll::adv::EXT_ADV_DATA_MAX as u16).to_le_bytes(),
                ));
                return;
            }
            // LE Read Number of Supported Advertising Sets.
            0x203b => {
                self.log_command(opcode, HCI_SUCCESS);
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[1],
                ));
                return;
            }
            // LE Remove Advertising Set.
            0x203c => {
                let status = self.remove_adv_set(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Clear Advertising Sets.
            0x203d => {
                let status = self.clear_adv_sets(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Set Advertising Set Random Address.
            0x2035 => {
                let status = self.set_adv_set_random_addr(params);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // Reset cannot succeed while the radio may still be running.
            0x0c03 if params.is_empty() && self.radio_stop_unconfirmed => {
                self.log_command(opcode, HCI_HARDWARE_FAILURE);
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_HARDWARE_FAILURE,
                    &[],
                ));
                return;
            }
            0x0c03 if params.is_empty() => {
                if self.any_connected() || self.any_establishing() {
                    self.reset_pending = true;
                    // Idle slots retire now; connected and establishing links
                    // wait for the RF owner to stop using their buffers.
                    for slot in 0..MAX_LINKS as u8 {
                        let active = self.bridge_slot(slot).is_connected()
                            || self.is_slot_establishing(slot);
                        let bridge = self.bridge_slot_mut(slot);
                        bridge.request_reset();
                        if !active {
                            bridge.reset_finished();
                        }
                    }
                } else if self.radio_needs_reset_ack() {
                    // Adv/scan/ext/periodic/sync/DTM have no link to ack the stop,
                    // so the RF owner must confirm it before Reset completes.
                    // Slot 0 keeps the request visible; other slots retire now.
                    if let Some(dtm) = self.test_mode.as_mut() {
                        dtm.stop_requested = true;
                    }
                    self.reset_pending = true;
                    self.reset_radio_ack = false;
                    self.bridge.request_reset();
                    for slot in 1..MAX_LINKS {
                        let bridge = self.bridge_slot_mut(slot as u8);
                        bridge.request_reset();
                        bridge.reset_finished();
                    }
                } else {
                    self.for_each_link_mut(|bridge| {
                        bridge.request_reset();
                        bridge.reset_finished();
                        bridge.take_reset_done();
                    });
                    self.finish_reset();
                }
                return;
            }
            _ => {}
        }

        // Own the address while the command handler mutates advertising state.
        let bd_addr = self.bd_addr;

        let result: Result<&[u8], u8> = match opcode {
            // Set Event Mask / LE Set Event Mask
            0x0c01 | 0x2001 if params.len() == 8 => {
                let mask = u64::from_le_bytes(params.try_into().unwrap());
                if opcode == 0x0c01 {
                    self.event_mask = mask;
                } else {
                    self.le_event_mask = mask;
                }
                let (event_mask, le_event_mask) = (self.event_mask, self.le_event_mask);
                self.for_each_link_mut(|bridge| bridge.set_masks(event_mask, le_event_mask));
                Ok(&[][..])
            }
            // Set Event Mask Page 2
            0x0c63 if params.len() == 8 => Ok(&[][..]),
            // Set Controller To Host Flow Control — only "off" accepted.
            0x0c31 if params == [0] => Ok(&[][..]),
            0x0c31 => Err(HCI_INVALID_PARAMETERS),
            // Host Buffer Size — accept and ignore (no C→H flow control).
            0x0c33 if params.len() == 7 => Ok(&[][..]),
            // Host Number Of Completed Packets — no C→H flow control, so a
            // well-formed list never gets an event, whatever handles it names
            // (Core 5.4 Vol 4 Part E §7.3.40). Only an invalid parameter list
            // returns Command Complete; Number_Of_Handles is 0…255, so an
            // empty list is well-formed too.
            0x0c35 => {
                let handles = usize::from(params.first().copied().unwrap_or(0));
                let malformed = params.is_empty() || params.len() != 1 + 4 * handles;
                self.log_command(
                    opcode,
                    if malformed {
                        HCI_INVALID_PARAMETERS
                    } else {
                        HCI_SUCCESS
                    },
                );
                if malformed {
                    self.pending_reply = Some(transport::command_complete_packet(
                        opcode,
                        HCI_INVALID_PARAMETERS,
                        &[],
                    ));
                }
                return;
            }
            // Read BD_ADDR
            0x1009 if params.is_empty() => Ok(&bd_addr[..]),
            // Read RSSI — no connection; disallowed until Phase C.
            0x1405 => Err(HCI_COMMAND_DISALLOWED),
            // LE Read Buffer Size (v1)
            0x2002 if params.is_empty() => {
                let [lo, hi] = ACL_DATA_PACKET_LENGTH.to_le_bytes();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[lo, hi, self.acl_credits_report],
                ));
                return;
            }
            // Features implemented by this controller build (bit 0 = LE
            // Encryption when the RF owner drives the start procedure).
            0x2003 if params.is_empty() => {
                let features = self.le_features;
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &features,
                ));
                return;
            }
            // LE Read PHY
            0x2030 if params.len() == 2 => {
                let handle = le16_from(params);
                let codes = self.live_key(handle).map(|key| {
                    let (tx, rx) = self.bridge_slot(key.slot).phy_codes();
                    (tx, rx)
                });
                let reply = match codes {
                    Some((tx, rx)) => transport::command_complete_packet(
                        opcode,
                        HCI_SUCCESS,
                        &[params[0], params[1], tx, rx],
                    ),
                    None => error_command_complete(opcode, HCI_UNKNOWN_CONNECTION, params),
                };
                let status = if codes.is_some() {
                    HCI_SUCCESS
                } else {
                    HCI_UNKNOWN_CONNECTION
                };
                self.log_command(opcode, status);
                self.pending_reply = Some(reply);
                return;
            }
            // LE Set Default PHY
            0x2031 if params.len() == 3 => {
                let status = self.set_default_phy_command(params[0], params[1], params[2]);
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Set Data Length: the RF owner performs LL_LENGTH_REQ.
            0x2022 if params.len() == 6 => {
                let handle = u16::from_le_bytes([params[0], params[1]]);
                let octets = u16::from_le_bytes([params[2], params[3]]);
                let time = u16::from_le_bytes([params[4], params[5]]);
                let status = if !(HCI_MIN_TX_OCTETS..=HCI_MAX_TX_OCTETS).contains(&octets)
                    || !(HCI_MIN_TX_TIME..=HCI_MAX_TX_TIME).contains(&time)
                {
                    HCI_INVALID_PARAMETERS
                } else {
                    self.live_key(handle)
                        .map(|key| {
                            self.bridge_slot_mut(key.slot)
                                .request_data_length(handle, octets, time)
                        })
                        .unwrap_or(HCI_UNKNOWN_CONNECTION)
                };
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    status,
                    &[params[0], params[1]],
                ));
                return;
            }
            // LE Read Suggested Default Data Length.
            0x2023 if params.is_empty() => {
                let octets = self.suggested_tx_octets.to_le_bytes();
                let time = self.suggested_tx_time.to_le_bytes();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[octets[0], octets[1], time[0], time[1]],
                ));
                return;
            }
            // LE Write Suggested Default Data Length.
            0x2024 if params.len() == 4 => {
                let octets = u16::from_le_bytes([params[0], params[1]]);
                let time = u16::from_le_bytes([params[2], params[3]]);
                let status = if (HCI_MIN_TX_OCTETS..=HCI_MAX_TX_OCTETS).contains(&octets)
                    && (HCI_MIN_TX_TIME..=HCI_MAX_TX_TIME).contains(&time)
                {
                    self.suggested_tx_octets = octets;
                    self.suggested_tx_time = time;
                    self.suggested_tx_explicit = true;
                    HCI_SUCCESS
                } else {
                    HCI_INVALID_PARAMETERS
                };
                self.pending_reply = Some(transport::command_complete_packet(opcode, status, &[]));
                return;
            }
            // LE Read Maximum Data Length uses TX first. RX must also fit
            // the Host transport, just as in our LL_LENGTH_REQ/RSP.
            0x202f if params.is_empty() => {
                let limits = DataLength::new().local_params();
                let [tx_lo, tx_hi] = limits.max_tx_octets.to_le_bytes();
                let [tx_t_lo, tx_t_hi] = limits.max_tx_time.to_le_bytes();
                let [rx_lo, rx_hi] = limits.max_rx_octets.to_le_bytes();
                let [rx_t_lo, rx_t_hi] = limits.max_rx_time.to_le_bytes();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[
                        tx_lo, tx_hi, tx_t_lo, tx_t_hi, rx_lo, rx_hi, rx_t_lo, rx_t_hi,
                    ],
                ));
                return;
            }
            // LE Read Buffer Size v2: no ISO buffers.
            0x2060 if params.is_empty() => {
                let [lo, hi] = ACL_DATA_PACKET_LENGTH.to_le_bytes();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[lo, hi, self.acl_credits_report, 0, 0, 0],
                ));
                return;
            }
            // LE Set Random Address — disallowed while advertising, scanning
            // or initiating, including extended roles (Core §7.8.4).
            0x2005 if params.len() == 6 => {
                if self.roles_active() {
                    Err(HCI_COMMAND_DISALLOWED)
                } else {
                    self.set_random_addr(params.try_into().unwrap());
                    Ok(&[][..])
                }
            }
            // LE Set Advertising Parameters (store interval / channel map only).
            0x2006 if params.len() == 15 => self.set_adv_params(params),
            // LE Set Advertising Data
            0x2008 if params.len() == 32 => {
                if self.ll.adv.enabled {
                    Err(HCI_COMMAND_DISALLOWED)
                } else if self.ll.adv.set_adv_data(params[0], &params[1..]) {
                    Ok(&[][..])
                } else {
                    Err(HCI_INVALID_PARAMETERS)
                }
            }
            // LE Set Scan Response Data
            0x2009 if params.len() == 32 => {
                if self.ll.adv.enabled {
                    Err(HCI_COMMAND_DISALLOWED)
                } else if self.ll.adv.set_scan_rsp(params[0], &params[1..]) {
                    Ok(&[][..])
                } else {
                    Err(HCI_INVALID_PARAMETERS)
                }
            }
            // LE Set Advertise Enable
            0x200a if params.len() == 1 && params[0] <= 1 => {
                let enable = params[0] != 0;
                // Legacy and extended advertising are mutually exclusive.
                if enable && (self.ll.ext_adv.enabled || self.dtm_active()) {
                    Err(HCI_COMMAND_DISALLOWED)
                } else if enable
                    && self.empty_scan_filter_required
                    && (self.privacy.filter_policy() != 1 || self.privacy.fal_len() != 0)
                {
                    Err(HCI_COMMAND_DISALLOWED)
                } else if enable && !self.adv_address_available() {
                    Err(HCI_INVALID_PARAMETERS)
                } else {
                    if enable {
                        // Resolve AdvA right before use; 0x2005 normally did
                        // this already, but Hosts may skip it.
                        self.sync_adv_addr(true);
                    }
                    self.ll.adv.enabled = enable;
                    Ok(&[][..])
                }
            }
            // LE Set Scan Parameters — passive only; disallowed while either
            // legacy or extended scanning is enabled (Core 7.8.10).
            0x200b if params.len() == 7 => {
                if self.scan.enabled || self.ext_scan.enabled {
                    Err(HCI_COMMAND_DISALLOWED)
                } else {
                    self.set_scan_params(params)
                }
            }
            // LE Set Scan Enable. Enabled scanning is refused only when no
            // free slot or initiator is left; the RF owner schedules the
            // window in its gaps.
            0x200c if params.len() == 2 && params[0] <= 1 && (params[0] == 0 || params[1] <= 1) => {
                let enable = params[0] != 0;
                let was_enabled = self.scan.enabled;
                if enable
                    && (self.all_links_connected()
                        || self.pending_connect.is_some()
                        || self.ext_scan.enabled
                        || self.dtm_active())
                {
                    Err(HCI_COMMAND_DISALLOWED)
                } else if enable && self.scan.own_addr_type == 1 && self.random_addr.is_none() {
                    // §7.8.11: a random scan address must be initialized first.
                    Err(HCI_INVALID_PARAMETERS)
                } else {
                    if enable {
                        self.sync_adv_addr(false);
                    }
                    self.scan.enabled = enable;
                    if enable {
                        // §7.8.11: Filter_Duplicates is ignored on disable.
                        self.scan.filter_duplicates = params[1] != 0;
                        if !was_enabled {
                            self.scan_enable_gen = self.scan_enable_gen.wrapping_add(1);
                        }
                    }
                    // The window spans one Scanning state (§4.4.3.5); only
                    // entering or leaving it resets.
                    if !enable || !was_enabled {
                        self.dedup.clear();
                    }
                    Ok(&[][..])
                }
            }
            // A known opcode with a reserved value or bad length is an
            // invalid parameter, not an unknown command.
            0x200c => Err(HCI_INVALID_PARAMETERS),
            // LE Create Connection Cancel — no pending initiation is a
            // synchronous Command Complete with Command Disallowed
            // (Core 5.4 Vol 4 Part E §7.8.13), not Command Status.
            0x200e if params.is_empty() => {
                if self.pending_connect.take().is_none() {
                    self.log_command(opcode, HCI_COMMAND_DISALLOWED);
                    self.pending_reply = Some(transport::command_complete_packet(
                        opcode,
                        HCI_COMMAND_DISALLOWED,
                        &[],
                    ));
                    return;
                }
                let _ = self.connection_failed(0x02);
                Ok(&[][..])
            }
            // Filter Accept List: size / clear / add / remove. Only the
            // connect filter (policy 2) uses it (S4b).
            0x200f if params.is_empty() => Ok(&[MAX_FILTER_ACCEPT_LIST as u8][..]),
            0x2010 if params.is_empty() => self.clear_filter_accept_list(),
            0x2011 if params.len() == 7 => self.add_filter_accept(params),
            0x2012 if params.len() == 7 => self.remove_filter_accept(params),
            0x200f | 0x2010 | 0x2011 | 0x2012 => Err(HCI_INVALID_PARAMETERS),
            // Resolving list (Core 5.4 Vol 4 Part E §7.8.38-40): add, remove,
            // clear, read size. Changes are disallowed while a role is active.
            0x2027 if params.len() == 39 => self.add_resolving_entry(params),
            0x2028 if params.len() == 7 => self.remove_resolving_entry(params),
            0x2029 if params.is_empty() => self.clear_resolving_list(),
            0x202a if params.is_empty() => Ok(&[MAX_RESOLVING_LIST as u8][..]),
            // Address resolution enable / RPA timeout / privacy mode.
            0x202d if params.len() == 1 && params[0] <= 1 => {
                self.set_resolution_enable(params[0] != 0)
            }
            0x202e if params.len() == 2 => self.set_rpa_timeout(params),
            0x204e if params.len() == 8 => self.set_privacy_mode(params),
            0x2027 | 0x2028 | 0x202d | 0x202e | 0x204e => Err(HCI_INVALID_PARAMETERS),
            // LE Encrypt — one AES-128 block, software engine (Host utility;
            // not on the connection timing path).
            0x2017 if params.len() == 32 => {
                // HCI carries 128-bit values least-significant-octet first,
                // while the AES block is big-endian: reverse in, reverse out.
                let mut key = [0u8; 16];
                key.copy_from_slice(&params[..16]);
                key.reverse();
                let mut block = [0u8; 16];
                block.copy_from_slice(&params[16..32]);
                block.reverse();
                Aes128::new(&key).encrypt_block(&mut block);
                block.reverse();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &block,
                ));
                return;
            }
            0x2017 => Err(HCI_INVALID_PARAMETERS),
            // LE LTK Request Reply / Negative Reply (Peripheral role). Both
            // return the connection handle in the Command Complete parameters
            // (Core 5.4 Vol 4 Part E §7.8.25/26); a Host that cannot decode it
            // reports `Invalid HCI Command Parameters` even on success.
            0x201a if params.len() == 18 => match self.live_key(le16_from(params)) {
                Some(key) => {
                    let mut ltk = [0u8; 16];
                    ltk.copy_from_slice(&params[2..18]);
                    self.ltk_reply[usize::from(key.slot)] = Some((key, LtkReply::Key(ltk)));
                    Ok(&params[..2])
                }
                None => Err(HCI_UNKNOWN_CONNECTION),
            },
            0x201a => Err(HCI_INVALID_PARAMETERS),
            0x201b if params.len() == 2 => match self.live_key(le16_from(params)) {
                Some(key) => {
                    self.ltk_reply[usize::from(key.slot)] = Some((key, LtkReply::Rejected));
                    Ok(&params[..2])
                }
                None => Err(HCI_UNKNOWN_CONNECTION),
            },
            0x201b => Err(HCI_INVALID_PARAMETERS),
            // LE Rand — DRBG output; the HAL seeds it from measured entropy.
            0x2018 if params.is_empty() => {
                let mut rand = [0u8; 8];
                self.drbg.fill(&mut rand);
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &rand,
                ));
                return;
            }
            // LE Set Extended Scan Parameters (Core 7.8.10). Passive only, as
            // with legacy scanning; the Coded PHY is not supported.
            0x2041 if params.len() >= 3 => self.set_ext_scan_params(params),
            0x2041 => Err(HCI_INVALID_PARAMETERS),
            // LE Set Extended Scan Enable (Core 7.8.11).
            0x2042 if params.len() == 6 => self.set_ext_scan_enable(params),
            0x2042 => Err(HCI_INVALID_PARAMETERS),
            // LE Set Periodic Advertising Parameters / Data / Enable.
            0x203e if params.len() == 7 => self.set_periodic_adv_params(params),
            0x203e => Err(HCI_INVALID_PARAMETERS),
            0x203f if params.len() >= 3 => self.set_periodic_adv_data(params),
            0x203f => Err(HCI_INVALID_PARAMETERS),
            0x2040 if params.len() == 2 => self.set_periodic_adv_enable(params),
            0x2040 => Err(HCI_INVALID_PARAMETERS),
            // LE Periodic Advertising Create Sync is async (Command Status).
            0x2044 => {
                let status = if params.len() == 14 {
                    self.create_sync(params)
                } else {
                    HCI_INVALID_PARAMETERS
                };
                self.log_command(opcode, status);
                self.pending_reply = Some(transport::command_status_packet(opcode, status));
                return;
            }
            0x2045 if params.is_empty() => self.cancel_sync(),
            0x2045 => Err(HCI_INVALID_PARAMETERS),
            0x2046 if params.len() == 2 => self.terminate_sync(params),
            0x2046 => Err(HCI_INVALID_PARAMETERS),
            // Periodic advertiser list.
            0x2047 if params.len() == 8 => self.add_periodic_list(params),
            0x2047 => Err(HCI_INVALID_PARAMETERS),
            0x2048 if params.len() == 8 => self.remove_periodic_list(params),
            0x2048 => Err(HCI_INVALID_PARAMETERS),
            0x2049 if params.is_empty() => self.clear_periodic_list(),
            0x204a if params.is_empty() => Ok(&PERIODIC_LIST_SIZE),
            0x2049 | 0x204a => Err(HCI_INVALID_PARAMETERS),
            // LE Set Periodic Advertising Receive Enable.
            0x2059 if params.len() == 3 => self.set_sync_receive_enable(params),
            0x2059 => Err(HCI_INVALID_PARAMETERS),
            // LE Receiver Test / Transmitter Test / Test End (classic + V2).
            0x201d if params.len() == 1 => self.le_receiver_test(params[0], 1),
            0x201d => Err(HCI_INVALID_PARAMETERS),
            0x201e if params.len() == 3 => {
                // Classic Transmitter Test caps Length_Of_Test_Data at 0x25.
                if params[1] > 0x25 {
                    Err(HCI_INVALID_PARAMETERS)
                } else {
                    self.le_transmitter_test(params[0], params[1], params[2], 1)
                }
            }
            0x201e => Err(HCI_INVALID_PARAMETERS),
            0x201f if params.is_empty() => {
                match self.le_test_end() {
                    Ok(count) => {
                        self.log_command(opcode, HCI_SUCCESS);
                        self.pending_reply = Some(transport::command_complete_packet(
                            opcode,
                            HCI_SUCCESS,
                            &count,
                        ));
                    }
                    Err(status) => {
                        self.log_command(opcode, status);
                        self.pending_reply = Some(error_command_complete(opcode, status, params));
                    }
                }
                return;
            }
            0x201f => Err(HCI_INVALID_PARAMETERS),
            0x2033 if params.len() == 3 => {
                // Modulation_Index is accepted only as 0x00/0x01, then ignored.
                if params[2] > 1 {
                    Err(HCI_INVALID_PARAMETERS)
                } else {
                    self.le_receiver_test(params[0], params[1])
                }
            }
            0x2033 => Err(HCI_INVALID_PARAMETERS),
            0x2034 if params.len() == 4 => {
                self.le_transmitter_test(params[0], params[1], params[2], params[3])
            }
            0x2034 => Err(HCI_INVALID_PARAMETERS),
            _ => Err(HCI_UNKNOWN_COMMAND),
        };

        let status = match &result {
            Ok(_) => HCI_SUCCESS,
            Err(status) => *status,
        };
        self.log_command(opcode, status);
        self.pending_reply = Some(match result {
            Ok(return_data) => transport::command_complete_packet(opcode, HCI_SUCCESS, return_data),
            Err(status) => error_command_complete(opcode, status, params),
        });
    }

    fn reply_status(&mut self, opcode: u16, status: u8) {
        self.pending_reply = Some(transport::command_status_packet(opcode, status));
    }
}

fn le16_from(params: &[u8]) -> u16 {
    u16::from_le_bytes([params[0], params[1]])
}

/// Error Command Complete for a command whose return parameters start with a
/// connection handle. §4.5 requires that handle to be echoed on errors too.
fn error_command_complete(opcode: u16, status: u8, params: &[u8]) -> Packet {
    let echo: &[u8] = if matches!(opcode, 0x201a | 0x201b | 0x2022 | 0x2030) && params.len() >= 2 {
        &params[..2]
    } else {
        &[]
    };
    transport::command_complete_packet(opcode, status, echo)
}

mod adv;
mod conn;
mod dtm;
mod scan;
mod sync;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod size_probe {
    /// Four bridges dominate the runner; keep a ring growth from silently
    /// eating the CH585 SRAM budget.
    #[test]
    #[cfg(all(feature = "multi-link", not(feature = "small-ram")))]
    fn connection_bridge_stays_within_the_per_link_budget() {
        assert!(core::mem::size_of::<crate::hci::connection::ConnectionBridge>() <= 8 * 1024);
    }
}
