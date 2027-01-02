//! Bounded per-slot HCI state. The radio/LL owner calls this bridge only
//! outside its timing-critical exchange; no method waits on the Host.

use bt_hci::transport::PacketKind;

use crate::ll::Role;

use super::transport::{self, LinkKey, Packet};

/// TX staging capacity in the HCI queue and the LL pending slot. The
/// bounded-link profile already limits Host ACL packets to 124 bytes.
/// Keep full staging for profiles that can fragment larger Host packets.
pub const ACL_DATA_PACKET_LENGTH: usize = if cfg!(feature = "ll-packet-128") {
    transport::HCI_PACKET_CAPACITY - 4
} else {
    251
};
/// Host ACL payload advertised by `LE Read Buffer Size`: the DLE maximum, or
/// `HCI_PACKET_CAPACITY - 4` when that is smaller (124 on CH573 `small-ram`).
pub const ACL_HOST_PACKET_LENGTH: usize =
    if transport::HCI_PACKET_CAPACITY - 4 < ACL_DATA_PACKET_LENGTH {
        transport::HCI_PACKET_CAPACITY - 4
    } else {
        ACL_DATA_PACKET_LENGTH
    };
/// Global Host ACL credits. Each bridge reserves this many TX slots.
#[cfg(feature = "hci-compact")]
pub const ACL_CREDITS: usize = if cfg!(feature = "hci-compact-2tx") {
    2
} else {
    1
};
#[cfg(not(feature = "hci-compact"))]
pub const ACL_CREDITS: usize = 5;
/// Scan reports share this queue with lifecycle events. Two slots stay
/// reserved for Connection/Disconnection Complete.
#[cfg(feature = "hci-compact")]
pub(crate) const EVENT_CAPACITY: usize = 4;
#[cfg(not(feature = "hci-compact"))]
pub(crate) const EVENT_CAPACITY: usize = 16;
const LIFECYCLE_RESERVE: usize = 2;
#[cfg(feature = "hci-compact")]
pub(super) const RX_CAPACITY: usize = 1;
#[cfg(not(feature = "hci-compact"))]
pub(super) const RX_CAPACITY: usize = 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ConnectionInfo {
    pub handle: u16,
    pub role: Role,
    pub peer_address_type: u8,
    pub peer_address: [u8; 6],
    pub interval: u16,
    pub latency: u16,
    pub supervision_timeout: u16,
    /// Master clock accuracy (SCA) reported in LE Connection Complete.
    pub master_clock_accuracy: u8,
    /// RPA received in CONNECT_IND; set even when it was not resolved.
    pub peer_rpa: Option<[u8; 6]>,
    /// Local RPA snapshot for this connection.
    pub local_rpa: Option<[u8; 6]>,
    /// Identity `(kind, address)` when the controller resolved the peer.
    pub peer_identity: Option<(u8, [u8; 6])>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BridgeError {
    NotConnected,
    InvalidPacket,
    Full,
    AlreadyConnected,
    /// The Host has not enabled the event required to continue.
    Disabled,
    /// No live `u32` generation remains for a new connection.
    GenerationExhausted,
    /// Another slot still owes the Host a lifecycle event for this handle.
    HandleRetiring,
}

/// An opaque identity for an actual Host ACL buffer, not an LL sequence number.
/// The complete link key keeps a tag from one slot/generation out of another.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TxTag {
    key: LinkKey,
    serial: u32,
}

/// Test-only identity for fixtures that supply their own TX buffer.
#[cfg(test)]
pub(crate) fn test_tag(slot: u8, generation: u32, serial: u32) -> TxTag {
    TxTag {
        key: LinkKey { slot, generation },
        serial,
    }
}

#[derive(Clone, Copy, Debug)]
pub struct TxAcl {
    pub tag: TxTag,
    pub llid: u8,
    pub len: usize,
    pub bytes: [u8; ACL_DATA_PACKET_LENGTH],
}

/// Write-only staging destination for [`ConnectionBridge::take_tx_acl_into`]
/// and [`crate::ll::link::LinkHost::take_tx_acl_into`].
///
/// Enforces initialization before the caller's slot can be activated: a safe
/// implementation cannot signal success without writing a valid [`TxAcl`].
pub struct TxAclSlot<'a> {
    out: &'a mut core::mem::MaybeUninit<TxAcl>,
    written: bool,
}

impl<'a> TxAclSlot<'a> {
    #[inline(always)]
    pub(crate) fn new(out: &'a mut core::mem::MaybeUninit<TxAcl>) -> Self {
        Self {
            out,
            written: false,
        }
    }

    /// Initialize the destination slot with `acl` and mark it written.
    #[inline(always)]
    pub fn write(&mut self, acl: TxAcl) {
        self.out.write(acl);
        self.written = true;
    }

    /// Copy `acl` directly into the destination slot and mark it written.
    #[inline(always)]
    pub fn write_from(&mut self, acl: &TxAcl) {
        // SAFETY: `self.out` is a valid, exclusively borrowed `MaybeUninit<TxAcl>`,
        // and `TxAcl: Copy`, so bitwise copy initializes the slot cleanly.
        unsafe {
            core::ptr::copy_nonoverlapping(core::ptr::addr_of!(*acl), self.out.as_mut_ptr(), 1);
        }
        self.written = true;
    }

    #[inline(always)]
    pub(crate) fn is_written(&self) -> bool {
        self.written
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RadioRequest {
    Disconnect { reason: u8 },
    Reset,
}

#[derive(Clone, Copy, Debug)]
struct TxSlot {
    acl: TxAcl,
    in_flight: bool,
}

/// Enhanced Connection Complete (v1) subevent.
const ENHANCED_CONNECTION_COMPLETE: u8 = 0x0a;
/// Legacy Connection Complete subevent.
const CONNECTION_COMPLETE: u8 = 0x01;

/// Picks the connection-complete event the Host enabled; Enhanced wins.
fn connection_event_slot_for(mask: u64, event_enabled: bool) -> Option<u8> {
    if !event_enabled {
        return None;
    }
    if mask & (1u64 << (ENHANCED_CONNECTION_COMPLETE - 1)) != 0 {
        Some(ENHANCED_CONNECTION_COMPLETE)
    } else if mask & (1u64 << (CONNECTION_COMPLETE - 1)) != 0 {
        Some(CONNECTION_COMPLETE)
    } else {
        None
    }
}

/// Encodes a Connection Complete / Enhanced event body (without the HCI
/// header). `None` means the attempt failed and every field is zero.
///
/// Enhanced layout (Core 5.4 Vol 4 Part E §7.7.65.10): peer address, local RPA,
/// peer RPA, then the timing fields.
fn connection_event(
    info: Option<&ConnectionInfo>,
    status: u8,
    enhanced: bool,
) -> ([u8; 31], usize) {
    let mut parameters = [0u8; 31];
    let len = if enhanced { 31 } else { 19 };
    parameters[0] = if enhanced {
        ENHANCED_CONNECTION_COMPLETE
    } else {
        CONNECTION_COMPLETE
    };
    parameters[1] = status;
    let Some(info) = info else {
        return (parameters, len);
    };
    parameters[2..4].copy_from_slice(&info.handle.to_le_bytes());
    parameters[4] = match info.role {
        Role::Central => 0,
        Role::Peripheral => 1,
        _ => return (parameters, len),
    };
    parameters[5] = info.peer_address_type;
    parameters[6..12].copy_from_slice(&info.peer_address);
    if !enhanced {
        parameters[12..14].copy_from_slice(&info.interval.to_le_bytes());
        parameters[14..16].copy_from_slice(&info.latency.to_le_bytes());
        parameters[16..18].copy_from_slice(&info.supervision_timeout.to_le_bytes());
        parameters[18] = info.master_clock_accuracy;
        return (parameters, len);
    }
    if let Some(rpa) = info.local_rpa {
        parameters[12..18].copy_from_slice(&rpa);
    }
    // Peer_RPA is valid only together with a resolved identity address.
    if let (Some((kind, address)), Some(rpa)) = (info.peer_identity, info.peer_rpa) {
        if kind <= 1 {
            parameters[5] = if kind == 0 { 2 } else { 3 };
            parameters[6..12].copy_from_slice(&address);
            parameters[18..24].copy_from_slice(&rpa);
        }
    }
    parameters[24..26].copy_from_slice(&info.interval.to_le_bytes());
    parameters[26..28].copy_from_slice(&info.latency.to_le_bytes());
    parameters[28..30].copy_from_slice(&info.supervision_timeout.to_le_bytes());
    parameters[30] = info.master_clock_accuracy;
    (parameters, len)
}

#[derive(Debug)]
pub struct ConnectionBridge {
    slot: u8,
    info: Option<ConnectionInfo>,
    epoch: u32,
    generation_exhausted: bool,
    serial: u32,
    tx: [Option<TxSlot>; ACL_CREDITS],
    rx: [Option<Packet>; RX_CAPACITY],
    events: [Option<Packet>; EVENT_CAPACITY],
    completed: u16,
    /// Host ACL packets refused by `enqueue_tx` (malformed or over the buffer).
    tx_rejected: u32,
    radio_request: Option<RadioRequest>,
    /// Accepted Host Disconnect preempted by a pending HCI Reset; restored if
    /// the Reset fails so the accepted command is never stranded.
    saved_disconnect: Option<u8>,
    disconnecting: bool,
    resetting: bool,
    reset_done: bool,
    event_mask: u64,
    le_event_mask: u64,
    /// Pending Host `LE Set Data Length` (`TX_Octets`, `TX_Time`) for the RF
    /// owner to negotiate on the link.
    data_length_request: Option<(u16, u16)>,
    /// Pending Host `LE Set PHY` preference masks for the RF owner.
    phy_request: Option<(u8, u8)>,
    /// True from `take_phy_request` until the LL procedure completes.
    phy_pending: bool,
    /// Pending Host `LE Connection Update` range for the RF owner.
    update_request: Option<(u16, u16, u16, u16)>,
    /// Current TX/RX PHY codes (1 = 1M, 2 = 2M), reported by the LL owner.
    phy_tx: u8,
    phy_rx: u8,
}

impl Default for ConnectionBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl ConnectionBridge {
    pub const fn new() -> Self {
        Self::for_slot(0)
    }

    /// Each bridge owns one transport slot; the slot is part of every TxTag.
    pub const fn for_slot(slot: u8) -> Self {
        assert!(slot < super::transport::MAX_LINKS as u8);
        Self {
            slot,
            info: None,
            epoch: 0,
            generation_exhausted: false,
            serial: 0,
            tx: [None; ACL_CREDITS],
            rx: [None; RX_CAPACITY],
            events: [None; EVENT_CAPACITY],
            completed: 0,
            tx_rejected: 0,
            radio_request: None,
            saved_disconnect: None,
            disconnecting: false,
            resetting: false,
            reset_done: false,
            event_mask: u64::MAX,
            le_event_mask: 0x1f,
            data_length_request: None,
            phy_request: None,
            phy_pending: false,
            update_request: None,
            phy_tx: 1,
            phy_rx: 1,
        }
    }

    /// Queue a Host `LE Set Data Length` request for the RF owner. Returns an
    /// HCI status: 0x00 accepted, 0x02 unknown connection, 0x0c disallowed.
    pub(crate) fn request_data_length(&mut self, handle: u16, tx_octets: u16, tx_time: u16) -> u8 {
        if self.handle() != Some(handle) {
            return 0x02;
        }
        if self.disconnecting || self.resetting || self.info.is_none() {
            return 0x0c;
        }
        // One procedure at a time; a second command must not overwrite it.
        if self.data_length_request.is_some() {
            return 0x0c;
        }
        self.data_length_request = Some((tx_octets, tx_time));
        0
    }

    /// Take the pending data-length request; the RF owner applies it once the
    /// link is idle enough to send `LL_LENGTH_REQ`.
    pub fn take_data_length_request(&mut self) -> Option<(u16, u16)> {
        self.data_length_request.take()
    }

    /// Queue a Host `LE Set PHY` request for the RF owner. Returns an HCI
    /// status: 0x00 accepted, 0x02 unknown connection, 0x0c disallowed.
    pub(crate) fn request_phy(&mut self, handle: u16, tx_phys: u8, rx_phys: u8) -> u8 {
        if self.handle() != Some(handle) {
            return 0x02;
        }
        if self.disconnecting || self.resetting || self.info.is_none() {
            return 0x0c;
        }
        // One procedure at a time; a second command must not overwrite it.
        if self.phy_request.is_some() || self.phy_pending {
            return 0x0c;
        }
        self.phy_request = Some((tx_phys, rx_phys));
        0
    }

    /// Queue a Host `LE Connection Update` range for the RF owner. Returns an
    /// HCI status: 0x00 accepted, 0x02 unknown connection, 0x0c disallowed,
    /// 0x12 invalid parameters. The HCI runner calls this; an embedded host
    /// without the command transport may call it directly instead of faking
    /// a command packet. Its completion is a normal update event.
    pub fn request_connection_update(
        &mut self,
        handle: u16,
        min: u16,
        max: u16,
        latency: u16,
        timeout: u16,
    ) -> u8 {
        if self.handle() != Some(handle) {
            return 0x02;
        }
        // The same bounds the HCI command applies (Core 5.4 Vol 4 Part E
        // 7.8.18); direct callers must not reach the LL with invalid values.
        if !(0x0006..=0x0c80).contains(&min)
            || max < min
            || max > 0x0c80
            || latency > 499
            || !(0x000a..=0x0c80).contains(&timeout)
            || u32::from(timeout) * 10_000 <= 2 * u32::from(latency + 1) * u32::from(max) * 1250
        {
            return 0x12;
        }
        if self.disconnecting || self.resetting || self.info.is_none() {
            return 0x0c;
        }
        if self.update_request.is_some() {
            return 0x0c;
        }
        self.update_request = Some((min, max, latency, timeout));
        0
    }

    /// Take the pending update range; the LL procedure owns it from here.
    pub fn take_connection_update(&mut self) -> Option<(u16, u16, u16, u16)> {
        self.update_request.take()
    }

    /// Take the pending PHY request; from here the LL procedure owns it.
    pub fn take_phy_request(&mut self) -> Option<(u8, u8)> {
        let request = self.phy_request.take();
        if request.is_some() {
            self.phy_pending = true;
        }
        request
    }

    /// Current PHY codes reported by `LE Read PHY`.
    pub fn phy_codes(&self) -> (u8, u8) {
        (self.phy_tx, self.phy_rx)
    }

    /// `LE Set PHY` with no preference in either direction: no procedure runs,
    /// but the Host still gets a completion. Returns an HCI status.
    pub(crate) fn complete_phy_now(&mut self, handle: u16) -> u8 {
        if self.handle() != Some(handle) {
            return 0x02;
        }
        if self.disconnecting || self.resetting || self.info.is_none() {
            return 0x0c;
        }
        if self.phy_request.is_some() || self.phy_pending {
            return 0x0c;
        }
        let (tx, rx) = self.phy_codes();
        let _ = self.phy_update_complete(0, tx, rx);
        0
    }

    /// Emit `LE PHY Update Complete` (LE Meta subevent 0x0C) and remember the
    /// new PHYs. A non-zero status leaves the current PHYs unchanged.
    pub fn phy_update_complete(
        &mut self,
        status: u8,
        tx_phy: u8,
        rx_phy: u8,
    ) -> Result<(), BridgeError> {
        self.phy_pending = false;
        let handle = self.info.as_ref().ok_or(BridgeError::NotConnected)?.handle;
        if self.resetting {
            return Err(BridgeError::NotConnected);
        }
        if status == 0 {
            self.phy_tx = tx_phy;
            self.phy_rx = rx_phy;
        }
        if !self.le_event_enabled(0x0c) {
            return Ok(());
        }
        // Keep one slot reserved for Disconnection Complete.
        if self.events.iter().filter(|slot| slot.is_none()).count() < 2 {
            return Err(BridgeError::Full);
        }
        let mut parameters = [0; 6];
        parameters[0] = 0x0c;
        parameters[1] = status;
        parameters[2..4].copy_from_slice(&handle.to_le_bytes());
        parameters[4] = tx_phy;
        parameters[5] = rx_phy;
        self.push_link_event(event_packet(0x3e, &parameters), handle);
        Ok(())
    }

    pub fn is_connected(&self) -> bool {
        self.info.is_some()
    }

    pub fn handle(&self) -> Option<u16> {
        self.info.map(|info| info.handle)
    }

    pub fn role(&self) -> Option<Role> {
        self.info.map(|info| info.role)
    }

    /// Test-only view of the generation counter.
    #[cfg(test)]
    pub(crate) fn epoch(&self) -> u32 {
        self.epoch
    }

    pub(crate) fn link_key(&self) -> LinkKey {
        LinkKey {
            slot: self.slot,
            generation: self.epoch,
        }
    }

    /// Advance the identity generation. Zero is never live, and wrapping past
    /// `u32::MAX` retires the slot instead of reusing an old identity.
    fn bump_generation(&mut self) -> bool {
        match self.epoch.checked_add(1) {
            Some(next) => {
                self.epoch = next;
                true
            }
            None => {
                self.generation_exhausted = true;
                false
            }
        }
    }

    /// Reserve lifecycle storage before the LL accepts a new connection.
    pub fn connected(&mut self, info: ConnectionInfo) -> Result<(), BridgeError> {
        if self.info.is_some() || self.resetting {
            return Err(BridgeError::AlreadyConnected);
        }
        if self.generation_exhausted {
            return Err(BridgeError::GenerationExhausted);
        }
        if info.handle > 0x0eff
            || info.peer_address_type > 1
            || !matches!(info.role, Role::Central | Role::Peripheral)
            || info.master_clock_accuracy > 7
        {
            return Err(BridgeError::InvalidPacket);
        }
        // A handle is a protocol label shared by both slots, so it may only
        // name one live link at a time.
        if transport::published_key(info.handle).is_some_and(|key| key.slot != self.slot) {
            return Err(BridgeError::InvalidPacket);
        }
        // Nor may it reopen elsewhere while the Host still owes the previous
        // link's Connection/Disconnection Complete: slot rotation could hand
        // the new connect over first.
        if transport::link_event_pending_elsewhere(self.slot, info.handle) {
            return Err(BridgeError::HandleRetiring);
        }
        if self.events.iter().filter(|slot| slot.is_none()).count() < 2 {
            return Err(BridgeError::Full);
        }
        if !self.bump_generation() {
            return Err(BridgeError::GenerationExhausted);
        }
        self.info = Some(info);
        self.saved_disconnect = None;
        self.disconnecting = false;
        transport::set_link(self.slot, Some((info.handle, self.link_key())));
        if let Some(subevent) = self.connection_event_slot() {
            let (parameters, len) =
                connection_event(Some(&info), 0, subevent == ENHANCED_CONNECTION_COMPLETE);
            self.push_link_event(event_packet(0x3e, &parameters[..len]), info.handle);
        }
        Ok(())
    }

    /// Report a connection attempt that never produced a link. The Host uses
    /// this to release the pending create-connection command (for example
    /// after a cancel or an initiator timeout).
    pub fn connection_failed(&mut self, status: u8) -> Result<(), BridgeError> {
        if self.info.is_some() || self.resetting {
            return Err(BridgeError::AlreadyConnected);
        }
        let Some(subevent) = self.connection_event_slot() else {
            return Ok(());
        };
        if self.events.iter().filter(|slot| slot.is_none()).count() < 2 {
            return Err(BridgeError::Full);
        }
        // Failure/cancel follows the same event choice: a Host that enabled
        // only the Enhanced event must still learn that the attempt ended.
        let (parameters, len) =
            connection_event(None, status, subevent == ENHANCED_CONNECTION_COMPLETE);
        self.push_event(event_packet(0x3e, &parameters[..len]));
        Ok(())
    }

    /// Close this link only: its TX/RX data, completions, DLE request and
    /// published identity. Event masks, addresses, lists and features stay.
    /// Called only once the radio has stopped using this connection's buffers.
    pub fn disconnected(&mut self, reason: u8) {
        let key = self.link_key();
        let Some(info) = self.info.take() else {
            return;
        };
        self.retire(Some(info.handle), key);
        transport::set_link(self.slot, None);
        self.radio_request = None;
        self.saved_disconnect = None;
        self.update_request = None;
        self.disconnecting = false;
        if self.resetting {
            // A Reset accepted as the link ended on its own is satisfied by
            // this close; keeping it pending would leave the Host unanswered.
            self.reset_finished();
            return;
        }
        if self.event_enabled(0x05) {
            let [lo, hi] = info.handle.to_le_bytes();
            self.push_link_event(event_packet(0x05, &[0, lo, hi, reason]), info.handle);
        }
    }

    pub fn connection_updated(
        &mut self,
        status: u8,
        interval: u16,
        latency: u16,
        timeout: u16,
    ) -> Result<(), BridgeError> {
        let info = self.info.as_mut().ok_or(BridgeError::NotConnected)?;
        info.interval = interval;
        info.latency = latency;
        info.supervision_timeout = timeout;
        let handle = info.handle;
        if !self.le_event_enabled(3) {
            return Ok(());
        }
        // Keep one slot reserved for Disconnection Complete.
        if self.events.iter().filter(|slot| slot.is_none()).count() < 2 {
            return Err(BridgeError::Full);
        }
        let mut parameters = [0; 10];
        parameters[0] = 3;
        parameters[1] = status;
        parameters[2..4].copy_from_slice(&handle.to_le_bytes());
        parameters[4..6].copy_from_slice(&interval.to_le_bytes());
        parameters[6..8].copy_from_slice(&latency.to_le_bytes());
        parameters[8..10].copy_from_slice(&timeout.to_le_bytes());
        self.push_link_event(event_packet(0x3e, &parameters), handle);
        Ok(())
    }

    /// Emit `LE Data Length Change` (LE Meta subevent 0x07) for the
    /// connected handle. The octet values are payload octets, MIC excluded.
    /// The controller generates this whenever the effective data length
    /// changes as a result of DLE (Core 5.4 Vol 4 Part E 7.7.65.7).
    pub fn data_length_change(
        &mut self,
        max_tx_octets: u16,
        max_tx_time: u16,
        max_rx_octets: u16,
        max_rx_time: u16,
    ) -> Result<(), BridgeError> {
        let info = self.info.as_ref().ok_or(BridgeError::NotConnected)?;
        if self.resetting {
            return Err(BridgeError::NotConnected);
        }
        if !self.le_event_enabled(7) {
            return Ok(());
        }
        let handle = info.handle;
        // Keep one slot reserved for Disconnection Complete.
        if self.events.iter().filter(|slot| slot.is_none()).count() < 2 {
            return Err(BridgeError::Full);
        }
        let mut parameters = [0; 11];
        parameters[0] = 0x07;
        parameters[1..3].copy_from_slice(&handle.to_le_bytes());
        parameters[3..5].copy_from_slice(&max_tx_octets.to_le_bytes());
        parameters[5..7].copy_from_slice(&max_tx_time.to_le_bytes());
        parameters[7..9].copy_from_slice(&max_rx_octets.to_le_bytes());
        parameters[9..11].copy_from_slice(&max_rx_time.to_le_bytes());
        self.push_link_event(event_packet(0x3e, &parameters), handle);
        Ok(())
    }

    /// Emit `Encryption Change` for the connected handle.
    ///
    /// `enabled` is the HCI Encryption_Enabled value (0x00 off, 0x01 on).
    /// Returns `Full` when no event slot is free so the caller can retry on a
    /// later pump rather than overwrite a lifecycle event.
    pub fn encryption_change(
        &mut self,
        handle: u16,
        status: u8,
        enabled: u8,
    ) -> Result<(), BridgeError> {
        if self.handle() != Some(handle) || self.resetting {
            return Err(BridgeError::NotConnected);
        }
        if !self.event_enabled(0x08) {
            return Ok(());
        }
        // Keep the lifecycle reserve: Disconnection Complete must always find
        // a slot, and `disconnected()` queues it without a capacity check.
        if self.events.iter().filter(|slot| slot.is_none()).count() < LIFECYCLE_RESERVE {
            return Err(BridgeError::Full);
        }
        let [lo, hi] = handle.to_le_bytes();
        self.push_link_event(event_packet(0x08, &[status, lo, hi, enabled]), handle);
        Ok(())
    }

    /// Emit `LE LTK Request` for the connected handle. The controller cannot
    /// continue the start-encryption procedure until the Host answers, so a
    /// disabled event mask or full queue is reported as an error.
    pub fn ltk_request(
        &mut self,
        handle: u16,
        rand: [u8; 8],
        ediv: u16,
    ) -> Result<(), BridgeError> {
        if self.handle() != Some(handle) || self.resetting {
            return Err(BridgeError::NotConnected);
        }
        if !self.le_event_enabled(5) {
            return Err(BridgeError::Disabled);
        }
        // Keep the lifecycle reserve (see `encryption_change`).
        if self.events.iter().filter(|slot| slot.is_none()).count() < LIFECYCLE_RESERVE {
            return Err(BridgeError::Full);
        }
        let [lo, hi] = handle.to_le_bytes();
        let [elo, ehi] = ediv.to_le_bytes();
        let mut parameters = [0u8; 13];
        parameters[0] = 0x05; // LE LTK Request
        parameters[1] = lo;
        parameters[2] = hi;
        parameters[3..11].copy_from_slice(&rand);
        parameters[11] = elo;
        parameters[12] = ehi;
        self.push_link_event(event_packet(0x3e, &parameters), handle);
        Ok(())
    }

    /// True while a Host disconnect or Reset is in flight.
    pub(crate) fn is_disconnecting(&self) -> bool {
        self.disconnecting || self.resetting
    }

    /// Check this before advancing NESN for a new, CRC-valid data PDU. The
    /// caller must not interleave another producer between this and receive_acl.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    pub fn can_receive_acl(&self, llid: u8, len: usize) -> bool {
        if self.info.is_none()
            || self.disconnecting
            || self.resetting
            || !matches!(llid, 1 | 2)
            // Same bound as `receive_acl`: never ACK a PDU the bridge drops.
            || 4 + len > transport::HCI_PACKET_CAPACITY
        {
            return false;
        }
        if llid == 1 && len == 0 {
            return true;
        }
        let mut i = 0;
        while i < self.rx.len() {
            if self.rx[i].is_none() {
                return true;
            }
            i += 1;
        }
        false
    }

    #[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
    pub fn receive_acl(&mut self, llid: u8, payload: &[u8]) -> Result<(), BridgeError> {
        let info = self.info.ok_or(BridgeError::NotConnected)?;
        // Do not rely on the destination buffer happening to be large enough:
        // a 4-octet ACL header plus payload must fit one HCI packet.
        if !matches!(llid, 1 | 2) || 4 + payload.len() > transport::HCI_PACKET_CAPACITY {
            return Err(BridgeError::InvalidPacket);
        }
        if !self.can_receive_acl(llid, payload.len()) {
            return Err(BridgeError::Full);
        }
        if llid == 1 && payload.is_empty() {
            return Ok(()); // LL empty ACK is not Host ACL.
        }
        let mut packet = Packet::empty(PacketKind::AclData);
        let pb = if llid == 2 { 2 } else { 1 }; // Trouble expects FirstFlushable.
        packet.bytes[..2].copy_from_slice(&(info.handle | (pb << 12)).to_le_bytes());
        packet.bytes[2..4].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        packet.bytes[4..4 + payload.len()].copy_from_slice(payload);
        packet.len = 4 + payload.len();
        *self.rx.iter_mut().find(|slot| slot.is_none()).unwrap() = Some(packet);
        Ok(())
    }

    /// Count and complete a Host ACL that `enqueue_tx` refused. The Host spent
    /// a buffer on it, so it still owes a Number_Of_Completed_Packets credit.
    pub(crate) fn reject_tx(&mut self) {
        self.tx_rejected = self.tx_rejected.saturating_add(1);
        if self.info.is_some() {
            self.completed = self.completed.saturating_add(1);
        }
    }

    /// Host ACL packets refused since the bridge was created.
    pub fn tx_rejected(&self) -> u32 {
        self.tx_rejected
    }

    /// Host ACL packets accepted but not yet completed. The controller-wide
    /// ledger sums this over both links; it is derived, so ack/retire cannot
    /// desynchronize a counter.
    pub fn tx_outstanding(&self) -> usize {
        self.tx.iter().filter(|slot| slot.is_some()).count()
    }

    /// Whether [`Self::take_tx_acl`] would return a packet.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    #[cfg_attr(small_ram_highcode, inline(never))]
    pub fn has_tx_acl(&self) -> bool {
        if self.disconnecting || self.resetting {
            return false;
        }
        let mut i = 0;
        while i < self.tx.len() {
            if let Some(slot) = &self.tx[i] {
                if !slot.in_flight {
                    return true;
                }
            }
            i += 1;
        }
        false
    }

    /// Moving a packet to LL does not release its HCI credit. The caller owns
    /// retransmission and must retain this tag until the LL acknowledges it.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    pub fn take_tx_acl(&mut self) -> Option<TxAcl> {
        let mut slot = core::mem::MaybeUninit::<TxAcl>::uninit();
        let mut dst = TxAclSlot::new(&mut slot);
        self.take_tx_acl_into(&mut dst);
        // SAFETY: `TxAclSlot::is_written` is only true after `write` or `write_from`
        // initialized `slot`.
        dst.is_written().then(|| unsafe { slot.assume_init() })
    }

    /// Move the oldest waiting ACL packet directly into `out` via direct
    /// staging, avoiding extra full-packet return-by-value copies.
    #[cfg_attr(highcode_tifs, link_section = ".highcode")]
    pub fn take_tx_acl_into(&mut self, out: &mut TxAclSlot<'_>) {
        if self.disconnecting || self.resetting {
            return;
        }
        let mut best: Option<usize> = None;
        let mut best_serial = u32::MAX;
        let mut i = 0;
        while i < self.tx.len() {
            if let Some(slot) = &self.tx[i] {
                if !slot.in_flight && (best.is_none() || slot.acl.tag.serial < best_serial) {
                    best = Some(i);
                    best_serial = slot.acl.tag.serial;
                }
            }
            i += 1;
        }
        let Some(index) = best else {
            return;
        };
        let Some(slot) = self.tx[index].as_mut() else {
            return;
        };
        slot.in_flight = true;
        out.write_from(&slot.acl);
    }

    /// Only the first acknowledgement of a live, in-flight ACL tag returns a
    /// credit. Empty/control PDUs have no TxTag and cannot call this by accident.
    #[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
    pub fn ack_tx(&mut self, tag: TxTag) -> bool {
        if tag.key != self.link_key() || self.resetting {
            return false;
        }
        let Some(slot) = self.tx.iter_mut().find(|slot| {
            slot.as_ref()
                .is_some_and(|slot| slot.in_flight && slot.acl.tag == tag)
        }) else {
            return false;
        };
        *slot = None;
        self.completed += 1;
        true
    }

    pub fn take_radio_request(&mut self) -> Option<RadioRequest> {
        self.radio_request.take()
    }

    /// Acknowledge Reset only after all RF activity (including advertising) is
    /// stopped. The runner then emits Command Complete and resumes command input.
    pub fn reset_finished(&mut self) {
        if !self.resetting {
            return;
        }
        self.info = None;
        self.retire(None, self.link_key());
        transport::set_link(self.slot, None);
        self.events = [None; EVENT_CAPACITY];
        self.radio_request = None;
        self.saved_disconnect = None;
        self.update_request = None;
        self.disconnecting = false;
        self.resetting = false;
        self.reset_done = true;
        transport::clear_link_events(self.slot);
    }

    pub(crate) fn set_masks(&mut self, event_mask: u64, le_event_mask: u64) {
        self.event_mask = event_mask;
        self.le_event_mask = le_event_mask;
    }

    pub(crate) fn request_disconnect(&mut self, handle: u16, reason: u8) -> u8 {
        if self.handle() != Some(handle) {
            return 0x02; // Unknown Connection Identifier
        }
        if self.disconnecting || self.resetting {
            return 0x0c;
        }
        self.disconnecting = true;
        self.radio_request = Some(RadioRequest::Disconnect { reason });
        0
    }

    /// The LL fixed its LL_TERMINATE_IND reason: a later HCI_Disconnect could
    /// not change it, so refuse it with Command Disallowed.
    pub(crate) fn terminate_committed(&mut self) {
        if self.info.is_some() {
            self.disconnecting = true;
        }
    }

    /// Hand the LL an accepted but not yet collected HCI_Disconnect, so it
    /// can still rank it before fixing a PDU. Any other request stays queued.
    pub(crate) fn take_disconnect_request(&mut self) -> Option<u8> {
        match self.radio_request {
            Some(RadioRequest::Disconnect { reason }) => {
                self.radio_request = None;
                Some(reason)
            }
            _ => None,
        }
    }

    pub(crate) fn request_reset(&mut self) {
        if let Some(RadioRequest::Disconnect { reason }) = self.radio_request {
            self.saved_disconnect = Some(reason);
        }
        self.resetting = true;
        self.radio_request = Some(RadioRequest::Reset);
    }

    /// The RF owner could not stop the radio for Reset: leave the link as it
    /// is, restoring any accepted Host Disconnect preempted by the Reset.
    pub(crate) fn reset_failed(&mut self) {
        self.resetting = false;
        self.reset_done = false;
        if self.radio_request == Some(RadioRequest::Reset) || self.radio_request.is_none() {
            self.radio_request = self
                .saved_disconnect
                .take()
                .map(|reason| RadioRequest::Disconnect { reason });
        }
    }

    /// A lifecycle event is still queued for the Host.
    pub(crate) fn has_pending_events(&self) -> bool {
        self.events[0].is_some()
    }

    pub(crate) fn is_resetting(&self) -> bool {
        self.resetting
    }

    pub(crate) fn take_reset_done(&mut self) -> bool {
        core::mem::take(&mut self.reset_done)
    }

    pub(crate) fn enqueue_tx(&mut self, packet: &Packet) -> Result<(), BridgeError> {
        let info = self.info.ok_or(BridgeError::NotConnected)?;
        let bytes = packet.payload();
        if bytes.len() < 4 {
            return Err(BridgeError::InvalidPacket);
        }
        let flags = u16::from_le_bytes([bytes[0], bytes[1]]);
        let len = u16::from_le_bytes([bytes[2], bytes[3]]) as usize;
        let pb = (flags >> 12) & 3;
        if flags & 0x0fff != info.handle
            || flags & 0xc000 != 0
            || !matches!(pb, 0 | 1)
            || len > ACL_HOST_PACKET_LENGTH
            || bytes.len() != len + 4
        {
            return Err(BridgeError::InvalidPacket);
        }
        if self.disconnecting || self.resetting {
            return Err(BridgeError::NotConnected);
        }
        let key = self.link_key();
        let slot = self
            .tx
            .iter_mut()
            .find(|slot| slot.is_none())
            .ok_or(BridgeError::Full)?;
        self.serial = self.serial.wrapping_add(1);
        let mut acl = TxAcl {
            tag: TxTag {
                key,
                serial: self.serial,
            },
            llid: if pb == 0 { 2 } else { 1 },
            len,
            bytes: [0; ACL_DATA_PACKET_LENGTH],
        };
        acl.bytes[..len].copy_from_slice(&bytes[4..]);
        *slot = Some(TxSlot {
            acl,
            in_flight: false,
        });
        Ok(())
    }

    pub(crate) fn has_output(&self) -> bool {
        self.events[0].is_some() || self.completed != 0 || self.rx[0].is_some()
    }

    pub(crate) fn flush_one(&mut self) -> bool {
        // Lifecycle events always precede ACL, including a newly opened link.
        if let Some(packet) = self.events[0] {
            if transport::try_send_controller_packet(packet).is_err() {
                return false;
            }
            shift(&mut self.events);
            if let Some(handle) = link_event_handle(&packet) {
                transport::release_link_event(self.slot, handle);
            }
            if self.events[0].is_none() {
                // Nothing from this slot can reach the Host after an empty
                // ring; a saturated handle table can be dropped now.
                transport::clear_link_events(self.slot);
            }
            return true;
        }
        if self.completed != 0 {
            if let Some(handle) = self.handle() {
                let [lo, hi] = handle.to_le_bytes();
                let [count_lo, count_hi] = self.completed.to_le_bytes();
                let packet = event_packet(0x13, &[1, lo, hi, count_lo, count_hi]);
                if transport::try_send_controller_packet(packet).is_err() {
                    return false;
                }
                self.completed = 0;
                return true;
            }
        }
        if let Some(packet) = self.rx[0] {
            if transport::try_send_controller_packet(packet).is_err() {
                return false;
            }
            shift(&mut self.rx);
            return true;
        }
        false
    }

    /// Retire the current identity and its queued data. `None` means Reset,
    /// which clears both links; a handle drains only that link's packets.
    fn retire(&mut self, handle: Option<u16>, key: LinkKey) {
        self.bump_generation();
        self.tx = [None; ACL_CREDITS];
        self.rx = [None; RX_CAPACITY];
        self.completed = 0;
        self.data_length_request = None;
        self.phy_request = None;
        self.update_request = None;
        self.phy_pending = false;
        self.phy_tx = 1;
        self.phy_rx = 1;
        match handle {
            Some(handle) => transport::discard_connection_data(handle, key),
            None => transport::discard_all_connection_data(),
        }
    }

    fn event_enabled(&self, code: u8) -> bool {
        self.event_mask & (1u64 << (code - 1)) != 0
    }

    pub(crate) fn le_event_enabled(&self, subevent: u8) -> bool {
        self.event_enabled(0x3e) && self.le_event_mask & (1u64 << (subevent - 1)) != 0
    }

    fn connection_event_slot(&self) -> Option<u8> {
        connection_event_slot_for(self.le_event_mask, self.event_enabled(0x3e))
    }

    fn push_event(&mut self, packet: Packet) {
        *self
            .events
            .iter_mut()
            .find(|slot| slot.is_none())
            .expect("reserved lifecycle slot") = Some(packet);
    }

    /// Queue an event that names a link and record it in the cross-slot
    /// barrier until the Host has it.
    fn push_link_event(&mut self, packet: Packet, handle: u16) {
        self.push_event(packet);
        transport::note_link_event(self.slot, handle);
    }

    /// Best-effort event for droppable diagnostics such as scan reports.
    /// Keeps `LIFECYCLE_RESERVE` slots free so a connect/disconnect event can
    /// always be queued.
    pub(crate) fn try_push_event(&mut self, packet: Packet) -> bool {
        let free = self.events.iter().filter(|slot| slot.is_none()).count();
        if free <= LIFECYCLE_RESERVE {
            return false;
        }
        self.push_event(packet);
        true
    }
}

/// Handle named by a link-scoped event (lifecycle, encryption, LTK, update,
/// DLE). Scan/adv reports and unrelated events have no link.
fn link_event_handle(packet: &Packet) -> Option<u16> {
    if packet.kind != bt_hci::transport::PacketKind::Event || packet.len < 5 {
        return None;
    }
    let at =
        |index: usize| u16::from_le_bytes([packet.bytes[index], packet.bytes[index + 1]]) & 0x0fff;
    match packet.bytes[0] {
        0x05 | 0x08 => Some(at(3)),
        0x3e if packet.len >= 6 => match packet.bytes[2] {
            // Connection Complete names a link only on success; a failure
            // event carries handle 0 and must not block a real handle 0.
            CONNECTION_COMPLETE | ENHANCED_CONNECTION_COMPLETE if packet.bytes[3] == 0 => {
                Some(at(4))
            }
            // Connection Update (0x03), LTK Request (0x05), DLE Change (0x07).
            0x03 => Some(at(4)),
            0x05 | 0x07 => Some(at(3)),
            _ => None,
        },
        _ => None,
    }
}

fn shift<const N: usize>(queue: &mut [Option<Packet>; N]) {
    queue.rotate_left(1);
    queue[N - 1] = None;
}

pub(crate) fn event_packet(code: u8, parameters: &[u8]) -> Packet {
    let mut packet = Packet::empty(PacketKind::Event);
    // Event packets are two header octets plus parameters; never write past
    // the configured HCI ceiling.
    let max = transport::HCI_PACKET_CAPACITY.saturating_sub(2);
    // Callers size to `max`; a longer body would disagree with its own length fields.
    debug_assert!(parameters.len() <= max);
    let n = parameters.len().min(max);
    packet.bytes[0] = code;
    packet.bytes[1] = n as u8;
    packet.bytes[2..2 + n].copy_from_slice(&parameters[..n]);
    packet.len = 2 + n;
    packet
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    const RPA: [u8; 6] = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66];
    const IDENTITY: [u8; 6] = [0x01, 0x02, 0x03, 0x04, 0x05, 0xc0];
    const LOCAL_RPA: [u8; 6] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x4f];

    fn info() -> ConnectionInfo {
        ConnectionInfo {
            handle: 0x0041,
            role: Role::Peripheral,
            peer_address_type: 1,
            peer_address: RPA,
            interval: 24,
            latency: 0,
            supervision_timeout: 200,
            master_clock_accuracy: 1,
            peer_rpa: Some(RPA),
            local_rpa: Some(LOCAL_RPA),
            peer_identity: Some((1, IDENTITY)),
        }
    }

    #[test]
    fn phy_request_is_owned_until_the_link_reports_the_outcome() {
        // `connected`/`disconnected` publish into the global link table.
        let _guard = serial();
        let mut bridge = ConnectionBridge::new();
        bridge.set_masks(u64::MAX, 0x1f | (1 << 11));
        bridge.connected(info()).unwrap();
        assert_eq!(bridge.request_phy(0x0041, 2, 2), 0);
        assert_eq!(bridge.request_phy(0x0041, 1, 1), 0x0c);
        assert_eq!(bridge.take_phy_request(), Some((2, 2)));
        // Handed to the LL: a new command is disallowed until it completes.
        assert_eq!(bridge.request_phy(0x0041, 1, 1), 0x0c);
        bridge.phy_update_complete(0, 2, 2).unwrap();
        assert_eq!(bridge.phy_codes(), (2, 2));
        assert_eq!(bridge.request_phy(0x0041, 1, 1), 0);
        assert_eq!(bridge.take_phy_request(), Some((1, 1)));
        // A failed procedure leaves the PHYs unchanged but frees the slot.
        bridge.phy_update_complete(0x2a, 1, 1).unwrap();
        assert_eq!(bridge.phy_codes(), (2, 2));
        assert_eq!(bridge.request_phy(0x0041, 2, 2), 0);
        bridge.disconnected(0x08);
        assert_eq!(bridge.phy_codes(), (1, 1));
        assert_eq!(bridge.request_phy(0x0041, 2, 2), 0x02);
    }

    #[test]
    fn enhanced_wins_over_legacy() {
        assert_eq!(connection_event_slot_for(0x201, true), Some(0x0a));
        assert_eq!(connection_event_slot_for(0x001, true), Some(0x01));
        assert_eq!(connection_event_slot_for(0x200, true), Some(0x0a));
        assert_eq!(connection_event_slot_for(0x002, true), None);
        assert_eq!(connection_event_slot_for(0x201, false), None);
    }

    #[test]
    fn enhanced_event_encodes_resolved_identity() {
        let (p, len) = connection_event(Some(&info()), 0, true);
        assert_eq!(len, 31);
        assert_eq!(p[0], 0x0a);
        assert_eq!(p[1], 0);
        assert_eq!(&p[2..4], &[0x41, 0x00]);
        assert_eq!(p[4], 1);
        assert_eq!(p[5], 3); // random identity
        assert_eq!(&p[6..12], &IDENTITY);
        assert_eq!(&p[12..18], &LOCAL_RPA);
        assert_eq!(&p[18..24], &RPA);
        assert_eq!(&p[24..26], &[24, 0]);
        assert_eq!(p[30], 1);
    }

    #[test]
    fn enhanced_event_keeps_unresolved_rpa_visible() {
        let mut info = info();
        info.peer_identity = None;
        let (p, len) = connection_event(Some(&info), 0, true);
        assert_eq!(len, 31);
        assert_eq!(p[5], 1);
        assert_eq!(&p[6..12], &RPA);
        assert_eq!(&p[12..18], &LOCAL_RPA);
        assert_eq!(&p[18..24], &[0; 6]);
    }

    #[test]
    fn identity_without_rpa_is_not_reported_as_resolved() {
        let mut info = info();
        info.peer_rpa = None;
        let (p, _) = connection_event(Some(&info), 0, true);
        assert_eq!(p[5], 1);
        assert_eq!(&p[6..12], &RPA);
        assert_eq!(&p[18..24], &[0; 6]);
    }

    #[test]
    fn public_identity_becomes_type_two() {
        let mut info = info();
        info.peer_identity = Some((0, [0x10, 0x20, 0x30, 0x40, 0x50, 0x60]));
        let (p, _) = connection_event(Some(&info), 0, true);
        assert_eq!(p[5], 2);
        assert_eq!(&p[6..12], &[0x10, 0x20, 0x30, 0x40, 0x50, 0x60]);
    }

    #[test]
    fn legacy_event_ignores_privacy_fields() {
        let (p, len) = connection_event(Some(&info()), 0, false);
        assert_eq!(len, 19);
        assert_eq!(p[0], 0x01);
        assert_eq!(p[5], 1);
        assert_eq!(&p[6..12], &RPA);
    }

    #[test]
    fn enhanced_event_parses_with_the_hci_crate() {
        use bt_hci::event::le::LeEnhancedConnectionComplete;
        use bt_hci::FromHciBytes;

        let (parameters, _) = connection_event(Some(&info()), 0, true);
        let event =
            LeEnhancedConnectionComplete::from_hci_bytes_complete(&parameters[1..]).unwrap();
        assert!(event.status.to_result().is_ok());
        assert_eq!(event.handle.raw(), 0x0041);
        assert_eq!(event.role, bt_hci::param::LeConnRole::Peripheral);
        assert_eq!(event.peer_addr_kind.as_raw(), 3);
        assert_eq!(event.peer_addr.raw(), IDENTITY);
        assert_eq!(event.local_resolvable_private_addr.raw(), LOCAL_RPA);
        assert_eq!(event.peer_resolvable_private_addr.raw(), RPA);
        assert_eq!(event.conn_interval.as_micros(), 24 * 1_250);
        assert_eq!(event.peripheral_latency, 0);
        assert_eq!(event.supervision_timeout.as_micros(), 200 * 10_000);
    }

    #[test]
    fn failure_uses_the_same_event_and_clears_fields() {
        let (p, len) = connection_event(None, 0x02, true);
        assert_eq!(len, 31);
        assert_eq!(p[0], 0x0a);
        assert_eq!(p[1], 0x02);
        assert!(p[2..].iter().all(|byte| *byte == 0));
        let (p, len) = connection_event(None, 0x02, false);
        assert_eq!(len, 19);
        assert_eq!(p[0], 0x01);
        assert!(p[2..].iter().all(|byte| *byte == 0));
    }

    fn info_for(handle: u16) -> ConnectionInfo {
        ConnectionInfo { handle, ..info() }
    }

    fn acl(handle: u16, data: &[u8]) -> Packet {
        let mut packet = Packet::empty(PacketKind::AclData);
        packet.bytes[..2].copy_from_slice(&handle.to_le_bytes());
        packet.bytes[2..4].copy_from_slice(&(data.len() as u16).to_le_bytes());
        packet.bytes[4..4 + data.len()].copy_from_slice(data);
        packet.len = data.len() + 4;
        packet
    }

    /// Every test here touches the global channels and link table.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        let guard = crate::hci::test_lock::lock();
        transport::drain_channels_for_test();
        guard
    }

    #[test]
    #[cfg(not(single_link))]
    fn a_tx_tag_is_bound_to_its_slot_and_generation() {
        let _guard = serial();
        let mut a = ConnectionBridge::for_slot(0);
        let mut b = ConnectionBridge::for_slot(1);
        a.connected(info_for(1)).unwrap();
        b.connected(info_for(2)).unwrap();
        // Both slots open their first link, so only the slot distinguishes the
        // identical generations.
        assert_eq!(a.link_key().slot, 0);
        assert_eq!(b.link_key().slot, 1);
        assert_ne!(a.link_key().generation, 0);
        assert_eq!(a.link_key().generation, b.link_key().generation);

        a.enqueue_tx(&acl(1, &[0x5a])).unwrap();
        let tag = a.take_tx_acl().unwrap().tag;
        assert!(!b.ack_tx(tag), "a tag from another slot must not settle");
        assert!(a.ack_tx(tag));
    }

    #[test]
    #[cfg(not(single_link))]
    fn a_handle_published_by_another_slot_is_rejected() {
        let _guard = serial();
        let mut a = ConnectionBridge::for_slot(0);
        let mut b = ConnectionBridge::for_slot(1);
        a.connected(info_for(7)).unwrap();
        assert_eq!(b.connected(info_for(7)), Err(BridgeError::InvalidPacket));
        assert!(b.handle().is_none());
    }

    #[test]
    #[cfg(not(any(single_link, feature = "hci-compact")))]
    fn disconnect_clears_only_the_closing_link() {
        let _guard = serial();
        let mut a = ConnectionBridge::for_slot(0);
        let mut b = ConnectionBridge::for_slot(1);
        a.connected(info_for(1)).unwrap();
        b.connected(info_for(2)).unwrap();
        a.enqueue_tx(&acl(1, &[0xaa])).unwrap();
        b.enqueue_tx(&acl(2, &[0xbb])).unwrap();
        let b_tag = b.take_tx_acl().unwrap().tag;

        // Queued output for both links: ACL, completed-packets, ACL, completed.
        transport::try_send_controller_packet(acl(1, &[1])).unwrap();
        transport::try_send_controller_packet(acl(2, &[2])).unwrap();
        transport::try_send_controller_packet(event_packet(0x13, &[1, 1, 0, 1, 0])).unwrap();
        transport::try_send_controller_packet(event_packet(0x13, &[1, 2, 0, 1, 0])).unwrap();
        // Stale Host data for the closing link only: the Host→Controller queue
        // holds a single packet.
        transport::try_send_host_packet(acl(1, &[3])).unwrap();

        a.disconnected(0x13);

        let surviving: [Packet; 2] = [
            transport::try_receive_controller_packet().unwrap(),
            transport::try_receive_controller_packet().unwrap(),
        ];
        assert!(transport::try_receive_controller_packet().is_none());
        assert!(surviving
            .iter()
            .all(|packet| packet.kind == PacketKind::AclData || packet.payload()[0] == 0x13));
        assert_eq!(surviving[0].payload()[..2], [2, 0]);
        assert_eq!(surviving[1].payload()[2..5], [1, 2, 0]);
        assert!(transport::try_receive_host_packet().is_none());

        // The remaining link keeps its credit and identity.
        assert!(b.ack_tx(b_tag));
        assert!(b.is_connected());
        assert!(a.handle().is_none());
    }

    #[test]
    #[cfg(not(single_link))]
    fn reconnect_allocates_a_fresh_generation() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(1);
        bridge.connected(info_for(3)).unwrap();
        let first = bridge.link_key();
        bridge.disconnected(0x16);
        bridge.connected(info_for(3)).unwrap();
        let second = bridge.link_key();
        assert_eq!(second.slot, 1);
        assert_ne!(second.generation, first.generation);
        assert_ne!(second.generation, 0);
    }

    #[test]
    fn generation_exhaustion_retires_the_slot() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(0);
        bridge.epoch = u32::MAX - 1;
        bridge.connected(info_for(5)).unwrap();
        assert_eq!(bridge.link_key().generation, u32::MAX);
        bridge.disconnected(0x13);
        assert_eq!(
            bridge.connected(info_for(5)),
            Err(BridgeError::GenerationExhausted)
        );
    }

    #[test]
    fn a_fresh_bridge_cannot_connect_after_generation_overflow() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(0);
        bridge.epoch = u32::MAX;
        assert_eq!(
            bridge.connected(info_for(5)),
            Err(BridgeError::GenerationExhausted)
        );
        assert!(bridge.handle().is_none());
        assert!(transport::published_key(5).is_none());
    }

    #[test]
    #[cfg(not(feature = "hci-compact"))]
    fn has_tx_acl_reports_only_packets_not_yet_in_flight() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(0);
        bridge.connected(info_for(1)).unwrap();
        assert!(!bridge.has_tx_acl());

        bridge.enqueue_tx(&acl(1, &[1])).unwrap();
        bridge.enqueue_tx(&acl(1, &[2])).unwrap();
        assert!(bridge.has_tx_acl());
        let first = bridge.take_tx_acl().unwrap().tag;
        assert!(bridge.has_tx_acl(), "the second packet is still waiting");
        let second = bridge.take_tx_acl().unwrap().tag;
        assert!(!bridge.has_tx_acl(), "both are in flight");
        assert!(bridge.ack_tx(first) && bridge.ack_tx(second));
        assert!(!bridge.has_tx_acl());

        bridge.enqueue_tx(&acl(1, &[3])).unwrap();
        bridge.request_reset();
        assert!(
            !bridge.has_tx_acl(),
            "nothing is handed out while resetting"
        );
        bridge.reset_finished();
    }

    #[test]
    fn reset_retires_the_key_and_link_data() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(0);
        bridge.connected(info_for(1)).unwrap();
        let old = bridge.link_key();
        bridge.enqueue_tx(&acl(1, &[1])).unwrap();
        let tag = bridge.take_tx_acl().unwrap().tag;
        transport::try_send_controller_packet(acl(1, &[2])).unwrap();
        transport::try_send_host_packet(acl(1, &[3])).unwrap();

        bridge.request_reset();
        assert_eq!(bridge.take_radio_request(), Some(RadioRequest::Reset));
        bridge.reset_finished();

        assert!(!bridge.ack_tx(tag), "a pre-Reset tag must not settle");
        assert_ne!(bridge.link_key(), old);
        assert!(bridge.handle().is_none());
        assert!(transport::published_key(1).is_none());
        assert!(transport::try_receive_controller_packet().is_none());
        assert!(transport::try_receive_host_packet().is_none());
    }

    #[test]
    fn failed_reset_restores_preempted_disconnect_request() {
        let _guard = serial();
        let mut bridge = ConnectionBridge::for_slot(0);
        bridge.connected(info_for(1)).unwrap();

        assert_eq!(bridge.request_disconnect(1, 0x13), 0);
        assert!(bridge.is_disconnecting());

        bridge.request_reset();
        assert_eq!(bridge.take_disconnect_request(), None);
        bridge.reset_failed();

        assert!(bridge.is_disconnecting());
        assert_eq!(bridge.take_disconnect_request(), Some(0x13));
        assert_eq!(bridge.take_radio_request(), None);

        // Also cover the case where Reset was already taken before failing.
        bridge.disconnected(0x16);
        bridge.connected(info_for(2)).unwrap();
        assert_eq!(bridge.request_disconnect(2, 0x13), 0);
        bridge.request_reset();
        assert_eq!(bridge.take_radio_request(), Some(RadioRequest::Reset));
        bridge.reset_failed();
        assert_eq!(
            bridge.take_radio_request(),
            Some(RadioRequest::Disconnect { reason: 0x13 })
        );
    }
}
