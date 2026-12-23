//! Soft HCI command/ACL pump and its fixed connection-bridge slots.
//!
//! A cooperative RF owner calls [`SoftRunner::pump_once`] only while idle and
//! synchronizes connection lifecycle through [`SoftRunner::bridge`] (slot 0)
//! and [`SoftRunner::link_bridge`]. LL radio timing, retransmission and
//! sequence numbers remain outside this module.

use bt_hci::transport::PacketKind;

use crate::crypto::Aes128;
use crate::ll::adv::DataOp;
use crate::ll::dle::{LL_LEGACY_PAYLOAD, LL_LEGACY_TIME_US, LL_MAX_PLAINTEXT, LL_MAX_TIME_US};
use crate::ll::dtm::{self, DtmConfig, DtmMode};
use crate::ll::privacy::{
    is_resolvable, Poll, Privacy, PrivacyStats, ResolvingEntry, MAX_FILTER_ACCEPT_LIST,
    MAX_RESOLVING_LIST,
};
use crate::ll::{scan, LinkLayer};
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EnableEncryption {
    pub handle: u16,
    /// Random number from the Host (zeros for LE Secure Connections).
    pub rand: [u8; 8],
    /// Encrypted diversifier (zero for LE Secure Connections).
    pub ediv: u16,
    pub ltk: [u8; 16],
}

/// Host answer to an `LE LTK Request` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LtkReply {
    Key([u8; 16]),
    Rejected,
}

/// Drains Host→Controller packets and emits Command Complete / Status.
#[derive(Debug)]
pub struct SoftRunner {
    pub ll: LinkLayer,
    /// Slot 0. Kept as a named field so existing N=1 callers keep their wiring.
    pub bridge: ConnectionBridge,
    /// Slots 1..MAX_LINKS. Empty on `small-ram`; two or four entries otherwise.
    bridges: [ConnectionBridge; MAX_LINKS - 1],
    /// Next slot to poll for output, so neither link starves the other.
    flush_slot: u8,
    scan: ScanState,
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
    event_mask: u64,
    le_event_mask: u64,
    bd_addr: [u8; 6],
    /// Address from `LE Set Random Address` / HAL seed; `None` = public BD_ADDR.
    random_addr: Option<[u8; 6]>,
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
            core::ptr::addr_of_mut!((*dst).adv_reports_dropped).write(0);
            core::ptr::addr_of_mut!((*dst).pending_reply).write(None);
            core::ptr::addr_of_mut!((*dst).pending_input).write([None; MAX_LINKS]);
            core::ptr::addr_of_mut!((*dst).reset_pending).write(false);
            core::ptr::addr_of_mut!((*dst).reset_radio_ack).write(true);
            core::ptr::addr_of_mut!((*dst).radio_stop_unconfirmed).write(false);
            core::ptr::addr_of_mut!((*dst).event_mask).write(u64::MAX);
            core::ptr::addr_of_mut!((*dst).le_event_mask).write(0x1f);
            core::ptr::addr_of_mut!((*dst).bd_addr).write(DEFAULT_BD_ADDR);
            core::ptr::addr_of_mut!((*dst).random_addr).write(None);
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

    /// Cap the ACL credits reported by `LE Read Buffer Size`. Values above
    /// the physical pool are refused; the pool itself is unchanged.
    pub fn set_acl_credits_report(&mut self, credits: u8) {
        if usize::from(credits) <= super::connection::ACL_CREDITS {
            self.acl_credits_report = credits;
        }
    }

    /// Bridge for `slot`, or `None` when the slot is out of range. Slots are
    /// fixed; only their links come and go.
    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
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

    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
    pub fn link_bridge_mut(&mut self, slot: u8) -> Option<&mut ConnectionBridge> {
        match slot {
            0 => Some(&mut self.bridge),
            slot => self.bridges.get_mut(usize::from(slot) - 1),
        }
    }

    /// Internal accessors: callers only pass slots from a `LinkKey`.
    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
    pub(crate) fn bridge_slot(&self, slot: u8) -> &ConnectionBridge {
        self.link_bridge(slot).unwrap_or(&self.bridge)
    }

    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
    pub(crate) fn bridge_slot_mut(&mut self, slot: u8) -> &mut ConnectionBridge {
        if slot == 0 {
            &mut self.bridge
        } else {
            &mut self.bridges[usize::from(slot) - 1]
        }
    }

    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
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
    #[cfg_attr(
        all(
            target_arch = "riscv32",
            any(not(feature = "small-ram"), feature = "ch32v208"),
            not(feature = "ch573")
        ),
        link_section = ".highcode"
    )]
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

    /// Every slot already holds a link. A single live link must not block the
    /// other role's scanning or initiating (X3.5 CP), so those commands ask
    /// this instead of [`any_connected`].
    fn all_links_connected(&self) -> bool {
        self.links().into_iter().all(ConnectionBridge::is_connected)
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

    /// Report a completed PHY procedure for `handle`, including peer-initiated
    /// ones. A stale handle is dropped with the link it belonged to.
    pub fn phy_update_complete_on(&mut self, handle: u16, status: u8, tx: u8, rx: u8) -> bool {
        match self.live_key(handle) {
            Some(key) => self
                .bridge_slot_mut(key.slot)
                .phy_update_complete(status, tx, rx)
                .is_ok(),
            None => false,
        }
    }

    /// Suggested default TX data length last written by the Host.
    pub fn suggested_data_length(&self) -> (u16, u16) {
        (self.suggested_tx_octets, self.suggested_tx_time)
    }

    /// The Host's suggestion, but only once it actually set one. New
    /// connections seed their TX preference from this; the controller's own
    /// default stays in force until then.
    pub fn suggested_data_length_explicit(&self) -> Option<(u16, u16)> {
        self.suggested_tx_explicit
            .then_some((self.suggested_tx_octets, self.suggested_tx_time))
    }

    /// Take slot 0's Host `LE Set Data Length` request (`TX_Octets`,
    /// `TX_Time`). The N=1 wiring; a dual-link owner uses
    /// [`Self::take_data_length_request_on`].
    pub fn take_data_length_request(&mut self) -> Option<(u16, u16)> {
        self.bridge.take_data_length_request()
    }

    /// Take `slot`'s DLE request, leaving any other link's untouched.
    pub fn take_data_length_request_on(&mut self, slot: u8) -> Option<(u16, u16)> {
        if usize::from(slot) >= MAX_LINKS {
            return None;
        }
        self.bridge_slot_mut(slot).take_data_length_request()
    }

    /// A 32-bit random value for LL use (access address / CRCInit).
    pub fn rand_u32(&mut self) -> u32 {
        self.drbg.next_u32()
    }

    /// Fill `out` from the DRBG for LL_ENC_REQ SKDm/IVm and similar values.
    pub fn fill_random(&mut self, out: &mut [u8]) {
        self.drbg.fill(out);
    }

    /// Take the pending `LE Enable Encryption` request (Central role).
    ///
    /// Tied to slot 0, the N=1 wiring; a multi-link owner uses
    /// [`Self::take_encryption_request_on`]. A request queued on an earlier
    /// connection is discarded: handles are reused, so without the full
    /// link-key check the RF owner could start encryption on the new link with
    /// the old key material.
    pub fn take_encryption_request(&mut self) -> Option<EnableEncryption> {
        self.take_encryption_request_on(0)
    }

    /// Take the request queued by `slot`, leaving the other link's untouched.
    pub fn take_encryption_request_on(&mut self, slot: u8) -> Option<EnableEncryption> {
        let (key, request) = self.pending_encryption.get_mut(usize::from(slot))?.take()?;
        self.link_live(key).then_some(request)
    }

    /// Take the Host's answer to an `LE LTK Request` (Peripheral role), slot 0
    /// only so a dual-link owner cannot consume the other link's answer.
    pub fn take_ltk_reply(&mut self) -> Option<LtkReply> {
        self.take_ltk_reply_on(0)
    }

    /// Take slot `slot`'s pending LTK answer.
    pub fn take_ltk_reply_on(&mut self, slot: u8) -> Option<LtkReply> {
        let (key, reply) = self.ltk_reply.get_mut(usize::from(slot))?.take()?;
        self.link_live(key).then_some(reply)
    }

    /// Take the answer for one specific link, leaving any other link's reply
    /// untouched.
    pub(crate) fn take_ltk_reply_for(&mut self, key: LinkKey) -> Option<LtkReply> {
        if !self.link_live(key) {
            return None;
        }
        let entry = self.ltk_reply.get_mut(usize::from(key.slot))?;
        let (tagged, reply) = entry.take()?;
        if tagged == key {
            return Some(reply);
        }
        *entry = Some((tagged, reply));
        None
    }

    /// Drop encryption state when the link is gone or Reset is processed.
    pub fn clear_encryption(&mut self) {
        self.pending_encryption = [None; MAX_LINKS];
        self.ltk_reply = [None; MAX_LINKS];
    }

    /// Drop only `key`'s security state; another link's pending reply survives.
    pub(crate) fn clear_encryption_for(&mut self, key: LinkKey) {
        let slot = usize::from(key.slot);
        if self
            .pending_encryption
            .get(slot)
            .is_some_and(|entry| entry.is_some_and(|(tagged, _)| tagged == key))
        {
            self.pending_encryption[slot] = None;
        }
        if self
            .ltk_reply
            .get(slot)
            .is_some_and(|entry| entry.is_some_and(|(tagged, _)| tagged == key))
        {
            self.ltk_reply[slot] = None;
        }
    }

    /// N=1 close entry: closes slot 0 only, and drops only that link's key
    /// material. A dual-link owner must use [`Self::connection_closed_on`]
    /// so this legacy call cannot retire the other link.
    pub fn connection_closed(&mut self, reason: u8) {
        let key = self.bridge.link_key();
        if self.bridge.is_connected() {
            self.bridge.disconnected(reason);
        }
        self.clear_encryption_for(key);
    }

    /// Close the link `key` names. A stale key (the slot already retired and
    /// reopened) is a no-op, even when the handle matches the new link.
    /// Close one slot from the RF owner after a scheduler-level retirement
    /// (supervision expiry, invalid window) that bypassed the link engine.
    pub fn close_link_slot(&mut self, slot: u8, reason: u8) {
        let Some(bridge) = self.link_bridge(slot) else {
            return;
        };
        let key = bridge.link_key();
        self.connection_closed_on(key, reason);
    }

    pub(crate) fn connection_closed_on(&mut self, key: LinkKey, reason: u8) {
        if let Some(bridge) = self.link_key_mut(key) {
            bridge.disconnected(reason);
        }
        self.clear_encryption_for(key);
    }

    /// Emit `LE LTK Request` for slot 0's connected handle. Returns false when
    /// the Host has not enabled the event or the queue is full; the RF owner
    /// must then reject `LL_ENC_REQ` instead of starting encryption.
    pub fn push_ltk_request(&mut self, rand: [u8; 8], ediv: u16) -> bool {
        let Some(handle) = self.bridge.handle() else {
            return false;
        };
        self.bridge.ltk_request(handle, rand, ediv).is_ok()
    }

    /// Emit `LE LTK Request` for `handle` only.
    pub(crate) fn push_ltk_request_on(&mut self, handle: u16, rand: [u8; 8], ediv: u16) -> bool {
        match self.live_key(handle) {
            Some(key) => self
                .bridge_slot_mut(key.slot)
                .ltk_request(handle, rand, ediv)
                .is_ok(),
            None => false,
        }
    }

    /// Report the outcome of the start-encryption procedure.
    ///
    /// `enabled` is the HCI Encryption_Enabled value: 0x00 off, 0x01 on.
    /// Returns false if the handle is gone or the event queue is full.
    pub fn encryption_change(&mut self, handle: u16, status: u8, enabled: u8) -> bool {
        match self.live_key(handle) {
            Some(key) => self
                .bridge_slot_mut(key.slot)
                .encryption_change(handle, status, enabled)
                .is_ok(),
            None => false,
        }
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

    /// True while Direct Test Mode owns the radio (including a pending stop).
    pub fn dtm_active(&self) -> bool {
        self.test_mode.is_some()
    }

    /// Snapshot for the RF owner. `None` once Test End / Reset cleared the mode.
    pub fn dtm_config(&self) -> Option<DtmConfig> {
        self.test_mode.map(|t| t.config)
    }

    /// Test End or Reset asked the RF owner to leave the air.
    ///
    /// After either, `test_mode` stays until [`Self::dtm_ack_stopped`] so other
    /// radio enables stay refused while the RF owner finishes the last packet.
    pub fn dtm_stop_requested(&self) -> bool {
        self.test_mode.map(|t| t.stop_requested).unwrap_or(false)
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

    /// The RF owner has since confirmed the radio idle.
    pub fn radio_stop_confirmed(&mut self) {
        self.radio_stop_unconfirmed = false;
    }

    /// Increment the Test End counter after a CRC-OK RX or a finished TX.
    pub fn dtm_note_packet(&mut self) {
        if let Some(dtm) = self.test_mode.as_mut() {
            if !dtm.stop_requested {
                dtm.count = dtm.count.saturating_add(1);
            }
        }
    }

    /// RF owner finished shutting the radio after Test End or Reset.
    pub fn dtm_ack_stopped(&mut self) {
        self.test_mode = None;
        self.reset_radio_stopped();
    }

    /// Legacy/ext/periodic/sync/DTM roles that need an RF-owner Reset ack.
    fn radio_needs_reset_ack(&self) -> bool {
        self.roles_active()
            || self.test_mode.is_some()
            || self.ll.periodic.enabled
            || self.create_sync.is_some()
            || self.sync.is_some()
    }

    /// Any radio role that conflicts with starting DTM.
    fn radio_busy_for_dtm(&self) -> bool {
        self.any_connected() || self.radio_needs_reset_ack()
    }

    fn le_receiver_test(&mut self, rf_channel: u8, phy: u8) -> Result<&'static [u8], u8> {
        if !dtm::phy_supported(phy) {
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        let Some(ble_channel) = dtm::rf_channel_to_ble(rf_channel) else {
            return Err(HCI_INVALID_PARAMETERS);
        };
        if self.radio_busy_for_dtm() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.test_mode = Some(DtmActive {
            config: DtmConfig {
                mode: DtmMode::Rx,
                rf_channel,
                ble_channel,
                length: 0,
                payload_type: 0,
                phy,
            },
            count: 0,
            stop_requested: false,
        });
        Ok(&[])
    }

    fn le_transmitter_test(
        &mut self,
        rf_channel: u8,
        length: u8,
        payload_type: u8,
        phy: u8,
    ) -> Result<&'static [u8], u8> {
        if !dtm::phy_supported(phy) {
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        if payload_type > 7 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let Some(ble_channel) = dtm::rf_channel_to_ble(rf_channel) else {
            return Err(HCI_INVALID_PARAMETERS);
        };
        if self.radio_busy_for_dtm() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.test_mode = Some(DtmActive {
            config: DtmConfig {
                mode: DtmMode::Tx,
                rf_channel,
                ble_channel,
                length,
                payload_type,
                phy,
            },
            count: 0,
            stop_requested: false,
        });
        Ok(&[])
    }

    fn le_test_end(&mut self) -> Result<[u8; 2], u8> {
        // Core §7.8.30: Test End outside a running test is Command Disallowed.
        // Num_Packets counts received packets; a transmitter test reports
        // 0x0000. EVT instead returns success with its TX count — we follow
        // Core and keep the TX count in the fixture's STATS.
        let Some(dtm) = self.test_mode.as_mut() else {
            return Err(HCI_COMMAND_DISALLOWED);
        };
        let count = if dtm.config.mode == DtmMode::Rx {
            dtm.count
        } else {
            0
        };
        // Keep the mode with stop_requested until the RF owner acks, so Enable
        // Adv/Scan stays Command Disallowed through the last on-air packet.
        dtm.stop_requested = true;
        Ok(count.to_le_bytes())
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

    /// One CONNECT_IND: policy 0 accepts and defers, policy 2 decides here.
    pub fn admit_connection(&mut self, address: [u8; 6], random: bool) -> bool {
        self.privacy.admit(address, random)
    }

    /// SCAN_REQ gate: a Network-mode peer may not scan us at its identity
    /// address (Core 5.4 Vol 6 Part B §6.2.1).
    pub fn scan_request_allowed(&self, address: [u8; 6], random: bool) -> bool {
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

    /// True while Host has advertising enabled.
    pub fn adv_enabled(&self) -> bool {
        self.ll.adv.enabled
    }

    /// Advertising interval in microseconds (from HCI slots).
    pub fn adv_interval_us(&self) -> u32 {
        self.ll.adv.interval_us()
    }

    /// Channels selected by the current advertising channel map.
    pub fn adv_channels(&self) -> impl Iterator<Item = u8> + '_ {
        self.ll.adv.channels()
    }

    /// Build the current ADV_IND PDU when advertising is enabled.
    pub fn build_adv_pdu(&self, out: &mut [u8]) -> Option<usize> {
        self.ll.adv.build_adv_ind(out)
    }

    pub fn scan_state(&self) -> ScanState {
        self.scan
    }

    pub fn ext_scan_state(&self) -> ExtScanState {
        self.ext_scan
    }

    fn flush_pending_scan_timeout(&mut self) -> bool {
        if !self.ext_scan.timeout_pending {
            return false;
        }
        if !self.bridge.le_event_enabled(17)
            || self.bridge.try_push_event(event_packet(0x3e, &[0x11]))
        {
            self.ext_scan.timeout_pending = false;
            return true;
        }
        false
    }

    /// Drive the extended-scan duration/period from the RF owner's loop.
    ///
    /// Returns whether a scan window should run now. Expiry of a one-shot
    /// duration disables scanning immediately and queues `LE Scan Timeout` once
    /// (retrying on subsequent `pump_once`/`poll_ext_scan` calls if the event
    /// queue was full).
    pub fn poll_ext_scan(&mut self, now_us: u32) -> bool {
        self.flush_pending_scan_timeout();
        self.flush_pending_sync_meta();
        if !self.ext_scan.enabled {
            return false;
        }
        // Accumulate wrapping deltas per poll: a poll interval is far below
        // the u32 range, while a Period can reach 23 h (65535 * 1.28 s).
        if let Some(last) = self.ext_scan_last_us {
            self.ext_scan.elapsed_us = self
                .ext_scan
                .elapsed_us
                .wrapping_add(u64::from(now_us.wrapping_sub(last)));
        }
        self.ext_scan_last_us = Some(now_us);
        if self.ext_scan.duration_10ms == 0 {
            return true;
        }
        let duration = u64::from(self.ext_scan.duration_10ms) * 10_000;
        if self.ext_scan.period_1280ms == 0 {
            if self.ext_scan.elapsed_us < duration {
                return true;
            }
            // Stop scanning immediately so queue backpressure cannot stretch
            // the scan past Duration; pump_once/poll_ext_scan delivers the event.
            self.ext_scan.enabled = false;
            self.ext_scan_last_us = None;
            self.dedup.clear();
            self.ext_scan.timeout_pending = true;
            self.flush_pending_scan_timeout();
            return false;
        }
        let period = u64::from(self.ext_scan.period_1280ms) * 1_280_000;
        self.ext_scan.elapsed_us % period < duration
    }

    /// Create Sync request waiting for the RF owner.
    pub fn pending_create_sync(&self) -> Option<CreateSyncRequest> {
        self.create_sync
    }

    /// The RF owner failed or abandoned the pending Create Sync.
    pub fn clear_create_sync(&mut self) {
        self.create_sync = None;
    }

    pub fn sync_state(&self) -> Option<SyncHandleState> {
        self.sync
    }

    /// Periodic advertiser list entries `(addr_kind, addr, sid)`.
    pub fn periodic_advertiser_list(&self) -> impl Iterator<Item = (u8, [u8; 6], u8)> + '_ {
        self.periodic_list
            .iter()
            .filter(|e| e.used)
            .map(|e| (e.addr_kind, e.addr, e.adv_sid))
    }

    /// Queue `LE Periodic Advertising Sync Established` (0x0e) and record the
    /// handle. A non-zero status leaves no established train.
    ///
    /// `matched` overrides the advertiser identity reported to the Host. List-
    /// based Create Sync (options bit0) must pass the peer that actually matched;
    /// the command's Address/SID fields are otherwise unused.
    pub fn sync_established(
        &mut self,
        status: u8,
        handle: u16,
        request: &CreateSyncRequest,
        phy: u8,
        interval_slots: u16,
        clock_accuracy: u8,
        matched: Option<(u8, [u8; 6], u8)>,
    ) -> bool {
        self.create_sync = None;
        let (addr_kind, addr, adv_sid) =
            matched.unwrap_or((request.addr_kind, request.addr, request.adv_sid));
        if status == HCI_SUCCESS {
            self.sync = Some(SyncHandleState {
                handle,
                adv_sid,
                addr_kind,
                addr,
                phy,
                interval_slots,
                clock_accuracy,
            });
            // Options bit1 asks for reports to start disabled (0x2059 toggles).
            self.sync_receive_enabled = request.options & 0x02 == 0;
        } else {
            self.sync = None;
        }
        let mut p = [0u8; 16];
        p[0] = 0x0e; // LE Periodic Advertising Sync Established
        p[1] = status;
        p[2..4].copy_from_slice(&handle.to_le_bytes());
        // Core says non-success fields are ignored, but bt-hci still decodes
        // PhyKind (1..=4). Keep a valid LE 1M value so Host parsers accept the
        // cancel/timeout event.
        p[4] = adv_sid;
        p[5] = addr_kind;
        p[6..12].copy_from_slice(&addr);
        p[12] = if status == HCI_SUCCESS { phy } else { 1 };
        p[13..15].copy_from_slice(&interval_slots.to_le_bytes());
        p[15] = clock_accuracy;
        self.queue_sync_meta(&p)
    }

    /// Queue `LE Periodic Advertising Report` (0x0f) for the established train.
    pub fn push_periodic_report(
        &mut self,
        tx_power: i8,
        rssi: i8,
        cte_type: u8,
        data_status: u8,
        data: &[u8],
    ) -> bool {
        let Some(sync) = self.sync else {
            return false;
        };
        if !self.sync_receive_enabled || !self.bridge.le_event_enabled(15) {
            return false;
        }
        let mut data = data;
        let mut status = data_status & 0x03;
        if data.len() > PERIODIC_REPORT_DATA_MAX {
            data = &data[..PERIODIC_REPORT_DATA_MAX];
            status = 0x02; // truncated to fit one event packet
        }
        let mut p = [0u8; 8 + PERIODIC_REPORT_DATA_MAX];
        p[0] = 0x0f;
        p[1..3].copy_from_slice(&sync.handle.to_le_bytes());
        p[3] = tx_power as u8;
        p[4] = rssi as u8;
        p[5] = cte_type;
        p[6] = status;
        p[7] = data.len() as u8;
        p[8..8 + data.len()].copy_from_slice(data);
        self.bridge
            .try_push_event(event_packet(0x3e, &p[..8 + data.len()]))
    }

    /// Queue `LE Periodic Advertising Sync Lost` (0x10) and drop the train.
    pub fn sync_lost(&mut self, handle: u16) -> bool {
        match self.sync {
            Some(sync) if sync.handle == handle => self.sync = None,
            _ => return false,
        }
        let [lo, hi] = handle.to_le_bytes();
        self.queue_sync_meta(&[0x10, lo, hi])
    }

    /// Push an LE meta sync lifecycle event, or hold it until the queue drains.
    ///
    /// Events never bypass an older pending entry: with a full bridge they wait
    /// in FIFO order so Established cannot be overwritten by a later Lost.
    fn queue_sync_meta(&mut self, payload: &[u8]) -> bool {
        let subevent = payload[0];
        let mask_bit = match subevent {
            0x0e => 14,
            0x10 => 16,
            _ => return false,
        };
        if !self.bridge.le_event_enabled(mask_bit) {
            return true;
        }
        let mut buf = [0u8; 16];
        let len = payload.len().min(16);
        buf[..len].copy_from_slice(&payload[..len]);
        // Drain older pending first so a free bridge slot keeps event order.
        self.flush_pending_sync_meta();
        if self.pending_sync_meta.iter().all(|slot| slot.is_none())
            && self.bridge.try_push_event(event_packet(0x3e, &buf[..len]))
        {
            return true;
        }
        for slot in self.pending_sync_meta.iter_mut() {
            if slot.is_none() {
                *slot = Some((buf, len as u8));
                return false;
            }
        }
        // Both slots occupied under sustained backpressure: drop this event.
        false
    }

    fn flush_pending_sync_meta(&mut self) -> bool {
        let mut flushed = false;
        while let Some((buf, len)) = self.pending_sync_meta[0] {
            if !self
                .bridge
                .try_push_event(event_packet(0x3e, &buf[..usize::from(len)]))
            {
                break;
            }
            self.pending_sync_meta[0] = self.pending_sync_meta[1].take();
            flushed = true;
        }
        flushed
    }

    pub fn pending_connect(&self) -> Option<CreateConnRequest> {
        self.pending_connect
    }

    /// The RF owner calls this once it has resolved the pending request
    /// (success or initiator timeout) so a later cancel is rejected.
    pub fn clear_pending_connect(&mut self) {
        self.pending_connect = None;
    }

    /// Is `(kind, addr)` a Filter Accept List member? Used by initiator
    /// policy 1 after resolving the observed advertiser.
    pub fn filter_accept_contains(&self, kind: u8, addr: [u8; 6]) -> bool {
        self.privacy.fal_contains(kind, addr)
    }

    /// `(kind, addr)` at `index`, or None. Policy-1 initiators snapshot the
    /// list so matching stays inside the RF owner's RAM-resident path.
    pub fn filter_accept_entry(&self, index: usize) -> Option<(u8, [u8; 6])> {
        self.privacy.fal_entry(index)
    }

    /// Report a failed or cancelled connection attempt on a slot that holds no
    /// live link. Slot 0 alone is wrong when a peripheral link already owns it
    /// (the bridge would refuse and the Host would hang).
    pub fn connection_failed(&mut self, status: u8) -> bool {
        for slot in 0..MAX_LINKS {
            let bridge = self.bridge_slot_mut(slot as u8);
            if bridge.is_connected() || bridge.is_disconnecting() || bridge.is_resetting() {
                continue;
            }
            return bridge.connection_failed(status).is_ok();
        }
        false
    }

    /// Currently selected own address and whether it is random (advertising).
    pub fn own_addr(&self) -> ([u8; 6], bool) {
        (self.ll.adv.own_addr, self.ll.adv.random_addr)
    }

    /// Own address for a pending create-connection request, selected by the
    /// request's Own_Address_Type rather than by advertising state
    /// (Core 5.4 Vol 4 Part E §7.8.12).
    pub fn initiator_addr(&self, request: &CreateConnRequest) -> ([u8; 6], bool) {
        if request.own_random {
            // `create_connection` rejects this selection without a random
            // address, so the fallback is unreachable in practice.
            (self.random_addr.unwrap_or([0; 6]), true)
        } else {
            (self.bd_addr, false)
        }
    }

    pub fn adv_reports_dropped(&self) -> u32 {
        self.adv_reports_dropped
    }

    /// §4.3.3: a directed advertisement is ignored unless TargetA is this
    /// scanner's address, or an RPA the local IRK resolves.
    fn directed_to_self(&self, pdu: &scan::Pdu<'_>) -> bool {
        let Some(target) = pdu.target_a() else {
            return false;
        };
        self.directed_target_matches(
            self.scan.own_addr_type,
            pdu.rx_add(),
            pdu.tx_add(),
            pdu.adv_a().copied(),
            *target,
        )
    }

    fn directed_target_matches(
        &self,
        own_addr_type: u8,
        rx_add: bool,
        tx_add: bool,
        adv_a: Option<[u8; 6]>,
        target: [u8; 6],
    ) -> bool {
        let (own, own_random) = match own_addr_type {
            1 => (self.random_addr.unwrap_or([0; 6]), true),
            _ => (self.bd_addr, false),
        };
        if rx_add == own_random && target == own {
            return true;
        }
        // Only a random TargetA can be an RPA (Core Vol 6 Part B §4.3.3).
        if !rx_add || !self.privacy.enabled() {
            return false;
        }
        let Some(adv_a) = adv_a else {
            return false;
        };
        // §4.7: resolve TargetA with the record used for AdvA.
        let (peer_kind, peer_identity) = if tx_add {
            match self.privacy.resolve(adv_a) {
                Some(identity) => identity,
                // Two unpaired RPAs cannot satisfy §4.7's same-record rule.
                None if crate::ll::privacy::is_resolvable(adv_a) => return false,
                None => (1, adv_a),
            }
        } else {
            (0, adv_a)
        };
        self.privacy
            .resolve_local_for(peer_kind, peer_identity, target)
    }

    /// Resolve AdvA to the identity used for filtering and duplicate checks.
    fn scan_device(&self, random: bool, addr: [u8; 6]) -> (u8, [u8; 6], bool) {
        if random && self.privacy.enabled() {
            if let Some((kind, identity)) = self.privacy.resolve(addr) {
                return (kind, identity, true);
            }
        }
        (u8::from(random), addr, false)
    }

    /// Queue one HCI Advertising Report for a CRC-valid legacy PDU.
    /// Returns false when scanning, filtering or the event queue rejects it.
    pub fn push_adv_report(&mut self, pdu: &scan::Pdu<'_>, rssi: i8) -> bool {
        if !self.scan.enabled || !self.bridge.le_event_enabled(2) {
            return false;
        }
        let event_type = match pdu.pdu_type() {
            scan::PduType::AdvInd => 0x00,
            scan::PduType::AdvDirectInd => 0x01,
            scan::PduType::AdvScanInd => 0x02,
            scan::PduType::AdvNonconnInd => 0x03,
            scan::PduType::ScanRsp => 0x04,
            _ => return false,
        };
        let adv_a = match pdu.adv_a() {
            Some(addr) => *addr,
            None => return false,
        };
        // Advertising Report Data excludes AdvA; ADV_DIRECT_IND carries none.
        let data: &[u8] = match pdu.pdu_type() {
            scan::PduType::AdvInd
            | scan::PduType::AdvScanInd
            | scan::PduType::AdvNonconnInd
            | scan::PduType::ScanRsp => pdu.payload().get(6..).unwrap_or(&[]),
            _ => &[],
        };
        if pdu.pdu_type() == scan::PduType::AdvDirectInd && !self.directed_to_self(pdu) {
            return false;
        }
        let (kind, addr, resolved) = self.scan_device(pdu.tx_add(), adv_a);
        // Network-mode peers with a peer IRK are accepted only via an RPA.
        if !resolved && self.privacy.blocks_identity(kind, addr) {
            return false;
        }
        if self.scan.filter_policy == 1 && !self.privacy.fal_contains(kind, addr) {
            return false;
        }
        if self.scan.filter_duplicates && self.dedup.contains(kind, NO_ADI, addr) {
            return false;
        }
        let mut parameters = [0u8; 2 + 10 + scan::MAX_LEGACY_ADV_PAYLOAD];
        parameters[0] = 0x02; // LE Advertising Report
        parameters[1] = 1; // one report
        parameters[2] = event_type;
        // Resolved peers are reported as identity addresses (§7.7.65.2).
        parameters[3] = if resolved { kind + 2 } else { kind };
        parameters[4..10].copy_from_slice(&addr);
        parameters[10] = data.len() as u8;
        parameters[11..11 + data.len()].copy_from_slice(data);
        parameters[11 + data.len()] = rssi as u8;
        let len = 12 + data.len();
        if !self
            .bridge
            .try_push_event(event_packet(0x3e, &parameters[..len]))
        {
            self.adv_reports_dropped = self.adv_reports_dropped.wrapping_add(1);
            return false;
        }
        // Only delivered reports open the duplicate window; a report lost to a
        // full queue must still be reportable next time.
        self.dedup.remember(kind, NO_ADI, addr);
        true
    }

    /// Queue one `LE Extended Advertising Report` from an assembled report.
    ///
    /// `report.secondary` is the AUX PDU carrying AdvA/ADI; `report.data` is
    /// the complete AdvData after following AuxPtr and any AUX_CHAIN_IND.
    /// Returns false when extended scanning, filtering or the queue rejects it.
    pub fn push_ext_adv_report(&mut self, report: &scan::ExtReport<'_>) -> bool {
        if !self.ext_scan.enabled
            || self.ext_scan.timeout_pending
            || !self.bridge.le_event_enabled(13)
        {
            return false;
        }
        let primary = report.primary;
        let secondary = report.secondary;
        // The auxiliary packet must belong to the primary's advertising set.
        if let (Some(primary_adi), Some(aux_adi)) =
            (primary.adi, secondary.and_then(|header| header.adi))
        {
            if primary_adi != aux_adi {
                return false;
            }
        }
        // Anonymous advertising has no AdvA; the report uses Address_Type
        // 0xFF with an all-zero address (Core 5.4 Vol 4 Part E §7.7.65.13).
        let address = match secondary.and_then(|header| header.adv_a.map(|a| (a, header.tx_add))) {
            Some(found) => Some(found),
            None => primary.adv_a.map(|addr| (addr, primary.tx_add)),
        };
        let (target, target_rx_add) = match primary.target_a {
            Some(target) => (Some(target), Some(primary.rx_add)),
            None => (
                secondary.and_then(|header| header.target_a),
                secondary.map(|header| header.rx_add),
            ),
        };
        if let Some(target) = target {
            // TargetA's type is the RxAdd of the PDU that carries it.
            let (_, tx_add) = address.unwrap_or(([0; 6], false));
            if !self.directed_target_matches(
                self.ext_scan.own_addr_type,
                target_rx_add.unwrap_or(false),
                tx_add,
                address.map(|(addr, _)| addr),
                target,
            ) {
                return false;
            }
        }
        let (kind, addr, resolved) = match address {
            Some((adv_a, tx_add)) => {
                let (kind, addr, resolved) = self.scan_device(tx_add, adv_a);
                // Network-mode peers with a peer IRK need an RPA.
                if !resolved && self.privacy.blocks_identity(kind, addr) {
                    return false;
                }
                if self.ext_scan.filter_policy == 1 && !self.privacy.fal_contains(kind, addr) {
                    return false;
                }
                (kind, addr, resolved)
            }
            None => {
                // No address to resolve or match against; FAL policy drops it.
                if self.ext_scan.filter_policy == 1 {
                    return false;
                }
                (0xff, [0u8; 6], false)
            }
        };
        let sid = primary
            .adi
            .or(secondary.and_then(|header| header.adi))
            .map(|adi| (adi >> 12) as u8)
            .unwrap_or(NO_ADI);
        // Anonymous advertisers share (0xff, [0; 6]) and cannot be
        // distinguished by address, so never suppress one against another.
        if kind != 0xff && self.ext_scan.filter_duplicates && self.dedup.contains(kind, sid, addr) {
            return false;
        }

        let mut data = report.data;
        let mut status = report.data_status & 0x03;
        if data.len() > EXT_REPORT_DATA_MAX {
            data = &data[..EXT_REPORT_DATA_MAX];
            status = 0x02; // Incomplete, data truncated.
        }
        let mut event_type = u16::from(status << 5);
        if primary.adv_mode == 1 {
            event_type |= 0x01; // Connectable.
        }
        if primary.adv_mode == 2 {
            event_type |= 0x02; // Scannable.
        }
        if target.is_some() {
            event_type |= 0x04; // Directed.
        }

        let tx_power = secondary
            .and_then(|header| header.tx_power)
            .or(primary.tx_power)
            .unwrap_or(0x7f);
        let (direct_kind, direct_addr) = match target {
            Some(addr) => (u8::from(target_rx_add.unwrap_or(false)), addr),
            None => (0, [0u8; 6]),
        };

        let mut parameters = [0u8; 26 + EXT_REPORT_DATA_MAX];
        parameters[0] = 0x0d; // LE Extended Advertising Report
        parameters[1] = 1; // one report
        parameters[2..4].copy_from_slice(&event_type.to_le_bytes());
        // Resolved peers are reported as identity addresses (§7.7.65.14).
        parameters[4] = if resolved { kind + 2 } else { kind };
        parameters[5..11].copy_from_slice(&addr);
        parameters[11] = report.primary_phy;
        parameters[12] = report.secondary_phy;
        parameters[13] = sid;
        parameters[14] = tx_power as u8;
        let periodic_interval = secondary
            .and_then(|header| header.sync_info)
            .or(primary.sync_info)
            .map(|bytes| crate::ll::sync::SyncInfo::parse(bytes).interval_slots)
            .unwrap_or(0);
        parameters[15] = report.rssi as u8;
        parameters[16..18].copy_from_slice(&periodic_interval.to_le_bytes());
        parameters[18] = direct_kind;
        parameters[19..25].copy_from_slice(&direct_addr);
        parameters[25] = data.len() as u8;
        parameters[26..26 + data.len()].copy_from_slice(data);
        let len = 26 + data.len();
        if !self
            .bridge
            .try_push_event(event_packet(0x3e, &parameters[..len]))
        {
            self.adv_reports_dropped = self.adv_reports_dropped.wrapping_add(1);
            return false;
        }
        if kind != 0xff {
            self.dedup.remember(kind, sid, addr);
        }
        true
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
                if self.any_connected() {
                    self.reset_pending = true;
                    // Idle slots retire now; only the active link waits for
                    // the RF owner to stop using its buffers.
                    self.for_each_link_mut(|bridge| {
                        bridge.request_reset();
                        if !bridge.is_connected() {
                            bridge.reset_finished();
                        }
                    });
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
            // LE Read Maximum Data Length. The fields are payload octets, so
            // the 251-octet air ceiling minus the MIC is what we can grant.
            0x202f if params.is_empty() => {
                let octets = LL_MAX_PLAINTEXT.to_le_bytes();
                let time = LL_MAX_TIME_US.to_le_bytes();
                self.pending_reply = Some(transport::command_complete_packet(
                    opcode,
                    HCI_SUCCESS,
                    &[
                        octets[0], octets[1], time[0], time[1], octets[0], octets[1], time[0],
                        time[1],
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

    fn set_adv_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.ll.adv.enabled {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let min = u16::from_le_bytes([params[0], params[1]]);
        let max = u16::from_le_bytes([params[2], params[3]]);
        if !(0x20..=0x4000).contains(&min) || !(min..=0x4000).contains(&max) {
            return Err(HCI_INVALID_PARAMETERS);
        }
        // ADV_IND, own address type 0..=3, channel map, and only the filter
        // policies we implement: 0 (unfiltered) and 2 (connect filter).
        if params[4] != 0
            || params[5] > 3
            || params[14] > 3
            || params[14] == 1
            || params[14] == 3
            || params[13] == 0
            || params[13] & !7 != 0
        {
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.ll.adv.interval_slots = min;
        self.ll.adv.channel_map = params[13];
        self.privacy.set_filter_policy(params[14]);
        self.adv_own_addr_type = params[5];
        self.privacy.set_own_addr_type(params[5]);
        self.sync_adv_addr(false);
        Ok(&[])
    }

    fn reply_status(&mut self, opcode: u16, status: u8) {
        self.pending_reply = Some(transport::command_status_packet(opcode, status));
    }

    fn set_scan_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        let scan_type = params[0];
        let interval = u16::from_le_bytes([params[1], params[2]]);
        let window = u16::from_le_bytes([params[3], params[4]]);
        if scan_type > 1
            || !(0x0004..=0x4000).contains(&interval)
            || !(0x0004..=0x4000).contains(&window)
            || window > interval
            || params[5] > 1
            // 0x02/0x03 need the optional Extended Scanner Filter Policies
            // feature (feature bit 7), which this controller does not advertise.
            || params[6] > 1
        {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if scan_type == 1 {
            // Active scanning needs SCAN_REQ pacing that this probe does not
            // implement; reject it rather than silently scanning passively.
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.scan.active = false;
        self.scan.interval_slots = interval;
        self.scan.window_slots = window;
        self.scan.own_addr_type = params[5];
        self.scan.filter_policy = params[6];
        Ok(&[])
    }

    /// `LE Set Extended Scan Parameters`: one 5-byte block per requested PHY.
    fn set_ext_scan_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.scan.enabled || self.ext_scan.enabled {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let own = params[0];
        let filter = params[1];
        let phys = params[2];
        if own > 1 || filter > 1 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        // Scanning_PHYs: bit 0 = LE 1M, bit 2 = LE Coded; every other bit is
        // reserved (Core 5.4 Vol 4 Part E §7.8.64). The primary channel has no
        // 2M mode; a 2M AUX is selected by AuxPtr, not here.
        if phys == 0 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if phys != 0x01 {
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        // Exactly one 5-byte block for the single supported PHY.
        if params.len() != 8 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let scan_type = params[3];
        let interval = u16::from_le_bytes([params[4], params[5]]);
        let window = u16::from_le_bytes([params[6], params[7]]);
        if scan_type > 1
            || !(0x0004..=0x4000).contains(&interval)
            || !(0x0004..=0x4000).contains(&window)
            || window > interval
        {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if scan_type == 1 {
            // Active scanning needs SCAN_REQ pacing this controller lacks.
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.ext_scan.scan_type = scan_type;
        self.ext_scan.interval_slots = interval;
        self.ext_scan.window_slots = window;
        self.ext_scan.own_addr_type = own;
        self.ext_scan.filter_policy = filter;
        self.ext_scan.phys = phys;
        Ok(&[])
    }

    /// `LE Set Extended Scan Enable`; Duration and Period drive
    /// [`Self::poll_ext_scan`] from the RF owner's loop.
    fn set_ext_scan_enable(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        let enable = params[0];
        if enable > 1 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if enable == 0 {
            self.ext_scan.enabled = false;
            self.ext_scan_last_us = None;
            // Preserve any already-occurred scan timeout until queued.
            self.flush_pending_scan_timeout();
            self.dedup.clear();
            return Ok(&[]);
        }
        let duplicates = params[1];
        let duration = u16::from_le_bytes([params[2], params[3]]);
        let period = u16::from_le_bytes([params[4], params[5]]);
        if duplicates > 1 || (duration == 0 && period != 0) {
            return Err(HCI_INVALID_PARAMETERS);
        }
        // Period is in 1.28 s units and must not cut the duration short.
        if period != 0 && u32::from(period) * 1_280 < u32::from(duration) * 10 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if self.scan.enabled || self.dtm_active() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        if self.all_links_connected() || self.pending_connect.is_some() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        if self.ext_scan.own_addr_type == 1 && self.random_addr.is_none() {
            // §7.8.11: a random scan address must be initialized first.
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.sync_adv_addr(false);
        self.flush_pending_scan_timeout();
        // A still-pending timeout belongs to the previous enable; refusing a
        // new enable keeps each completed scan's LE Scan Timeout deliverable.
        if self.ext_scan.timeout_pending {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.ext_scan.enabled = true;
        self.ext_scan.filter_duplicates = duplicates != 0;
        self.ext_scan.duration_10ms = duration;
        self.ext_scan.period_1280ms = period;
        self.ext_scan_last_us = None;
        self.ext_scan.elapsed_us = 0;
        self.dedup.clear();
        Ok(&[])
    }

    fn create_connection(&mut self, params: &[u8]) -> u8 {
        if params.len() != 25 {
            return HCI_INVALID_PARAMETERS;
        }
        // Only a full link set or an initiator already in flight refuses a
        // new connection; one live link must not block the other role.
        if self.all_links_connected() || self.pending_connect.is_some() || self.dtm_active() {
            return HCI_COMMAND_DISALLOWED;
        }
        let le16 = |index: usize| u16::from_le_bytes([params[index], params[index + 1]]);
        let scan_interval = le16(0);
        let scan_window = le16(2);
        let filter_policy = params[4];
        let peer_kind = params[5];
        let own_kind = params[12];
        let interval_min = le16(13);
        let interval_max = le16(15);
        let latency = le16(17);
        let timeout = le16(19);
        // Policy 1 uses the Filter Accept List and ignores Peer_Address;
        // policies 2–3 stay rejected rather than silently unfiltered.
        if filter_policy > 1
            || peer_kind > 1
            || own_kind > 1
            || !(0x0004..=0x4000).contains(&scan_interval)
            || !(0x0004..=0x4000).contains(&scan_window)
            || scan_window > scan_interval
            || !(0x0006..=0x0c80).contains(&interval_min)
            || interval_max < interval_min
            || interval_max > 0x0c80
            || latency > 499
            || !(0x000a..=0x0c80).contains(&timeout)
            || u32::from(timeout) * 10_000
                <= 2 * u32::from(latency + 1) * u32::from(interval_max) * 1250
        {
            return HCI_INVALID_PARAMETERS;
        }
        if own_kind == 1 && self.random_addr.is_none() {
            // §7.8.12: Random own address requires an initialized random
            // address; otherwise the command is disallowed.
            return HCI_COMMAND_DISALLOWED;
        }
        let mut peer_addr = [0; 6];
        peer_addr.copy_from_slice(&params[6..12]);
        self.pending_connect = Some(CreateConnRequest {
            peer_addr,
            peer_random: peer_kind == 1,
            own_random: own_kind == 1,
            use_accept_list: filter_policy == 1,
            scan_interval_slots: scan_interval,
            scan_window_slots: scan_window,
            interval_min,
            interval_max,
            latency,
            timeout,
            min_ce: le16(21),
            max_ce: le16(23),
        });
        // Initiating replaces scanning on the radio owner (legacy and extended).
        self.scan.enabled = false;
        if self.ext_scan.enabled {
            self.ext_scan.enabled = false;
            self.ext_scan_last_us = None;
            self.flush_pending_scan_timeout();
            self.dedup.clear();
        }
        HCI_SUCCESS
    }

    /// Validate `LE Connection Update` and queue it for the link engine.
    /// Trouble's L2CAP accept path issues this command from the Peripheral too;
    /// the link engine then runs the Peripheral's Connection Parameters Request
    /// procedure, since only the Central may send `LL_CONNECTION_UPDATE_IND`.
    fn connection_update_command(&mut self, params: &[u8]) -> u8 {
        if params.len() != 14 {
            return HCI_INVALID_PARAMETERS;
        }
        let le16 = |index: usize| u16::from_le_bytes([params[index], params[index + 1]]);
        let handle = le16(0);
        let (min, max) = (le16(2), le16(4));
        let latency = le16(6);
        let timeout = le16(8);
        let (min_ce, max_ce) = (le16(10), le16(12));
        let Some(key) = self.live_key(handle) else {
            return HCI_UNKNOWN_CONNECTION;
        };
        // §7.8.18 bounds both CE lengths and requires the order. The bridge
        // applies the interval/latency/timeout bounds for every caller.
        if max_ce > 0x0c80 || max_ce < min_ce {
            return HCI_INVALID_PARAMETERS;
        }
        self.bridge_slot_mut(key.slot)
            .request_connection_update(handle, min, max, latency, timeout)
    }

    fn set_default_phy_command(&mut self, all_phys: u8, tx: u8, rx: u8) -> u8 {
        if all_phys & !0x03 != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        let no_tx = all_phys & 0x01 != 0;
        let no_rx = all_phys & 0x02 != 0;
        // Only LE 1M and LE 2M are implemented; zero or Coded is unsupported.
        if !no_tx && (tx == 0 || tx & !0x03 != 0) {
            return HCI_UNSUPPORTED_FEATURE;
        }
        if !no_rx && (rx == 0 || rx & !0x03 != 0) {
            return HCI_UNSUPPORTED_FEATURE;
        }
        if !no_tx {
            self.default_phy.0 = tx;
        }
        if !no_rx {
            self.default_phy.1 = rx;
        }
        HCI_SUCCESS
    }

    /// `LE Set PHY` parameters: handle(2), all_phys, tx_phys, rx_phys,
    /// phy_options(2). The LL owner performs the procedure.
    fn set_phy_command(&mut self, params: &[u8]) -> u8 {
        // Without the advertised LE 2M bit the LL procedure cannot run; fail
        // here instead of accepting a request that would never complete.
        if self.le_features[1] & 1 == 0 {
            return HCI_UNSUPPORTED_FEATURE;
        }
        let handle = le16_from(params);
        let all_phys = params[2];
        let options = le16_from(&params[5..]);
        if all_phys & !0x03 != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        // Phy_Options is a Coded coding preference; Core 5.4 7.8.49 allows
        // it even without Coded in the masks. Only reserved bits fail.
        if options & !0x03 != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        let no_tx = all_phys & 0x01 != 0;
        let no_rx = all_phys & 0x02 != 0;
        if no_tx && no_rx {
            // Nothing to negotiate: report the current PHYs immediately.
            return self
                .live_key(handle)
                .map(|key| self.bridge_slot_mut(key.slot).complete_phy_now(handle))
                .unwrap_or(HCI_UNKNOWN_CONNECTION);
        }
        // "No preference" covers every supported PHY (Core 5.4 7.8.49): Set
        // PHY overrides the Set Default PHY masks, so they do not apply.
        let tx = if no_tx { 0x03 } else { params[3] };
        let rx = if no_rx { 0x03 } else { params[4] };
        if tx == 0 || tx & !0x03 != 0 || rx == 0 || rx & !0x03 != 0 {
            return HCI_UNSUPPORTED_FEATURE;
        }
        self.live_key(handle)
            .map(|key| self.bridge_slot_mut(key.slot).request_phy(handle, tx, rx))
            .unwrap_or(HCI_UNKNOWN_CONNECTION)
    }

    /// `LE Set Extended Advertising Parameters` (Core 7.8.53). X2a accepts
    /// only set 0, non-connectable and non-scannable (Core 7.8.53):
    /// handle(1) props(2) int_min(3) int_max(3) map(1) own(1) peer(1)
    /// peer_addr(6) filter(1) tx_power(1) primary_phy(1) max_skip(1)
    /// secondary_phy(1) adv_sid(1) scan_req_notify(1) = 25 octets.
    fn set_ext_adv_params(&mut self, p: &[u8]) -> (u8, u8) {
        if p.len() != 25 {
            return (HCI_INVALID_PARAMETERS, 0);
        }
        if p[0] != 0 {
            return (HCI_UNKNOWN_ADV_IDENTIFIER, 0);
        }
        if self.ll.ext_adv.enabled {
            return (HCI_COMMAND_DISALLOWED, 0);
        }
        if u16::from_le_bytes([p[1], p[2]]) != 0 {
            // Unsupported or invalid property combinations (7.8.53).
            return (HCI_INVALID_PARAMETERS, 0);
        }
        let min = u32::from(p[3]) | u32::from(p[4]) << 8 | u32::from(p[5]) << 16;
        let max = u32::from(p[6]) | u32::from(p[7]) << 8 | u32::from(p[8]) << 16;
        // Core allows up to 0xFFFFFF; this stack keeps the legacy radio budget.
        if !(0x20..=0x4000).contains(&min) || !(min..=0x4000).contains(&max) {
            return (HCI_UNSUPPORTED_FEATURE, 0);
        }
        // Non-directed only: peer kind and address must be zero.
        if p[11] != 0 || p[12..18] != [0; 6] {
            return (HCI_INVALID_PARAMETERS, 0);
        }
        if p[9] == 0 || p[9] & !0x07 != 0 || p[10] > 3 || p[18] != 0 || p[23] > 0x0f || p[24] != 0 {
            return (HCI_INVALID_PARAMETERS, 0);
        }
        // Primary stays 1M; the secondary channel carries 1M or 2M.
        if p[20] != 0x01 || (p[22] != 0x01 && p[22] != 0x02) {
            return (HCI_UNSUPPORTED_FEATURE, 0);
        }
        self.ext_own_addr_type = p[10];
        let ext = &mut self.ll.ext_adv;
        // No duty-cycle backoff: a min != max range runs at max.
        ext.interval_slots = max as u16;
        ext.channel_map = p[9];
        ext.adv_sid = p[23];
        ext.aux_phy = p[22];
        ext.configured = true;
        // Power is echoed, never programmed into the radio.
        let selected = p[19];
        (HCI_SUCCESS, selected)
    }

    /// Roll the Advertising DID randomly, never repeating the previous value
    /// (Core Vol 6 Part B 4.4.2.11).
    fn roll_ext_did(&mut self) {
        let previous = self.ll.ext_adv.did;
        for _ in 0..4 {
            let mut bytes = [0u8; 2];
            self.drbg.fill(&mut bytes);
            let candidate = u16::from_le_bytes(bytes) & 0x0fff;
            if candidate != previous {
                self.ll.ext_adv.did = candidate;
                return;
            }
        }
        // The DRBG should not repeat four times; degrade to a step.
        self.ll.ext_adv.did = (previous.wrapping_add(1)) & 0x0fff;
    }

    /// `LE Set Extended Advertising Data` (Core 7.8.54):
    /// handle(1) operation(1) fragment_pref(1) len(1) data.
    fn set_ext_adv_data(&mut self, p: &[u8]) -> u8 {
        if p.len() < 4 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[0] != 0 || !self.ll.ext_adv.configured {
            return HCI_UNKNOWN_ADV_IDENTIFIER;
        }
        let len = p[3] as usize;
        if len != p.len() - 4 {
            return HCI_INVALID_PARAMETERS;
        }
        let op = match p[1] {
            0x00 => Some(DataOp::Intermediate),
            0x01 => Some(DataOp::First),
            0x02 => Some(DataOp::Last),
            0x03 => Some(DataOp::Complete),
            0x04 => {
                // Unchanged: enabled, no bytes, existing data (7.8.54); the
                // point of the operation is a fresh DID.
                if !self.ll.ext_adv.enabled || len != 0 || self.ll.ext_adv.data_len == 0 {
                    return HCI_INVALID_PARAMETERS;
                }
                self.roll_ext_did();
                return HCI_SUCCESS;
            }
            _ => None,
        };
        let Some(op) = op else {
            return HCI_INVALID_PARAMETERS;
        };
        // Only Complete/Unchanged may carry data while enabled (7.8.54).
        if self.ll.ext_adv.enabled && !matches!(op, DataOp::Complete) {
            return HCI_COMMAND_DISALLOWED;
        }
        // Any fragmenting operation needs at least one byte (7.8.54).
        if !matches!(op, DataOp::Complete) && len == 0 {
            return HCI_INVALID_PARAMETERS;
        }
        match self.ll.ext_adv.append_adv_data(op, &p[4..4 + len]) {
            Ok(()) => {}
            Err(_) => return HCI_MEMORY_CAPACITY_EXCEEDED,
        }
        // Complete or Last finalize what the scanner receives; even an empty
        // Complete is new data and must refresh the DID (4.4.2.11).
        if matches!(op, DataOp::Complete | DataOp::Last) {
            self.roll_ext_did();
        }
        HCI_SUCCESS
    }

    /// `LE Set Extended Scan Response Data`: this set is never scannable, so
    /// non-empty data is invalid and empty data is a discard (7.8.55).
    fn set_ext_scan_rsp_data(&mut self, p: &[u8]) -> u8 {
        if p.len() < 4 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[0] != 0 || !self.ll.ext_adv.configured {
            return HCI_UNKNOWN_ADV_IDENTIFIER;
        }
        let len = p[3] as usize;
        if len != p.len() - 4 {
            return HCI_INVALID_PARAMETERS;
        }
        if len != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        HCI_SUCCESS
    }

    /// `LE Set Extended Advertising Enable` (Core 7.8.56):
    /// enable(1) num_sets(1) [handle(1) duration(2) max_events(1)].
    fn set_ext_adv_enable(&mut self, p: &[u8]) -> u8 {
        if p.is_empty() {
            return HCI_INVALID_PARAMETERS;
        }
        if p[0] == 0 {
            if p.len() != 2 || p[1] != 0 {
                return HCI_INVALID_PARAMETERS;
            }
            self.ll.ext_adv.enabled = false;
            return HCI_SUCCESS;
        }
        if p.len() != 6 || p[1] != 1 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[2] != 0 || !self.ll.ext_adv.configured {
            return HCI_UNKNOWN_ADV_IDENTIFIER;
        }
        // Legacy and extended advertising are mutually exclusive.
        if self.ll.adv.enabled || self.dtm_active() {
            return HCI_COMMAND_DISALLOWED;
        }
        // A random own type needs a seeded address before going on air.
        if !self.ext_adv_address_available() {
            return HCI_INVALID_PARAMETERS;
        }
        self.sync_ext_adv_addr();
        let ext = &mut self.ll.ext_adv;
        ext.enabled = true;
        ext.duration_10ms = u16::from_le_bytes([p[3], p[4]]);
        ext.max_events = p[5];
        ext.events_done = 0;
        // The RF owner seeds the enable instant via `ext_adv_started`.
        ext.enabled_at_us = 0;
        HCI_SUCCESS
    }

    /// `LE Set Periodic Advertising Parameters` (Core 7.8.61):
    /// handle(1) interval_min(2) interval_max(2) properties(2).
    fn set_periodic_adv_params(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        if p[0] != 0 {
            return Err(HCI_UNKNOWN_ADV_IDENTIFIER);
        }
        if !self.ll.ext_adv.configured {
            return Err(HCI_UNKNOWN_ADV_IDENTIFIER);
        }
        if self.ll.periodic.enabled {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let min = le16_from(&p[1..]);
        let max = le16_from(&p[3..]);
        let properties = le16_from(&p[5..]);
        // Interval bounds are 7.5 ms..; only bit6 (Include TxPower) is defined
        // (bt-hci PeriodicAdvProps / Core 7.8.61).
        if min < 0x0006 || max < min || properties & !0x0040 != 0 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let periodic = &mut self.ll.periodic;
        periodic.configured = true;
        periodic.interval_slots = min;
        periodic.properties = properties;
        Ok(&[])
    }

    /// `LE Set Periodic Advertising Data` (Core 7.8.62):
    /// handle(1) operation(1) data_len(1) data.
    fn set_periodic_adv_data(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        if p[0] != 0 || !self.ll.periodic.configured {
            return Err(HCI_UNKNOWN_ADV_IDENTIFIER);
        }
        let len = usize::from(p[2]);
        if len != p.len() - 3 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let bytes = &p[3..3 + len];
        let op = match p[1] {
            0x00 => DataOp::Intermediate,
            0x01 => DataOp::First,
            0x02 => DataOp::Last,
            0x03 => DataOp::Complete,
            0x04 => {
                // Unchanged: enabled, no bytes, existing data.
                if !self.ll.periodic.enabled || !bytes.is_empty() || self.ll.periodic.data_len == 0
                {
                    return Err(HCI_INVALID_PARAMETERS);
                }
                self.roll_periodic_did();
                return Ok(&[]);
            }
            _ => return Err(HCI_INVALID_PARAMETERS),
        };
        if self.ll.periodic.enabled && !matches!(op, DataOp::Complete) {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        if !matches!(op, DataOp::Complete) && bytes.is_empty() {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if self.ll.periodic.append_periodic_data(op, bytes).is_err() {
            return Err(HCI_MEMORY_CAPACITY_EXCEEDED);
        }
        if matches!(op, DataOp::Complete | DataOp::Last) {
            self.roll_periodic_did();
        }
        Ok(&[])
    }

    /// Roll the periodic DID without repeating the previous value.
    fn roll_periodic_did(&mut self) {
        let previous = self.ll.periodic.did;
        for _ in 0..4 {
            let mut bytes = [0u8; 2];
            self.drbg.fill(&mut bytes);
            let candidate = u16::from_le_bytes(bytes) & 0x0fff;
            if candidate != previous {
                self.ll.periodic.did = candidate;
                return;
            }
        }
        self.ll.periodic.did = (previous.wrapping_add(1)) & 0x0fff;
    }

    /// `LE Set Periodic Advertising Enable` (Core 7.8.63): enable(1) handle(1).
    fn set_periodic_adv_enable(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        if p[1] != 0 || !self.ll.ext_adv.configured || !self.ll.periodic.configured {
            return Err(HCI_UNKNOWN_ADV_IDENTIFIER);
        }
        // Bit 0 = Enable, bit 1 = IncludeADI; bits 2..7 RFU. Bit 1 without bit 0 is invalid.
        if p[0] > 0x03 || p[0] == 0x02 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if p[0] == 0 {
            self.ll.periodic.enabled = false;
            return Ok(&[]);
        }
        if !self.ll.ext_adv.enabled || self.dtm_active() {
            // Periodic advertising rides on an enabled extended set.
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let (sid, did, own_addr, random_addr) = (
            self.ll.ext_adv.adv_sid,
            self.ll.ext_adv.did,
            self.ll.ext_adv.own_addr,
            self.ll.ext_adv.random_addr,
        );
        let periodic = &mut self.ll.periodic;
        periodic.adv_sid = sid;
        periodic.did = did;
        periodic.include_adi = p[0] & 0x02 != 0;
        periodic.own_addr = own_addr;
        periodic.random_addr = random_addr;
        periodic.event_counter = 0;
        periodic.enabled = true;
        Ok(&[])
    }

    /// `LE Periodic Advertising Create Sync` (Core 7.8.67).
    fn create_sync(&mut self, p: &[u8]) -> u8 {
        let options = p[0];
        if options & !0x07 != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        if options & 0x04 != 0 {
            // Periodic duplicate filtering is not implemented.
            return HCI_UNSUPPORTED_FEATURE;
        }
        if options & 0x01 != 0 {
            // Sync to the periodic advertiser list; it must not be empty.
            if self.periodic_list_count() == 0 {
                return HCI_UNKNOWN_ADV_IDENTIFIER;
            }
        } else if p[1] > 0x0f || p[2] > 1 {
            return HCI_INVALID_PARAMETERS;
        }
        let skip = le16_from(&p[9..]);
        if skip > 0x01f3 {
            return HCI_INVALID_PARAMETERS;
        }
        let timeout = le16_from(&p[11..]);
        if !(0x000a..=0x4000).contains(&timeout) {
            return HCI_INVALID_PARAMETERS;
        }
        if p[13] & !0x1f != 0 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[13] != 0 {
            // No CTE transmitter or receiver on these targets.
            return HCI_UNSUPPORTED_FEATURE;
        }
        if self.sync.is_some() || self.create_sync.is_some() || self.dtm_active() {
            return HCI_COMMAND_DISALLOWED;
        }
        // A still-pending Established/Lost must reach the Host before a new
        // Create Sync can start, otherwise event order collapses under load.
        if self.pending_sync_meta.iter().any(|slot| slot.is_some()) {
            return HCI_COMMAND_DISALLOWED;
        }
        let mut addr = [0u8; 6];
        addr.copy_from_slice(&p[3..9]);
        self.create_sync = Some(CreateSyncRequest {
            options,
            adv_sid: p[1],
            addr_kind: p[2],
            addr,
            skip,
            timeout_10ms: timeout,
        });
        HCI_SUCCESS
    }

    /// `LE Periodic Advertising Create Sync Cancel` (Core 7.8.68).
    fn cancel_sync(&mut self) -> Result<&'static [u8], u8> {
        let Some(request) = self.create_sync.take() else {
            return Err(HCI_COMMAND_DISALLOWED);
        };
        let _ = self.sync_established(HCI_OPERATION_CANCELLED_BY_HOST, 0, &request, 0, 0, 0, None);
        Ok(&[])
    }

    /// `LE Periodic Advertising Terminate Sync`.
    fn terminate_sync(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        let handle = le16_from(p);
        match self.sync {
            Some(sync) if sync.handle == handle => {
                self.sync = None;
                Ok(&[])
            }
            _ => Err(HCI_UNKNOWN_CONNECTION),
        }
    }

    fn periodic_list_busy(&self) -> bool {
        self.create_sync
            .is_some_and(|request| request.options & 0x01 != 0)
    }

    fn periodic_list_count(&self) -> usize {
        self.periodic_list.iter().filter(|e| e.used).count()
    }

    fn periodic_list_index(&self, p: &[u8]) -> Option<usize> {
        self.periodic_list.iter().position(|e| {
            e.used && e.addr_kind == p[0] && e.addr[..] == p[1..7] && e.adv_sid == p[7]
        })
    }

    /// `LE Add Device To Periodic Advertiser List`.
    fn add_periodic_list(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        if self.periodic_list_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        if p[0] > 1 || p[7] > 0x0f {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if self.periodic_list_index(p).is_some() {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let Some(entry) = self.periodic_list.iter_mut().find(|e| !e.used) else {
            return Err(HCI_MEMORY_CAPACITY_EXCEEDED);
        };
        entry.used = true;
        entry.addr_kind = p[0];
        entry.addr.copy_from_slice(&p[1..7]);
        entry.adv_sid = p[7];
        Ok(&[])
    }

    /// `LE Remove Device From Periodic Advertiser List`.
    fn remove_periodic_list(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        if self.periodic_list_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        if p[0] > 1 || p[7] > 0x0f {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let Some(index) = self.periodic_list_index(p) else {
            return Err(HCI_UNKNOWN_ADV_IDENTIFIER);
        };
        self.periodic_list[index] = PeriodicListEntry::default();
        Ok(&[])
    }

    /// `LE Clear Periodic Advertiser List`.
    fn clear_periodic_list(&mut self) -> Result<&'static [u8], u8> {
        if self.periodic_list_busy() {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        self.periodic_list = [PeriodicListEntry::default(); PERIODIC_LIST_MAX];
        Ok(&[])
    }

    /// `LE Set Periodic Advertising Receive Enable`: handle(2) enable(1).
    fn set_sync_receive_enable(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
        let handle = le16_from(p);
        if p[2] & !0x03 != 0 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        if p[2] & 0x02 != 0 {
            // Periodic duplicate filtering is not implemented.
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        match self.sync {
            Some(sync) if sync.handle == handle => {
                self.sync_receive_enabled = p[2] & 0x01 != 0;
                Ok(&[])
            }
            _ => Err(HCI_UNKNOWN_CONNECTION),
        }
    }

    /// `LE Remove Advertising Set`.
    fn remove_adv_set(&mut self, p: &[u8]) -> u8 {
        if p.len() != 1 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[0] != 0 || !self.ll.ext_adv.configured {
            return HCI_UNKNOWN_ADV_IDENTIFIER;
        }
        if self.ll.ext_adv.enabled || self.ll.periodic.enabled {
            return HCI_COMMAND_DISALLOWED;
        }
        self.ll.ext_adv = crate::ll::adv::ExtAdvState::default();
        self.ll.periodic = crate::ll::adv::PeriodicAdvState::default();
        HCI_SUCCESS
    }

    /// `LE Clear Advertising Sets`: refused while any set is enabled.
    fn clear_adv_sets(&mut self, p: &[u8]) -> u8 {
        if !p.is_empty() {
            return HCI_INVALID_PARAMETERS;
        }
        if self.ll.ext_adv.enabled || self.ll.periodic.enabled {
            return HCI_COMMAND_DISALLOWED;
        }
        self.ll.ext_adv = crate::ll::adv::ExtAdvState::default();
        self.ll.periodic = crate::ll::adv::PeriodicAdvState::default();
        HCI_SUCCESS
    }

    /// `LE Set Advertising Set Random Address`: handle(1) addr(6).
    fn set_adv_set_random_addr(&mut self, p: &[u8]) -> u8 {
        if p.len() != 7 {
            return HCI_INVALID_PARAMETERS;
        }
        if p[0] != 0 {
            return HCI_UNKNOWN_ADV_IDENTIFIER;
        }
        // This writes the shared random address that scanning and initiating
        // resolve; refuse while those roles own it (§7.8.4 spirit).
        if self.scan.enabled || self.ext_scan.enabled || self.pending_connect.is_some() {
            return HCI_COMMAND_DISALLOWED;
        }
        self.random_addr = Some([p[1], p[2], p[3], p[4], p[5], p[6]]);
        // A live set picks the new address up immediately (Core 7.8.52).
        if self.ll.ext_adv.enabled {
            self.sync_ext_adv_addr();
        }
        HCI_SUCCESS
    }

    /// Seed the enable instant for the extended-advertising duration
    /// countdown; the RF owner calls this once when the set turns enabled.
    pub fn ext_adv_started(&mut self, now_us: u32) {
        self.ll.ext_adv.enabled_at_us = now_us;
    }

    /// Record a completed extended advertising event; true when the set
    /// terminated (duration or event cap reached) and was disabled. The
    /// `LE Advertising Set Terminated` event follows on termination.
    pub fn ext_adv_round_done(&mut self, now_us: u32) -> bool {
        let ext = &mut self.ll.ext_adv;
        if !ext.round_done(now_us) {
            return false;
        }
        // The event cap wins when both expire together.
        let capped = ext.max_events != 0 && ext.events_done >= u32::from(ext.max_events);
        let status = if capped {
            HCI_LIMIT_REACHED
        } else {
            HCI_ADVERTISING_TIMEOUT
        };
        let num_completed = if ext.max_events != 0 {
            ext.events_done as u8
        } else {
            0
        };
        ext.enabled = false;
        if self.bridge.le_event_enabled(0x12) {
            // Subevent 0x12: Status, Adv_Handle, Connection_Handle(2),
            // Num_Completed_Extended_Advertising_Events (7.7.65.18).
            let params = [0x12u8, status, 0, 0, 0, num_completed];
            let _ = self.bridge.try_push_event(event_packet(0x3e, &params));
        }
        true
    }

    fn enable_encryption(&mut self, params: &[u8]) -> u8 {
        // Connection_Handle 2 + Random_Number 8 + Encrypted_Diversifier 2 +
        // Long_Term_Key 16 = 28 octets (Core 5.4 Vol 4 Part E §7.8.24).
        if params.len() != 28 {
            return HCI_INVALID_PARAMETERS;
        }
        let handle = le16_from(params);
        let Some(key) = self.live_key(handle) else {
            return HCI_UNKNOWN_CONNECTION;
        };
        let bridge = self.bridge_slot(key.slot);
        if bridge.is_disconnecting() {
            return HCI_UNKNOWN_CONNECTION;
        }
        // Only the Central starts encryption; a Peripheral waits for
        // LL_ENC_REQ and raises LE LTK Request instead.
        if bridge.role() != Some(crate::ll::Role::Central) {
            return HCI_COMMAND_DISALLOWED;
        }
        // A request already queued for this link must not be silently
        // replaced; a stale one from an earlier generation is overwritten.
        let slot = usize::from(key.slot);
        if self.pending_encryption[slot].is_some_and(|(tagged, _)| tagged == key) {
            return HCI_COMMAND_DISALLOWED;
        }
        let mut rand = [0u8; 8];
        rand.copy_from_slice(&params[2..10]);
        let mut ltk = [0u8; 16];
        ltk.copy_from_slice(&params[12..28]);
        self.pending_encryption[slot] = Some((
            key,
            EnableEncryption {
                handle,
                rand,
                ediv: u16::from_le_bytes([params[10], params[11]]),
                ltk,
            },
        ));
        HCI_SUCCESS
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

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use bt_hci::transport::PacketKind;

    /// Global HCI channels are shared; serialize tests that touch them.
    fn test_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::hci::test_lock::lock()
    }

    fn inject_cmd(opcode: u16, params: &[u8]) {
        assert!(
            params.len() <= transport::HCI_PACKET_CAPACITY.saturating_sub(3),
            "HCI command exceeds packet capacity"
        );
        let mut bytes = [0u8; transport::HCI_PACKET_CAPACITY];
        bytes[0..2].copy_from_slice(&opcode.to_le_bytes());
        bytes[2] = params.len() as u8;
        bytes[3..3 + params.len()].copy_from_slice(params);
        let packet = Packet::from_bytes(PacketKind::Cmd, &bytes[..3 + params.len()]).unwrap();
        transport::try_send_host_packet(packet).unwrap();
    }

    fn expect_command_complete(opcode: u16, status: u8, return_data: &[u8]) {
        let packet = transport::try_receive_controller_packet().expect("missing CC");
        assert_eq!(packet.kind, PacketKind::Event);
        let payload = packet.payload();
        assert_eq!(payload[0], 0x0e);
        assert_eq!(payload[1] as usize, 4 + return_data.len());
        assert_eq!(payload[2], 1);
        assert_eq!(u16::from_le_bytes([payload[3], payload[4]]), opcode);
        assert_eq!(payload[5], status);
        assert_eq!(&payload[6..6 + return_data.len()], return_data);
    }

    #[test]
    fn set_random_addr_survives_reset() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let addr = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];
        runner.set_random_addr(addr);

        pollster::block_on(async {
            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        });

        assert_eq!(runner.ll.adv.own_addr, addr);
        assert!(runner.ll.adv.random_addr);
    }

    #[test]
    fn reset_and_read_bd_addr_roundtrip() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_bd_addr([1, 2, 3, 4, 5, 6]);

        pollster::block_on(async {
            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);

            inject_cmd(0x1009, &[]);
            runner.serve_one().await;
            expect_command_complete(0x1009, HCI_SUCCESS, &[1, 2, 3, 4, 5, 6]);
        });
    }

    #[test]
    fn reset_keeps_configured_advertising_chsel() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.ll.adv.chsel = true;
        runner.finish_reset();
        // The Host resets the controller before it advertises. ChSel is a
        // controller capability, so Reset must not silently select CSA #1.
        assert!(runner.ll.adv.chsel);
        transport::drain_channels_for_test();
    }

    #[test]
    fn le_set_adv_data_builds_pdu() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            // Random address + params + AdvData + enable.
            inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01]);
            runner.serve_one().await;
            expect_command_complete(0x2005, HCI_SUCCESS, &[]);

            let mut params = [0u8; 15];
            params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes()); // 100 ms
            params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
            params[4] = 0; // ADV_IND
            params[5] = 1; // random own
            params[13] = 0x07; // 37/38/39
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_SUCCESS, &[]);

            let mut adv = [0u8; 32];
            adv[0] = 3;
            adv[1..4].copy_from_slice(&[0x02, 0x01, 0x06]);
            inject_cmd(0x2008, &adv);
            runner.serve_one().await;
            expect_command_complete(0x2008, HCI_SUCCESS, &[]);

            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);

            assert!(runner.adv_enabled());
            let mut chs = [0u8; 3];
            let mut n = 0;
            for ch in runner.adv_channels() {
                chs[n] = ch;
                n += 1;
            }
            assert_eq!(&chs[..n], &[37, 38, 39]);
            let mut pdu = [0u8; 40];
            let n = runner.build_adv_pdu(&mut pdu).unwrap();
            assert_eq!(n, 2 + 6 + 3);
            assert_eq!(pdu[0], 0x40);
            assert_eq!(&pdu[2..8], &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01]);
            assert_eq!(&pdu[8..11], &[0x02, 0x01, 0x06]);
        });
    }

    /// Valid 0x2036 parameters: set 0, non-connectable, 1M primary, 2M AUX.
    fn ext_adv_params_bytes(own_type: u8) -> [u8; 25] {
        let mut p = [0u8; 25];
        p[3..6].copy_from_slice(&[0x20, 0, 0]); // min interval (u24)
        p[6..9].copy_from_slice(&[0x30, 0, 0]); // max interval
        p[9] = 0x07; // channel map
        p[10] = own_type;
        p[19] = 0x7f; // tx power
        p[20] = 0x01; // primary 1M
        p[22] = 0x02; // secondary 2M
        p[23] = 0x01; // SID
        p
    }

    #[test]
    fn ext_adv_params_validate_fields_and_echo_tx_power() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let params = ext_adv_params_bytes(0);

        pollster::block_on(async {
            let mut p = params;
            p[0] = 1;
            inject_cmd(0x2036, &p);
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2036, &params[..24]);
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_INVALID_PARAMETERS, &[]);

            for (index, value, status) in [
                (1, 0x01, HCI_INVALID_PARAMETERS),   // connectable property
                (3, 0x10, HCI_UNSUPPORTED_FEATURE),  // min below 0x20
                (9, 0x08, HCI_INVALID_PARAMETERS),   // bad channel map
                (10, 0x04, HCI_INVALID_PARAMETERS),  // own address type
                (11, 0x01, HCI_INVALID_PARAMETERS),  // directed peer type
                (18, 0x01, HCI_INVALID_PARAMETERS),  // filter policy
                (20, 0x03, HCI_UNSUPPORTED_FEATURE), // Coded primary
                (22, 0x03, HCI_UNSUPPORTED_FEATURE), // Coded secondary
                (23, 0x10, HCI_INVALID_PARAMETERS),  // SID range
                (24, 0x01, HCI_INVALID_PARAMETERS),  // scan notification
            ] {
                let mut p = params;
                p[index] = value;
                inject_cmd(0x2036, &p);
                runner.serve_one().await;
                expect_command_complete(0x2036, status, &[]);
            }
            let mut p = params;
            p[6..9].copy_from_slice(&[0x00, 0x50, 0x00]); // max 0x5000
            inject_cmd(0x2036, &p);
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_UNSUPPORTED_FEATURE, &[]);

            // Success echoes the requested tx power.
            inject_cmd(0x2036, &params);
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

            // Parameters are immutable while the set is enabled.
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
            inject_cmd(0x2036, &params);
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn ext_adv_data_operations_overflow_and_did_rotation() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            // Before configuration the set does not exist.
            inject_cmd(0x2037, &[0, 3, 0, 2, 0xAA, 0xBB]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

            // Declared length must match the payload.
            inject_cmd(0x2037, &[0, 3, 0, 3, 0xAA, 0xBB]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

            // Unknown operation, and fragments without bytes.
            inject_cmd(0x2037, &[0, 5, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2037, &[0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

            // Complete stores the fragment and rolls the DID (4.4.2.11).
            let did_before = runner.ll.ext_adv.did;
            inject_cmd(0x2037, &[0, 3, 0, 2, 0xAA, 0xBB]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_SUCCESS, &[]);
            assert_eq!(runner.ll.ext_adv.data_len, 2);
            assert_ne!(runner.ll.ext_adv.did, did_before);

            // 240 + 6 exceeds the single-AUX limit of 245. Fragment when one
            // HCI command cannot carry 240 data octets.
            let max_chunk = transport::HCI_PACKET_CAPACITY.saturating_sub(7);
            if 240 <= max_chunk {
                let mut big = std::vec![0u8; 244];
                big[0] = 0;
                big[1] = 3;
                big[2] = 0;
                big[3] = 240;
                inject_cmd(0x2037, &big);
                runner.serve_one().await;
                expect_command_complete(0x2037, HCI_SUCCESS, &[]);
            } else {
                let mut remaining = 240usize;
                let mut first = true;
                while remaining > 0 {
                    let chunk = remaining.min(max_chunk);
                    remaining -= chunk;
                    let mut frag = std::vec![0u8; 4 + chunk];
                    frag[0] = 0;
                    frag[1] = if first {
                        0x01
                    } else if remaining == 0 {
                        0x02
                    } else {
                        0x00
                    };
                    frag[3] = chunk as u8;
                    inject_cmd(0x2037, &frag);
                    runner.serve_one().await;
                    expect_command_complete(0x2037, HCI_SUCCESS, &[]);
                    first = false;
                }
            }
            inject_cmd(0x2037, &[0, 0, 0, 6, 1, 2, 3, 4, 5, 6]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
            assert_eq!(runner.ll.ext_adv.data_len, 240);

            // Unchanged requires the set to be enabled.
            inject_cmd(0x2037, &[0, 4, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);

            // First/Intermediate/Last would change on-air content mid-flight.
            inject_cmd(0x2037, &[0, 1, 0, 1, 0xAA]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2037, &[0, 0, 0, 1, 0xAA]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2037, &[0, 2, 0, 1, 0xAA]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_COMMAND_DISALLOWED, &[]);

            // Unchanged keeps the data and only refreshes the DID.
            let data_len = runner.ll.ext_adv.data_len;
            let did = runner.ll.ext_adv.did;
            inject_cmd(0x2037, &[0, 4, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_SUCCESS, &[]);
            assert_eq!(runner.ll.ext_adv.data_len, data_len);
            assert_ne!(runner.ll.ext_adv.did, did);

            // An empty Complete is still new data: it clears and rolls the DID.
            let did = runner.ll.ext_adv.did;
            inject_cmd(0x2037, &[0, 3, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_SUCCESS, &[]);
            assert_eq!(runner.ll.ext_adv.data_len, 0);
            assert_ne!(runner.ll.ext_adv.did, did);
        });
    }

    #[test]
    fn ext_adv_scan_rsp_data_accepts_only_empty() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x2038, &[0, 3, 0, 1, 0xAA]);
            runner.serve_one().await;
            expect_command_complete(0x2038, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

            inject_cmd(0x2038, &[0, 3, 0, 1, 0xAA]);
            runner.serve_one().await;
            expect_command_complete(0x2038, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x2038, &[0, 3, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2038, HCI_SUCCESS, &[]);

            inject_cmd(0x2038, &[0, 3]);
            runner.serve_one().await;
            expect_command_complete(0x2038, HCI_INVALID_PARAMETERS, &[]);
        });
    }

    #[test]
    fn ext_adv_enable_guards_legacy_interlock_and_resolves_address() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let addr = [0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x01];

        pollster::block_on(async {
            // Enable before configuration.
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            // A random own type cannot go on air without a seeded address.
            inject_cmd(0x2036, &ext_adv_params_bytes(1));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);

            // Random address: handle 0 only.
            let mut p = [1u8, 0, 0, 0, 0, 0, 0];
            p[0] = 1;
            inject_cmd(0x2035, &p);
            runner.serve_one().await;
            expect_command_complete(0x2035, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
            let mut p = [0u8, 0, 0, 0, 0, 0, 0];
            p[1..7].copy_from_slice(&addr);
            inject_cmd(0x2035, &p);
            runner.serve_one().await;
            expect_command_complete(0x2035, HCI_SUCCESS, &[]);

            inject_cmd(0x2036, &ext_adv_params_bytes(1));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

            // One set only; enable form must be [enable, 1, handle, dur(2), max].
            inject_cmd(0x2039, &[1, 2, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2039, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2039, &[1, 1, 1, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
            assert!(runner.ll.ext_adv.enabled);
            assert_eq!(runner.ll.ext_adv.own_addr, addr);
            assert!(runner.ll.ext_adv.random_addr);

            // Legacy and extended advertising are mutually exclusive.
            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2039, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);

            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x200a, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);
        });
    }

    #[test]
    fn ext_adv_read_caps_remove_clear_and_reset_lifecycle() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x203a, &[]);
            runner.serve_one().await;
            expect_command_complete(0x203a, HCI_SUCCESS, &(245u16).to_le_bytes());
            inject_cmd(0x203b, &[]);
            runner.serve_one().await;
            expect_command_complete(0x203b, HCI_SUCCESS, &[1]);

            // Remove/Clear on an unconfigured set.
            inject_cmd(0x203c, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x203c, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);

            inject_cmd(0x203c, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x203c, HCI_SUCCESS, &[]);
            assert!(!runner.ll.ext_adv.configured);

            // Remove also retires the unknown handle for later commands.
            inject_cmd(0x2037, &[0, 3, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);

            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);

            // Enabled sets refuse Remove and Clear (Core 7.8.57/7.8.60).
            inject_cmd(0x203c, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x203c, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x203d, &[]);
            runner.serve_one().await;
            expect_command_complete(0x203d, HCI_COMMAND_DISALLOWED, &[]);

            inject_cmd(0x2039, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
            inject_cmd(0x203d, &[]);
            runner.serve_one().await;
            expect_command_complete(0x203d, HCI_SUCCESS, &[]);
            assert!(!runner.ll.ext_adv.configured);

            // Reset retires the set too (Core 7.8.60 note).
            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
            inject_cmd(0x2037, &[0, 3, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2037, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        });
    }

    #[test]
    fn ext_adv_terminated_event_reports_duration_limit_and_cap() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // Subevent 0x12 rides the LE meta event: mask bit 17.
        runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 17));

        pollster::block_on(async {
            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            // Duration 1 x 10 ms, no event cap.
            inject_cmd(0x2039, &[1, 1, 0, 1, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        });

        runner.ext_adv_started(1_000);
        assert!(!runner.ext_adv_round_done(1_000 + 9_999));
        assert!(transport::try_receive_controller_packet().is_none());
        assert!(runner.ext_adv_round_done(1_000 + 10_000));
        assert!(!runner.ll.ext_adv.enabled);
        // The Terminated event rides the bridge queue until a pump.
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(
            &event.payload()[..8],
            &[0x3e, 6, 0x12, HCI_ADVERTISING_TIMEOUT, 0, 0, 0, 0]
        );

        pollster::block_on(async {
            // Three-event cap, unlimited duration.
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 3]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        });
        runner.ext_adv_started(0);
        assert!(!runner.ext_adv_round_done(1));
        assert!(!runner.ext_adv_round_done(1));
        assert!(runner.ext_adv_round_done(1));
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(
            &event.payload()[..8],
            &[0x3e, 6, 0x12, HCI_LIMIT_REACHED, 0, 0, 0, 3]
        );

        // The cap wins when both limits expire together.
        pollster::block_on(async {
            inject_cmd(0x2039, &[1, 1, 0, 1, 0, 1]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        });
        runner.ext_adv_started(0);
        assert!(runner.ext_adv_round_done(0));
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(
            &event.payload()[..8],
            &[0x3e, 6, 0x12, HCI_LIMIT_REACHED, 0, 0, 0, 1]
        );

        // Without the LE meta mask bit the event is suppressed.
        runner.bridge.set_masks(u64::MAX, 0x1f);
        pollster::block_on(async {
            inject_cmd(0x2039, &[1, 1, 0, 1, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
        });
        runner.ext_adv_started(0);
        assert!(runner.ext_adv_round_done(10_000));
        assert!(!runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());
    }

    fn connection_info() -> super::super::connection::ConnectionInfo {
        super::super::connection::ConnectionInfo {
            handle: 1,
            role: crate::ll::Role::Peripheral,
            peer_address_type: 1,
            peer_address: [1, 2, 3, 4, 5, 0xc6],
            interval: 24,
            latency: 0,
            supervision_timeout: 200,
            master_clock_accuracy: 0,
            peer_rpa: None,
            local_rpa: None,
            peer_identity: None,
        }
    }

    fn acl(handle: u16, pb: u16, data: &[u8]) -> Packet {
        assert!(4 + data.len() <= transport::HCI_PACKET_CAPACITY);
        let mut packet = Packet::empty(PacketKind::AclData);
        packet.bytes[..2].copy_from_slice(&(handle | (pb << 12)).to_le_bytes());
        packet.bytes[2..4].copy_from_slice(&(data.len() as u16).to_le_bytes());
        packet.bytes[4..4 + data.len()].copy_from_slice(data);
        packet.len = data.len() + 4;
        packet
    }

    fn open(runner: &mut SoftRunner) {
        runner.bridge.connected(connection_info()).unwrap();
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(&event.payload()[..3], &[0x3e, 19, 1]);
        assert_eq!(&event.payload()[4..8], &[1, 0, 1, 1]);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn acl_five_real_slots_and_more_than_five_credit_cycles() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        for cycle in 0..4 {
            for n in 0..5 {
                runner
                    .bridge
                    .enqueue_tx(&acl(1, n % 2, &[cycle as u8; 251]))
                    .unwrap();
            }
            assert_eq!(
                runner.bridge.enqueue_tx(&acl(1, 0, &[0])),
                Err(BridgeError::Full)
            );
            let mut tags = [None; 5];
            for (n, tag) in tags.iter_mut().enumerate() {
                let tx = runner.bridge.take_tx_acl().unwrap();
                assert_eq!(tx.llid, if n % 2 == 0 { 2 } else { 1 });
                assert_eq!(tx.len, 251);
                assert_eq!(&tx.bytes[..tx.len], &[cycle as u8; 251]);
                *tag = Some(tx.tag);
            }
            assert!(runner.bridge.take_tx_acl().is_none());
            assert_eq!(
                runner.bridge.enqueue_tx(&acl(1, 0, &[0])),
                Err(BridgeError::Full)
            );
            assert!(transport::try_receive_controller_packet().is_none());
            for tag in tags.into_iter().flatten() {
                assert!(runner.bridge.ack_tx(tag));
                assert!(!runner.bridge.ack_tx(tag));
            }
            assert!(runner.pump_once());
            assert_eq!(
                transport::try_receive_controller_packet()
                    .unwrap()
                    .payload(),
                &[0x13, 5, 1, 1, 0, 5, 0]
            );
            assert!(!runner.pump_once());
        }
    }

    #[test]
    fn acl_validates_handle_pb_bc_and_the_251_byte_limit() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        assert_eq!(
            runner.bridge.enqueue_tx(&acl(1, 0, &[1])),
            Err(BridgeError::NotConnected)
        );
        open(&mut runner);
        for packet in [
            acl(2, 0, &[1]),
            acl(1, 2, &[1]),
            acl(1, 3, &[1]),
            acl(0x4001, 0, &[1]),
        ] {
            assert_eq!(
                runner.bridge.enqueue_tx(&packet),
                Err(BridgeError::InvalidPacket)
            );
        }
        // A claimed payload one octet past the transport ceiling cannot fit.
        const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
        let mut oversized = acl(1, 0, &[1; MAX_PAYLOAD]);
        oversized.bytes[2..4].copy_from_slice(&((MAX_PAYLOAD as u16) + 1).to_le_bytes());
        assert_eq!(
            runner.bridge.enqueue_tx(&oversized),
            Err(BridgeError::InvalidPacket)
        );
        let mut truncated = acl(1, 0, &[1, 2]);
        truncated.len -= 1;
        assert_eq!(
            runner.bridge.enqueue_tx(&truncated),
            Err(BridgeError::InvalidPacket)
        );
        assert!(runner
            .bridge
            .enqueue_tx(&acl(1, 0, &[1; MAX_PAYLOAD]))
            .is_ok());
    }

    #[test]
    fn refused_host_acl_is_counted_and_returns_its_credit() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        assert_eq!(runner.bridge.tx_rejected(), 0);

        // Data_Total_Length one past the advertised buffer: the Host still
        // spent a credit, so the controller must hand it back.
        const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
        let mut oversized = acl(1, 0, &[1; MAX_PAYLOAD]);
        oversized.bytes[2..4].copy_from_slice(&((MAX_PAYLOAD as u16) + 1).to_le_bytes());
        transport::try_send_host_packet(oversized).unwrap();
        for _ in 0..4 {
            runner.pump_once();
        }
        assert_eq!(runner.bridge.tx_rejected(), 1);
        assert!(runner.bridge.take_tx_acl().is_none());
        assert_eq!(
            transport::try_receive_controller_packet()
                .expect("refused ACL owes Number Of Completed Packets")
                .payload(),
            &[0x13, 5, 1, 1, 0, 1, 0]
        );

        // A malformed packet on the live handle gets the same treatment.
        transport::try_send_host_packet(acl(1, 3, &[1])).unwrap();
        for _ in 0..4 {
            runner.pump_once();
        }
        assert_eq!(runner.bridge.tx_rejected(), 2);
        assert_eq!(
            transport::try_receive_controller_packet()
                .expect("refused ACL owes Number Of Completed Packets")
                .payload(),
            &[0x13, 5, 1, 1, 0, 1, 0]
        );

        // The returned credit lets the Host keep sending.
        transport::try_send_host_packet(acl(1, 0, &[7; MAX_PAYLOAD])).unwrap();
        for _ in 0..4 {
            runner.pump_once();
        }
        let tx = runner.bridge.take_tx_acl().expect("legal ACL accepted");
        assert_eq!(tx.len, MAX_PAYLOAD);
        assert!(runner.bridge.ack_tx(tx.tag));
    }

    #[test]
    fn rx_acl_longer_than_one_hci_packet_is_not_acknowledged() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        const MAX_PAYLOAD: usize = transport::HCI_PACKET_CAPACITY - 4;
        // `can_receive_acl` gates the LL ACK, so it must refuse what
        // `receive_acl` would drop.
        assert!(!runner.bridge.can_receive_acl(2, MAX_PAYLOAD + 1));
        // The pre-fix bound (251) sat above the 128-byte transport's 124.
        assert_eq!(
            runner.bridge.can_receive_acl(2, 251),
            transport::HCI_PACKET_CAPACITY >= 4 + 251
        );
        assert_eq!(
            runner
                .bridge
                .receive_acl(2, &std::vec![0x5a; MAX_PAYLOAD + 1]),
            Err(BridgeError::InvalidPacket)
        );
        assert!(runner.bridge.can_receive_acl(2, MAX_PAYLOAD));
        runner
            .bridge
            .receive_acl(2, &std::vec![0x5a; MAX_PAYLOAD])
            .unwrap();
    }

    #[test]
    fn host_reads_buffer_size_and_features() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_le_features([1, 0, 0, 0, 0, 0, 0, 0]);

        pollster::block_on(async {
            inject_cmd(0x2002, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2002,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    ACL_CREDITS,
                ],
            );

            inject_cmd(0x2003, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2003, HCI_SUCCESS, &[1, 0, 0, 0, 0, 0, 0, 0]);
        });
    }

    #[test]
    fn dle_commands_report_the_maximum_and_store_the_suggestion() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x202f, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x202f,
                HCI_SUCCESS,
                &[0xf7, 0, 0x48, 0x08, 0xf7, 0, 0x48, 0x08],
            );

            inject_cmd(0x2060, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2060,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    ACL_CREDITS,
                    0,
                    0,
                    0,
                ],
            );

            inject_cmd(0x2023, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2023, HCI_SUCCESS, &[27, 0, 0x48, 0x01]);

            assert_eq!(runner.suggested_data_length_explicit(), None);
            inject_cmd(0x2024, &[0xf7, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2024, HCI_SUCCESS, &[]);
            assert_eq!(runner.suggested_data_length(), (247, 2120));
            assert_eq!(runner.suggested_data_length_explicit(), Some((247, 2120)));

            // 251 octets / 2120 us is wire-valid even though this controller
            // negotiates 247: the suggestion is stored and clamped when a
            // session applies it.
            inject_cmd(0x2024, &[0xfb, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2024, HCI_SUCCESS, &[]);
            assert_eq!(runner.suggested_data_length_explicit(), Some((251, 2120)));
            assert_eq!(runner.suggested_data_length(), (251, 2120));
            // Outside the wire-valid range is still rejected.
            inject_cmd(0x2024, &[0x1a, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2024, HCI_INVALID_PARAMETERS, &[]);
            assert_eq!(runner.suggested_data_length(), (251, 2120));
            inject_cmd(0x2024, &[0xfb, 0, 0x47, 0x01]);
            runner.serve_one().await;
            expect_command_complete(0x2024, HCI_INVALID_PARAMETERS, &[]);
        });
    }

    #[test]
    fn le_set_data_length_queues_a_request_for_a_live_handle() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        pollster::block_on(async {
            inject_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2022, HCI_SUCCESS, &[1, 0]);

            // A second command must not overwrite the queued request.
            inject_cmd(0x2022, &[1, 0, 0x40, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2022, HCI_COMMAND_DISALLOWED, &[1, 0]);

            assert_eq!(runner.take_data_length_request(), Some((247, 2120)));
            assert_eq!(runner.take_data_length_request(), None);

            // Unknown handle.
            inject_cmd(0x2022, &[0xfe, 0x0f, 0xf7, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2022, HCI_UNKNOWN_CONNECTION, &[0xfe, 0x0f]);

            // Out-of-range octets.
            inject_cmd(0x2022, &[1, 0, 0x1a, 0, 0x48, 0x08]);
            runner.serve_one().await;
            expect_command_complete(0x2022, HCI_INVALID_PARAMETERS, &[1, 0]);
            assert_eq!(runner.take_data_length_request(), None);
        });
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn data_length_requests_are_taken_per_link() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);

        inject_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08]);
        assert!(runner.pump_once());
        expect_command_complete(0x2022, HCI_SUCCESS, &[1, 0]);
        inject_cmd(0x2022, &[2, 0, 0xfa, 0, 0x40, 0x06]);
        assert!(runner.pump_once());
        expect_command_complete(0x2022, HCI_SUCCESS, &[2, 0]);

        // Each link keeps its own request; the N=1 entry is slot 0 only.
        assert_eq!(runner.take_data_length_request_on(1), Some((250, 1600)));
        assert_eq!(runner.take_data_length_request(), Some((247, 2120)));
        assert_eq!(runner.take_data_length_request_on(1), None);
        assert_eq!(runner.take_data_length_request_on(5), None);
    }

    #[test]
    fn resolving_list_commands_track_real_entries() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        let mut add = [0u8; 39];
        add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        add[7..23].fill(0x11);
        add[23..39].fill(0x22);

        pollster::block_on(async {
            inject_cmd(0x202a, &[]);
            runner.serve_one().await;
            expect_command_complete(0x202a, HCI_SUCCESS, &[8]);

            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            assert_eq!(runner.privacy_stats().list_len, 1);

            // Same four parameters: idempotent.
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            assert_eq!(runner.privacy_stats().list_len, 1);

            let mut mode = [0u8; 8];
            mode[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
            mode[7] = 1;
            inject_cmd(0x204e, &mode);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_SUCCESS, &[]);
            mode[7] = 2;
            inject_cmd(0x204e, &mode);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_INVALID_PARAMETERS, &[]);
            mode[1] = 9;
            mode[7] = 0;
            inject_cmd(0x204e, &mode);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_UNKNOWN_CONNECTION, &[]);

            // RPA timeout is in seconds: 16 is the minimum, 0 is invalid.
            inject_cmd(0x202e, &[0x10, 0x00]);
            runner.serve_one().await;
            expect_command_complete(0x202e, HCI_SUCCESS, &[]);
            inject_cmd(0x202e, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x202e, HCI_INVALID_PARAMETERS, &[]);

            let mut remove = [0u8; 7];
            remove[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
            inject_cmd(0x2028, &remove);
            runner.serve_one().await;
            expect_command_complete(0x2028, HCI_SUCCESS, &[]);
            inject_cmd(0x2028, &remove);
            runner.serve_one().await;
            expect_command_complete(0x2028, HCI_UNKNOWN_CONNECTION, &[]);

            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[2]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_INVALID_PARAMETERS, &[]);
        });
    }

    #[test]
    fn reset_clears_privacy_state() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        let mut add = [0u8; 39];
        add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        add[7..23].fill(0x11);
        add[23..39].fill(0x22);
        let fal = [0, 7, 8, 9, 10, 11, 12];

        pollster::block_on(async {
            for (opcode, params) in [(0x2027, &add[..]), (0x202d, &[1u8][..]), (0x2011, &fal[..])] {
                inject_cmd(opcode, params);
                runner.serve_one().await;
                expect_command_complete(opcode, HCI_SUCCESS, &[]);
            }
            let before = runner.privacy_stats();
            assert_eq!(before.list_len, 1);
            assert_ne!(
                before.flags & crate::ll::privacy::flags::RESOLUTION_ENABLED,
                0
            );
            assert_ne!(before.flags & crate::ll::privacy::flags::FAL_NONEMPTY, 0);

            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);

            let after = runner.privacy_stats();
            assert_eq!(after.list_len, 0);
            assert_eq!(
                after.flags
                    & (crate::ll::privacy::flags::RESOLUTION_ENABLED
                        | crate::ll::privacy::flags::FAL_NONEMPTY),
                0
            );
        });
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn close_drops_link_state_but_reset_clears_global_configuration() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let fal = [0, 7, 8, 9, 10, 11, 12];

        pollster::block_on(async {
            inject_cmd(0x2011, &fal);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            open(&mut runner);
            let mut ltk = [0u8; 18];
            ltk[0..2].copy_from_slice(&1u16.to_le_bytes());
            ltk[2..].fill(0x33);
            inject_cmd(0x201a, &ltk);
            runner.serve_one().await;
            expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
            runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();

            runner.connection_closed(0x13);
            assert!(!runner.bridge.is_connected());
            assert!(runner.take_ltk_reply().is_none());
            // Global configuration survives a link close.
            assert_ne!(
                runner.privacy_stats().flags & crate::ll::privacy::flags::FAL_NONEMPTY,
                0
            );
            // The closed link's queued ACL must not reach a new link.
            runner.bridge.connected(connection_info()).unwrap();
            assert!(runner.bridge.take_tx_acl().is_none());
            runner.connection_closed(0x14);

            // Flush the close events before the reset reply.
            while runner.pump_once() {}
            while transport::try_receive_controller_packet().is_some() {}
            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
            assert_eq!(
                runner.privacy_stats().flags & crate::ll::privacy::flags::FAL_NONEMPTY,
                0
            );
        });
    }

    #[test]
    fn resolving_list_edits_are_disallowed_while_active() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        pollster::block_on(async {
            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            runner.ll.adv.enabled = true;
            for (opcode, params) in [
                (0x2027, &[0u8; 39][..]),
                (0x2028, &[0u8; 7][..]),
                (0x2029, &[][..]),
                (0x202d, &[0u8][..]),
            ] {
                inject_cmd(opcode, params);
                runner.serve_one().await;
                expect_command_complete(opcode, HCI_COMMAND_DISALLOWED, &[]);
            }
        });
    }

    #[test]
    fn resolving_list_edits_are_allowed_while_resolution_is_off() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.ll.adv.enabled = true;

        let mut add = [0u8; 39];
        add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        add[7..23].fill(0x11);
        add[23..39].fill(0x22);

        pollster::block_on(async {
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            assert_eq!(runner.privacy_stats().list_len, 1);

            inject_cmd(0x2029, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2029, HCI_SUCCESS, &[]);
            assert_eq!(runner.privacy_stats().list_len, 0);
        });
    }

    #[test]
    fn scan_request_from_a_network_mode_identity_is_ignored() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        let mut add = [0u8; 39];
        add[1..7].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        add[7..23].fill(0x11);
        add[23..39].fill(0x22);

        pollster::block_on(async {
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);

            assert!(!runner.scan_request_allowed([1, 2, 3, 4, 5, 6], false));
            assert!(runner.scan_request_allowed([9; 6], false));
            assert!(runner.scan_request_allowed([1, 2, 3, 4, 5, 0x46], true));
        });
    }

    #[test]
    fn first_advertising_frame_is_the_local_rpa() {
        // Spec §16.2.11: the offline hard proof is the PDU the RF owner sends,
        // not a sniffer capture. Own type 2 must already advertise an RPA in
        // the very first frame, with no identity-address frame in between.
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        // The Host seeds the local IRK through the default resolving-list entry
        // (zero peer identity), exactly like Trouble's full sync.
        let mut add = [0u8; 39];
        add[23..39].fill(0x22);

        let mut params = [0u8; 15];
        params[0..4].copy_from_slice(&[0x20, 0x00, 0x20, 0x00]);
        params[5] = 2;
        params[13] = 0x07;
        let mut adv = [0u8; 32];
        adv[0] = 3;
        adv[1..4].copy_from_slice(&[0x02, 0x01, 0x06]);

        pollster::block_on(async {
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);

            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_SUCCESS, &[]);
            inject_cmd(0x2008, &adv);
            runner.serve_one().await;
            expect_command_complete(0x2008, HCI_SUCCESS, &[]);
            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);

            let rpa = runner.local_rpa().expect("own type 2 needs a local RPA");
            let mut pdu = [0u8; 40];
            let n = runner.build_adv_pdu(&mut pdu).unwrap();
            assert_eq!(n, 2 + 6 + 3);
            assert_eq!(pdu[0], 0x40);
            assert_eq!(&pdu[2..8], &rpa);
            assert_eq!(rpa[5] & 0xc0, 0x40, "prand top bits must be 01");
            assert_eq!(&pdu[8..11], &[0x02, 0x01, 0x06]);

            let stats = runner.privacy_stats();
            assert_eq!(stats.generations, 1);
            assert!(stats.flags & crate::ll::privacy::flags::ADV_USES_RPA != 0);
            assert_eq!(
                stats.flags & crate::ll::privacy::flags::IDENTITY_FALLBACK,
                0
            );
        });
    }

    #[test]
    fn filter_accept_list_commands_report_real_status() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let mut member = [0u8; 7];
        member[1..7].copy_from_slice(&[7, 7, 7, 7, 7, 7]);

        pollster::block_on(async {
            inject_cmd(0x200f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200f, HCI_SUCCESS, &[8]);

            inject_cmd(0x2011, &member);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            // Adding an existing member is not an error.
            inject_cmd(0x2011, &member);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);

            inject_cmd(0x2012, &member);
            runner.serve_one().await;
            expect_command_complete(0x2012, HCI_SUCCESS, &[]);
            inject_cmd(0x2012, &member);
            runner.serve_one().await;
            expect_command_complete(0x2012, HCI_UNKNOWN_CONNECTION, &[]);

            inject_cmd(0x2011, &member);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            inject_cmd(0x2010, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2010, HCI_SUCCESS, &[]);
        });
    }
    #[test]
    fn filter_accept_list_rejects_bad_lengths_identities_and_overflow() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            for (opcode, params) in [
                (0x200f, &[0u8][..]),
                (0x2010, &[0u8][..]),
                (0x2011, &[0u8; 6][..]),
                (0x2012, &[0u8; 8][..]),
            ] {
                inject_cmd(opcode, params);
                runner.serve_one().await;
                expect_command_complete(opcode, HCI_INVALID_PARAMETERS, &[]);
            }

            // §7.8.16: device addresses only (kinds 0 and 1). A resolvable
            // private address is accepted and matched raw until it rotates.
            inject_cmd(0x2011, &[2, 1, 2, 3, 4, 5, 6]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2011, &[1, 1, 2, 3, 4, 5, 0x40]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            inject_cmd(0x2012, &[1, 1, 2, 3, 4, 5, 0x40]);
            runner.serve_one().await;
            expect_command_complete(0x2012, HCI_SUCCESS, &[]);

            for n in 0..8u8 {
                inject_cmd(0x2011, &[0, n, 0, 0, 0, 0, 0]);
                runner.serve_one().await;
                expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            }
            inject_cmd(0x2011, &[0, 9, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
        });
    }

    #[test]
    fn advertising_filter_policy_accepts_only_zero_and_two() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let mut params = [0u8; 15];
        params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes());
        params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
        params[13] = 0x07;

        pollster::block_on(async {
            for policy in [0u8, 2] {
                params[14] = policy;
                inject_cmd(0x2006, &params);
                runner.serve_one().await;
                expect_command_complete(0x2006, HCI_SUCCESS, &[]);
                assert_eq!(runner.privacy.filter_policy(), policy);
            }
            for policy in [1u8, 3, 4] {
                params[14] = policy;
                inject_cmd(0x2006, &params);
                runner.serve_one().await;
                expect_command_complete(0x2006, HCI_INVALID_PARAMETERS, &[]);
                // A rejected policy must not disturb the stored one.
                assert_eq!(runner.privacy.filter_policy(), 2);
            }
        });
    }

    #[test]
    fn fal_edits_are_disallowed_only_during_filtered_advertising() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let member = [0, 1, 2, 3, 4, 5, 0];
        let mut params = [0u8; 15];
        params[0..2].copy_from_slice(&0x00a0u16.to_le_bytes());
        params[2..4].copy_from_slice(&0x00a0u16.to_le_bytes());
        params[13] = 0x07;

        pollster::block_on(async {
            params[14] = 0; // unfiltered advertising does not pin the list
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_SUCCESS, &[]);
            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);
            inject_cmd(0x2011, &member);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            inject_cmd(0x200a, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);

            params[14] = 2;
            inject_cmd(0x2006, &params);
            runner.serve_one().await;
            expect_command_complete(0x2006, HCI_SUCCESS, &[]);
            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);

            for (opcode, bytes) in [
                (0x2010, &[][..]),
                (0x2011, &member[..]),
                (0x2012, &member[..]),
            ] {
                inject_cmd(opcode, bytes);
                runner.serve_one().await;
                expect_command_complete(opcode, HCI_COMMAND_DISALLOWED, &[]);
            }
            // The size is still readable while advertising.
            inject_cmd(0x200f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200f, HCI_SUCCESS, &[8]);

            inject_cmd(0x200a, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_SUCCESS, &[]);
            inject_cmd(0x2010, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2010, HCI_SUCCESS, &[]);
        });
    }

    #[test]
    fn scan_filter_policies_zero_and_one_are_accepted() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let mut params = scan_params();

        pollster::block_on(async {
            for policy in 0u8..=1 {
                params[6] = policy;
                inject_cmd(0x200b, &params);
                runner.serve_one().await;
                expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            }
            assert_eq!(runner.scan_state().filter_policy, 1);
            // Extended policies need feature bit 7; this build lacks it.
            for policy in 2u8..=3 {
                params[6] = policy;
                inject_cmd(0x200b, &params);
                runner.serve_one().await;
                expect_command_complete(0x200b, HCI_INVALID_PARAMETERS, &[]);
            }
        });
    }

    #[test]
    fn scan_filter_policy_one_uses_the_accept_list() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        let mut params = scan_params();
        params[6] = 1;
        let member = [0u8, 1, 2, 3, 4, 5, 6];

        pollster::block_on(async {
            inject_cmd(0x2011, &member);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
            inject_cmd(0x200b, &params);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);

            // A filtered scanner pins the list (§7.8.15–7.8.17).
            inject_cmd(0x2011, &[0u8, 7, 8, 9, 10, 11, 12]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);
        });

        let mut dma = [0u8; 8];
        dma[0] = 0x00;
        dma[1] = 6;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Once scanning stops, the list is editable again.
        drain_controller(&mut runner);
        pollster::block_on(async {
            inject_cmd(0x200c, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x2011, &[0u8, 7, 8, 9, 10, 11, 12]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_SUCCESS, &[]);
        });
    }

    #[test]
    fn directed_adv_is_reported_only_when_targeted() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        // ADV_DIRECT_IND: AdvA public, TargetA = this scanner's random address.
        let mut dma = [0u8; 14];
        dma[0] = 0x01 | 0x80;
        dma[1] = 12;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8..14].copy_from_slice(&[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let payload = packet.payload();
        assert_eq!(payload[2], 0x02);
        assert_eq!(payload[4], 0x01); // ADV_DIRECT_IND
        assert_eq!(payload[12], 0, "directed reports carry no data");

        // Another target address is not this scanner.
        dma[13] = 0x22;
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        // Same bytes but a public TargetA does not match a random own address.
        dma[0] = 0x01;
        dma[13] = 0x21;
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    fn directed_adv_rpa_target_needs_local_resolution() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        // Seed the local IRK through the default resolving-list entry.
        let mut add = [0u8; 39];
        add[23..39].fill(0x22);
        let prand = crate::ll::privacy::prand_from([0x12, 0x34, 0x56]).unwrap();
        let rpa = crate::ll::privacy::rpa_from(&[0x22; 16], prand);
        let mut dma = [0u8; 14];
        dma[0] = 0x01 | 0x80;
        dma[1] = 12;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8..14].copy_from_slice(&rpa);

        pollster::block_on(async {
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // A public TargetA is never resolved, even with RPA-like bits.
        dma[0] = 0x01;
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Two unpaired RPAs cannot share a record (§4.7): the AdvA RPA does
        // not resolve, so the TargetA must not be accepted with a global key.
        dma[0] = 0x01 | 0x40 | 0x80;
        dma[2..8].copy_from_slice(&[0x44, 0x55, 0x66, 0x12, 0x34, 0x56]);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        dma[0] = 0x01 | 0x80;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);

        // Resolution off: an RPA TargetA is not this public scanner address.
        drain_controller(&mut runner);
        pollster::block_on(async {
            inject_cmd(0x200c, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn rx_backpressure_pb_mapping_and_empty_control_packets() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.bridge.connected(connection_info()).unwrap();
        assert!(!runner.bridge.can_receive_acl(3, 1));
        assert!(!runner.bridge.can_receive_acl(2, 252));
        assert_eq!(
            runner.bridge.receive_acl(3, &[0]),
            Err(BridgeError::InvalidPacket)
        );
        for n in 0..5 {
            assert!(runner.bridge.can_receive_acl(2, 27));
            runner
                .bridge
                .receive_acl(if n == 0 { 2 } else { 1 }, &[n; 27])
                .unwrap();
        }
        assert!(!runner.bridge.can_receive_acl(2, 1));
        assert_eq!(runner.bridge.receive_acl(2, &[9]), Err(BridgeError::Full));
        assert!(runner.bridge.can_receive_acl(1, 0));
        runner.bridge.receive_acl(1, &[]).unwrap();
        assert!(runner.pump_once());
        assert_eq!(
            &transport::try_receive_controller_packet()
                .unwrap()
                .payload()[..3],
            &[0x3e, 19, 1]
        );
        for n in 0..5 {
            assert!(runner.pump_once());
            let packet = transport::try_receive_controller_packet().unwrap();
            assert_eq!(packet.kind, PacketKind::AclData);
            assert_eq!(packet.bytes[1] >> 4, if n == 0 { 2 } else { 1 });
            assert_eq!(&packet.payload()[4..], &[n; 27]);
        }
        assert!(!runner.pump_once()); // No ACL/credits for empty or control.
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn transport_full_retains_lifecycle_acl_and_command_reply() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        for _ in 0..4 {
            transport::try_send_controller_packet(transport::command_complete_packet(
                0x1009,
                0,
                &[],
            ))
            .unwrap();
        }
        inject_cmd(0x2003, &[]);
        assert!(runner.pump_once());
        runner.bridge.connected(connection_info()).unwrap();
        runner.bridge.receive_acl(2, &[7]).unwrap();
        assert!(!runner.pump_once());
        for _ in 0..4 {
            transport::try_receive_controller_packet().unwrap();
        }
        assert!(runner.pump_once());
        expect_command_complete(0x2003, 0, &[0; 8]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet().unwrap().bytes[0],
            0x3e
        );
        assert_eq!(
            transport::try_receive_controller_packet().unwrap().kind,
            PacketKind::AclData
        );
    }

    #[test]
    fn disconnect_status_precedes_completion_and_old_epoch_cannot_ack() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
        let old = runner.bridge.take_tx_acl().unwrap().tag;
        inject_cmd(0x0406, &[2, 0, 0x13]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 2, 1, 6, 4]
        );
        assert!(runner.bridge.take_radio_request().is_none());
        inject_cmd(0x0406, &[1, 0, 0x13]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 6, 4]
        );
        assert_eq!(
            runner.bridge.take_radio_request(),
            Some(super::super::connection::RadioRequest::Disconnect { reason: 0x13 })
        );
        assert!(!runner.pump_once()); // Completion waits for actual RF teardown.
        runner.bridge.disconnected(0x16);
        runner.bridge.connected(connection_info()).unwrap();
        assert!(!runner.bridge.ack_tx(old));
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[5, 4, 0, 1, 0, 0x16]
        );
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet().unwrap().bytes[0],
            0x3e
        );
        assert!(!runner.pump_once());
    }

    #[test]
    fn connected_reset_waits_for_rf_and_preserves_next_command() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
        let old = runner.bridge.take_tx_acl().unwrap().tag;
        runner.bridge.receive_acl(2, &[9]).unwrap();
        // RX may be published first; Reset must remove it before reusing handle.
        assert!(runner.pump_once());
        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert_eq!(
            runner.bridge.take_radio_request(),
            Some(super::super::connection::RadioRequest::Reset)
        );
        inject_cmd(0x1009, &[]);
        assert!(!runner.pump_once());
        runner.bridge.reset_finished();
        assert!(transport::try_receive_controller_packet().is_none());
        // The same pump completes Reset and dispatches the command queued
        // behind it; both replies are now in the channel.
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0, &[]);
        expect_command_complete(0x1009, 0, &DEFAULT_BD_ADDR);
        assert!(!runner.bridge.ack_tx(old));
        assert!(!runner.bridge.is_connected());
        open(&mut runner);
        assert!(!runner.pump_once());
    }

    #[test]
    fn failed_reset_answers_the_host_and_keeps_the_link_reportable() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        // No pending Reset: nothing to fail.
        runner.reset_failed(0x03);
        assert!(!runner.host_event_pending());

        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert_eq!(
            runner.bridge.take_radio_request(),
            Some(super::super::connection::RadioRequest::Reset)
        );
        assert!(runner.reset_pending());

        // The RF owner could not stop the radio.
        runner.reset_failed(0x03);
        assert!(!runner.reset_pending());
        assert!(runner.host_event_pending());
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0x03, &[]);
        assert!(!runner.host_event_pending());
        assert!(runner.bridge.is_connected(), "the link was left as it was");

        // The link end is still reported afterwards, not swallowed by `resetting`.
        runner.connection_closed(0x1f);
        assert!(runner.host_event_pending());
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[5, 4, 0, 1, 0, 0x1f]
        );
        assert!(!runner.host_event_pending());
    }

    #[test]
    fn a_reset_accepted_as_the_link_closes_is_still_answered() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert!(runner.reset_pending());

        // The budget cap (or a supervision timeout) closes the link before the
        // LL collects the Reset request.
        runner.connection_closed(0x16);
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0x00, &[]);
        assert!(!runner.reset_pending());
        assert!(!runner.bridge.is_connected());
        assert!(!runner.host_event_pending());
    }

    #[test]
    fn a_host_disconnect_is_refused_once_the_terminate_reason_is_fixed() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        runner.bridge.terminate_committed();
        inject_cmd(0x0406, &[1, 0, 0x14]);
        assert!(runner.pump_once());
        expect_command_status(0x0406, 0x0c);
        assert_eq!(
            runner.bridge.take_disconnect_request(),
            None,
            "the refused request is not handed to the LL"
        );
    }

    #[test]
    fn an_accepted_disconnect_can_be_collected_but_a_reset_cannot() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        inject_cmd(0x0406, &[1, 0, 0x14]);
        assert!(runner.pump_once());
        expect_command_status(0x0406, 0x00);
        assert_eq!(runner.bridge.take_disconnect_request(), Some(0x14));
        assert_eq!(runner.bridge.take_disconnect_request(), None);
    }

    #[test]
    fn a_reset_request_stays_queued_when_the_ll_asks_for_a_disconnect() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        assert_eq!(runner.bridge.take_disconnect_request(), None);
        assert_eq!(
            runner.bridge.take_radio_request(),
            Some(super::super::connection::RadioRequest::Reset)
        );
    }

    #[test]
    fn a_reset_after_an_unconfirmed_stop_fails_and_keeps_the_disconnect_event() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        // The radio stop is unconfirmed and the Host is not reading, so the
        // Disconnection Complete stays queued in the bridge.
        runner.unconfirmed_stop(0x1f, 0x03);
        while transport::try_send_controller_packet(transport::command_complete_packet(
            0x0000,
            0,
            &[],
        ))
        .is_ok()
        {}
        assert!(runner.host_event_pending());

        // A new Reset must not take the idle path: that would drop the event
        // and answer success while the radio may still run.
        inject_cmd(0x0c03, &[]);
        runner.pump_once();
        assert!(!runner.reset_pending());
        assert!(runner.host_event_pending(), "event and reply still queued");

        let mut packets = std::vec::Vec::new();
        for _ in 0..8 {
            while let Some(p) = transport::try_receive_controller_packet() {
                packets.push(p.payload().to_vec());
            }
            runner.pump_once();
        }
        assert!(!runner.host_event_pending());
        let fail = std::vec![0x0e, 4, 1, 0x03, 0x0c, 0x03];
        let disc = std::vec![5, 4, 0, 1, 0, 0x1f];
        assert!(
            packets.contains(&fail),
            "Reset answered with Hardware Failure"
        );
        assert!(packets.contains(&disc), "Disconnection Complete was kept");

        // Once the RF owner confirms the stop, Reset works again.
        runner.radio_stop_confirmed();
        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0x00, &[]);
    }

    #[test]
    fn data_length_change_reports_the_negotiated_values() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        // The default mask enables subevents 1..=5; a Host that wants Data
        // Length Change sets bit 6.
        runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 6));
        runner
            .bridge
            .data_length_change(247, 2120, 132, 1120)
            .unwrap();
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x3e, 11, 7, 1, 0, 0xf7, 0, 0x48, 0x08, 0x84, 0, 0x60, 0x04]
        );
        // Masked-off subevent is dropped.
        runner.bridge.set_masks(u64::MAX, 0x1f & !(1 << 6));
        runner
            .bridge
            .data_length_change(247, 2120, 247, 2120)
            .unwrap();
        assert!(!runner.pump_once());
    }

    #[test]
    fn le_set_phy_queues_one_procedure_and_reports_completion() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_le_features(crate::ll::ctrl::feature_bits(&[
            crate::ll::ctrl::FEATURE_LE_2M_PHY,
        ]));
        open(&mut runner);
        runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 11));
        // handle 1, all_phys 0, TX 2M, RX 2M, options 0.
        inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), Some((2, 2)));
        // A second command cannot overwrite the live procedure.
        inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0x0c, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), None);
        // The LL owner completes it; LE Read PHY reports the new codes.
        assert!(runner.phy_update_complete_on(1, 0, 2, 2));
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x3e, 6, 0x0c, 0, 1, 0, 2, 2]
        );
        inject_cmd(0x2030, &[1, 0]);
        assert!(runner.pump_once());
        expect_command_complete(0x2030, 0, &[1, 0, 2, 2]);
        // The procedure is done, so another request is accepted.
        inject_cmd(0x2032, &[1, 0, 0, 0x01, 0x01, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 0x32, 0x20]
        );
    }

    #[test]
    fn le_set_phy_requires_the_2m_feature_bit() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0x11, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), None);
    }

    #[test]
    fn le_phy_commands_validate_masks_and_the_handle() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_le_features(crate::ll::ctrl::feature_bits(&[
            crate::ll::ctrl::FEATURE_LE_2M_PHY,
        ]));
        open(&mut runner);
        runner.bridge.set_masks(u64::MAX, 0x1f | (1 << 11));

        // Unknown handle: Read PHY echoes it, Set PHY reports 0x02.
        inject_cmd(0x2030, &[9, 0]);
        assert!(runner.pump_once());
        expect_command_complete(0x2030, 0x02, &[9, 0]);
        inject_cmd(0x2032, &[9, 0, 0, 0x02, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0x02, 1, 0x32, 0x20]
        );
        // Coded PHY in the mask is unsupported (Core 5.4 7.8.49: 0x11).
        inject_cmd(0x2032, &[1, 0, 0, 0x04, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0x11, 1, 0x32, 0x20]
        );
        // A Coded coding preference is legal even without Coded in the masks
        // (Core 5.4 7.8.49); reserved option bits are invalid parameters.
        inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0x01, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), Some((2, 2)));
        // End that procedure before the next command; its event is masked.
        runner.bridge.set_masks(u64::MAX, 0x7ff & !(1 << 11));
        runner.bridge.phy_update_complete(0, 2, 2).unwrap();
        inject_cmd(0x2032, &[1, 0, 0, 0x02, 0x02, 0x04, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0x12, 1, 0x32, 0x20]
        );
        // Set Default PHY: a zero mask without "no preference" is unsupported.
        inject_cmd(0x2031, &[0, 0, 0x02]);
        assert!(runner.pump_once());
        expect_command_complete(0x2031, 0x11, &[]);
        // A 2M default must not leak into a Set PHY "no preference"
        // direction: that covers every PHY the controller supports.
        inject_cmd(0x2031, &[0, 0x02, 0x02]);
        assert!(runner.pump_once());
        expect_command_complete(0x2031, 0, &[]);
        inject_cmd(0x2032, &[1, 0, 0x01, 0, 0x02, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), Some((0x03, 0x02)));
        runner.bridge.set_masks(u64::MAX, 0x7ff & !(1 << 11));
        runner.bridge.phy_update_complete(0, 2, 2).unwrap();

        // Both directions "no preference": no procedure, current PHYs reported.
        inject_cmd(0x2032, &[1, 0, 0x03, 0, 0, 0, 0]);
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x0f, 4, 0, 1, 0x32, 0x20]
        );
        assert_eq!(runner.bridge.take_phy_request(), None);
        // The completion event was masked off, so it is not queued.
        assert!(!runner.pump_once());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn update_mask_and_lifecycle_slots_remain_bounded() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        runner.bridge.connection_updated(0, 30, 1, 300).unwrap();
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x3e, 10, 3, 0, 1, 0, 30, 0, 1, 0, 44, 1]
        );
        inject_cmd(0x2001, &[0; 8]);
        assert!(runner.pump_once());
        expect_command_complete(0x2001, 0, &[]);
        runner.bridge.connection_updated(0, 32, 0, 300).unwrap();
        assert!(!runner.pump_once());
        runner.bridge.set_masks(u64::MAX, 0x1f);
        for _ in 0..15 {
            runner.bridge.connection_updated(0, 32, 0, 300).unwrap();
        }
        assert_eq!(
            runner.bridge.connection_updated(0, 32, 0, 300),
            Err(BridgeError::Full)
        );
        runner.bridge.disconnected(0x08); // Reserved slot, even with fifteen updates.
        assert!(!runner.bridge.is_connected());
        assert_eq!(
            runner.bridge.connected(connection_info()),
            Err(BridgeError::Full)
        );
        for _ in 0..15 {
            assert!(runner.pump_once());
            assert_eq!(
                transport::try_receive_controller_packet().unwrap().bytes[0],
                0x3e
            );
        }
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet().unwrap().bytes[0],
            5
        );
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn stale_full_input_cannot_cross_handle_reuse() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        for _ in 0..5 {
            runner.bridge.enqueue_tx(&acl(1, 0, &[1])).unwrap();
        }
        transport::try_send_host_packet(acl(1, 0, &[99])).unwrap();
        assert!(!runner.pump_once());
        runner.bridge.disconnected(0x13);
        runner.bridge.connected(connection_info()).unwrap();
        for _ in 0..2 {
            assert!(runner.pump_once());
            transport::try_receive_controller_packet().unwrap();
        }
        runner.pump_once();
        assert!(runner.bridge.take_tx_acl().is_none());
    }

    fn scoped_cmd(opcode: u16, params: &[u8], key: transport::LinkKey) -> Packet {
        let mut bytes = [0u8; transport::HCI_PACKET_CAPACITY];
        bytes[0..2].copy_from_slice(&opcode.to_le_bytes());
        bytes[2] = params.len() as u8;
        bytes[3..3 + params.len()].copy_from_slice(params);
        let packet = Packet::from_bytes(PacketKind::Cmd, &bytes[..3 + params.len()]).unwrap();
        transport::try_send_host_packet_scoped(
            packet,
            transport::PacketScope::Connection { handle: 1, key },
        )
        .unwrap();
        packet
    }

    fn reopen_with_a_new_generation(runner: &mut SoftRunner) -> transport::LinkKey {
        let old = runner.bridge.link_key();
        runner.bridge.disconnected(0x13);
        assert!(runner.pump_once());
        transport::try_receive_controller_packet().unwrap();
        runner.bridge.connected(connection_info()).unwrap();
        assert!(runner.pump_once());
        transport::try_receive_controller_packet().unwrap();
        assert_ne!(old, runner.bridge.link_key());
        old
    }

    #[test]
    fn stale_ltk_reply_is_answered_not_applied_after_handle_reuse() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        let old = reopen_with_a_new_generation(&mut runner);

        let mut params = [0u8; 18];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x5a; 16]);
        scoped_cmd(0x201a, &params, old);
        assert!(runner.pump_once());
        // §4.5: the handle follows Status even on an error response.
        expect_command_complete(0x201a, HCI_UNKNOWN_CONNECTION, &[1, 0]);
        assert!(runner.ltk_reply.iter().all(Option::is_none));
    }

    #[test]
    fn stale_disconnect_and_set_data_length_keep_their_response_shape() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        let old = reopen_with_a_new_generation(&mut runner);

        scoped_cmd(0x0406, &[1, 0, 0x13], old);
        assert!(runner.pump_once());
        expect_command_status(0x0406, HCI_UNKNOWN_CONNECTION);
        assert!(runner.bridge.take_radio_request().is_none());

        scoped_cmd(0x2022, &[1, 0, 0xf7, 0, 0x48, 0x08], old);
        assert!(runner.pump_once());
        expect_command_complete(0x2022, HCI_UNKNOWN_CONNECTION, &[1, 0]);
        assert!(runner.bridge.take_data_length_request().is_none());
    }

    #[test]
    fn le_read_buffer_size() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // The Host segments to this value, so the controller must accept it:
        // a 4-octet header plus the payload fits one HCI packet.
        assert!(4 + usize::from(ACL_DATA_PACKET_LENGTH) <= transport::HCI_PACKET_CAPACITY);
        assert!(usize::from(ACL_DATA_PACKET_LENGTH) <= 251);
        if transport::HCI_PACKET_CAPACITY == 128 {
            assert_eq!(ACL_DATA_PACKET_LENGTH, 124);
        } else {
            assert_eq!(ACL_DATA_PACKET_LENGTH, 251);
        }

        pollster::block_on(async {
            inject_cmd(0x2002, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2002,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    ACL_CREDITS,
                ],
            );
            inject_cmd(0x2060, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2060,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    ACL_CREDITS,
                    0,
                    0,
                    0,
                ],
            );
        });
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn acl_credits_report_cap_rejects_values_above_the_pool() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // X3 decision A: a two-link owner halves the report; the pool itself
        // stays at `connection::ACL_CREDITS`, so a larger ask is refused.
        runner.set_acl_credits_report(2);

        pollster::block_on(async {
            inject_cmd(0x2002, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2002,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    2,
                ],
            );

            runner.set_acl_credits_report(super::super::connection::ACL_CREDITS as u8 + 1);
            inject_cmd(0x2002, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2002,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    2,
                ],
            );
        });
    }

    fn expect_command_status(opcode: u16, status: u8) {
        let packet = transport::try_receive_controller_packet().expect("missing CS");
        assert_eq!(packet.kind, PacketKind::Event);
        let payload = packet.payload();
        assert_eq!(payload[0], 0x0f);
        assert_eq!(payload[1], 4);
        assert_eq!(payload[2], status);
        assert_eq!(payload[3], 1);
        assert_eq!(u16::from_le_bytes([payload[4], payload[5]]), opcode);
    }

    fn scan_params() -> [u8; 7] {
        // Passive, 30 ms interval, 15 ms window, random own address, no filter.
        [0, 0x30, 0x00, 0x18, 0x00, 1, 0]
    }

    fn create_params(peer: [u8; 6]) -> [u8; 25] {
        let mut params = [0u8; 25];
        params[0..2].copy_from_slice(&0x0030u16.to_le_bytes());
        params[2..4].copy_from_slice(&0x0018u16.to_le_bytes());
        params[5] = 1;
        params[6..12].copy_from_slice(&peer);
        params[12] = 1;
        params[13..15].copy_from_slice(&24u16.to_le_bytes());
        params[15..17].copy_from_slice(&24u16.to_le_bytes());
        params[19..21].copy_from_slice(&200u16.to_le_bytes());
        params
    }

    #[test]
    fn scan_reports_exclude_adv_a_and_encode_rssi() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);

            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.scan_state().enabled);

        // ADV_IND with AdvA 06:05:04:03:02:01 and one local-name AD field.
        let mut dma = [0u8; 2 + 6 + 11];
        dma[0] = 0x00; // ADV_IND, public TxAdd
        dma[1] = 17;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8] = 10;
        dma[9] = 0x09;
        dma[10..19].copy_from_slice(b"wch585-c1");
        let pdu = scan::Pdu::parse(&dma, true).unwrap();
        assert!(runner.push_adv_report(&pdu, -42));

        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let payload = packet.payload();
        assert_eq!(payload[0], 0x3e);
        assert_eq!(payload[2], 0x02);
        assert_eq!(payload[3], 1);
        assert_eq!(payload[4], 0x00); // ADV_IND
        assert_eq!(payload[5], 0); // public address
        assert_eq!(&payload[6..12], &[1, 2, 3, 4, 5, 6]);
        assert_eq!(payload[12], 11); // AdvA removed
        assert_eq!(&payload[13..24], &dma[8..19]);
        assert_eq!(payload[24], (-42i8) as u8);
    }

    #[test]
    fn create_connection_status_and_cancel_failure_event() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        let peer = [1, 2, 3, 4, 5, 6];

        pollster::block_on(async {
            inject_cmd(0x200d, &create_params(peer));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
        });
        let request = runner.pending_connect().unwrap();
        assert_eq!(request.peer_addr, peer);
        assert!(request.peer_random && request.own_random);
        assert_eq!(
            runner.own_addr(),
            ([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21], true)
        );
        assert_eq!(
            runner.initiator_addr(&request),
            ([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21], true)
        );

        pollster::block_on(async {
            inject_cmd(0x200e, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200e, HCI_SUCCESS, &[]);
        });
        assert!(runner.pending_connect().is_none());
        // `serve_one` already flushed the failure event after the command reply.
        let event = transport::try_receive_controller_packet().unwrap();
        let payload = event.payload();
        assert_eq!(payload[0], 0x3e);
        assert_eq!(payload[2], 0x01); // LE Connection Complete
        assert_eq!(payload[3], 0x02); // Unknown Connection Identifier
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn filter_duplicates_suppresses_by_device_address() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        let mut dma = [0u8; 19];
        dma[0] = 0x00;
        dma[1] = 17;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8] = 10;
        dma[9] = 0x09;
        dma[10..19].copy_from_slice(b"wch585-c1");
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // §4.4.3.5: changed payload from the same address is still a duplicate.
        dma[18] = b'2';
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Same payload, another advertiser: a new report.
        dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        dma[18] = b'1';
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Re-enabling while already scanning keeps the window.
        drain_controller(&mut runner);
        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Disabling leaves the Scanning state, so the window starts again.
        pollster::block_on(async {
            inject_cmd(0x200c, &[0, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        assert!(runner.scan_state().filter_duplicates);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn filter_duplicates_retains_the_window_across_a_mode_change() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        let mut dma = [0u8; 19];
        dma[0] = 0x00;
        dma[1] = 17;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8] = 10;
        dma[9] = 0x09;
        dma[10..19].copy_from_slice(b"wch585-c1");
        // Filtering off: the report is delivered and still opens the window.
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        drain_controller(&mut runner);

        pollster::block_on(async {
            // §7.8.11: a redundant enable applies the new setting.
            inject_cmd(0x200c, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.scan_state().filter_duplicates);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        // Disable ignores Filter_Duplicates and leaves the Scanning state.
        pollster::block_on(async {
            inject_cmd(0x200c, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.scan_state().filter_duplicates);
        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn filter_duplicates_keeps_one_slot_per_device() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        let mut dma = [0u8; 19];
        dma[0] = 0x00;
        dma[1] = 17;
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        dma[8] = 10;
        dma[9] = 0x09;
        dma[10..19].copy_from_slice(b"wch585-c1");
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        drain_controller(&mut runner);

        dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        for _ in 0..4 {
            assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
            drain_controller(&mut runner);
        }

        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });
        // Repeats must not evict the first device from the window.
        dma[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
        dma[2..8].copy_from_slice(&[7, 8, 9, 10, 11, 12]);
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    fn network_mode_identity_advertisement_is_not_reported() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        let identity = [1, 2, 3, 4, 5, 6];
        let mut add = [0u8; 39];
        add[1..7].copy_from_slice(&identity);
        add[7..23].fill(0x11); // non-zero peer IRK, network mode by default

        pollster::block_on(async {
            inject_cmd(0x2027, &add);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        let mut dma = [0u8; 19];
        dma[0] = 0x00;
        dma[1] = 17;
        dma[2..8].copy_from_slice(&identity);
        dma[8] = 10;
        dma[9] = 0x09;
        dma[10..19].copy_from_slice(b"wch585-c1");
        // §4.7: network mode accepts only an RPA from this peer.
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        let mut mode = [0u8; 8];
        mode[1..7].copy_from_slice(&identity);
        mode[7] = 1; // device privacy mode
        pollster::block_on(async {
            inject_cmd(0x204e, &mode);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_SUCCESS, &[]);
        });
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    fn directed_target_uses_the_record_paired_with_the_advertiser() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        let peer_a = [1, 2, 3, 4, 5, 6];
        let peer_b = [7, 8, 9, 10, 11, 12];
        let mut add_a = [0u8; 39];
        add_a[1..7].copy_from_slice(&peer_a);
        add_a[7..23].fill(0x11);
        let mut add_b = [0u8; 39];
        add_b[1..7].copy_from_slice(&peer_b);
        add_b[7..23].fill(0x33);
        add_b[23..39].fill(0x22);
        let prand = crate::ll::privacy::prand_from([0x12, 0x34, 0x56]).unwrap();
        let target = crate::ll::privacy::rpa_from(&[0x22; 16], prand);
        let mut mode_a = [0u8; 8];
        mode_a[1..7].copy_from_slice(&peer_a);
        mode_a[7] = 1;
        let mut mode_b = [0u8; 8];
        mode_b[1..7].copy_from_slice(&peer_b);
        mode_b[7] = 1;

        pollster::block_on(async {
            inject_cmd(0x2027, &add_a);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            inject_cmd(0x2027, &add_b);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_SUCCESS, &[]);
            // Device mode so the identity advertisements reach the target check.
            inject_cmd(0x204e, &mode_a);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_SUCCESS, &[]);
            inject_cmd(0x204e, &mode_b);
            runner.serve_one().await;
            expect_command_complete(0x204e, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        let mut dma = [0u8; 14];
        dma[0] = 0x01 | 0x80;
        dma[1] = 12;
        dma[2..8].copy_from_slice(&peer_a);
        dma[8..14].copy_from_slice(&target);
        // A's record has a zero local IRK: B's key must not resolve it.
        assert!(!runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));

        dma[2..8].copy_from_slice(&peer_b);
        // B's record pairs this local IRK with the TargetA.
        assert!(runner.push_adv_report(&scan::Pdu::parse(&dma, true).unwrap(), -40));
    }

    #[test]
    fn initiator_policy_one_uses_the_accept_list() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        let mut params = create_params([1, 2, 3, 4, 5, 6]);

        params[4] = 1;
        pollster::block_on(async {
            inject_cmd(0x200d, &params);
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
        });
        let request = runner.pending_connect().unwrap();
        assert!(request.use_accept_list);
        pollster::block_on(async {
            inject_cmd(0x2011, &[0, 1, 2, 3, 4, 5, 6]);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);
        });
        runner.clear_pending_connect();

        params[4] = 2;
        pollster::block_on(async {
            inject_cmd(0x200d, &params);
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
        });
        assert!(runner.pending_connect().is_none());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn cancel_with_a_live_link_reports_on_the_free_slot() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        assert!(runner.bridge.is_connected());
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
        });
        assert!(runner.pending_connect().is_some());

        pollster::block_on(async {
            inject_cmd(0x200e, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200e, HCI_SUCCESS, &[]);
        });
        assert!(runner.pending_connect().is_none());
        let event = transport::try_receive_controller_packet().unwrap();
        let payload = event.payload();
        assert_eq!(payload[0], 0x3e);
        assert_eq!(payload[2], 0x01); // LE Connection Complete
        assert_eq!(payload[3], 0x02); // Unknown Connection Identifier
        assert!(runner.bridge.is_connected());
        assert!(runner.bridge_slot_mut(1).handle().is_none());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn acl_credit_ledger_spans_both_links_and_ncp_conserves() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_acl_credits_report(2);
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
        drain_controller(&mut runner);

        const TOTAL: u32 = 10_000;
        let mut ncp = [0u32; 2];
        let mut accepted = [0u32; 2];
        let mut sent = 0u32;
        let mut next = 0u32;
        let mut max_outstanding = 0usize;

        loop {
            while let Some(packet) = transport::try_receive_controller_packet() {
                let p = packet.payload();
                if p[0] == 0x13 {
                    let handle = u16::from_le_bytes([p[3], p[4]]);
                    let count = u32::from(u16::from_le_bytes([p[5], p[6]]));
                    ncp[usize::from(handle - 1)] += count;
                }
            }
            if sent == TOTAL && ncp[0] + ncp[1] == TOTAL && runner.acl_outstanding() == 0 {
                break;
            }
            if sent < TOTAL {
                let slot = (next % 2) as u8;
                let handle = 1 + u16::from(slot);
                if runner.acl_outstanding() >= 2 {
                    let tag = runner.bridge_slot_mut(slot).take_tx_acl().unwrap().tag;
                    assert!(runner.bridge_slot_mut(slot).ack_tx(tag));
                }
                let packet = acl(handle, 0, &[next as u8; 27]);
                if transport::try_send_host_packet(packet).is_ok() {
                    sent += 1;
                    next += 1;
                    accepted[usize::from(slot)] += 1;
                }
            } else {
                for slot in 0..2u8 {
                    if let Some(tx) = runner.bridge_slot_mut(slot).take_tx_acl() {
                        assert!(runner.bridge_slot_mut(slot).ack_tx(tx.tag));
                    }
                }
            }
            runner.pump_once();
            max_outstanding = max_outstanding.max(runner.acl_outstanding());
        }
        while let Some(packet) = transport::try_receive_controller_packet() {
            let p = packet.payload();
            if p[0] == 0x13 {
                let handle = u16::from_le_bytes([p[3], p[4]]);
                let count = u32::from(u16::from_le_bytes([p[5], p[6]]));
                ncp[usize::from(handle - 1)] += count;
            }
        }

        assert_eq!(sent, TOTAL);
        assert!(max_outstanding <= 2, "ledger exceeded the advertised 2");
        assert_eq!(ncp, accepted);
        assert_eq!(ncp[0] + ncp[1], TOTAL);
    }

    #[test]
    fn cancel_without_pending_is_command_complete() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x200e, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200e, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn scan_enable_rejects_reserved_filter_duplicates() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 2]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_INVALID_PARAMETERS, &[]);
            assert!(!runner.scan_state().enabled);

            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            // §7.8.11: the ignored field must not block a disable.
            inject_cmd(0x200c, &[0, 2]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            assert!(!runner.scan_state().enabled);
        });
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn one_connected_link_still_allows_scanning_and_initiating() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        runner.bridge.connected(connection_info()).unwrap();
        drain_controller(&mut runner);

        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            assert!(runner.scan_state().enabled);

            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
        });
        assert!(runner.pending_connect().is_some());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_full_link_set_refuses_scanning_and_initiating() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);
        connect_all(&mut runner);

        pollster::block_on(async {
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);
            assert!(!runner.scan_state().enabled);

            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_COMMAND_DISALLOWED);
        });
        assert!(runner.pending_connect().is_none());
    }

    #[test]
    fn scan_state_rejects_address_and_scan_parameter_changes() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0x21, 0x00, 0x00, 0xEE, 0xFF, 0xC1]);

        pollster::block_on(async {
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);

            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);

            // While scanning: neither the scan parameters nor the random
            // address may change (§7.8.4, §7.8.10).
            inject_cmd(0x200b, &scan_params());
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_COMMAND_DISALLOWED, &[]);

            inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
            runner.serve_one().await;
            expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn random_address_is_rejected_while_initiating() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0x21, 0x00, 0x00, 0xEE, 0xFF, 0xC1]);

        pollster::block_on(async {
            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);

            inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
            runner.serve_one().await;
            expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn public_own_address_survives_reset_and_selects_initiator_addr() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let public = [9, 8, 7, 6, 5, 4];
        runner.set_bd_addr(public);

        pollster::block_on(async {
            inject_cmd(0x0c03, &[]);
            runner.serve_one().await;
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
        });
        assert_eq!(runner.own_addr(), (public, false));

        let mut params = create_params([1, 2, 3, 4, 5, 6]);
        params[12] = 0; // Own_Address_Type = Public
        pollster::block_on(async {
            inject_cmd(0x200d, &params);
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
        });
        let request = runner.pending_connect().unwrap();
        assert!(!request.own_random);
        assert_eq!(runner.initiator_addr(&request), (public, false));
    }

    #[test]
    fn random_own_address_requires_an_initialized_random_address() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            // `create_params` selects Own_Address_Type = Random (1).
            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_COMMAND_DISALLOWED);
        });
        assert!(runner.pending_connect().is_none());
    }

    #[test]
    fn completed_packets_is_silent_unless_malformed() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        // Well-formed, but no connection exists: no event at all.
        inject_cmd(0x0c35, &[1, 0x01, 0x00, 0x00, 0x00]);
        assert!(runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());

        // Connected, and the handle matches: still no event on success, so
        // the Host cannot mistake the reply for a completed command.
        runner.bridge.connected(connection_info()).unwrap();
        assert!(runner.pump_once()); // flush the queued LE Connection Complete
        transport::drain_channels_for_test();
        inject_cmd(0x0c35, &[1, 0x01, 0x00, 0x00, 0x00]);
        assert!(runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());

        // An empty list is well-formed (Number_Of_Handles is 0…255).
        inject_cmd(0x0c35, &[0]);
        assert!(runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());

        // A malformed parameter list still gets an error response.
        inject_cmd(0x0c35, &[2, 0x01, 0x00, 0x00, 0x00]);
        assert!(runner.pump_once());
        expect_command_complete(0x0c35, HCI_INVALID_PARAMETERS, &[]);
    }

    #[test]
    fn create_connection_rejects_invalid_parameters() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            let mut params = create_params([1, 2, 3, 4, 5, 6]);
            params[4] = 2; // filter policy
            inject_cmd(0x200d, &params);
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
            assert!(runner.pending_connect().is_none());

            let mut params = create_params([1, 2, 3, 4, 5, 6]);
            params[19] = 0x06; // 60 ms is not above 2 x interval
            inject_cmd(0x200d, &params);
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_INVALID_PARAMETERS);
        });
    }

    fn le_rand_once(runner: &mut SoftRunner) -> [u8; 8] {
        transport::drain_channels_for_test();
        inject_cmd(0x2018, &[]);
        pollster::block_on(runner.serve_one());
        let packet = transport::try_receive_controller_packet().expect("missing LE Rand CC");
        let payload = packet.payload();
        assert_eq!(payload[0], 0x0e);
        assert_eq!(payload[2], 1);
        assert_eq!(u16::from_le_bytes([payload[3], payload[4]]), 0x2018);
        assert_eq!(payload[5], HCI_SUCCESS);
        let mut out = [0u8; 8];
        out.copy_from_slice(&payload[6..14]);
        out
    }

    #[test]
    fn le_rand_advances_and_tracks_seed() {
        let _guard = test_lock();
        let mut runner = SoftRunner::new();
        assert!(!runner.entropy_seeded());

        let first = le_rand_once(&mut runner);
        let second = le_rand_once(&mut runner);
        assert_ne!(first, second);
        assert_ne!(first, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88]);

        let seed = [0x42u8; 32];
        assert!(runner.set_entropy_seed(&seed));
        assert!(runner.entropy_seeded());
        let seeded = le_rand_once(&mut runner);
        let expected = crate::rand::chacha20_block(&seed, 0, &[0u8; 12]);
        assert_eq!(seeded, expected[..8]);

        // Re-installing the same seed is rejected and does not rewind.
        assert!(!runner.set_entropy_seed(&seed));
        assert_ne!(le_rand_once(&mut runner), seeded);
    }

    #[test]
    fn le_encrypt_matches_fips_197() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // HCI sends 128-bit values least-significant-octet first, so the FIPS
        // key 000102..0f and plaintext 001122..ff travel reversed.
        let mut params = [0u8; 32];
        for i in 0..16 {
            params[i] = 15 - i as u8;
            params[16 + i] = 0xff - (i as u8) * 0x11;
        }

        pollster::block_on(async {
            inject_cmd(0x2017, &params);
            runner.serve_one().await;
            // AES(000102..0f, 001122..ff) = 69c4e0d8..b4c55a, returned reversed.
            expect_command_complete(
                0x2017,
                HCI_SUCCESS,
                &[
                    0x5a, 0xc5, 0xb4, 0x70, 0x80, 0xb7, 0xcd, 0xd8, 0x30, 0x04, 0x7b, 0x6a, 0xd8,
                    0xe0, 0xc4, 0x69,
                ],
            );
        });
    }

    #[test]
    fn le_encrypt_matches_the_core_session_key_sample() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // Core 5.4 Vol 6 Part C: SK = AES(LTK, SKD) with SKD = r ||
        // (diversifier || 0). Both inputs and the result are in HCI wire order.
        let mut params = [0u8; 32];
        params[..16].copy_from_slice(&[
            0xbf, 0x01, 0xfb, 0x9d, 0x4e, 0xf3, 0xbc, 0x36, 0xd8, 0x74, 0xf5, 0x39, 0x41, 0x38,
            0x68, 0x4c,
        ]);
        params[16..].copy_from_slice(&[
            0x13, 0x02, 0xf1, 0xe0, 0xdf, 0xce, 0xbd, 0xac, 0x79, 0x68, 0x57, 0x46, 0x35, 0x24,
            0x13, 0x02,
        ]);

        pollster::block_on(async {
            inject_cmd(0x2017, &params);
            runner.serve_one().await;
            expect_command_complete(
                0x2017,
                HCI_SUCCESS,
                &[
                    0x66, 0xc6, 0xc2, 0x27, 0x8e, 0x3b, 0x8e, 0x05, 0x3e, 0x7e, 0xa3, 0x26, 0x52,
                    0x1b, 0xad, 0x99,
                ],
            );
        });
    }

    #[test]
    fn le_encrypt_rejects_a_wrong_parameter_length() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            inject_cmd(0x2017, &[0u8; 31]);
            runner.serve_one().await;
            expect_command_complete(0x2017, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2017, &[0u8; 33]);
            runner.serve_one().await;
            expect_command_complete(0x2017, HCI_INVALID_PARAMETERS, &[]);
        });
    }

    #[test]
    fn enable_encryption_waits_for_radio_owner_and_validates_state() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        // Encryption is a Central procedure; the Peripheral path is LTK Request.
        let mut info = connection_info();
        info.role = crate::ll::Role::Central;
        runner.bridge.connected(info).unwrap();
        assert!(runner.pump_once());
        transport::try_receive_controller_packet().unwrap();

        let mut params = [0u8; 28];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..10].copy_from_slice(&[0xa0; 8]);
        params[10..12].copy_from_slice(&0x1234u16.to_le_bytes());
        params[12..28].copy_from_slice(&[0x5a; 16]);

        pollster::block_on(async {
            inject_cmd(0x2019, &params);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_SUCCESS);

            // A second request before the RF owner consumes the first.
            inject_cmd(0x2019, &params);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_COMMAND_DISALLOWED);

            // Unknown handle.
            let mut bad = params;
            bad[0] = 2;
            inject_cmd(0x2019, &bad);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_UNKNOWN_CONNECTION);

            // Short and long parameters are rejected before any state changes.
            inject_cmd(0x2019, &params[..27]);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_INVALID_PARAMETERS);
            let mut long = [0u8; 29];
            long[..28].copy_from_slice(&params);
            inject_cmd(0x2019, &long);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_INVALID_PARAMETERS);
        });

        let request = runner.take_encryption_request().unwrap();
        assert_eq!(request.handle, 1);
        assert_eq!(request.rand, [0xa0; 8]);
        assert_eq!(request.ediv, 0x1234);
        assert_eq!(request.ltk, [0x5a; 16]);
        assert!(runner.take_encryption_request().is_none());
    }

    #[test]
    fn connection_update_is_validated_and_queued_for_the_link_owner() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let mut info = connection_info();
        info.role = crate::ll::Role::Central;
        runner.bridge.connected(info).unwrap();
        assert!(runner.pump_once());
        transport::try_receive_controller_packet().unwrap();

        let mut params = [0u8; 14];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..4].copy_from_slice(&0x0018u16.to_le_bytes());
        params[4..6].copy_from_slice(&0x0028u16.to_le_bytes());
        params[6..8].copy_from_slice(&0u16.to_le_bytes());
        params[8..10].copy_from_slice(&0x0190u16.to_le_bytes());

        pollster::block_on(async {
            inject_cmd(0x2013, &params);
            runner.serve_one().await;
            expect_command_status(0x2013, HCI_SUCCESS);
            // One procedure at a time until the RF owner takes it.
            inject_cmd(0x2013, &params);
            runner.serve_one().await;
            expect_command_status(0x2013, HCI_COMMAND_DISALLOWED);
        });
        assert_eq!(
            runner.bridge.take_connection_update(),
            Some((0x0018, 0x0028, 0, 0x0190))
        );

        let reject = |runner: &mut SoftRunner, params: &[u8]| {
            pollster::block_on(async {
                inject_cmd(0x2013, params);
                runner.serve_one().await;
                expect_command_status(0x2013, HCI_INVALID_PARAMETERS);
            });
        };
        // Interval range reversed, below the 7.5 ms floor, latency over 499,
        // a supervision timeout under 100 ms, and one too short for the
        // latency: all invalid parameters.
        let mut bad = params;
        bad[2..4].copy_from_slice(&0x0030u16.to_le_bytes());
        reject(&mut runner, &bad);
        let mut bad = params;
        bad[2..4].copy_from_slice(&0x0005u16.to_le_bytes());
        reject(&mut runner, &bad);
        let mut bad = params;
        bad[6..8].copy_from_slice(&500u16.to_le_bytes());
        reject(&mut runner, &bad);
        let mut bad = params;
        bad[8..10].copy_from_slice(&9u16.to_le_bytes());
        reject(&mut runner, &bad);
        let mut bad = params;
        bad[6..8].copy_from_slice(&4u16.to_le_bytes());
        bad[8..10].copy_from_slice(&0x000au16.to_le_bytes());
        reject(&mut runner, &bad);
        // CE lengths: reversed and past the §7.8.18 ceiling.
        let mut bad = params;
        bad[10..12].copy_from_slice(&0x000cu16.to_le_bytes());
        bad[12..14].copy_from_slice(&0x0008u16.to_le_bytes());
        reject(&mut runner, &bad);
        let mut bad = params;
        bad[12..14].copy_from_slice(&0x0c81u16.to_le_bytes());
        reject(&mut runner, &bad);
        reject(&mut runner, &params[..13]);

        // Unknown handle, then the Peripheral role.
        let mut bad = params;
        bad[0..2].copy_from_slice(&9u16.to_le_bytes());
        pollster::block_on(async {
            inject_cmd(0x2013, &bad);
            runner.serve_one().await;
            expect_command_status(0x2013, HCI_UNKNOWN_CONNECTION);
        });
        assert!(runner.bridge.take_connection_update().is_none());

        // Trouble's L2CAP accept path issues this from the Peripheral too; the
        // Peripheral engine turns it into LL_CONNECTION_UPDATE_IND.
        let mut runner = SoftRunner::new();
        open(&mut runner);
        pollster::block_on(async {
            inject_cmd(0x2013, &params);
            runner.serve_one().await;
            expect_command_status(0x2013, HCI_SUCCESS);
        });
        assert_eq!(
            runner.bridge.take_connection_update(),
            Some((0x0018, 0x0028, 0, 0x0190))
        );
    }

    #[test]
    fn enable_encryption_is_disallowed_in_the_peripheral_role() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        let mut params = [0u8; 28];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());

        pollster::block_on(async {
            inject_cmd(0x2019, &params);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_COMMAND_DISALLOWED);
        });
        assert!(runner.take_encryption_request().is_none());
    }

    #[test]
    fn ltk_reply_commands_reach_the_radio_owner() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        let mut params = [0u8; 18];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x33; 16]);

        pollster::block_on(async {
            inject_cmd(0x201a, &params);
            runner.serve_one().await;
            // bt-hci parses the Command Complete return parameters as a
            // `ConnHandle`; empty parameters become
            // `Error::INVALID_HCI_PARAMETERS` even though the status is 0.
            let echoed = [1u8, 0];
            expect_command_complete(0x201a, HCI_SUCCESS, &echoed);
            use bt_hci::FromHciBytes as _;
            let (handle, rest) =
                bt_hci::param::ConnHandle::from_hci_bytes(&echoed).expect("conn handle");
            assert_eq!(handle.raw(), 1);
            assert!(rest.is_empty());
            assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Key([0x33; 16])));

            inject_cmd(0x201b, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x201b, HCI_SUCCESS, &echoed);
            assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Rejected));

            let mut bad = params;
            bad[0] = 2;
            inject_cmd(0x201a, &bad);
            runner.serve_one().await;
            expect_command_complete(0x201a, HCI_UNKNOWN_CONNECTION, &[2, 0]);

            inject_cmd(0x201b, &[2, 0]);
            runner.serve_one().await;
            expect_command_complete(0x201b, HCI_UNKNOWN_CONNECTION, &[2, 0]);
        });
    }

    /// Drain every queued controller event, including the lifecycle pair a
    /// disconnect/reconnect produces, so the next command sees an idle channel.
    fn drain_controller(runner: &mut SoftRunner) {
        while runner.pump_once() {
            while transport::try_receive_controller_packet().is_some() {}
        }
        while transport::try_receive_controller_packet().is_some() {}
    }

    #[test]
    fn ltk_reply_does_not_survive_disconnect_and_reconnect() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        let mut params = [0u8; 18];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x33; 16]);

        pollster::block_on(async {
            inject_cmd(0x201a, &params);
            runner.serve_one().await;
            expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
        });

        // The reply was queued for the first link; every link uses handle 1, so
        // the epoch is the only thing that can reject it after a reconnect.
        runner.bridge.disconnected(0x13);
        runner.bridge.connected(connection_info()).unwrap();
        drain_controller(&mut runner);
        assert!(runner.take_ltk_reply().is_none());

        // A fresh reply on the new link still reaches the RF owner.
        pollster::block_on(async {
            inject_cmd(0x201a, &params);
            runner.serve_one().await;
            expect_command_complete(0x201a, HCI_SUCCESS, &[1, 0]);
        });
        assert_eq!(runner.take_ltk_reply(), Some(LtkReply::Key([0x33; 16])));
    }

    #[test]
    fn enable_encryption_does_not_survive_disconnect_and_reconnect() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        let mut info = connection_info();
        info.role = crate::ll::Role::Central;
        runner.bridge.connected(info).unwrap();
        drain_controller(&mut runner);

        let mut params = [0u8; 28];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[12..28].copy_from_slice(&[0x5a; 16]);

        pollster::block_on(async {
            inject_cmd(0x2019, &params);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_SUCCESS);
        });

        runner.bridge.disconnected(0x13);
        runner.bridge.connected(info).unwrap();
        drain_controller(&mut runner);
        assert!(runner.take_encryption_request().is_none());

        // A stale entry must not make the new link look busy.
        pollster::block_on(async {
            inject_cmd(0x2019, &params);
            runner.serve_one().await;
            expect_command_status(0x2019, HCI_SUCCESS);
        });
        assert_eq!(
            runner.take_encryption_request(),
            Some(EnableEncryption {
                handle: 1,
                rand: [0; 8],
                ediv: 0,
                ltk: [0x5a; 16],
            })
        );
    }

    #[test]
    fn security_events_keep_the_disconnect_slot() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        // Fill the event queue down to the lifecycle reserve.
        while runner.bridge.connection_updated(0, 30, 1, 300).is_ok() {}
        // Only the reserved disconnect slot is left; security events must not
        // take it.
        assert_eq!(
            runner.bridge.encryption_change(1, 0, 1),
            Err(BridgeError::Full)
        );
        assert_eq!(
            runner.bridge.ltk_request(1, [0; 8], 0),
            Err(BridgeError::Full)
        );
        // Disconnection still finds its slot instead of panicking, and the
        // queued event survives the full queue intact.
        runner.bridge.disconnected(0x13);
        assert!(!runner.bridge.is_connected());
        let mut disconnect = None;
        while runner.pump_once() {
            while let Some(packet) = transport::try_receive_controller_packet() {
                let payload = packet.payload();
                if payload.first() == Some(&0x05) {
                    disconnect = Some(payload[1..].to_vec());
                }
            }
        }
        while let Some(packet) = transport::try_receive_controller_packet() {
            let payload = packet.payload();
            if payload.first() == Some(&0x05) {
                disconnect = Some(payload[1..].to_vec());
            }
        }
        // [code 0x05][param len 4][status 0][handle 1][reason 0x13]
        assert_eq!(disconnect.as_deref(), Some(&[4, 0, 1, 0, 0x13][..]));
    }

    #[test]
    fn ltk_request_and_encryption_change_events() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);

        assert!(runner.push_ltk_request([0xa5; 8], 0xbeef));
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        assert_eq!(
            event.payload(),
            &[0x3e, 13, 5, 1, 0, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xa5, 0xef, 0xbe,]
        );

        assert!(runner.encryption_change(1, 0, 1));
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload(),
            &[0x08, 4, 0, 1, 0, 1]
        );
    }

    #[test]
    fn ltk_request_is_refused_when_the_host_disabled_the_event() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        runner.bridge.set_masks(u64::MAX, 0);
        assert!(!runner.push_ltk_request([0; 8], 0));
        // Encryption Change is a normal event; a disabled mask is not an error.
        assert!(runner.encryption_change(1, 0, 1));
    }

    #[test]
    fn connection_complete_reports_central_role_and_clock_accuracy() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let mut info = connection_info();
        info.role = crate::ll::Role::Central;
        info.master_clock_accuracy = 3;
        runner.bridge.connected(info).unwrap();
        assert!(runner.pump_once());
        let event = transport::try_receive_controller_packet().unwrap();
        let payload = event.payload();
        assert_eq!(payload[0], 0x3e);
        assert_eq!(payload[2], 0x01);
        assert_eq!(payload[6], 0); // Central (parameters[4])
        assert_eq!(payload[20], 3); // master clock accuracy (parameters[18])
    }

    fn info_h(handle: u16) -> super::super::connection::ConnectionInfo {
        super::super::connection::ConnectionInfo {
            handle,
            ..connection_info()
        }
    }

    #[cfg(not(feature = "small-ram"))]
    fn connect_two(runner: &mut SoftRunner) {
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
        drain_controller(runner);
    }

    #[cfg(not(feature = "small-ram"))]
    fn connect_all(runner: &mut SoftRunner) {
        for slot in 0..MAX_LINKS {
            runner
                .bridge_slot_mut(slot as u8)
                .connected(info_h(slot as u16 + 1))
                .unwrap();
        }
        drain_controller(runner);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn two_slots_share_the_handle_namespace_but_keep_separate_tags() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        assert_eq!(
            runner.bridge_slot_mut(1).connected(info_h(1)),
            Err(BridgeError::InvalidPacket)
        );
        runner.bridge_slot_mut(1).connected(info_h(2)).unwrap();
        drain_controller(&mut runner);

        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[0x11]))
            .unwrap();
        runner
            .bridge_slot_mut(1)
            .enqueue_tx(&acl(2, 0, &[0x22]))
            .unwrap();
        let t0 = runner.bridge_slot_mut(0).take_tx_acl().unwrap().tag;
        let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;
        assert!(!runner.bridge_slot_mut(1).ack_tx(t0));
        assert!(!runner.bridge_slot_mut(0).ack_tx(t1));
        assert!(runner.bridge_slot_mut(0).ack_tx(t0));
        assert!(runner.bridge_slot_mut(1).ack_tx(t1));
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn closing_one_link_keeps_the_other_links_state() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[1]))
            .unwrap();
        runner
            .bridge_slot_mut(1)
            .enqueue_tx(&acl(2, 0, &[2]))
            .unwrap();
        let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;
        assert!(runner.push_ltk_request_on(2, [7; 8], 0));

        // Host answers slot 1's LTK request.
        let mut cmd = [0u8; 21];
        cmd[0..2].copy_from_slice(&0x201au16.to_le_bytes());
        cmd[2] = 18;
        cmd[3..5].copy_from_slice(&2u16.to_le_bytes());
        cmd[5..21].copy_from_slice(&[0x44; 16]);
        runner.handle_command(&cmd);

        let key0 = runner.bridge_slot(0).link_key();
        let key1 = runner.bridge_slot(1).link_key();
        runner.connection_closed_on(key0, 0x13);

        assert!(!runner.bridge_slot(0).is_connected());
        assert!(runner.bridge_slot(1).is_connected());
        assert!(runner.bridge_slot_mut(1).ack_tx(t1));
        assert_eq!(
            runner.take_ltk_reply_for(key1),
            Some(LtkReply::Key([0x44; 16]))
        );
    }

    #[test]
    fn a_stale_close_does_not_touch_a_reused_handle() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        let old = runner.bridge_slot(0).link_key();
        runner.connection_closed_on(old, 0x13);

        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[9]))
            .unwrap();
        runner.connection_closed_on(old, 0x13);

        assert!(runner.bridge_slot(0).is_connected());
        assert!(runner.bridge_slot_mut(0).take_tx_acl().is_some());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn pump_alternates_between_filled_links() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        runner.bridge_slot_mut(0).receive_acl(2, &[0xaa]).unwrap();
        runner.bridge_slot_mut(1).receive_acl(2, &[0xbb]).unwrap();

        let mut seen = [0u16; 2];
        for entry in &mut seen {
            assert!(runner.pump_once());
            let packet = transport::try_receive_controller_packet().unwrap();
            *entry = u16::from_le_bytes([packet.payload()[0], packet.payload()[1]]) & 0x0fff;
        }
        seen.sort_unstable();
        assert_eq!(seen, [1, 2]);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_blocked_link_does_not_block_the_other_links_output() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        for _ in 0..5 {
            runner
                .bridge_slot_mut(0)
                .enqueue_tx(&acl(1, 0, &[1]))
                .unwrap();
        }
        transport::try_send_host_packet(acl(1, 0, &[9])).unwrap();
        // The sixth ACL cannot enter: it is held instead of being dropped.
        assert!(!runner.pump_once());
        assert!(runner.pending_input[0].is_some());

        // The blocked link must not stop the other link's queued response.
        runner.bridge_slot_mut(1).receive_acl(2, &[7]).unwrap();
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let handle = u16::from_le_bytes([packet.payload()[0], packet.payload()[1]]) & 0x0fff;
        assert_eq!(handle, 2);
        assert!(runner.pending_input[0].is_some());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_full_link_does_not_starve_the_other() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        while runner
            .bridge_slot_mut(0)
            .connection_updated(0, 30, 1, 300)
            .is_ok()
        {}
        runner
            .bridge_slot_mut(1)
            .connection_updated(0, 30, 1, 300)
            .unwrap();

        let mut handles = [0u16; 4];
        for handle in &mut handles {
            assert!(runner.pump_once());
            let packet = transport::try_receive_controller_packet().unwrap();
            *handle = u16::from_le_bytes([packet.payload()[4], packet.payload()[5]]);
        }
        // Slot 1's single event reaches the Host after one slot-0 event, not
        // after slot 0's whole backlog.
        assert_eq!(handles[..2], [1, 2]);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn reset_is_global_across_both_slots() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        runner
            .bridge_slot_mut(0)
            .enqueue_tx(&acl(1, 0, &[1]))
            .unwrap();
        runner
            .bridge_slot_mut(1)
            .enqueue_tx(&acl(2, 0, &[2]))
            .unwrap();
        let t0 = runner.bridge_slot_mut(0).take_tx_acl().unwrap().tag;
        let t1 = runner.bridge_slot_mut(1).take_tx_acl().unwrap().tag;

        inject_cmd(0x0c03, &[]);
        assert!(runner.pump_once());
        runner.bridge_slot_mut(0).reset_finished();
        // Slot 1 has not stopped yet, so no Command Complete is allowed.
        assert!(!runner.pump_once());
        assert!(transport::try_receive_controller_packet().is_none());
        runner.bridge_slot_mut(1).reset_finished();
        assert!(runner.pump_once());
        expect_command_complete(0x0c03, 0, &[]);

        assert!(!runner.bridge_slot(0).is_connected());
        assert!(!runner.bridge_slot(1).is_connected());
        assert!(!runner.bridge_slot_mut(0).ack_tx(t0));
        assert!(!runner.bridge_slot_mut(1).ack_tx(t1));
        assert!(transport::published_key(1).is_none());
        assert!(transport::published_key(2).is_none());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_handle_cannot_reopen_elsewhere_before_its_lifecycle_event_is_delivered() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        // Deliver the Connection Complete so only the disconnect is pending.
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload()[0],
            0x3e
        );

        runner.bridge_slot_mut(0).disconnected(0x13);
        // Slot rotation starts at slot 1: reusing the handle now would hand
        // the Host a second connect before the promised disconnect.
        runner.flush_slot = 1;
        assert_eq!(
            runner.bridge_slot_mut(1).connected(info_h(1)),
            Err(BridgeError::HandleRetiring)
        );
        assert!(runner.bridge_slot(1).handle().is_none());

        assert!(runner.pump_once());
        let disconnect = transport::try_receive_controller_packet().unwrap();
        assert_eq!(disconnect.payload()[0], 0x05);
        assert_eq!(&disconnect.payload()[3..5], &[1, 0]);

        runner.bridge_slot_mut(1).connected(info_h(1)).unwrap();
        assert!(runner.pump_once());
        let connect = transport::try_receive_controller_packet().unwrap();
        assert_eq!(connect.payload()[0], 0x3e);
        assert_eq!(&connect.payload()[4..6], &[1, 0]);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_handle_cannot_reopen_elsewhere_while_old_link_events_are_queued() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // No Disconnection Complete is promised, so only the DLE event remains
        // queued and it alone must delay the cross-slot reopen.
        runner
            .bridge_slot_mut(0)
            .set_masks(u64::MAX & !(1u64 << 4), 0x1f);
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        assert!(runner.pump_once());
        assert_eq!(
            transport::try_receive_controller_packet()
                .unwrap()
                .payload()[0],
            0x3e
        );

        runner
            .bridge_slot_mut(0)
            .set_masks(u64::MAX & !(1u64 << 4), 0x1f | (1 << 6));
        runner
            .bridge_slot_mut(0)
            .data_length_change(27, 328, 27, 328)
            .unwrap();
        runner.bridge_slot_mut(0).disconnected(0x13);
        assert_eq!(
            runner.bridge_slot_mut(1).connected(info_h(1)),
            Err(BridgeError::HandleRetiring)
        );

        assert!(runner.pump_once());
        let stale = transport::try_receive_controller_packet().unwrap();
        assert_eq!(stale.payload()[0], 0x3e, "the old DLE event is delivered");
        runner.bridge_slot_mut(1).connected(info_h(1)).unwrap();
    }

    #[test]
    fn reconnecting_in_the_same_slot_keeps_its_events_in_order() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();
        runner.bridge_slot_mut(0).disconnected(0x13);
        // Same-slot reuse is safe: one FIFO queue orders both events.
        runner.bridge_slot_mut(0).connected(info_h(1)).unwrap();

        let mut kinds = std::vec::Vec::new();
        while runner.pump_once() {
            while let Some(packet) = transport::try_receive_controller_packet() {
                kinds.push(packet.payload()[0]);
            }
        }
        while let Some(packet) = transport::try_receive_controller_packet() {
            kinds.push(packet.payload()[0]);
        }
        assert_eq!(kinds, std::vec![0x3e, 0x05, 0x3e]);
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn security_pending_is_per_link_and_survives_the_other_close() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        let k0 = runner.bridge_slot(0).link_key();
        let k1 = runner.bridge_slot(1).link_key();

        // The Host answers the LTK request on both links.
        let mut params = [0u8; 18];
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x11; 16]);
        inject_cmd(0x201a, &params);
        assert!(runner.pump_once());
        expect_command_complete(0x201a, 0, &[1, 0]);
        params[0..2].copy_from_slice(&2u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x22; 16]);
        inject_cmd(0x201a, &params);
        assert!(runner.pump_once());
        expect_command_complete(0x201a, 0, &[2, 0]);

        // Each accessor sees one link only, and exactly once.
        assert_eq!(
            runner.take_ltk_reply(),
            Some(LtkReply::Key([0x11; 16])),
            "slot-0 accessor"
        );
        assert_eq!(
            runner.take_ltk_reply_for(k1),
            Some(LtkReply::Key([0x22; 16]))
        );
        assert_eq!(runner.take_ltk_reply_for(k1), None);
        assert!(runner.take_ltk_reply().is_none());

        // Queue again, then close link 0: link 1's answer must survive.
        inject_cmd(0x201a, &params);
        assert!(runner.pump_once());
        params[0..2].copy_from_slice(&1u16.to_le_bytes());
        params[2..18].copy_from_slice(&[0x11; 16]);
        inject_cmd(0x201a, &params);
        assert!(runner.pump_once());
        runner.connection_closed_on(k0, 0x13);
        assert_eq!(
            runner.take_ltk_reply_for(k0),
            None,
            "closing link 0 clears it"
        );
        assert_eq!(
            runner.take_ltk_reply_for(k1),
            Some(LtkReply::Key([0x22; 16])),
            "link 1's answer survives"
        );
        assert!(runner.take_ltk_reply().is_none());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn the_n1_close_entry_cannot_retire_the_other_link() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        let k1 = runner.bridge_slot(1).link_key();

        // Both links queue an LTK answer through the real command path.
        let mut params = [0u8; 18];
        for (handle, byte) in [(1u16, 0x11u8), (2, 0x22)] {
            params[0..2].copy_from_slice(&handle.to_le_bytes());
            params[2..18].copy_from_slice(&[byte; 16]);
            inject_cmd(0x201a, &params);
            assert!(runner.pump_once());
            expect_command_complete(0x201a, 0, &[handle as u8, 0]);
        }

        // The N=1 entry acts on slot 0 only.
        runner.connection_closed(0x13);
        assert!(!runner.bridge_slot(0).is_connected());
        assert!(runner.bridge_slot(1).is_connected());
        assert_eq!(
            runner.take_ltk_reply_for(k1),
            Some(LtkReply::Key([0x22; 16])),
            "slot 1's answer survives the legacy close"
        );

        // Calling it again while slot 0 is idle is a no-op for slot 1.
        runner.connection_closed(0x13);
        assert!(runner.bridge_slot(1).is_connected());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn encryption_requests_are_queued_per_link() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        for (slot, handle) in [(0u8, 1u16), (1, 2)] {
            let info = super::super::connection::ConnectionInfo {
                role: crate::ll::Role::Central,
                ..info_h(handle)
            };
            runner.bridge_slot_mut(slot).connected(info).unwrap();
        }
        drain_controller(&mut runner);

        for handle in [1u16, 2] {
            let mut params = [0u8; 28];
            params[0..2].copy_from_slice(&handle.to_le_bytes());
            params[2..10].copy_from_slice(&[handle as u8; 8]);
            params[10..12].copy_from_slice(&0u16.to_le_bytes());
            params[12..28].copy_from_slice(&[handle as u8 + 0x30; 16]);
            inject_cmd(0x2019, &params);
            assert!(runner.pump_once());
            expect_command_status(0x2019, HCI_SUCCESS);
        }

        // Taking one link's request leaves the other in place.
        assert_eq!(
            runner
                .take_encryption_request_on(1)
                .map(|request| request.handle),
            Some(2)
        );
        assert!(runner.take_encryption_request_on(1).is_none());
        assert_eq!(
            runner
                .take_encryption_request()
                .map(|request| request.handle),
            Some(1),
            "slot-0 accessor"
        );
        assert!(runner.take_encryption_request_on(0).is_none());
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn close_link_slot_retires_only_that_links_security_work() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        for (slot, handle) in [(0u8, 1u16), (1, 2)] {
            let info = super::super::connection::ConnectionInfo {
                role: crate::ll::Role::Central,
                ..info_h(handle)
            };
            runner.bridge_slot_mut(slot).connected(info).unwrap();
        }
        drain_controller(&mut runner);
        for handle in [1u16, 2] {
            let mut params = [0u8; 28];
            params[0..2].copy_from_slice(&handle.to_le_bytes());
            params[2..10].copy_from_slice(&[handle as u8; 8]);
            params[10..12].copy_from_slice(&0u16.to_le_bytes());
            params[12..28].copy_from_slice(&[handle as u8 + 0x30; 16]);
            inject_cmd(0x2019, &params);
            assert!(runner.pump_once());
            expect_command_status(0x2019, HCI_SUCCESS);
        }

        // The RF owner retires slot 1 after a scheduler-level close.
        runner.close_link_slot(1, 0x08);
        assert!(!runner.bridge_slot(1).is_connected());
        assert!(runner.take_encryption_request_on(1).is_none());
        assert!(runner.bridge_slot(0).is_connected());
        assert!(
            runner.take_encryption_request_on(0).is_some(),
            "the other link keeps its queued request"
        );
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_busy_output_does_not_starve_input() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        // Keep slot 0's output queue non-empty for the whole window.
        for _ in 0..8 {
            let _ = runner.bridge_slot_mut(0).connection_updated(0, 24, 0, 200);
        }
        inject_cmd(0x1009, &[]);

        let mut answered = false;
        for _ in 0..16 {
            runner.pump_once();
            while let Some(packet) = transport::try_receive_controller_packet() {
                let payload = packet.payload();
                if payload[0] == 0x0e && u16::from_le_bytes([payload[3], payload[4]]) == 0x1009 {
                    answered = true;
                }
            }
        }
        assert!(answered, "input starved behind continuous output");
    }

    #[test]
    #[cfg(not(feature = "small-ram"))]
    fn a_full_link_does_not_hold_the_shared_input() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        connect_two(&mut runner);
        for _ in 0..5 {
            runner
                .bridge_slot_mut(0)
                .enqueue_tx(&acl(1, 0, &[1]))
                .unwrap();
        }
        transport::try_send_host_packet(acl(1, 0, &[9])).unwrap();
        assert!(!runner.pump_once());
        assert!(runner.pending_input[0].is_some());

        // A command queued behind the held ACL is still answered.
        inject_cmd(0x1009, &[]);
        let mut answered = false;
        for _ in 0..8 {
            runner.pump_once();
            while let Some(packet) = transport::try_receive_controller_packet() {
                let payload = packet.payload();
                if payload[0] == 0x0e && u16::from_le_bytes([payload[3], payload[4]]) == 0x1009 {
                    answered = true;
                }
            }
        }
        assert!(answered, "the blocked link wedged the shared input");
        assert!(
            runner.pending_input[0].is_some(),
            "the held ACL is not dropped"
        );
    }

    #[test]
    fn reset_while_only_a_background_role_runs_waits_for_the_radio() {
        let _guard = test_lock();
        for scanning in [false, true] {
            transport::drain_channels_for_test();
            let mut runner = SoftRunner::new();
            if scanning {
                runner.scan.enabled = true;
            } else {
                runner.ll.adv.enabled = true;
            }
            inject_cmd(0x0c03, &[]);
            assert!(runner.pump_once());
            assert_eq!(
                runner.bridge.take_radio_request(),
                Some(super::super::connection::RadioRequest::Reset),
                "the owner still gets the stop request"
            );

            // No Command Complete while the radio may still transmit.
            assert!(!runner.pump_once());
            assert!(transport::try_receive_controller_packet().is_none());

            runner.reset_radio_stopped();
            assert!(!runner.pump_once(), "the slot must retire as well");
            runner.bridge.reset_finished();
            assert!(runner.pump_once());
            expect_command_complete(0x0c03, 0, &[]);
            assert!(!runner.adv_enabled());
            assert!(!runner.scan.enabled);
        }
    }

    #[cfg(feature = "small-ram")]
    #[test]
    fn small_ram_runs_one_link_slot_and_reuses_it() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        assert_eq!(MAX_LINKS, 1);
        assert!(runner.link_bridge(0).is_some());
        assert!(runner.link_bridge(1).is_none());
        assert!(runner.any_link_connected());

        runner.bridge.disconnected(0x13);
        assert!(!runner.any_link_connected());
        runner.bridge.connected(connection_info()).unwrap();
        assert!(runner.any_link_connected());
    }

    #[cfg(feature = "small-ram")]
    #[test]
    fn small_ram_event_queue_keeps_a_lifecycle_slot() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        open(&mut runner);
        runner.bridge.set_masks(u64::MAX, 0x1f);
        let mut queued = 0;
        while runner.bridge.connection_updated(0, 32, 0, 300).is_ok() {
            queued += 1;
            assert!(queued < 16);
        }
        // One slot stays reserved for Disconnection Complete.
        assert_eq!(queued + 1, super::super::connection::EVENT_CAPACITY);
        runner.bridge.disconnected(0x08);
        assert!(!runner.bridge.is_connected());
    }

    fn ext_primary(adi: u16, aux: [u8; 3]) -> [u8; 16] {
        let mut dma = [0u8; 16];
        dma[0] = 0x47; // ADV_EXT_IND, TxAdd random
        dma[1] = 7;
        dma[2] = 0x06; // AdvMode 00b, ExtHdrLen 6
        dma[3] = 0x18; // ADI | AuxPtr
        dma[4..6].copy_from_slice(&adi.to_le_bytes());
        dma[6..9].copy_from_slice(&aux);
        dma
    }

    fn ext_aux(adi: u16, adv_a: [u8; 6], data: &[u8]) -> std::vec::Vec<u8> {
        let mut pdu = std::vec![0u8; 2 + 10 + data.len()];
        pdu[0] = 0x47;
        pdu[1] = (10 + data.len()) as u8;
        pdu[2] = 0x09; // AdvMode 00b, ExtHdrLen 9
        pdu[3] = 0x09; // AdvA | ADI
        pdu[4..10].copy_from_slice(&adv_a);
        pdu[10..12].copy_from_slice(&adi.to_le_bytes());
        pdu[12..].copy_from_slice(data);
        pdu
    }

    fn enable_ext_scan(runner: &mut SoftRunner, duplicates: bool) {
        // One block for the only supported primary PHY: passive, 30 ms
        // interval, 15 ms window.
        let params = [
            0u8, 0, 0x01, // public, unfiltered, LE 1M
            0, 0x30, 0x00, 0x18, 0x00, // 1M
        ];
        pollster::block_on(async {
            // LE Set Event Mask: legacy reports plus extended reports.
            inject_cmd(0x2001, &[0x1f, 0x10, 0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, u8::from(duplicates), 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
    }

    fn ext_report<'a>(
        primary: &'a scan::Pdu<'a>,
        secondary: &'a scan::Pdu<'a>,
        data: &'a [u8],
    ) -> scan::ExtReport<'a> {
        scan::ExtReport {
            primary: primary.ext_header().unwrap(),
            secondary: Some(secondary.ext_header().unwrap()),
            data,
            primary_phy: 1,
            secondary_phy: 2,
            data_status: 0,
            rssi: -42,
        }
    }

    #[test]
    fn ext_scan_params_accept_one_block_per_phy() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, false);
        let state = runner.ext_scan_state();
        assert!(state.enabled);
        assert_eq!(state.phys, 0x01);
        assert_eq!(state.interval_slots, 0x30);
        assert_eq!(state.window_slots, 0x18);
        assert_eq!(state.own_addr_type, 0);
        assert_eq!(state.scan_type, 0);
    }

    #[test]
    fn extended_roles_gate_address_fal_rl_and_create_conn() {
        // Extended Scan/Adv must behave like legacy for Set Random Address,
        // FAL/RL edits, and Create Connection must stop Extended Scan.
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x21]);

        pollster::block_on(async {
            // Filtered Extended Scan pins the Filter Accept List.
            inject_cmd(0x2041, &[0, 1, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
            assert!(runner.ext_scan_state().enabled);

            inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
            runner.serve_one().await;
            expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);

            // 0x2035 writes the same shared random address; refuse it too.
            inject_cmd(0x2035, &[0, 0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
            runner.serve_one().await;
            expect_command_complete(0x2035, HCI_COMMAND_DISALLOWED, &[]);

            let fal = [0u8, 1, 2, 3, 4, 5, 0];
            inject_cmd(0x2011, &fal);
            runner.serve_one().await;
            expect_command_complete(0x2011, HCI_COMMAND_DISALLOWED, &[]);

            // Resolution On + Extended Scan blocks RL edits / disable.
            inject_cmd(0x2042, &[0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
            inject_cmd(0x202d, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &[0, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
            inject_cmd(0x2027, &[0u8; 39]);
            runner.serve_one().await;
            expect_command_complete(0x2027, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x202d, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x202d, HCI_COMMAND_DISALLOWED, &[]);

            // Create Connection clears Extended Scan like legacy scanning.
            inject_cmd(0x200d, &create_params([1, 2, 3, 4, 5, 6]));
            runner.serve_one().await;
            expect_command_status(0x200d, HCI_SUCCESS);
            assert!(!runner.ext_scan_state().enabled);
            assert!(runner.pending_connect().is_some());

            // 0x2035 is refused while initiating.
            inject_cmd(0x2035, &[0, 0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x22]);
            runner.serve_one().await;
            expect_command_complete(0x2035, HCI_COMMAND_DISALLOWED, &[]);

            // Extended Adv also refuses Set Random Address.
            inject_cmd(0x200e, &[]);
            runner.serve_one().await;
            expect_command_complete(0x200e, HCI_SUCCESS, &[]);
            let cancel_evt = transport::try_receive_controller_packet().unwrap();
            assert_eq!(cancel_evt.payload()[0], 0x3e);
            assert_eq!(cancel_evt.payload()[2], 0x01);
            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
            inject_cmd(0x2005, &[0xC1, 0xFF, 0xEE, 0x00, 0x00, 0x33]);
            runner.serve_one().await;
            expect_command_complete(0x2005, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn ext_scan_params_validate_ranges_and_phys() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let ok = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];

        pollster::block_on(async {
            for (params, status) in [
                (&[0u8, 0][..], HCI_INVALID_PARAMETERS),
                (
                    &[0u8, 0, 0x00, 0, 0x30, 0x00, 0x18, 0x00][..],
                    HCI_INVALID_PARAMETERS,
                ),
                // Bit 2 is Coded; bits 1 and 3+ are reserved. No primary 2M.
                (
                    &[0u8, 0, 0x04, 0, 0x30, 0x00, 0x18, 0x00][..],
                    HCI_UNSUPPORTED_FEATURE,
                ),
                (
                    &[0u8, 0, 0x02, 0, 0x30, 0x00, 0x18, 0x00][..],
                    HCI_UNSUPPORTED_FEATURE,
                ),
                (
                    &[0u8, 0, 0x08, 0, 0x30, 0x00, 0x18, 0x00][..],
                    HCI_UNSUPPORTED_FEATURE,
                ),
                // One block only; the mask selects exactly one PHY.
                (
                    &[
                        0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00, 0, 0x30, 0x00, 0x18, 0x00,
                    ][..],
                    HCI_INVALID_PARAMETERS,
                ),
                // Active scanning, interval/window bounds, window > interval.
                (
                    &[0u8, 0, 0x01, 1, 0x30, 0x00, 0x18, 0x00][..],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    &[0u8, 0, 0x01, 0, 0x03, 0x00, 0x03, 0x00][..],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    &[0u8, 0, 0x01, 0, 0x30, 0x00, 0x31, 0x00][..],
                    HCI_INVALID_PARAMETERS,
                ),
            ] {
                inject_cmd(0x2041, params);
                runner.serve_one().await;
                expect_command_complete(0x2041, status, &[]);
            }
            // The exact block for the mask is required.
            inject_cmd(0x2041, &ok);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
        });
        assert_eq!(runner.ext_scan_state().phys, 0x01);

        // Already-enabled scanning refuses a parameter change.
        enable_ext_scan(&mut runner, false);
        pollster::block_on(async {
            inject_cmd(0x2041, &ok);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn ext_scan_enable_validates_duration_and_period() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];

        pollster::block_on(async {
            inject_cmd(0x2041, &params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            for (bytes, status) in [
                ([2u8, 0, 0, 0, 0, 0], HCI_INVALID_PARAMETERS),
                ([1, 2, 0, 0, 0, 0], HCI_INVALID_PARAMETERS),
                // A period without a duration, and one shorter than it.
                ([1, 0, 0, 0, 1, 0], HCI_INVALID_PARAMETERS),
                ([1, 0, 200, 0, 1, 0], HCI_INVALID_PARAMETERS),
                ([0, 0xaa, 0xff, 0xff, 0xff, 0xff], HCI_SUCCESS),
            ] {
                inject_cmd(0x2042, &bytes);
                runner.serve_one().await;
                expect_command_complete(0x2042, status, &[]);
            }
        });
    }

    #[test]
    fn legacy_and_extended_scan_are_mutually_exclusive() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        runner.set_random_addr([0xC1, 0xFF, 0xEE, 0, 0, 0x21]);
        let mut params = scan_params();

        pollster::block_on(async {
            inject_cmd(0x200b, &params);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &[0, 0, 1, 0, 0x30, 0x00, 0x18, 0x00]);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x200c, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
        });

        enable_ext_scan(&mut runner, false);
        params[5] = 0;
        pollster::block_on(async {
            inject_cmd(0x200b, &params);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);
        });
    }

    #[test]
    fn ext_scan_report_encodes_the_event() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, false);
        let data = [0x02, 0x01, 0x06, 0x03, 0xff, 0x34, 0x12];
        let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];
        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x20]);
        let aux_dma = ext_aux(0x1123, adv_a, &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();

        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[0], 0x3e);
        assert_eq!(p[1], 33, "subevent + count + 24 fixed + 7 data");
        assert_eq!(p[2], 0x0d);
        assert_eq!(p[3], 1);
        assert_eq!(&p[4..6], &[0x00, 0x00], "complete, non-connectable");
        assert_eq!(p[6], 1, "random AdvA");
        assert_eq!(&p[7..13], &adv_a);
        assert_eq!(p[13], 1, "primary 1M");
        assert_eq!(p[14], 2, "secondary 2M");
        assert_eq!(p[15], 1, "SID from ADI");
        assert_eq!(p[16], 0x7f, "Tx power unavailable");
        assert_eq!(p[17], (-42i8) as u8);
        assert_eq!(&p[18..20], &[0, 0], "no periodic interval");
        assert_eq!(p[20], 0, "no direct address");
        assert_eq!(&p[21..27], &[0; 6]);
        assert_eq!(p[27], 7);
        assert_eq!(&p[28..35], &data);
    }

    #[test]
    fn ext_scan_duplicate_filter_uses_the_sid() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, true);
        let data = [0x02, 0x01, 0x06];
        let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];

        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x1123, adv_a, &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
        assert!(!runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));

        // A different advertising set (SID 2) is not a duplicate.
        let primary_dma = ext_primary(0x2123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x2123, adv_a, &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
    }

    #[test]
    fn ext_scan_report_truncates_oversized_data() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, false);
        let data = [0xab; 240];
        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x1123, [1; 6], &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();

        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[1] as usize, 26 + EXT_REPORT_DATA_MAX);
        assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
        assert_eq!(p[4] & 0x60, 0x40, "data status = truncated");
        assert_eq!(p[27], EXT_REPORT_DATA_MAX as u8);
        assert!(p[28..].iter().all(|&b| b == 0xab));
        assert_eq!(p[28..].len(), EXT_REPORT_DATA_MAX);
    }

    #[test]
    fn report_data_caps_follow_hci_packet_capacity() {
        assert_eq!(EXT_REPORT_DATA_MAX, transport::HCI_PACKET_CAPACITY - 28);
        assert_eq!(
            PERIODIC_REPORT_DATA_MAX,
            transport::HCI_PACKET_CAPACITY - 10
        );
        if transport::HCI_PACKET_CAPACITY == 128 {
            assert_eq!(EXT_REPORT_DATA_MAX, 100);
            assert_eq!(PERIODIC_REPORT_DATA_MAX, 118);
        }
    }

    #[test]
    fn report_data_fits_or_truncates_at_packet_capacity() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, false);

        let fit = std::vec![0xcd; EXT_REPORT_DATA_MAX];
        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x1123, [1; 6], &fit);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &fit)));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
        assert_eq!(p[4] & 0x60, 0, "data status = complete");
        assert_eq!(p[27] as usize, EXT_REPORT_DATA_MAX);
        assert_eq!(&p[28..], fit.as_slice());

        transport::drain_channels_for_test();
        let over = std::vec![0xcd; EXT_REPORT_DATA_MAX + 1];
        let aux_dma = ext_aux(0x1123, [1; 6], &over);
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &over)));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(packet.len, transport::HCI_PACKET_CAPACITY);
        assert_eq!(p[4] & 0x60, 0x40, "data status = truncated");
        assert_eq!(p[27] as usize, EXT_REPORT_DATA_MAX);

        transport::drain_channels_for_test();
        periodic_event_mask(&mut runner);
        let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
        let mut params = [0u8; 14];
        params[1] = 5;
        params[2] = 1;
        params[3..9].copy_from_slice(&addr);
        params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
        pollster::block_on(async {
            inject_cmd(0x2044, &params);
            runner.serve_one().await;
            expect_command_status(0x2044, HCI_SUCCESS);
        });
        let request = runner.pending_create_sync().unwrap();
        assert!(runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
        assert!(runner.pump_once());
        let _ = transport::try_receive_controller_packet().unwrap();

        let fit = std::vec![0x5a; PERIODIC_REPORT_DATA_MAX];
        assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &fit));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
        assert_eq!(p[8], 0, "data status = complete");
        assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
        assert_eq!(&p[10..], fit.as_slice());

        let over = std::vec![0x5a; PERIODIC_REPORT_DATA_MAX + 1];
        assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &over));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
        assert_eq!(p[8], 0x02, "data status = truncated");
        assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
    }

    #[test]
    fn ext_scan_report_anonymous_uses_no_address() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        enable_ext_scan(&mut runner, false);
        let data = [0x02, 0x01, 0x06];
        // Primary: AuxPtr only, no AdvA/ADI. Secondary: no extended header.
        let primary_dma = [0x07, 5, 4, 0x10, 0x19, 0x14, 0x00];
        let aux_dma = [0x07, 4, 0x00, 0x02, 0x01, 0x06];
        let primary = scan::Pdu::parse(&primary_dma, true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();

        assert!(runner.push_ext_adv_report(&ext_report(&primary, &aux, &data)));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[6], 0xff, "Address_Type 0xFF for anonymous advertising");
        assert_eq!(&p[7..13], &[0; 6]);
        assert_eq!(p[15], 0xff, "SID 0xFF without ADI");
    }

    #[test]
    fn ext_scan_report_directed_uses_target_rx_add() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let adv_a = [0xC1, 0xFF, 0xEE, 0, 0, 0x2A];
        let target = [0x42, 0x00, 0x00, 0xEE, 0xFF, 0xC1];
        // Scan with the target address so the directed report is not filtered.
        runner.set_random_addr(target);
        pollster::block_on(async {
            inject_cmd(0x2001, &[0x1f, 0x10, 0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &[1, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00]);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        // Header: ADV_EXT_IND with TxAdd (random AdvA) and RxAdd (random
        // TargetA). ExtHdrLen 13: flags + AdvA + TargetA.
        let mut primary_dma = [0u8; 16];
        primary_dma[0] = 0x87;
        primary_dma[1] = 14;
        primary_dma[2] = 13;
        primary_dma[3] = 0x03;
        primary_dma[4..10].copy_from_slice(&adv_a);
        primary_dma[10..16].copy_from_slice(&target);
        let data = [0x02, 0x01, 0x06];
        let primary = scan::Pdu::parse(&primary_dma, true).unwrap();
        let report = scan::ExtReport {
            primary: primary.ext_header().unwrap(),
            secondary: None,
            data: &data,
            primary_phy: 1,
            secondary_phy: 0,
            data_status: 0,
            rssi: -42,
        };

        assert!(runner.push_ext_adv_report(&report));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[4] & 0x04, 0x04, "directed event type");
        assert_eq!(p[20], 1, "Direct_Address_Type follows RxAdd");
        assert_eq!(&p[21..27], &target);
    }

    #[test]
    fn ext_scan_timeout_retries_when_the_queue_is_full() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
        pollster::block_on(async {
            // Extended reports (subevent 13) and Scan Timeout (subevent 17).
            inject_cmd(0x2001, &[0, 0x10, 0x01, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 1, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        let data = [0x02, 0x01, 0x06];
        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x1123, [1; 6], &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        let report = ext_report(&primary, &aux, &data);
        // Fill the bridge event queue, leaving only the lifecycle reserve.
        let mut queued = 0;
        while runner.push_ext_adv_report(&report) {
            queued += 1;
            assert!(queued < 32);
        }

        assert!(runner.poll_ext_scan(1_000));
        assert!(
            !runner.poll_ext_scan(11_000),
            "expiry must stop scanning even while the event waits for a slot"
        );
        assert!(!runner.ext_scan_state().enabled);
        assert!(runner.ext_scan_state().timeout_pending);
        assert!(!runner.push_ext_adv_report(&report));

        // Even a disable/enable command must not drop the already-expired timeout.
        let mut saw_timeout = false;
        pollster::block_on(async {
            inject_cmd(0x2042, &[0, 0, 0, 0, 0, 0]);
            for _ in 0..64 {
                while let Some(packet) = transport::try_receive_controller_packet() {
                    if packet.payload() == [0x3e, 1, 0x11] {
                        saw_timeout = true;
                    }
                }
                runner.pump_once();
            }
        });
        assert!(!runner.ext_scan_state().timeout_pending);
        assert!(saw_timeout, "LE Scan Timeout was never delivered");
    }

    #[test]
    fn ext_scan_anonymous_reports_are_not_cross_deduplicated() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        pollster::block_on(async {
            inject_cmd(0x2001, &[0, 0x10, 0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &[0, 0, 0x01, 0, 0x30, 0, 0x18, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            // Duplicate filtering enabled.
            inject_cmd(0x2042, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        // Primary ADV_EXT_IND with no AdvA and no ADI (anonymous).
        let anon_a = [0x07u8, 4, 0, 0x02, 0x01, 0x06];
        let anon_b = [0x07u8, 4, 0, 0x02, 0x01, 0x04];
        let pdu_a = scan::Pdu::parse(&anon_a, true).unwrap();
        let pdu_b = scan::Pdu::parse(&anon_b, true).unwrap();
        let rep_a = scan::ExtReport {
            primary: pdu_a.ext_header().unwrap(),
            secondary: None,
            data: &[0x02, 0x01, 0x06],
            primary_phy: 1,
            secondary_phy: 0,
            data_status: 0,
            rssi: -50,
        };
        let rep_b = scan::ExtReport {
            primary: pdu_b.ext_header().unwrap(),
            secondary: None,
            data: &[0x02, 0x01, 0x04],
            primary_phy: 1,
            secondary_phy: 0,
            data_status: 0,
            rssi: -52,
        };
        assert!(runner.push_ext_adv_report(&rep_a));
        assert!(
            runner.push_ext_adv_report(&rep_b),
            "distinct anonymous advertisers must not suppress each other"
        );
    }

    #[test]
    fn ext_scan_period_beyond_u32_microseconds() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
        pollster::block_on(async {
            inject_cmd(0x2041, &params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            // 10 ms duration, Period 65535 * 1.28 s (23.3 h).
            inject_cmd(0x2042, &[1, 0, 1, 0, 0xff, 0xff]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        let period = 0xffffu64 * 1_280_000;
        assert!(
            period > u64::from(u32::MAX),
            "test must cross the u32 range"
        );
        let duration = 10_000u64;
        let step_us = 1_000_000u32;
        let mut now = 1_000u32;
        let mut elapsed = 0u64;
        for _ in 0..=period / u64::from(step_us) {
            let in_window = runner.poll_ext_scan(now);
            assert_eq!(
                in_window,
                elapsed % period < duration,
                "phase drift at elapsed {elapsed} µs"
            );
            now = now.wrapping_add(step_us);
            elapsed += u64::from(step_us);
        }
        assert!(runner.ext_scan_state().enabled);
        // The first poll only latches the clock; the rest accumulate one step.
        assert_eq!(
            runner.ext_scan_state().elapsed_us,
            (period / u64::from(step_us)) * u64::from(step_us)
        );
    }

    #[test]
    fn ext_scan_timeout_and_period() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
        pollster::block_on(async {
            // LE Set Event Mask: LE Scan Timeout (subevent 17).
            inject_cmd(0x2001, &[0, 0, 0x01, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 1, 0, 0, 0]); // 10 ms, one-shot
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        assert!(runner.poll_ext_scan(1_000));
        assert!(runner.poll_ext_scan(10_999));
        assert!(!runner.poll_ext_scan(11_000));
        assert!(!runner.ext_scan_state().enabled);
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        assert_eq!(packet.payload(), &[0x3e, 1, 0x11]);

        // A period restarts the same duration instead of timing out.
        pollster::block_on(async {
            inject_cmd(0x2042, &[1, 0, 1, 0, 1, 0]); // 10 ms each 1.28 s
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
        });
        assert!(runner.poll_ext_scan(20_000));
        assert!(!runner.poll_ext_scan(30_000));
        assert!(runner.poll_ext_scan(1_280_000 + 20_000));
        assert!(runner.ext_scan_state().enabled);
    }

    fn periodic_event_mask(runner: &mut SoftRunner) {
        pollster::block_on(async {
            // Sync Established (14), Report (15), Sync Lost (16).
            inject_cmd(0x2001, &[0, 0xe0, 0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
        });
    }

    #[test]
    fn periodic_adv_commands_configure_and_enable() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        pollster::block_on(async {
            // No set yet: every handle is unknown.
            inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x203e, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            for (params, status) in [
                ([1u8, 0x50, 0, 0x50, 0, 0, 0], HCI_UNKNOWN_ADV_IDENTIFIER),
                ([0, 0x05, 0, 0x50, 0, 0, 0], HCI_INVALID_PARAMETERS),
                ([0, 0x60, 0, 0x50, 0, 0, 0], HCI_INVALID_PARAMETERS),
                ([0, 0x50, 0, 0x50, 0, 0x01, 0], HCI_INVALID_PARAMETERS), // bit0 RFU
            ] {
                inject_cmd(0x203e, &params);
                runner.serve_one().await;
                expect_command_complete(0x203e, status, &[]);
            }
            // Include TxPower is bit 6 (0x0040).
            inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0x40, 0]);
            runner.serve_one().await;
            expect_command_complete(0x203e, HCI_SUCCESS, &[]);
            // 0x203f layout: handle(1), op(1), data_len(1), data.
            inject_cmd(0x203f, &[1, 3, 1, 0xaa]);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
            inject_cmd(0x203f, &[0, 3, 2, 0xaa]);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_INVALID_PARAMETERS, &[]);
            // Periodic advertising needs the extended set on air.
            inject_cmd(0x2040, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2040, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2040, &[2, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2040, HCI_INVALID_PARAMETERS, &[]);
            inject_cmd(0x2040, &[1, 1]);
            runner.serve_one().await;
            expect_command_complete(0x2040, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
            inject_cmd(0x2039, &[1, 1, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2039, HCI_SUCCESS, &[]);
            inject_cmd(0x203f, &[0, 3, 2, 0xaa, 0xbb]);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_SUCCESS, &[]);
            // Enable with IncludeADI (bit 1).
            inject_cmd(0x2040, &[3, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2040, HCI_SUCCESS, &[]);
        });
        let periodic = runner.ll.periodic;
        assert!(periodic.enabled);
        assert!(periodic.include_adi);
        assert_eq!(periodic.interval_slots, 0x50);
        assert_eq!(periodic.properties, 0x0040);
        assert_eq!(periodic.data_len, 2);
        assert!(periodic.sync_info().is_some());
        // A parameter change while enabled is refused.
        pollster::block_on(async {
            inject_cmd(0x203e, &[0, 0x60, 0, 0x60, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x203e, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2040, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2040, HCI_SUCCESS, &[]);
        });
        assert!(!runner.ll.periodic.enabled);
    }

    #[test]
    fn periodic_adv_data_operations_and_capacity() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        pollster::block_on(async {
            inject_cmd(0x2036, &ext_adv_params_bytes(0));
            runner.serve_one().await;
            expect_command_complete(0x2036, HCI_SUCCESS, &[0x7f]);
            inject_cmd(0x203e, &[0, 0x50, 0, 0x50, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x203e, HCI_SUCCESS, &[]);
            // Complete then Intermediate assemble; over-capacity is rejected.
            inject_cmd(0x203f, &[0, 3, 3, 1, 2, 3]);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_SUCCESS, &[]);
            inject_cmd(0x203f, &[0, 0, 2, 4, 5]);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_SUCCESS, &[]);
            let mut stored = 5usize;
            let max_chunk = transport::HCI_PACKET_CAPACITY.saturating_sub(6);
            while stored + max_chunk <= 250 {
                let mut fill = std::vec![0u8; 3 + max_chunk];
                fill[0] = 0;
                fill[1] = 0x00;
                fill[2] = max_chunk as u8;
                inject_cmd(0x203f, &fill);
                runner.serve_one().await;
                expect_command_complete(0x203f, HCI_SUCCESS, &[]);
                stored += max_chunk;
            }
            let overflow = 250 - stored + 1;
            let mut big = std::vec![0u8; 3 + overflow];
            big[0] = 0;
            big[1] = 0x00;
            big[2] = overflow as u8;
            inject_cmd(0x203f, &big);
            runner.serve_one().await;
            expect_command_complete(0x203f, HCI_MEMORY_CAPACITY_EXCEEDED, &[]);
            assert_eq!(runner.ll.periodic.data_len, stored);
        });
        assert_eq!(&runner.ll.periodic.data[..5], &[1, 2, 3, 4, 5]);
    }

    #[test]
    fn create_sync_validates_and_reports() {
        use bt_hci::event::le::{
            LePeriodicAdvertisingReport, LePeriodicAdvertisingSyncEstablished,
            LePeriodicAdvertisingSyncLost,
        };
        use bt_hci::FromHciBytes as _;

        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        periodic_event_mask(&mut runner);
        let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
        let mut params = [0u8; 14];
        params[0] = 0x00;
        params[1] = 5; // SID
        params[2] = 1; // random
        params[3..9].copy_from_slice(&addr);
        params[9..11].copy_from_slice(&0u16.to_le_bytes()); // skip
        params[11..13].copy_from_slice(&0x0064u16.to_le_bytes()); // 1 s
        pollster::block_on(async {
            for (bytes, status) in [
                (
                    [0x08, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [0x04, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0],
                    HCI_UNSUPPORTED_FEATURE,
                ),
                (
                    [
                        0x00, 0x10, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0,
                    ],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [
                        0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0xf4, 0x01, 0x64, 0, 0,
                    ],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x09, 0, 0],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [
                        0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x01, 0x40, 0,
                    ],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [
                        0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 0x20,
                    ],
                    HCI_INVALID_PARAMETERS,
                ),
                (
                    [0x00, 5, 1, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 0, 0, 0x64, 0, 1],
                    HCI_UNSUPPORTED_FEATURE,
                ),
                (
                    [0x01, 5, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x64, 0, 0],
                    HCI_UNKNOWN_ADV_IDENTIFIER,
                ),
            ] {
                inject_cmd(0x2044, &bytes);
                runner.serve_one().await;
                expect_command_status(0x2044, status);
            }
            inject_cmd(0x2044, &params);
            runner.serve_one().await;
            expect_command_status(0x2044, HCI_SUCCESS);
            inject_cmd(0x2044, &params);
            runner.serve_one().await;
            expect_command_status(0x2044, HCI_COMMAND_DISALLOWED);
        });
        let request = runner.pending_create_sync().unwrap();
        assert_eq!(request.addr, addr);
        assert_eq!(request.timeout_10ms, 0x64);
        assert!(runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
        assert!(runner.sync_state().is_some());
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[0], 0x3e);
        assert_eq!(p[2], 0x0e);
        let expected_handle =
            bt_hci::param::SyncHandle::from_hci_bytes_complete(&[0x41, 0]).unwrap();
        let est = LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(&p[3..])
            .expect("bt-hci decode 0x0e");
        assert_eq!(est.sync_handle, expected_handle);
        assert_eq!(est.adv_sid, 5);
        assert_eq!(est.adv_addr.raw(), addr);
        assert_eq!(est.adv_phy, bt_hci::param::PhyKind::Le2M);
        assert_eq!(
            est.periodic_adv_interval,
            bt_hci::param::Duration::from_u16(80)
        );

        // Reports carry Data_Length + Data and decode through bt-hci.
        assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &[1, 2, 3]));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[2], 0x0f);
        let rep = LePeriodicAdvertisingReport::from_hci_bytes_complete(&p[3..])
            .expect("bt-hci decode 0x0f");
        assert_eq!(rep.sync_handle, expected_handle);
        assert_eq!(rep.tx_power, -4);
        assert_eq!(rep.rssi, -50);
        assert_eq!(rep.data, &[1, 2, 3]);

        // Oversized periodic data is truncated to one HCI event packet.
        let oversized = [0x5a; 250];
        assert!(runner.push_periodic_report(-4, -50, 0xff, 0, &oversized));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p[2], 0x0f);
        assert_eq!(packet.len, 10 + PERIODIC_REPORT_DATA_MAX);
        assert_eq!(p[8], 0x02, "data status = truncated");
        assert_eq!(p[9] as usize, PERIODIC_REPORT_DATA_MAX);
        assert!(p[10..].iter().all(|&b| b == 0x5a));

        pollster::block_on(async {
            inject_cmd(0x2059, &[0x41, 0, 0x02]);
            runner.serve_one().await;
            expect_command_complete(0x2059, HCI_UNSUPPORTED_FEATURE, &[]);
            inject_cmd(0x2059, &[0x41, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2059, HCI_SUCCESS, &[]);
        });
        assert!(!runner.push_periodic_report(0, 0, 0xff, 0, &[1]));
        assert!(runner.sync_lost(0x0041));
        assert!(runner.pump_once());
        let packet = transport::try_receive_controller_packet().unwrap();
        let p = packet.payload();
        assert_eq!(p, &[0x3e, 3, 0x10, 0x41, 0]);
        let lost = LePeriodicAdvertisingSyncLost::from_hci_bytes_complete(&p[3..])
            .expect("bt-hci decode 0x10");
        assert_eq!(lost.sync_handle, expected_handle);
        assert!(runner.sync_state().is_none());
    }

    #[test]
    fn periodic_list_commands() {
        use bt_hci::event::le::LePeriodicAdvertisingSyncEstablished;
        use bt_hci::FromHciBytes as _;
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        periodic_event_mask(&mut runner);
        let entry = [1u8, 0xc1, 0xff, 0xee, 0, 0, 0x2a, 7];
        pollster::block_on(async {
            inject_cmd(0x204a, &[]);
            runner.serve_one().await;
            expect_command_complete(0x204a, HCI_SUCCESS, &[PERIODIC_LIST_MAX as u8]);
            inject_cmd(0x2047, &entry);
            runner.serve_one().await;
            expect_command_complete(0x2047, HCI_SUCCESS, &[]);
            // Duplicates are invalid; a missing remove is unknown.
            inject_cmd(0x2047, &entry);
            runner.serve_one().await;
            expect_command_complete(0x2047, HCI_INVALID_PARAMETERS, &[]);
            let mut other = entry;
            other[7] = 8;
            inject_cmd(0x2048, &other);
            runner.serve_one().await;
            expect_command_complete(0x2048, HCI_UNKNOWN_ADV_IDENTIFIER, &[]);
        });
        assert_eq!(runner.periodic_advertiser_list().count(), 1);
        assert!(runner.pending_create_sync().is_none());
        // With a list entry, options bit0 is accepted and locks the list until cancelled.
        let mut params = [0u8; 14];
        params[0] = 0x01;
        params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
        pollster::block_on(async {
            inject_cmd(0x2044, &params);
            runner.serve_one().await;
            expect_command_status(0x2044, HCI_SUCCESS);
            inject_cmd(0x2049, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2049, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2045, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2045, HCI_SUCCESS, &[]);
            // Cancel also emits Sync Established with Operation Cancelled by Host (0x44).
            runner.pump_once();
            let cancel_ev = transport::try_receive_controller_packet().expect("cancel event");
            assert_eq!(cancel_ev.payload()[2], 0x0e);
            assert_eq!(cancel_ev.payload()[3], HCI_OPERATION_CANCELLED_BY_HOST);
            // Failed events keep a valid PhyKind so bt-hci Host parsers accept them.
            let cancel = LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(
                &cancel_ev.payload()[3..],
            )
            .expect("bt-hci decode cancelled 0x0e");
            assert_eq!(u8::from(cancel.status), HCI_OPERATION_CANCELLED_BY_HOST);
            assert_eq!(cancel.adv_phy, bt_hci::param::PhyKind::Le1M);
            inject_cmd(0x2045, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2045, HCI_COMMAND_DISALLOWED, &[]);
            inject_cmd(0x2048, &entry);
            runner.serve_one().await;
            expect_command_complete(0x2048, HCI_SUCCESS, &[]);
            inject_cmd(0x2049, &[]);
            runner.serve_one().await;
            expect_command_complete(0x2049, HCI_SUCCESS, &[]);
        });
        assert_eq!(runner.periodic_advertiser_list().count(), 0);
    }

    #[test]
    fn sync_lifecycle_events_queue_in_order_under_backpressure() {
        use bt_hci::FromHciBytes as _;
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        let addr = [0xc1, 0xff, 0xee, 0, 0, 0x2a];
        let mut params = [0u8; 14];
        params[0] = 0x00;
        params[1] = 5;
        params[2] = 1;
        params[3..9].copy_from_slice(&addr);
        params[11..13].copy_from_slice(&0x0064u16.to_le_bytes());
        let scan_params = [0u8, 0, 0x01, 0, 0x30, 0x00, 0x18, 0x00];
        pollster::block_on(async {
            // Extended report (13) + Sync Established (14) + Sync Lost (16).
            inject_cmd(0x2001, &[0, 0xb0, 0, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2001, HCI_SUCCESS, &[]);
            inject_cmd(0x2041, &scan_params);
            runner.serve_one().await;
            expect_command_complete(0x2041, HCI_SUCCESS, &[]);
            inject_cmd(0x2042, &[1, 0, 0, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2042, HCI_SUCCESS, &[]);
            inject_cmd(0x2044, &params);
            runner.serve_one().await;
            expect_command_status(0x2044, HCI_SUCCESS);
        });
        let request = runner.pending_create_sync().unwrap();

        // Fill the bridge so lifecycle events must park in pending_sync_meta.
        let data = [0x02, 0x01, 0x06];
        let primary_dma = ext_primary(0x1123, [0x19, 0x14, 0x00]);
        let aux_dma = ext_aux(0x1123, [1; 6], &data);
        let primary = scan::Pdu::parse(&primary_dma[..9], true).unwrap();
        let aux = scan::Pdu::parse(&aux_dma, true).unwrap();
        let report = ext_report(&primary, &aux, &data);
        let mut queued = 0;
        while runner.push_ext_adv_report(&report) {
            queued += 1;
            assert!(queued < 32);
        }

        assert!(!runner.sync_established(0, 0x0041, &request, 2, 80, 3, None));
        assert!(runner.sync_state().is_some());
        assert!(!runner.sync_lost(0x0041));
        assert!(runner.sync_state().is_none());
        // Do not call serve_one while the bridge is full: has_output would wait
        // forever. Drive pump_once + Host drains instead (same as scan timeout).
        assert_eq!(
            runner.create_sync(&params),
            HCI_COMMAND_DISALLOWED,
            "Create Sync must wait until pending lifecycle events drain"
        );

        let mut saw_established = false;
        let mut saw_lost = false;
        let mut lost_before_established = false;
        for _ in 0..64 {
            while let Some(packet) = transport::try_receive_controller_packet() {
                let p = packet.payload();
                if p.len() >= 3 && p[0] == 0x3e {
                    if p[2] == 0x0e {
                        saw_established = true;
                        let _ = bt_hci::event::le::LePeriodicAdvertisingSyncEstablished::from_hci_bytes_complete(
                            &p[3..],
                        )
                        .expect("bt-hci decode pending 0x0e");
                    } else if p[2] == 0x10 {
                        if !saw_established {
                            lost_before_established = true;
                        }
                        saw_lost = true;
                    }
                }
            }
            runner.pump_once();
            if saw_established && saw_lost {
                break;
            }
        }
        assert!(saw_established, "Sync Established never drained");
        assert!(saw_lost, "Sync Lost never drained");
        assert!(
            !lost_before_established,
            "Sync Lost must not overtake a pending Established"
        );
    }

    #[cfg(feature = "small-ram")]
    #[test]
    fn small_ram_reports_one_acl_credit() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();
        // The pool holds one packet; a larger ask stays at the pool size.
        runner.set_acl_credits_report(5);
        assert_eq!(runner.acl_credits_report, 1);
        pollster::block_on(async {
            inject_cmd(0x2002, &[]);
            runner.serve_one().await;
            expect_command_complete(
                0x2002,
                HCI_SUCCESS,
                &[
                    ACL_DATA_PACKET_LENGTH as u8,
                    (ACL_DATA_PACKET_LENGTH >> 8) as u8,
                    1,
                ],
            );
        });
    }

    #[test]
    fn dtm_classic_rx_tx_end_and_bounds() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            // Test End outside a running test is Command Disallowed (§7.8.30).
            inject_cmd(0x201f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x201f, HCI_COMMAND_DISALLOWED, &[]);

            inject_cmd(0x201d, &[40]);
            runner.serve_one().await;
            expect_command_complete(0x201d, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x201d, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x201d, HCI_SUCCESS, &[]);
            assert!(runner.dtm_active());
            assert_eq!(runner.dtm_config().unwrap().ble_channel, 37);
            assert_eq!(runner.dtm_config().unwrap().phy, 1);

            // Second start while active is refused.
            inject_cmd(0x201e, &[0, 37, 0]);
            runner.serve_one().await;
            expect_command_complete(0x201e, HCI_COMMAND_DISALLOWED, &[]);

            runner.dtm_note_packet();
            runner.dtm_note_packet();
            inject_cmd(0x201f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x201f, HCI_SUCCESS, &[2, 0]);
            assert!(runner.dtm_active());
            assert!(runner.dtm_stop_requested());
            // Enable Adv stays refused until the RF owner acks the stop.
            inject_cmd(0x200a, &[1]);
            runner.serve_one().await;
            expect_command_complete(0x200a, HCI_COMMAND_DISALLOWED, &[]);
            runner.dtm_ack_stopped();
            assert!(!runner.dtm_active());

            // Classic Length_Of_Test_Data max is 0x25.
            inject_cmd(0x201e, &[0, 0x26, 0]);
            runner.serve_one().await;
            expect_command_complete(0x201e, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x201e, &[0, 37, 8]);
            runner.serve_one().await;
            expect_command_complete(0x201e, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x201e, &[12, 10, 1]);
            runner.serve_one().await;
            expect_command_complete(0x201e, HCI_SUCCESS, &[]);
            let cfg = runner.dtm_config().unwrap();
            assert_eq!(cfg.mode, crate::ll::dtm::DtmMode::Tx);
            assert_eq!(cfg.ble_channel, 38);
            assert_eq!(cfg.length, 10);
            assert_eq!(cfg.payload_type, 1);

            // TX Test End reports 0x0000 (Core §7.8.30), not the TX count.
            runner.dtm_note_packet();
            runner.dtm_note_packet();
            runner.dtm_note_packet();
            inject_cmd(0x201f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x201f, HCI_SUCCESS, &[0, 0]);
            runner.dtm_ack_stopped();
            assert!(!runner.dtm_active());
        });
    }

    #[test]
    fn dtm_v2_phy_gate_and_busy_roles() {
        let _guard = test_lock();
        transport::drain_channels_for_test();
        let mut runner = SoftRunner::new();

        pollster::block_on(async {
            // Coded PHY is unsupported (no silent 1M).
            inject_cmd(0x2033, &[0, 3, 0]);
            runner.serve_one().await;
            expect_command_complete(0x2033, HCI_UNSUPPORTED_FEATURE, &[]);

            // Modulation_Index outside 0/1 is Invalid Parameters.
            inject_cmd(0x2033, &[0, 1, 2]);
            runner.serve_one().await;
            expect_command_complete(0x2033, HCI_INVALID_PARAMETERS, &[]);

            inject_cmd(0x2034, &[0, 20, 0, 4]);
            runner.serve_one().await;
            expect_command_complete(0x2034, HCI_UNSUPPORTED_FEATURE, &[]);

            inject_cmd(0x2034, &[0, 20, 0, 2]);
            runner.serve_one().await;
            expect_command_complete(0x2034, HCI_SUCCESS, &[]);
            assert_eq!(runner.dtm_config().unwrap().phy, 2);

            // While DTM is live, legacy scan enable is refused.
            inject_cmd(0x200b, &[0, 0x10, 0, 0x10, 0, 0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200b, HCI_SUCCESS, &[]);
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_COMMAND_DISALLOWED, &[]);

            inject_cmd(0x201f, &[]);
            runner.serve_one().await;
            expect_command_complete(0x201f, HCI_SUCCESS, &[0, 0]);
            runner.dtm_ack_stopped();

            // With scan enabled, DTM start is refused.
            inject_cmd(0x200c, &[1, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x201d, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x201d, HCI_COMMAND_DISALLOWED, &[]);

            // Clear scan, start DTM, then Reset must wait for RF ack.
            inject_cmd(0x200c, &[0, 0]);
            runner.serve_one().await;
            expect_command_complete(0x200c, HCI_SUCCESS, &[]);
            inject_cmd(0x201d, &[0]);
            runner.serve_one().await;
            expect_command_complete(0x201d, HCI_SUCCESS, &[]);
            inject_cmd(0x0c03, &[]);
            assert!(runner.pump_once());
            assert!(runner.reset_pending());
            assert!(runner.dtm_stop_requested());
            assert!(transport::try_receive_controller_packet().is_none());
            runner.dtm_ack_stopped();
            // Radio ack is not enough; the Reset request slot must retire too.
            assert!(!runner.pump_once());
            runner.bridge.reset_finished();
            assert!(runner.pump_once());
            expect_command_complete(0x0c03, HCI_SUCCESS, &[]);
            assert!(!runner.dtm_active());
            assert!(!runner.reset_pending());
        });
    }
}

#[cfg(test)]
mod size_probe {
    /// Four bridges dominate the runner; keep a ring growth from silently
    /// eating the CH585 SRAM budget.
    #[test]
    #[cfg(all(feature = "multi-link", not(feature = "small-ram")))]
    fn connection_bridge_stays_within_the_per_link_budget() {
        assert!(core::mem::size_of::<super::ConnectionBridge>() <= 8 * 1024);
    }
}
