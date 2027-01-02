//! Central-role link engine (X3.5), driven by [`LinkTable`] for advancement.
//!
//! [`LinkTable`]: crate::ll::sched::LinkTable

use crate::crypto::engine::AesEngine;
use crate::crypto::BLE_MIC_LEN;
use crate::hci::connection::{ConnectionInfo, RadioRequest, TxAcl, TxTag};
use crate::hci::runner::EnableEncryption;
use crate::ll::acl::{DataPdu, LinkSequence, RxStatus};
use crate::ll::central::CentralConnection;
use crate::ll::conn::{time_reached, ConnError, ConnectParams, ConnectionUpdate};
use crate::ll::ctrl::{
    termination_reason, CentralControlAction, ControlAction, ControlPdu, ControlState,
    FEATURE_LE_ENCRYPTION,
};
use crate::ll::enc::{
    CentralStage, CentralStart, EncError, Encryption, MAX_ENCRYPTED, MAX_PLAINTEXT,
};
use crate::ll::sched::{CloseCause, Expiry, LinkWindow, ScheduledLink, ARM_LEAD_US, EVENT_TAIL_US};
use crate::ll::Role;
use crate::rf::txrx::{DmaBuf, MAX_PDU, RX_DMA_MIN};
use crate::rf::LinkRadio;
use crate::time::InstantUs;

use super::{
    earlier, reached, receive_window, rx_air_limit, Control, DeferredRx, EncTx, EventEnd, LinkHost,
    RxResult, RxTurnaround, LOCAL_VERSION, SEC_ACTIVE, SEC_ENCRYPTED_RX, SEC_ENCRYPTED_TX,
    SEC_ENC_REQ, SEC_ENC_RSP, SEC_MIC_FAILURE, SEC_PREPARED, SEC_START_REQ, SEC_START_RSP,
    STAT_ACCEPTED, STAT_BRIDGE_FAIL, STAT_CHANNEL, STAT_CLOSE_REASON, STAT_CONTROL_RX,
    STAT_DUPLICATE, STAT_EMPTY_EVENTS, STAT_EVENTS, STAT_EVENT_NO, STAT_FIRST_ANCHOR,
    STAT_FIRST_ANCHOR_US, STAT_INVALID_PDU, STAT_LAST_CONTROL, STAT_LAST_HEADER, STAT_LAST_LEN,
    STAT_MAX_CONNECTION_US, STAT_RETRANSMIT, STAT_RX_BACKPRESSURE, STAT_RX_PDUS,
    STAT_TERMINATED_ACK, STAT_TX_ERR, STAT_TX_LATE, STAT_TX_OK,
};

/// Trace after a successful local terminate TX and its RX window. The time
/// is the TX return. Header and length describe the transmitted PDU. Word
/// A gives microseconds to RX arm return (u32::MAX if unavailable). Word B
/// has status in bits 0..7 (0 missed, 1 bad CRC, 2 good CRC, 3 stop failed)
/// and, for completed packets, RX header and air length in the next bytes.
/// Only the sequence engine can accept an ACK.
pub const TRACE_TERMINATE_RX: u32 = 10;

/// Response window after our event packet, as in the single-link example.
const RESPONSE_WINDOW_US: u32 = 2_000;

/// The table dispatches this long before the event so the flash-resident
/// `step` (Host snapshot, DLE service, channel/AA restore) finishes before
/// the TX start at `event_start - ARM_LEAD_US`; measured pre-TX work is
/// ~150-190 us.
pub const PREPARE_LEAD_US: u32 = 500;

/// Host ACL packet split across LL PDUs; only the last fragment owns the tag.
struct PendingHost {
    acl: TxAcl,
    offset: usize,
}

fn pop_control_slot(slots: &mut [Option<DataPdu>; 2]) -> Option<DataPdu> {
    let pdu = slots[0].take();
    if pdu.is_some() {
        slots[0] = slots[1].take();
    }
    pdu
}

/// One Central-role connection on the shared scheduler contract.
pub struct CentralLink<E: AesEngine> {
    pub conn: CentralConnection,
    link: LinkSequence,
    control: ControlState,
    pending_control: [Option<DataPdu>; 2],
    pending_host: Option<PendingHost>,
    acl_tag: Option<TxTag>,
    terminating: Option<u8>,
    terminate_requested: Option<u8>,
    /// Reason the Host sees when the link ends after an HCI_Disconnect.
    terminate_report: Option<u8>,
    /// The encrypted terminate PDU is already built, so its reason is final.
    terminate_frozen: bool,
    /// `finish` is the session budget, so a running T_terminate outlasts it;
    /// otherwise it is an RF slot boundary that nothing may cross.
    finish_is_budget: bool,
    /// Last `(tx, tx_time, rx, rx_time)` exported as LE Data Length Change.
    dl_reported: Option<(u16, u16, u16, u16)>,
    began: u32,
    complete_sent: bool,
    peer_identity: Option<(u8, [u8; 6])>,
    event_served: bool,
    start: CentralStart,
    enc: Option<Encryption<E>>,
    /// Peer PDUs carry the MIC from this point on.
    rx_encrypted: bool,
    /// Set when the precomputed encrypted LL_START_ENC_RSP is queued; RX
    /// decryption is armed only after that PDU is on air.
    arm_rx_on_send: bool,
    /// Encrypted PDU prepared outside the event.
    pending_enc_tx: Option<EncTx>,
    /// Ciphertext received last event; decrypted in the next gap.
    deferred_rx: DeferredRx,
    /// HCI Encryption Change to report: `(status, enabled)`.
    enc_change: Option<(u8, u8)>,
    /// A Host Enable Encryption request that arrived while TX was busy.
    pending_enable: Option<EnableEncryption>,
    /// LTK supplied in `HCI LE_Enable_Encryption`, held until `LL_ENC_RSP`
    /// completes the session-key derivation (Core 5.4 Vol 4 Part E §7.8.24).
    pending_ltk: Option<[u8; 16]>,
    /// The Peripheral's LL_ENC_RSP arrived; derive the session key from `pending_ltk`.
    enc_rsp_seen: bool,
    /// The Peripheral's plaintext LL_START_ENC_REQ arrived; the service
    /// releases the precomputed response.
    start_req_seen: bool,
    /// `SKDm || IVm` drawn when the procedure starts.
    enc_random: [u8; 12],
    /// `(instant, interval, latency, timeout)` reported once the update lands.
    update_report: Option<(u16, u16, u16, u16)>,
    /// `(status, interval, latency, timeout)` completion the Host queue refused.
    update_failure: Option<(u8, u16, u16, u16)>,
    /// Host update not yet armed; armed only when its IND is queued.
    update_request: Option<(u16, u16, u16, u16)>,
    /// Peer terminate decrypted after an event whose TX did not ACK it.
    deferred_terminate: Option<u8>,
}

impl<E: AesEngine> CentralLink<E> {
    /// `params` must have passed `validate`. With the LE Encryption feature
    /// bit set the engine runs the initiator-side start procedure; without it
    /// a Host Enable Encryption request is failed with `0x11`.
    pub fn new(
        params: ConnectParams,
        connect_ind_end_us: u32,
        now: u32,
        local_features: [u8; 8],
    ) -> Self {
        let mut control = ControlState::new();
        control.local_features = local_features;
        Self {
            conn: CentralConnection::new(params, connect_ind_end_us)
                .with_first_event_bias_us(u32::from(params.win_size) * 625),
            link: LinkSequence::new(),
            control,
            pending_control: [None, None],
            pending_host: None,
            acl_tag: None,
            terminating: None,
            terminate_requested: None,
            terminate_report: None,
            terminate_frozen: false,
            finish_is_budget: false,
            dl_reported: None,
            began: now,
            complete_sent: false,
            peer_identity: None,
            event_served: false,
            start: CentralStart::new(),
            enc: None,
            rx_encrypted: false,
            arm_rx_on_send: false,
            pending_enc_tx: None,
            deferred_rx: DeferredRx::empty(),
            enc_change: None,
            pending_enable: None,
            pending_ltk: None,
            enc_rsp_seen: false,
            start_req_seen: false,
            enc_random: [0; 12],
            update_report: None,
            update_failure: None,
            update_request: None,
            deferred_terminate: None,
        }
    }

    /// Record the identity resolved from the advertiser's RPA at initiation.
    /// Keep the actual AdvA in the link parameters for the radio and pairing.
    pub fn set_peer_identity(&mut self, identity: Option<(u8, [u8; 6])>) {
        self.peer_identity = identity;
    }

    fn enc_supported(&self) -> bool {
        self.control.local_features[0] & (1 << FEATURE_LE_ENCRYPTION) != 0
    }

    /// Both sides encrypted and the precomputed response acknowledged.
    fn enc_active(&self) -> bool {
        self.start.is_active()
    }

    /// Seed TX preference from the Host's `LE Write Suggested Default Data Length`.
    pub fn set_suggested_data_length(&mut self, octets: u16, time: u16) {
        self.control.data_length.set_suggested_tx(octets, time);
    }

    /// True once the link's own start procedure completed.
    pub fn encrypted(&self) -> bool {
        self.start.is_active()
    }

    /// Drop a start procedure that never completed so a termination PDU can
    /// leave in plaintext. An active session keeps its cipher.
    fn abandon_unfinished_encryption(&mut self) {
        if self.start.owns_link() {
            self.start.abort();
            self.enc = None;
            self.clear_pending_ltk();
            self.pending_enc_tx = None;
            self.deferred_rx.pending = false;
            self.rx_encrypted = false;
            self.arm_rx_on_send = false;
            self.pending_host = None;
        }
    }

    fn clear_pending_ltk(&mut self) {
        if let Some(ltk) = self.pending_ltk.as_mut() {
            zeroize_key(ltk);
        }
        self.pending_ltk = None;
    }

    #[cfg(test)]
    pub(super) fn has_pending_ltk(&self) -> bool {
        self.pending_ltk.is_some()
    }

    fn clear_pending_enable(&mut self) {
        if let Some(req) = self.pending_enable.as_mut() {
            zeroize_key(&mut req.ltk);
        }
        self.pending_enable = None;
    }

    /// True once if the last [`step`] ran a connection event body.
    pub fn take_event_served(&mut self) -> bool {
        core::mem::take(&mut self.event_served)
    }

    fn expiration<H: LinkHost>(&mut self, host: &mut H, now: u32) -> Option<u8> {
        super::expired_reason(host, now, self.event_deadline())
    }

    /// Ask for LL_TERMINATE_IND. T_terminate starts when the PDU is queued,
    /// not here (Core Vol 6 Part B §5.1.6).
    pub(super) fn request_terminate(&mut self, reason: u8, now: u32) {
        let _ = now;
        if self.terminate_frozen {
            return;
        }
        self.terminate_requested.get_or_insert(reason);
    }

    /// HCI_Disconnect: `reason` goes on air, the local Host sees 0x16
    /// (Core Vol 4 Part E §7.1.6). It outranks a protocol request whose PDU is
    /// not fixed yet; once fixed the report keeps matching what went on air.
    pub(super) fn request_host_terminate(&mut self, reason: u8, now: u32) {
        let _ = now;
        if self.terminating.is_some() || self.terminate_frozen {
            return;
        }
        self.terminate_requested = Some(reason);
        self.terminate_report = Some(0x16);
    }

    /// A session budget, pushed out to the end of a T_terminate that is
    /// already running (Core Vol 6 Part B §5.1.6). An RF slot boundary stays.
    fn effective_finish(&self, finish: u32) -> u32 {
        match self.control.termination_deadline_us() {
            Some(end)
                if self.finish_is_budget
                    && self.terminating.is_some()
                    && time_reached(end, finish) =>
            {
                end
            }
            _ => finish,
        }
    }

    /// Rank an accepted but uncollected HCI_Disconnect before a terminate
    /// PDU is fixed, so its reason does not depend on which side ran first.
    fn absorb_host_disconnect<H: LinkHost>(&mut self, host: &mut H) {
        if self.terminate_requested.is_some() {
            if let Some(reason) = host.take_disconnect_request() {
                host.on_disconnect_request(reason);
                self.request_host_terminate(reason, 0);
            }
        }
    }

    /// LL_TERMINATE_IND went into the TX slot: wait for its ACK, at most
    /// connSupervisionTimeout.
    fn terminate_queued(&mut self, reason: u8, now: u32) {
        self.terminating = Some(reason);
        self.control
            .start_termination(now, self.conn.params.timeout);
    }

    /// `(requested, report, built)`: the reason still to send, the one the Host
    /// will see, and the reason of an already built encrypted PDU.
    #[cfg(test)]
    pub(super) fn terminate_state(&self) -> (Option<u8>, Option<u8>, Option<u8>) {
        (
            self.terminate_requested,
            self.terminate_report,
            self.pending_enc_tx.as_ref().and_then(|tx| tx.terminate),
        )
    }

    #[cfg(test)]
    pub(super) fn procedure_deadline_us(&self) -> Option<u32> {
        self.control.procedure_deadline_us()
    }

    #[cfg(test)]
    pub(super) fn termination_deadline_us(&self) -> Option<u32> {
        self.control.termination_deadline_us()
    }

    #[cfg(all(test, feature = "ch592"))]
    pub(super) fn negotiate_full_length(&mut self, host: &mut impl LinkHost) {
        let length = &mut self.control.data_length;
        length.on_peer_length(length.local_params());
        self.apply_data_length(host);
    }

    /// Hard deadline of the next event, with the cause the table reports.
    fn event_deadline(&self) -> (u32, CloseCause) {
        self.control
            .link_deadline(self.conn.supervision_deadline_us(), self.conn.established())
    }

    /// Copy negotiated DLE limits into the link, the RX window and the Host.
    #[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
    fn apply_data_length<H: LinkHost>(&mut self, host: &mut H) {
        let tx = self.control.data_length.tx_octets(self.enc_active());
        let rx = self.control.data_length.rx_octets(self.rx_encrypted);
        self.link.set_max_payloads(tx, rx);
        self.conn.set_rx_max_payload(rx);
        let data = &self.control.data_length;
        let reported = (
            data.tx_payload(),
            data.tx_time_us(),
            data.rx_payload(),
            data.rx_time_us(),
        );
        if data.negotiated()
            && self.dl_reported != Some(reported)
            && host.data_length_change(reported.0, reported.1, reported.2, reported.3)
        {
            self.dl_reported = Some(reported);
        }
    }

    fn push_control(&mut self, pdu: DataPdu) {
        if self.pending_control[0].is_none() {
            self.pending_control[0] = Some(pdu);
        } else {
            debug_assert!(self.pending_control[1].is_none());
            self.pending_control[1] = Some(pdu);
        }
    }

    fn pop_control(&mut self) -> Option<DataPdu> {
        let pdu = self.pending_control[0].take();
        if pdu.is_some() {
            self.pending_control[0] = self.pending_control[1].take();
        }
        pdu
    }

    fn has_control_room(&self) -> bool {
        self.pending_control[1].is_none()
    }

    /// True while no control exchange, queued Host data or start procedure
    /// owns the link.
    fn link_idle(&self) -> bool {
        self.pending_control[0].is_none()
            && self.pending_host.is_none()
            && self.terminate_requested.is_none()
            && self.terminating.is_none()
            && self.pending_enc_tx.is_none()
            && !self.deferred_rx.pending
            && self.control.procedure_deadline_us().is_none()
            && !self.start.owns_link()
            && !self.link.has_outstanding()
    }
}

impl<E: AesEngine> ScheduledLink for CentralLink<E> {
    fn window(&self) -> LinkWindow {
        let air = self.conn.rx_complete_allowance_us();
        let (deadline_us, deadline_cause) = self.event_deadline();
        LinkWindow {
            prepare_us: self.conn.event_start_us().wrapping_sub(PREPARE_LEAD_US),
            latest_start_us: self.conn.event_start_us(),
            // Our packet plus one reply of the same size, then the tail.
            reservation_end_us: self
                .conn
                .event_start_us()
                .wrapping_add(air)
                .wrapping_add(air)
                .wrapping_add(EVENT_TAIL_US),
            min_service_us: air + 80 + EVENT_TAIL_US,
            deadline_us,
            deadline_cause,
            deadline_reason: deadline_cause.default_reason(),
            channel: self.conn.channel(),
            priority: 0,
            event: self.conn.event_counter(),
        }
    }

    fn advance_one(&mut self) -> Result<(), ConnError> {
        self.conn.next_event()
    }

    fn expiry(&self, now: u32) -> Option<Expiry> {
        let (at_us, cause) = self.event_deadline();
        time_reached(now, at_us).then_some(Expiry {
            at_us,
            cause,
            reason: cause.default_reason(),
        })
    }
}

/// Queue the next LL fragment of the Host ACL packet. Returns false when
/// nothing was queued.
#[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
fn queue_next_host_fragment<E: AesEngine, H: LinkHost>(
    host: &mut H,
    l: &mut CentralLink<E>,
) -> bool {
    if l.pending_host.is_none() {
        let Some(acl) = host.take_tx_acl() else {
            return false;
        };
        if acl.len == 0 {
            let _ = host.ack_tx(acl.tag);
            return false;
        }
        l.pending_host = Some(PendingHost { acl, offset: 0 });
    }
    let max_fragment = usize::from(l.link.tx_max_payload());
    let done = {
        let host_packet = l.pending_host.as_mut().expect("pending host packet");
        let remaining = host_packet.acl.len - host_packet.offset;
        let n = remaining.min(max_fragment);
        // Only the first fragment carries the Host LLID; the rest continue it.
        let llid = if host_packet.offset == 0 {
            host_packet.acl.llid
        } else {
            1
        };
        let start = host_packet.offset;
        let end = start + n;
        l.link
            .queue(llid, &host_packet.acl.bytes[start..end])
            .expect("fragment fits the LL PDU");
        host_packet.offset = end;
        (end == host_packet.acl.len).then_some(host_packet.acl.tag)
    };
    if let Some(tag) = done {
        l.pending_host = None;
        l.acl_tag = Some(tag);
    }
    true
}

/// Ask for DLE once features are known and the link is otherwise idle.
#[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
fn service_dle<E: AesEngine, H: LinkHost>(host: &mut H, l: &mut CentralLink<E>) -> Option<u8> {
    if !l.conn.established() || !l.link_idle() {
        return None;
    }
    if let Some((octets, time)) = host.take_data_length_request() {
        l.control.data_length.set_local_tx(octets, time);
        let pdu = l.control.length_request();
        l.push_control(DataPdu::new(3, pdu.as_bytes()).expect("length request"));
        return None;
    }
    if l.control.data_length.requested() {
        return None;
    }
    if let Some(pdu) = l.control.request_length_if_supported() {
        l.push_control(DataPdu::new(3, pdu.as_bytes()).expect("length request"));
    } else if host.allows_feature_request() {
        if let Some(pdu) = l.control.feature_request(false) {
            l.push_control(DataPdu::new(3, pdu.as_bytes()).expect("feature request"));
        }
    }
    None
}

/// Publish LE Connection Complete (role Central) once.
fn report_connection<E: AesEngine, H: LinkHost>(
    host: &mut H,
    l: &mut CentralLink<E>,
) -> Option<u8> {
    if l.complete_sent {
        return None;
    }
    l.complete_sent = true;
    let p = l.conn.params;
    let mut info = ConnectionInfo {
        handle: 1,
        role: Role::Central,
        peer_address_type: u8::from(p.peer_random),
        peer_address: p.peer_addr,
        interval: p.interval,
        latency: p.latency,
        supervision_timeout: p.timeout,
        master_clock_accuracy: p.sca,
        peer_rpa: l.peer_identity.map(|_| p.peer_addr),
        local_rpa: None,
        peer_identity: l.peer_identity,
    };
    if !host.publish_connection(&mut info) {
        host.stat_inc(STAT_BRIDGE_FAIL);
        return Some(0x1f);
    }
    // A PDU fixed before the bridge had a handle was not seen as committed.
    if l.terminating.is_some() || l.terminate_frozen {
        host.terminate_committed();
    }
    None
}

/// Encrypt and stage one PDU for the next event. Returns a termination reason
/// when the cipher refused a block.
#[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
pub(super) fn prefetch_encrypted<E: AesEngine, H: LinkHost<Aes = E>>(
    host: &mut H,
    l: &mut CentralLink<E>,
) -> Option<u8> {
    if !l.enc_active() || l.pending_enc_tx.is_some() || l.link.has_outstanding() {
        return None;
    }
    l.absorb_host_disconnect(host);
    let Some(enc) = l.enc.as_mut() else {
        return None;
    };
    let mut out = [0u8; MAX_ENCRYPTED];
    let mut opcode = None;
    let staged = if let Some(reason) = l.terminate_requested.take() {
        // The CCM counter advances now, so the reason is final.
        l.terminate_frozen = true;
        host.terminate_committed();
        enc.encrypt(3, &[2, reason], &mut out)
            .map(|len| (3, len, None, Some(reason)))
    } else if let Some(pdu) = pop_control_slot(&mut l.pending_control) {
        opcode = Some(pdu.payload()[0]);
        enc.encrypt(3, pdu.payload(), &mut out)
            .map(|len| (3, len, None, None))
    } else if let Some((bytes, len)) = stage_update(
        host,
        &mut l.conn,
        &mut l.update_request,
        &mut l.update_report,
        &mut l.update_failure,
        // A staged PDU leaves this event in the pre-event pass; after the
        // event body it waits for the next one.
        if l.event_served { 7 } else { 6 },
    ) {
        enc.encrypt(3, &bytes[..len], &mut out)
            .map(|len| (3, len, None, None))
    } else {
        if l.pending_host.is_none() {
            let Some(acl) = host.take_tx_acl() else {
                return None;
            };
            if acl.len == 0 {
                let _ = host.ack_tx(acl.tag);
                return None;
            }
            l.pending_host = Some(PendingHost { acl, offset: 0 });
        }
        // The on-air ceiling already includes the MIC.
        let max_fragment = usize::from(l.link.tx_max_payload()).saturating_sub(BLE_MIC_LEN);
        let host_packet = l.pending_host.as_mut().expect("pending host packet");
        let remaining = host_packet.acl.len - host_packet.offset;
        let n = remaining.min(max_fragment);
        // Only the first fragment carries the Host LLID; the rest continue it.
        let llid = if host_packet.offset == 0 {
            host_packet.acl.llid
        } else {
            1
        };
        let start = host_packet.offset;
        let end = start + n;
        match enc.encrypt(llid, &host_packet.acl.bytes[start..end], &mut out) {
            Ok(len) => {
                host_packet.offset = end;
                let tag = (end == host_packet.acl.len).then_some(host_packet.acl.tag);
                if tag.is_some() {
                    l.pending_host = None;
                }
                Ok((llid, len, tag, None))
            }
            Err(error) => Err(error),
        }
    };
    let (llid, len, tag, terminate) = match staged {
        Ok(staged) => staged,
        Err(_) => {
            host.sec_error(0x1e);
            return Some(0x1e);
        }
    };
    let mut bytes = [0u8; MAX_ENCRYPTED];
    bytes[..len].copy_from_slice(&out[..len]);
    l.pending_enc_tx = Some(EncTx {
        opcode,
        llid,
        bytes,
        len: len as u8,
        tag,
        terminate,
    });
    host.sec_inc(SEC_ENCRYPTED_TX);
    None
}

/// Dispatch a peer control PDU on a Central link. A peer-initiated
/// Connection Parameters Request becomes an update; a collision with an
/// update already in progress is rejected with 0x23.
fn on_peer_control<E: AesEngine>(
    l: &mut CentralLink<E>,
    payload: &[u8],
) -> Result<ControlAction, ConnError> {
    if payload.first() == Some(&0x0f)
        && l.control.conn_param_supported()
        && (l.update_request.is_some() || l.update_report.is_some() || l.update_failure.is_some())
    {
        return Ok(ControlAction::Reply(ControlPdu::reject_ext_ind(0x0f, 0x23)));
    }
    match l
        .control
        .on_central_pdu(&mut l.conn, payload, LOCAL_VERSION)?
    {
        CentralControlAction::Action(action) => Ok(action),
        CentralControlAction::ConnParam(params) => {
            l.update_request = Some((
                params.interval_min,
                params.interval_max,
                params.latency,
                params.timeout,
            ));
            Ok(ControlAction::None)
        }
    }
}

/// Decrypt the PDU deferred by the last event and dispatch it. MIC failure
/// terminates with 0x3d.
fn finish_deferred<E: AesEngine, H: LinkHost<Aes = E>>(
    host: &mut H,
    l: &mut CentralLink<E>,
    now: u32,
) -> Option<u8> {
    if !l.deferred_rx.pending {
        return None;
    }
    let header = l.deferred_rx.header;
    let payload_len = usize::from(l.deferred_rx.len);
    l.deferred_rx.pending = false;
    let mut plain = [0u8; MAX_PLAINTEXT];
    let decrypted = {
        let Some(enc) = l.enc.as_mut() else {
            return Some(0x1e);
        };
        enc.decrypt(header, &l.deferred_rx.payload[..payload_len], &mut plain)
    };
    let len = match decrypted {
        Ok(len) => len,
        Err(EncError::MicFailure) => {
            host.sec_inc(SEC_MIC_FAILURE);
            host.sec_error(0x3d);
            return Some(0x3d);
        }
        Err(_) => {
            host.sec_error(0x1e);
            return Some(0x1e);
        }
    };
    host.sec_inc(SEC_ENCRYPTED_RX);
    let llid = header & 3;
    let payload = &plain[..len];
    if llid == 3 {
        if !l.enc_active() {
            // The link's first ciphertext must be the Peripheral's RSP.
            if payload == ControlPdu::start_enc_rsp().as_bytes()
                && l.start.stage() == CentralStage::WaitingRsp
            {
                if l.start.on_peer_rsp().is_ok() {
                    l.control.encryption_complete();
                    host.sec_inc(SEC_ACTIVE);
                    l.enc_change = Some((0, 1));
                    l.apply_data_length(host);
                }
                return None;
            }
            host.sec_error(0x1e);
            return Some(0x1e);
        }
        host.stat_put(STAT_LAST_CONTROL, u32::from(payload[0]));
        host.diag_control_opcode(payload[0]);
        match on_peer_control(l, payload) {
            Ok(action) => {
                l.apply_data_length(host);
                match action {
                    ControlAction::Reply(reply) => {
                        l.push_control(DataPdu::new(3, reply.as_bytes()).expect("control reply"));
                    }
                    ControlAction::Terminate(reason) => {
                        // The Central transmits before it receives, so this
                        // event cannot ACK the peer's terminate. Close after
                        // the next fresh TX, which carries the NESN.
                        l.deferred_terminate = Some(reason);
                    }
                    ControlAction::None => {}
                }
            }
            Err(error) => l.request_terminate(termination_reason(error), now),
        }
    } else if llid == 2 || !payload.is_empty() {
        if !host.receive_acl(llid, payload) {
            host.stat_inc(STAT_BRIDGE_FAIL);
            return Some(0x1f);
        }
    }
    None
}

/// Everything the start procedure needs outside the event: HCI reports, the
/// Host's LTK answer and precomputed ciphertext.
fn service_security<E: AesEngine, H: LinkHost<Aes = E>>(
    host: &mut H,
    l: &mut CentralLink<E>,
    now: u32,
) -> Option<u8> {
    let decrypted = finish_deferred(host, l, now);
    if decrypted.is_some() {
        report_enc_change(host, l);
        return decrypted;
    }
    // The Peripheral's LL_ENC_RSP arrived: derive the session key directly from
    // the LTK provided in HCI LE_Enable_Encryption (Core 5.4 Vol 4 Part E §7.8.24).
    if l.enc_rsp_seen && l.enc.is_none() {
        l.enc_rsp_seen = false;
        let session = l
            .pending_ltk
            .as_ref()
            .and_then(|ltk| l.start.session(ltk).ok());
        l.clear_pending_ltk();
        let prepared = session.and_then(|session| {
            let engine = host.new_aes(session.key());
            let mut enc = Encryption::new(session, crate::ll::enc::EncRole::Central, engine);
            l.start.prepare_start_rsp(&mut enc).ok()?;
            Some(enc)
        });
        if let Some(enc) = prepared {
            l.enc = Some(enc);
            host.sec_inc(SEC_PREPARED);
        } else {
            host.sec_error(0x1e);
            l.start.abort();
            l.enc_change = Some((0x1e, 0));
            l.request_terminate(0x1e, now);
        }
    }
    // A Host started the procedure.
    if l.pending_enable.is_none() {
        l.pending_enable = host.take_encryption_request();
    }
    if let Some(request) = l.pending_enable.as_ref() {
        if !l.complete_sent {
            l.clear_pending_enable();
            l.enc_change = Some((0x0c, 0));
        } else if l.enc_active() {
            // Already encrypted with the Host's key; pause/resume is not
            // implemented, so report the link as encrypted.
            l.clear_pending_enable();
            l.enc_change = Some((0, 1));
        } else if !l.enc_supported() {
            l.clear_pending_enable();
            l.enc_change = Some((0x11, 0));
        } else if l.start.is_idle() && l.link_idle() {
            host.fill_random(&mut l.enc_random);
            let mut skdm = [0; 8];
            skdm.copy_from_slice(&l.enc_random[..8]);
            let mut ivm = [0; 4];
            ivm.copy_from_slice(&l.enc_random[8..]);
            match l.start.begin(request.rand, request.ediv, skdm, ivm) {
                Ok(pdu) => {
                    // Copy directly between the two slots, then wipe the source.
                    l.pending_ltk = Some(request.ltk);
                    l.clear_pending_enable();
                    l.link.queue(3, pdu.as_bytes()).expect("LL_ENC_REQ fits");
                    l.control.control_queued(0x03, now);
                    host.sec_inc(SEC_ENC_REQ);
                }
                Err(_) => {
                    l.clear_pending_enable();
                    l.clear_pending_ltk();
                    host.sec_error(0x1e);
                    l.enc_change = Some((0x1e, 0));
                    l.request_terminate(0x1e, now);
                }
            }
        }
    }
    // The Peripheral's plaintext LL_START_ENC_REQ releases the response.
    if l.start.is_idle() {
        l.start_req_seen = false;
    }
    if l.start_req_seen && l.start.stage() == CentralStage::Prepared {
        l.start_req_seen = false;
        match l.start.on_start_enc_req() {
            Ok(bytes) => {
                let len = bytes.len();
                let mut buf = [0u8; MAX_ENCRYPTED];
                buf[..len].copy_from_slice(bytes);
                l.pending_enc_tx = Some(EncTx {
                    opcode: Some(0x06),
                    llid: 3,
                    bytes: buf,
                    len: len as u8,
                    tag: None,
                    terminate: None,
                });
                l.arm_rx_on_send = true;
                host.sec_inc(SEC_START_RSP);
            }
            Err(_) => {
                host.sec_error(0x1e);
                l.start.abort();
                l.enc_change = Some((0x1e, 0));
                l.request_terminate(0x1e, now);
            }
        }
    }
    report_enc_change(host, l);
    if l.enc_active() {
        return prefetch_encrypted(host, l);
    }
    None
}

/// Accept a Host `LE Connection Update` and report it once the instant passed.
///
/// The instant is not stamped here: the PDU may leave in a later event on an
/// encrypted link, so [`stage_update`] arms the procedure when it is queued.
fn service_update<E: AesEngine, H: LinkHost<Aes = E>>(host: &mut H, l: &mut CentralLink<E>) {
    if let Some((status, interval, latency, timeout)) = l.update_failure {
        // A refused queue must not lose the command's completion: retry until
        // the Host accepts it, and do not arm another update meanwhile.
        if host.connection_updated(status, interval, latency, timeout) {
            l.update_failure = None;
        }
    }
    if let Some((instant, interval, latency, timeout)) = l.update_report {
        // The complete event names the parameters the link now uses.
        if l.conn.event_counter().wrapping_sub(instant) < 0x8000
            && host.connection_updated(0, interval, latency, timeout)
        {
            l.update_report = None;
        }
    }
    if !l.conn.established()
        || l.update_report.is_some()
        || l.update_failure.is_some()
        || l.update_request.is_some()
    {
        return;
    }
    l.update_request = host.take_connection_update();
}

/// Arm the Host's update for an event that will carry its IND. `margin` counts
/// from the current event to the stamped instant (6 = sent in this event).
fn stage_update<H: LinkHost>(
    host: &mut H,
    conn: &mut CentralConnection,
    request: &mut Option<(u16, u16, u16, u16)>,
    report: &mut Option<(u16, u16, u16, u16)>,
    failure: &mut Option<(u8, u16, u16, u16)>,
    margin: u16,
) -> Option<([u8; 12], usize)> {
    let (min, max, latency, timeout) = request.take()?;
    // Prefer the low end of the Host's band; the HCI layer already validated
    // the range, so a failing schedule is a collision the link cannot have.
    let interval = min.max(0x0006).min(max);
    let instant = conn.event_counter().wrapping_add(margin);
    let update = ConnectionUpdate {
        win_size: 1,
        win_offset: 0,
        interval,
        latency,
        timeout,
        instant,
    };
    let mut bytes = [0u8; 12];
    let pdu = ControlPdu::connection_update(&update);
    let len = pdu.as_bytes().len();
    bytes[..len].copy_from_slice(pdu.as_bytes());
    match conn.schedule_update(update) {
        Ok(()) => {
            *report = Some((instant, interval, latency, timeout));
            Some((bytes, len))
        }
        Err(_) => {
            host.stat_inc(STAT_INVALID_PDU);
            let p = conn.params;
            if !host.connection_updated(0x1f, p.interval, p.latency, p.timeout) {
                *failure = Some((0x1f, p.interval, p.latency, p.timeout));
            }
            None
        }
    }
}

/// Send a queued HCI Encryption Change; report after every state transition so
/// a failure and its reason leave in the same pass.
fn report_enc_change<E: AesEngine, H: LinkHost<Aes = E>>(host: &mut H, l: &mut CentralLink<E>) {
    if let Some((status, enabled)) = l.enc_change {
        if let Some(handle) = host.local_handle() {
            host.encryption_change(handle, status, enabled);
            l.enc_change = None;
        }
    }
}

fn close<E: AesEngine, H: LinkHost, R: LinkRadio, C: InstantUs>(
    host: &mut H,
    radio: &mut R,
    clock: &C,
    l: &CentralLink<E>,
    reason: u8,
) -> bool {
    if !radio.stop(clock) {
        return false;
    }
    let duration = clock.now_us().wrapping_sub(l.began);
    if duration > host.stat_get(STAT_MAX_CONNECTION_US) {
        host.stat_put(STAT_MAX_CONNECTION_US, duration);
    }
    host.stat_put(STAT_CLOSE_REASON, u32::from(reason));
    host.trace(
        clock.now_us(),
        6,
        l.conn.event_counter(),
        l.conn.channel(),
        0,
        0,
        u32::from(reason),
        duration,
    );
    host.connection_closed(reason);
    host.after_close();
    true
}

/// One outer-loop iteration for a Central link: deferred services, the idle
/// gap, one connection event and the shared close. The table advances the
/// event counter after the dispatch.
///
/// # Safety
///
/// `rx` and `tx` must stay valid and unmodified at the same address until
/// `stop` confirms idle or the device resets; the radio must not be moved,
/// reused or dropped in the meantime, and its `stop` must be truthful.
#[allow(clippy::too_many_arguments)]
pub unsafe fn step<E: AesEngine, H: LinkHost<Aes = E>, R: LinkRadio, C: InstantUs>(
    l: &mut CentralLink<E>,
    host: &mut H,
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    finish: u32,
) -> Control {
    l.finish_is_budget = false;
    // SAFETY: forwarded from this unsafe entry point's caller.
    unsafe { step_inner(l, host, radio, clock, rx, tx, finish) }
}

/// [`step`] with `budget` as the link's own end. A T_terminate already
/// running outlasts it until its ACK or expiry (Core Vol 6 Part B §5.1.6); an
/// expiry closes with 0x22, not `Finish`.
///
/// # Safety
///
/// Same as [`step`].
#[allow(clippy::too_many_arguments)]
pub unsafe fn step_budget<E: AesEngine, H: LinkHost<Aes = E>, R: LinkRadio, C: InstantUs>(
    l: &mut CentralLink<E>,
    host: &mut H,
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    budget: u32,
) -> Control {
    l.finish_is_budget = true;
    // SAFETY: forwarded from this unsafe entry point's caller.
    unsafe { step_inner(l, host, radio, clock, rx, tx, budget) }
}

#[allow(clippy::too_many_arguments)]
unsafe fn step_inner<E: AesEngine, H: LinkHost<Aes = E>, R: LinkRadio, C: InstantUs>(
    l: &mut CentralLink<E>,
    host: &mut H,
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    finish: u32,
) -> Control {
    host.pre_iteration();
    l.event_served = false;
    let finish = l.effective_finish(finish);
    // An expired T_terminate falls through to `expiration` for its 0x22.
    if reached(clock.now_us(), finish)
        && !(l.finish_is_budget && l.control.termination_expired(clock.now_us()))
    {
        return Control::Finish;
    }
    if let Some(request) = host.take_radio_request() {
        match request {
            RadioRequest::Reset => {
                if !radio.stop(clock) {
                    return Control::StopTimeout;
                }
                host.on_reset();
                return Control::Reset;
            }
            RadioRequest::Disconnect { reason } => {
                host.on_disconnect_request(reason);
                l.abandon_unfinished_encryption();
                l.request_host_terminate(reason, clock.now_us());
            }
        }
    }
    let mut reason = l.expiration(host, clock.now_us());
    let prepare = l.conn.event_start_us().wrapping_sub(ARM_LEAD_US);
    let mut serviced = false;
    if reason.is_none() && !reached(clock.now_us().wrapping_add(4000), prepare) {
        serviced = true;
        reason = service_security(host, l, clock.now_us());
        if reason.is_none() {
            service_update(host, l);
            reason = service_dle(host, l);
        }
    }
    // The channel plan moves every event; program it before the RF arming
    // allowance, and restore our AA after any background advertising.
    if reason.is_none() && radio.channel() != l.conn.channel() {
        radio
            .set_channel(l.conn.channel())
            .expect("channel map is valid");
    }
    if reason.is_none() {
        radio.set_aa_crc(l.conn.params.access_addr, l.conn.params.crc_init);
    }
    if reason.is_none() && !reached(clock.now_us().wrapping_add(2000), prepare) {
        let until = earlier(prepare, earlier(finish, l.event_deadline().0));
        host.idle_gap(prepare, until);
        return Control::Continue;
    }
    if reason.is_none() {
        // SAFETY: forwarded from this unsafe entry point's caller.
        reason = match unsafe { connection_event(radio, clock, rx, tx, l, host, finish) } {
            EventEnd::Continue => {
                l.event_served = true;
                None
            }
            EventEnd::Close(reason) => {
                l.event_served = true;
                Some(reason)
            }
            EventEnd::Stopped => return Control::StopTimeout,
        };
        // A scheduler dispatches `step` at the arm boundary, so the 4 ms
        // pre-event pass may never run; catch up in the long gap after it.
        if !serviced && reason.is_none() {
            reason = service_security(host, l, clock.now_us());
            if reason.is_none() {
                service_update(host, l);
                reason = service_dle(host, l);
            }
        }
    }
    if let Some(reason) = reason {
        if !close(host, radio, clock, l, reason) {
            return Control::StopTimeout;
        }
        return Control::Closed(reason);
    }
    Control::Continue
}

/// Run one connection event. Returns a close reason when the link ends.
///
/// # Safety
///
/// `rx` and `tx` must stay valid and unmodified at the same address until
/// `stop` confirms idle or the device resets; the radio must not be moved,
/// reused or dropped in the meantime, and its `stop` must be truthful.
#[cfg_attr(highcode_hot_ll, link_section = ".highcode")]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
pub unsafe fn connection_event<E: AesEngine, H: LinkHost<Aes = E>, R: LinkRadio, C: InstantUs>(
    radio: &mut R,
    clock: &C,
    rx: &mut DmaBuf<RX_DMA_MIN>,
    tx: &mut DmaBuf<MAX_PDU>,
    l: &mut CentralLink<E>,
    host: &mut H,
    finish: u32,
) -> EventEnd {
    if let Some(reason) = l.expiration(host, clock.now_us()) {
        return EventEnd::Close(reason);
    }
    let event = l.conn.event_counter();
    let channel = l.conn.channel();
    host.stat_put(STAT_EVENT_NO, u32::from(event));
    host.stat_put(STAT_CHANNEL, u32::from(channel));
    host.stat_inc(STAT_EVENTS);
    let event_start = l.conn.event_start_us();
    let event_limit = event_start
        .wrapping_add(u32::from(l.conn.params.interval) * 1250)
        .wrapping_sub(600);
    let expires = earlier(event_limit, earlier(finish, l.event_deadline().0));
    // The table dispatches at `prepare_us`; *tx_basic* is the late authority
    // (it rejects a start more than 10 us in the past), so it is not re-checked.
    let deadline = event_start.wrapping_sub(ARM_LEAD_US);
    radio.set_channel(channel).expect("channel map is valid");

    let retry = l.link.has_outstanding();
    if !retry {
        l.absorb_host_disconnect(host);
        if let Some(tx) = l.pending_enc_tx.take() {
            // Prepared outside the event: an encrypted response or PDU.
            l.link
                .queue(tx.llid, &tx.bytes[..usize::from(tx.len)])
                .expect("prepared PDU fits");
            if let Some(opcode) = tx.opcode {
                l.control.control_queued(opcode, clock.now_us());
            }
            l.acl_tag = tx.tag;
            if let Some(reason) = tx.terminate {
                l.terminate_queued(reason, clock.now_us());
            }
        } else if l.start.owns_link() || l.enc_active() {
            // The start procedure owns the link; with encryption active only
            // an empty PDU may share an event that has nothing prepared.
            l.link.queue(1, &[]).expect("empty PDU");
        } else if let Some(pdu) = l.pop_control() {
            l.link.queue(3, pdu.payload()).expect("control PDU fits");
            l.control.control_queued(pdu.payload()[0], clock.now_us());
        } else if let Some(reason) = l.terminate_requested.take() {
            l.link.queue(3, &[2, reason]).expect("terminate PDU");
            host.terminate_committed();
            l.terminate_queued(reason, clock.now_us());
        } else if let Some((bytes, len)) = stage_update(
            host,
            &mut l.conn,
            &mut l.update_request,
            &mut l.update_report,
            &mut l.update_failure,
            6,
        ) {
            l.link.queue(3, &bytes[..len]).expect("control PDU fits");
        } else if !queue_next_host_fragment(host, l) {
            l.link.queue(1, &[]).expect("empty PDU");
        }
    }
    let pdu = l.link.tx_pdu();
    let frame = pdu.as_bytes();
    tx.0[..frame.len()].copy_from_slice(frame);
    // SAFETY: `tx_basic` completes the DMA, starts none on `Late`, or stops the
    // engine on a failed send; `tx` outlives the call.
    let sent = unsafe { radio.tx_basic(clock, &tx.0[..frame.len()], 0, Some(deadline)) };
    let tx_return = clock.now_us();
    host.trace(
        tx_return,
        1,
        event,
        channel,
        tx.0[0],
        tx.0[1],
        tx_return.wrapping_sub(deadline),
        frame.len() as u32,
    );
    match &sent {
        Ok(()) => {
            host.stat_inc(STAT_TX_OK);
            if retry {
                host.stat_inc(STAT_RETRANSMIT);
            }
        }
        Err(crate::Error::Late) => host.stat_inc(STAT_TX_LATE),
        Err(_) => host.stat_inc(STAT_TX_ERR),
    }
    if sent.is_err() {
        // A failed send may still own the TX DMA; do not report a close.
        if !radio.stop(clock) {
            return EventEnd::Stopped;
        }
        return match l.expiration(host, clock.now_us()) {
            Some(reason) => EventEnd::Close(reason),
            None => EventEnd::Continue,
        };
    }
    // A deferred encrypted terminate closes on the first fresh TX: its NESN
    // acknowledges the peer's terminate even if the peer sends nothing after.
    if !retry {
        if let Some(reason) = l.deferred_terminate.take() {
            host.stat_inc(STAT_TERMINATED_ACK);
            if !radio.stop(clock) {
                return EventEnd::Stopped;
            }
            return EventEnd::Close(reason);
        }
    }
    if l.arm_rx_on_send {
        // Our encrypted LL_START_ENC_RSP is on air: the peer's next PDU is
        // its encrypted response. RX stays off until exactly this point.
        l.arm_rx_on_send = false;
        l.rx_encrypted = true;
        if let Some(enc) = l.enc.as_mut() {
            enc.enable_rx();
        }
        l.apply_data_length(host);
    }

    // TX_DONE leaves the LLE command engaged; `rx_basic` force-stops it.
    let capture_us = l.conn.rx_complete_allowance_us() + 64;
    let rx_until = earlier(tx_return.wrapping_add(RESPONSE_WINDOW_US), event_limit);
    let rx_expires = earlier(rx_until.wrapping_add(capture_us), expires);
    let mut arm_times = [0; 2];
    // SAFETY: forwarded from this unsafe entry point's caller.
    let received = unsafe {
        receive_window(
            radio,
            clock,
            host,
            rx,
            rx_until,
            rx_expires,
            capture_us,
            &mut arm_times,
            RxTurnaround::None,
            rx_air_limit(l.rx_encrypted),
        )
    };
    if l.terminating.is_some() {
        let status = match &received {
            RxResult::Missed => 0,
            RxResult::Stopped => 3,
            RxResult::Packet(p) => {
                (if p.crc_ok { 2 } else { 1 })
                    | (u32::from(rx.0[0]) << 8)
                    | (u32::from(p.air_len) << 16)
            }
        };
        let delay = if arm_times[1] == 0 {
            u32::MAX
        } else {
            arm_times[1].wrapping_sub(tx_return)
        };
        host.trace(
            tx_return,
            TRACE_TERMINATE_RX,
            event,
            channel,
            tx.0[0],
            tx.0[1],
            delay,
            status,
        );
    }
    let packet = match received {
        RxResult::Packet(packet) => packet,
        RxResult::Missed => {
            host.stat_inc(STAT_EMPTY_EVENTS);
            host.trace(
                clock.now_us(),
                5,
                event,
                channel,
                0,
                0,
                event_start,
                event_limit,
            );
            return match l.expiration(host, clock.now_us()) {
                Some(reason) => EventEnd::Close(reason),
                None => EventEnd::Continue,
            };
        }
        RxResult::Stopped => return EventEnd::Stopped,
    };
    let first = !l.conn.established();
    let payload_len = packet.len.saturating_sub(2) as u8;
    // Any packet with a matching access address establishes the link, even
    // with a CRC error; only a valid packet refreshes supervision.
    if !l
        .conn
        .on_rx(packet.end, payload_len, packet.crc_ok && packet.len >= 2)
    {
        return match l.expiration(host, packet.end) {
            Some(reason) => EventEnd::Close(reason),
            None => EventEnd::Close(0x08),
        };
    }
    if first {
        host.stat_inc(STAT_FIRST_ANCHOR);
        if host.stat_get(STAT_FIRST_ANCHOR_US) == 0 {
            host.stat_put(STAT_FIRST_ANCHOR_US, event_start);
        }
    }
    // Publish after the time-critical work; a CRC-error first packet is still
    // a real link and the Host must learn about it.
    if let Some(reason) = report_connection(host, l) {
        return EventEnd::Close(reason);
    }
    if !packet.crc_ok || packet.len < 2 {
        return EventEnd::Continue;
    }
    let header = rx.0[0];
    let payload = &rx.0[2..packet.len];
    if payload.len() > host.rx_payload_limit().min(MAX_ENCRYPTED) {
        host.note_bad_pdu(header, payload.len());
        host.stat_inc(STAT_INVALID_PDU);
        return EventEnd::Continue;
    }
    let llid = header & 3;
    // After our encrypted LL_START_ENC_RSP the peer's PDUs carry the MIC;
    // empty PDUs are never encrypted.
    let ciphertext = l.rx_encrypted && !(llid == 1 && payload.is_empty());
    let capacity = if ciphertext {
        !l.deferred_rx.pending
            && match llid {
                // The bridge stores plaintext: reserve without the MIC.
                1 | 2 => host.can_receive_acl(llid, payload.len().saturating_sub(BLE_MIC_LEN)),
                3 => true,
                _ => false,
            }
    } else {
        match llid {
            1 if payload.is_empty() => true,
            1 | 2 => host.can_receive_acl(llid, payload.len()),
            3 => l.has_control_room() && l.terminate_requested.is_none(),
            _ => false,
        }
    };
    let outcome = l.link.on_rx(header, payload, true, capacity);
    if outcome.status == RxStatus::Invalid {
        host.note_bad_pdu(header, payload.len());
        host.stat_inc(STAT_INVALID_PDU);
        return EventEnd::Continue;
    }
    host.stat_inc(STAT_RX_PDUS);
    host.stat_put(STAT_LAST_HEADER, u32::from(header));
    host.stat_put(STAT_LAST_LEN, payload.len() as u32);
    let acknowledged_acl = if outcome.tx_acked {
        l.acl_tag.take()
    } else {
        None
    };
    if outcome.tx_acked {
        if let Some(reason) = l.terminating {
            // The peer's only packet acknowledges our LL_TERMINATE_IND.
            host.stat_inc(STAT_TERMINATED_ACK);
            if !radio.stop(clock) {
                return EventEnd::Stopped;
            }
            return EventEnd::Close(l.terminate_report.unwrap_or(reason));
        }
    }
    let mut remote_terminate = None;
    match outcome.status {
        RxStatus::Accepted => {
            host.stat_inc(STAT_ACCEPTED);
            if matches!(llid, 1 | 2) {
                host.diag_acl_raw(llid, payload, ciphertext);
            }
            if ciphertext {
                // AES-CCM cannot fit in the response window; hold the PDU and
                // decrypt it after the event.
                l.deferred_rx.store(header, payload, packet.end);
            } else {
                match llid {
                    1 if payload.is_empty() => {}
                    1 | 2 => {
                        if !host.receive_acl(llid, payload) {
                            host.stat_inc(STAT_BRIDGE_FAIL);
                            return EventEnd::Close(0x1f);
                        }
                    }
                    3 => {
                        host.stat_inc(STAT_CONTROL_RX);
                        host.stat_put(STAT_LAST_CONTROL, u32::from(payload[0]));
                        host.diag_control_opcode(payload[0]);
                        match payload[0] {
                            // The Peripheral's contributions; the LTK request
                            // is HCI work and waits for the gap.
                            0x04 if l.start.stage() == CentralStage::AwaitingRsp => {
                                if l.start.on_enc_rsp(payload).is_ok() {
                                    l.enc_rsp_seen = true;
                                    host.sec_inc(SEC_ENC_RSP);
                                } else {
                                    host.sec_error(0x1e);
                                    l.start.abort();
                                    l.clear_pending_ltk();
                                    l.enc_change = Some((0x1e, 0));
                                    l.request_terminate(0x1e, packet.end);
                                }
                            }
                            // The Peripheral may send this before our post-event
                            // pass prepares `LL_START_ENC_RSP`; hold it until then.
                            0x05 if matches!(
                                l.start.stage(),
                                CentralStage::AwaitingKey | CentralStage::Prepared
                            ) =>
                            {
                                l.start_req_seen = true;
                                host.sec_inc(SEC_START_REQ);
                            }
                            0x07 | 0x0d | 0x11
                                if l.start.owns_link()
                                    && matches!(
                                        payload,
                                        [0x07, 0x03] | [0x0d, _] | [0x11, 0x03, _]
                                    ) =>
                            {
                                // Only a refusal of LL_ENC_REQ ends this exchange.
                                let reason = match payload {
                                    [0x0d, reason] | [0x11, 0x03, reason] => *reason,
                                    _ => 0x1a, // LL_UNKNOWN_RSP: unsupported remote feature.
                                };
                                l.control.encryption_complete();
                                host.sec_error(reason);
                                l.abandon_unfinished_encryption();
                                l.enc_rsp_seen = false;
                                l.enc_change = Some((reason, 0));
                            }
                            _ => match on_peer_control(l, payload) {
                                Ok(action) => {
                                    l.apply_data_length(host);
                                    match action {
                                        ControlAction::Reply(reply) => {
                                            l.push_control(
                                                DataPdu::new(3, reply.as_bytes())
                                                    .expect("control reply"),
                                            );
                                        }
                                        ControlAction::Terminate(reason) => {
                                            remote_terminate = Some(reason);
                                        }
                                        ControlAction::None => {}
                                    }
                                }
                                Err(error) => {
                                    l.request_terminate(termination_reason(error), packet.end)
                                }
                            },
                        }
                    }
                    _ => host.note_bad_pdu(header, payload.len()),
                }
            }
        }
        RxStatus::Duplicate => host.stat_inc(STAT_DUPLICATE),
        RxStatus::Backpressure => host.stat_inc(STAT_RX_BACKPRESSURE),
        RxStatus::Invalid => {}
    }
    if let Some(tag) = acknowledged_acl {
        if !host.ack_tx(tag) {
            host.stat_inc(STAT_BRIDGE_FAIL);
            return EventEnd::Close(0x1f);
        }
    }
    if let Some(reason) = remote_terminate {
        // Acknowledge the peer's terminate with an empty PDU before leaving.
        l.link.queue(1, &[]).expect("empty PDU");
        let ack = l.link.tx_pdu();
        let frame = ack.as_bytes();
        tx.0[..frame.len()].copy_from_slice(frame);
        // SAFETY: `tx` is the caller's DMA storage, kept alive per this
        // entry point's contract until a stop confirms idle.
        if unsafe {
            radio.tx_basic(
                clock,
                &tx.0[..frame.len()],
                0,
                Some(clock.now_us().wrapping_add(120)),
            )
        }
        .is_ok()
        {
            host.stat_inc(STAT_TX_OK);
        }
        // The ACK may still own the TX DMA; do not report a close.
        if !radio.stop(clock) {
            return EventEnd::Stopped;
        }
        return EventEnd::Close(reason);
    }
    // A control response received in time must take effect before expiry,
    // even if the next Host service pass would be beyond the deadline.
    if l.deferred_rx.pending && l.deferred_rx.header & 3 == 3 {
        if let Some(reason) = finish_deferred(host, l, clock.now_us()) {
            return EventEnd::Close(reason);
        }
    }
    match l.expiration(host, clock.now_us()) {
        Some(reason) => EventEnd::Close(reason),
        None => EventEnd::Continue,
    }
}

pub(super) fn zeroize_key(key: &mut [u8; 16]) {
    for byte in key.iter_mut() {
        // SAFETY: `byte` is a valid, aligned mutable reference to a `u8`.
        unsafe { core::ptr::write_volatile(byte, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
    #[cfg(test)]
    super::tests::record_ltk_wipe(key);
}

impl<E: AesEngine> Drop for CentralLink<E> {
    fn drop(&mut self) {
        self.clear_pending_ltk();
        self.clear_pending_enable();
    }
}
