//! Lifecycle fixtures for the shared Peripheral session engine.
//!
//! A scripted [`FakeRadio`] feeds frames into the production event path, a
//! self-advancing clock keeps the RF waits finite, and [`RecHost`] records the
//! Host-visible order so close/publish/re-arm invariants are asserted on the
//! real code rather than a test copy.

extern crate std;

use core::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;
use std::vec::Vec;

use super::central::{CentralLink, PREPARE_LEAD_US};
use super::cp::CpLink;
use super::*;
use crate::crypto::aes::Aes128;
use crate::ll::conn::ConnectParams;
use crate::ll::enc::{EncRole, Encryption, SessionKey};
#[cfg(not(single_link))]
use crate::ll::sched::{Decision, EventOutcome, LinkTable};
use crate::rf::{PhyMode, Radio, RfCallback, RxState};

/// Self-advancing microsecond clock: every read moves time forward.
#[derive(Clone)]
pub(crate) struct FakeClock {
    now: Rc<Cell<u32>>,
    tick: u32,
}

impl FakeClock {
    pub(crate) fn new(start: u32) -> Self {
        Self {
            now: Rc::new(Cell::new(start)),
            tick: 1,
        }
    }
    pub(crate) fn advance(&self, us: u32) {
        self.now.set(self.now.get().wrapping_add(us));
    }
    pub(crate) fn now(&self) -> u32 {
        self.now.get()
    }
    pub(crate) fn handle(&self) -> Rc<Cell<u32>> {
        self.now.clone()
    }
}

impl InstantUs for FakeClock {
    fn now_us(&self) -> u32 {
        let v = self.now.get();
        self.now.set(v.wrapping_add(self.tick));
        v
    }
    fn delay_us(&self, us: u32) {
        self.now.set(self.now.get().wrapping_add(us));
    }
}

#[derive(Clone)]
pub(crate) struct Window {
    frame: Option<Vec<u8>>,
    crc_ok: bool,
    /// Extra time before RX completion, modelling a late-starting packet.
    done_delay_us: u32,
}

pub(crate) struct FakeRadio {
    clock: FakeClock,
    windows: VecDeque<Window>,
    pub(crate) sent: Vec<Vec<u8>>,
    /// Channel, requested start, RX end and number of stops at response entry.
    pub(crate) response: Option<(u8, u32, u32, u32)>,
    /// Next transmit returns `Error::Late` without going on air.
    late: bool,
    /// Next transmit returns this error, with the engine stopped, once.
    tx_error: Option<crate::Error>,
    /// Fail only the response, after a successful ADV_IND.
    response_error: Option<crate::Error>,
    tx_channels: Vec<u8>,
    last_stop_us: u32,
    /// Next response has no completion evidence. The value says whether
    /// the frame reached the peer in the fixture.
    response_unconfirmed: Option<bool>,
    /// Report a capture that never completes, to exercise the capture timeout.
    stall_capture: bool,
    stop_ok: bool,
    /// Per-call `stop` results consumed before falling back to `stop_ok`.
    stop_results: VecDeque<bool>,
    /// `finish_rx` leaves the engine running, as a primed backend does.
    primed: bool,
    stops: Rc<Cell<u32>>,
    channel: u8,
    armed: Option<Window>,
    /// Model CH582 scratch DMA. Only finish_rx copies into the RX buffer.
    defer_copy: bool,
    destination: Option<*mut u8>,
    /// RX completion time the engine will read as `end` (clock + 150 us).
    last_end: Option<u32>,
    /// RX window widths requested by the engine, in half microseconds.
    pub(crate) windows_armed: Vec<u32>,
    /// TX start deadlines passed to `tx_basic`.
    tx_deadlines: Vec<Option<u32>>,
    /// Clock at each `rx_basic` entry (the event's RX arm times).
    rx_entries: Vec<u32>,
    /// Last access address programmed by the engine.
    access_address: u32,
    /// Last CRC init programmed by the engine.
    crc_init: u32,
    /// Every `set_phy` call, in order.
    phys: Vec<(PhyMode, PhyMode)>,
}

impl FakeRadio {
    pub(crate) fn new(clock: &FakeClock, stops: Rc<Cell<u32>>) -> Self {
        Self {
            clock: clock.clone(),
            windows: VecDeque::new(),
            sent: Vec::new(),
            response: None,
            late: false,
            tx_error: None,
            response_error: None,
            tx_channels: Vec::new(),
            last_stop_us: 0,
            response_unconfirmed: None,
            stall_capture: false,
            stop_ok: true,
            stop_results: VecDeque::new(),
            primed: false,
            stops,
            channel: 0,
            armed: None,
            defer_copy: false,
            destination: None,
            last_end: None,
            windows_armed: Vec::new(),
            tx_deadlines: Vec::new(),
            rx_entries: Vec::new(),
            access_address: 0x8e89_bed6,
            crc_init: 0x55_5555,
            phys: Vec::new(),
        }
    }
    /// Makes the next `stop` calls report an unconfirmed idle.
    pub(crate) fn set_stop_ok(&mut self, ok: bool) {
        self.stop_ok = ok;
    }
    /// Script one `stop` result, consumed in order before `stop_ok`.
    pub(crate) fn push_stop_result(&mut self, ok: bool) {
        self.stop_results.push_back(ok);
    }
    /// Leave the engine running after RX, as a primed response does.
    pub(crate) fn set_primed(&mut self, primed: bool) {
        self.primed = primed;
    }
    /// Make the next `respond` return `Ok(Response::Unconfirmed)` without waiting.
    pub(crate) fn set_response_unconfirmed(&mut self, on_air: bool) {
        self.response_unconfirmed = Some(on_air);
    }
    /// Clock timestamp recorded at the most recent `stop` call.
    pub(crate) fn last_stop_us(&self) -> u32 {
        self.last_stop_us
    }
    pub(crate) fn push(&mut self, window: Window) {
        self.windows.push_back(window);
    }
    pub(crate) fn frame(frame: Vec<u8>) -> Window {
        Window {
            frame: Some(frame),
            crc_ok: true,
            done_delay_us: 0,
        }
    }
    pub(crate) fn delayed_frame(frame: Vec<u8>, done_delay_us: u32) -> Window {
        Window {
            frame: Some(frame),
            crc_ok: true,
            done_delay_us,
        }
    }
    pub(crate) fn bad_frame(frame: Vec<u8>) -> Window {
        Window {
            frame: Some(frame),
            crc_ok: false,
            done_delay_us: 0,
        }
    }
    pub(crate) fn missed() -> Window {
        Window {
            frame: None,
            crc_ok: true,
            done_delay_us: 0,
        }
    }
}

impl Radio for FakeRadio {
    fn init<T: InstantUs>(&mut self, _clock: &T) -> crate::Result<()> {
        Ok(())
    }
    fn recalibrate<T: InstantUs>(&mut self, _clock: &T) -> crate::Result<()> {
        Ok(())
    }
    fn shut(&mut self) {}
    fn set_channel(&mut self, channel: crate::rf::Channel) -> crate::Result<()> {
        self.channel = channel;
        Ok(())
    }
    fn channel(&self) -> crate::rf::Channel {
        self.channel
    }
    fn set_aa_crc(&mut self, access_address: u32, crc_init: u32) {
        self.access_address = access_address;
        self.crc_init = crc_init;
    }
    fn set_phy(&mut self, tx: crate::rf::PhyMode, rx: crate::rf::PhyMode) {
        self.phys.push((tx, rx));
    }
    fn set_whiten_disabled(&mut self, _disabled: bool) {}
    fn set_encrypt(&mut self, _enabled: bool) {}
    fn set_callback(&mut self, _cb: Option<RfCallback>) {}
    unsafe fn tx_basic<T: InstantUs>(
        &mut self,
        _clock: &T,
        frame: &[u8],
        _timeout_half_us: u32,
        _start_cputime: Option<u32>,
    ) -> crate::Result<()> {
        self.tx_channels.push(self.channel);
        self.tx_deadlines.push(_start_cputime);
        if let Some(error) = self.tx_error.take() {
            return Err(error);
        }
        if self.late {
            self.late = false;
            return Err(crate::Error::Late);
        }
        self.sent.push(frame.to_vec());
        self.clock.advance(80 + 8 * frame.len() as u32);
        Ok(())
    }
    unsafe fn rx_basic<T: InstantUs>(
        &mut self,
        _clock: &T,
        rxbuf: &mut [u8],
        window_half_us: u32,
    ) -> crate::Result<()> {
        self.windows_armed.push(window_half_us);
        self.rx_entries.push(self.clock.now());
        let window = self.windows.pop_front().unwrap_or_else(FakeRadio::missed);
        if let Some(frame) = &window.frame {
            if self.defer_copy {
                assert!(frame.len() <= rxbuf.len());
                self.destination = Some(rxbuf.as_mut_ptr());
            } else {
                rxbuf[..frame.len()].copy_from_slice(frame);
            }
        }
        self.armed = Some(window);
        Ok(())
    }
    fn rssi(&self) -> i8 {
        0
    }
    fn crc_ok(&self) -> bool {
        true
    }
}

impl LinkRadio for FakeRadio {
    fn clear_rx_status(&mut self) {
        self.armed = None;
    }
    fn rx_state(&mut self) -> RxState {
        if self.stall_capture {
            return RxState {
                done: false,
                crc_ok: true,
                captured: true,
            };
        }
        match &self.armed {
            Some(w) if w.frame.is_some() => {
                // `receive` reads the clock once more after this returns.
                let delay = 150 + w.done_delay_us;
                self.last_end = Some(self.clock.now().wrapping_add(delay));
                self.clock.advance(delay);
                RxState {
                    done: true,
                    crc_ok: w.crc_ok,
                    captured: true,
                }
            }
            _ => RxState::default(),
        }
    }
    fn note_capture(&mut self, _now_us: u32) {}
    fn stop<T: InstantUs>(&mut self, _clock: &T) -> bool {
        self.destination = None;
        self.last_stop_us = self.clock.now();
        self.stops.set(self.stops.get() + 1);
        self.stop_results.pop_front().unwrap_or(self.stop_ok)
    }
    unsafe fn respond<T: InstantUs>(
        &mut self,
        clock: &T,
        frame: &[u8],
        start: u32,
    ) -> crate::Result<Response> {
        self.response = self
            .last_end
            .map(|end| (self.channel, start, end, self.stops.get()));
        if let Some(error) = self.response_error.take() {
            return Err(error);
        }
        if let Some(on_air) = self.response_unconfirmed.take() {
            if on_air {
                self.sent.push(frame.to_vec());
            }
            return Ok(Response::Unconfirmed);
        }
        // SAFETY: forwarded from the caller.
        unsafe { self.tx_basic(clock, frame, 0, Some(start)) }.map(|()| Response::Completed)
    }

    fn finish_rx<T: InstantUs>(&mut self, clock: &T, for_response: bool) -> bool {
        if let Some(destination) = self.destination.take() {
            assert!(!for_response);
            let frame = self.armed.as_ref().unwrap().frame.as_ref().unwrap();
            // SAFETY: rx_basic checked capacity and its caller keeps the
            // destination live and exclusive through this completion.
            unsafe { core::ptr::copy_nonoverlapping(frame.as_ptr(), destination, frame.len()) };
        }
        (for_response && self.primed) || self.stop(clock)
    }
}

struct RecHost {
    stats: [u32; 64],
    features: [u8; 8],
    sec: [u32; 16],
    traces: Vec<(u32, u8, u32)>,
    log: Vec<&'static str>,
    connections: u32,
    closes: Vec<u8>,
    connected: bool,
    reject_connection: bool,
    adv_enabled: bool,
    stops_at_close: Option<u32>,
    stops: Rc<Cell<u32>>,
    clock: Option<Rc<Cell<u32>>>,
    acl_rx: Vec<(u8, Vec<u8>)>,
    diag_rx: Vec<(u8, Vec<u8>, bool)>,
    diag_tx: Vec<(u8, Vec<u8>)>,
    acl_tx: VecDeque<TxAcl>,
    acked: Vec<TxTag>,
    acl_reply_calls: Vec<(u8, Vec<u8>)>,
    acl_replies: VecDeque<Option<AclReply>>,
    payload_limit: usize,
    capture_timeout: Option<u32>,
    rearm: Option<u32>,
    feature_request_allowed: bool,
    establishment_limit: Option<u16>,
    can_receive: bool,
    capacity_requests: Vec<usize>,
    skipped: u32,
    rx_frames: Vec<usize>,
    idle_gaps: u32,
    after_close: u32,
    resets: u32,
    /// Times the LL reported a terminate reason as fixed.
    commits: u32,
    /// Of those, the ones that came after the connection was published.
    live_commits: u32,
    radio_requests: VecDeque<RadioRequest>,
    x1: Option<X1Snapshot>,
    published: Vec<ConnectionInfo>,
    phy_requests: VecDeque<(u8, u8)>,
    length_requests: VecDeque<(u16, u16)>,
    phy_events: Vec<(u8, u8, u8)>,
    enable_request: Option<crate::hci::runner::EnableEncryption>,
    update_request: Option<(u16, u16, u16, u16)>,
    updates: Vec<(u8, u16, u16, u16)>,
    /// Refuse this many `connection_updated` calls before accepting one.
    update_refusals: u32,
    ltk_reply: Option<crate::hci::runner::LtkReply>,
    enc_changes: Vec<(u16, u8, u8)>,
    ltk_requests: Vec<([u8; 8], u16)>,
    accepts_ltk_request: bool,
}

impl RecHost {
    fn new(stops: Rc<Cell<u32>>) -> Self {
        Self {
            stats: [0; 64],
            features: crate::ll::ctrl::feature_bits(&[
                crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
                crate::ll::ctrl::FEATURE_LE_CSA2,
            ]),
            sec: [0; 16],
            traces: Vec::new(),
            log: Vec::new(),
            connections: 0,
            closes: Vec::new(),
            connected: false,
            reject_connection: false,
            adv_enabled: true,
            stops_at_close: None,
            stops,
            clock: None,
            acl_rx: Vec::new(),
            diag_rx: Vec::new(),
            diag_tx: Vec::new(),
            acl_tx: VecDeque::new(),
            acked: Vec::new(),
            acl_reply_calls: Vec::new(),
            acl_replies: VecDeque::new(),
            payload_limit: MAX_ENCRYPTED,
            capture_timeout: None,
            rearm: None,
            feature_request_allowed: true,
            establishment_limit: None,
            can_receive: true,
            capacity_requests: Vec::new(),
            skipped: 0,
            rx_frames: Vec::new(),
            idle_gaps: 0,
            after_close: 0,
            resets: 0,
            commits: 0,
            live_commits: 0,
            radio_requests: VecDeque::new(),
            x1: None,
            published: Vec::new(),
            phy_requests: VecDeque::new(),
            length_requests: VecDeque::new(),
            phy_events: Vec::new(),
            enable_request: None,
            update_request: None,
            updates: Vec::new(),
            update_refusals: 0,
            ltk_reply: None,
            enc_changes: Vec::new(),
            ltk_requests: Vec::new(),
            accepts_ltk_request: true,
        }
    }
}

impl LinkHost for RecHost {
    type Aes = crate::crypto::aes::Aes128;

    fn local_features(&self) -> [u8; 8] {
        self.features
    }
    fn new_aes(&mut self, key: &[u8; 16]) -> Self::Aes {
        crate::crypto::aes::Aes128::new(key)
    }
    fn fill_random(&mut self, out: &mut [u8]) {
        // Fixture: deterministic material the tests can reproduce.
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = 0xa0 | (i as u8 & 0x0f);
        }
    }
    fn take_encryption_request(&mut self) -> Option<crate::hci::runner::EnableEncryption> {
        self.enable_request.take()
    }
    fn take_connection_update(&mut self) -> Option<(u16, u16, u16, u16)> {
        self.update_request.take()
    }

    fn stat_inc(&mut self, slot: usize) {
        self.stats[slot] = self.stats[slot].wrapping_add(1);
    }
    fn stat_put(&mut self, slot: usize, value: u32) {
        self.stats[slot] = value;
    }
    fn stat_get(&self, slot: usize) -> u32 {
        self.stats[slot]
    }
    fn sec_inc(&mut self, slot: usize) {
        self.sec[slot] = self.sec[slot].wrapping_add(1);
    }
    fn sec_put(&mut self, slot: usize, value: u32) {
        self.sec[slot] = value;
    }

    fn trace(
        &mut self,
        _now_us: u32,
        kind: u32,
        _event: u16,
        _channel: u8,
        header: u8,
        _len: u8,
        _a: u32,
        b: u32,
    ) {
        self.traces.push((kind, header, b));
    }

    fn diag_acl_raw(&mut self, llid: u8, payload: &[u8], ciphertext: bool) {
        self.diag_rx.push((llid, payload.to_vec(), ciphertext));
    }
    fn diag_acl_tx(&mut self, llid: u8, payload: &[u8]) {
        self.diag_tx.push((llid, payload.to_vec()));
    }
    fn diag_acl_plain(&mut self, llid: u8, payload: &[u8]) {
        self.diag_rx.push((llid, payload.to_vec(), false));
    }
    fn diag_control_opcode(&mut self, _opcode: u8) {}
    fn note_bad_pdu(&mut self, _header: u8, _len: usize) {
        self.log.push("bad_pdu");
    }
    fn note_rx_frame(&mut self, len: usize) {
        self.rx_frames.push(len);
    }
    fn note_rx_oversize(&mut self) {
        self.log.push("oversize");
    }
    fn note_start_req_queued(&mut self) {}
    fn note_start_rsp_queued(&mut self) {}
    fn diag_skipped_event(&mut self) {
        self.skipped += 1;
    }

    fn can_receive_acl(&mut self, _llid: u8, len: usize) -> bool {
        self.capacity_requests.push(len);
        self.can_receive && len <= 251
    }
    fn receive_acl(&mut self, llid: u8, payload: &[u8]) -> bool {
        if !self.can_receive {
            return false;
        }
        self.acl_rx.push((llid, payload.to_vec()));
        true
    }
    fn take_tx_acl(&mut self) -> Option<TxAcl> {
        self.acl_tx.pop_front()
    }
    fn has_tx_acl(&self) -> bool {
        !self.acl_tx.is_empty()
    }
    fn ack_tx(&mut self, tag: TxTag) -> bool {
        self.acked.push(tag);
        true
    }

    fn acl_reply(&mut self, llid: u8, payload: &[u8]) -> Option<AclReply> {
        self.acl_reply_calls.push((llid, payload.to_vec()));
        self.acl_replies.pop_front().unwrap_or(None)
    }
    fn rx_payload_limit(&self) -> usize {
        self.payload_limit
    }
    fn rx_capture_timeout_us(&self) -> Option<u32> {
        self.capture_timeout
    }
    fn rx_rearm_window_us(&self) -> Option<u32> {
        self.rearm
    }
    fn allows_feature_request(&self) -> bool {
        self.feature_request_allowed
    }
    fn establishment_event_limit(&self) -> Option<u16> {
        self.establishment_limit
    }

    fn is_connected(&self) -> bool {
        self.connected
    }
    fn publish_connection(&mut self, info: &mut ConnectionInfo) -> bool {
        if self.reject_connection {
            self.log.push("publish_refused");
            return false;
        }
        self.published.push(*info);
        self.connected = true;
        self.connections += 1;
        self.log.push("connect");
        true
    }
    fn disable_adv(&mut self) {
        if self.adv_enabled {
            self.adv_enabled = false;
            self.log.push("adv_off");
        }
    }
    fn connection_closed(&mut self, reason: u8) {
        self.closes.push(reason);
        self.stops_at_close = Some(self.stops.get());
        // The real bridge drops the event when no link was ever published.
        if self.connected {
            self.connected = false;
            self.log.push("disconnect");
        }
    }
    fn encryption_change(&mut self, handle: u16, status: u8, enabled: u8) {
        self.enc_changes.push((handle, status, enabled));
    }
    fn local_handle(&self) -> Option<u16> {
        Some(1)
    }
    fn connection_updated(
        &mut self,
        status: u8,
        interval: u16,
        latency: u16,
        timeout: u16,
    ) -> bool {
        if self.update_refusals > 0 {
            self.update_refusals -= 1;
            return false;
        }
        self.updates.push((status, interval, latency, timeout));
        true
    }
    fn data_length_change(&mut self, _a: u16, _b: u16, _c: u16, _d: u16) -> bool {
        true
    }

    fn take_ltk_reply(&mut self) -> Option<LtkReply> {
        self.ltk_reply.take()
    }
    fn push_ltk_request(&mut self, rand: [u8; 8], ediv: u16) -> bool {
        if !self.accepts_ltk_request {
            return false;
        }
        self.ltk_requests.push((rand, ediv));
        true
    }
    fn take_data_length_request(&mut self) -> Option<(u16, u16)> {
        self.length_requests.pop_front()
    }
    fn take_phy_request(&mut self) -> Option<(u8, u8)> {
        self.phy_requests.pop_front()
    }
    fn phy_update_complete(&mut self, status: u8, tx: u8, rx: u8) {
        self.phy_events.push((status, tx, rx));
    }

    fn publish_x1(&mut self, snapshot: &X1Snapshot) {
        self.x1 = Some(*snapshot);
    }

    fn idle_gap(&mut self, _deadline: u32, until: u32) {
        self.idle_gaps += 1;
        if let Some(clock) = &self.clock {
            clock.set(until);
        }
    }
    fn after_close(&mut self) {
        self.after_close += 1;
    }
    fn on_reset(&mut self) {
        self.resets += 1;
        self.log.push("reset");
    }
    fn on_disconnect_request(&mut self, _reason: u8) {}
    fn terminate_committed(&mut self) {
        self.commits += 1;
        if self.connected {
            self.live_commits += 1;
        }
    }
    fn take_disconnect_request(&mut self) -> Option<u8> {
        match self.radio_requests.front() {
            Some(RadioRequest::Disconnect { reason }) => {
                let reason = *reason;
                self.radio_requests.pop_front();
                Some(reason)
            }
            _ => None,
        }
    }
    fn pre_iteration(&mut self) {}
    fn take_radio_request(&mut self) -> Option<RadioRequest> {
        self.radio_requests.pop_front()
    }
}

pub(crate) fn connect_pdu() -> [u8; 36] {
    let mut pdu = [0; 36];
    pdu[0] = 0x85;
    pdu[1] = 34;
    pdu[2..8].copy_from_slice(&[1, 2, 3, 4, 5, 6]);
    pdu[8..14].copy_from_slice(&[0xc0; 6]);
    pdu[14..18].copy_from_slice(&0x1234_5678u32.to_le_bytes());
    pdu[18..21].copy_from_slice(&[0x55, 0x55, 0x55]);
    pdu[21] = 2;
    pdu[24..26].copy_from_slice(&24u16.to_le_bytes());
    pdu[28..30].copy_from_slice(&200u16.to_le_bytes());
    pdu[30..35].copy_from_slice(&[0xff, 0xff, 0xff, 0xff, 0x1f]);
    pdu[35] = 5;
    pdu
}

pub(crate) fn params() -> ConnectParams {
    ConnectParams::parse(&connect_pdu(), true, [0xc0; 6], true).unwrap()
}

pub(crate) const CONNECT_END: u32 = 1_000;
/// Run budget far enough out to avoid the wrap-sensitive `earlier` path.
pub(crate) const FINISH: u32 = 120_000_000;

struct Harness {
    clock: FakeClock,
    radio: FakeRadio,
    host: RecHost,
    session: Session<crate::crypto::aes::Aes128>,
    rx: DmaBuf<RX_DMA_MIN>,
    tx: DmaBuf<MAX_PDU>,
}

impl Harness {
    fn new() -> Self {
        Self::new_at(0)
    }

    fn new_at(start: u32) -> Self {
        Self::new_at_with_features(start, None)
    }

    fn new_with_features(features: [u8; 8]) -> Self {
        Self::new_at_with_features(0, Some(features))
    }

    fn new_at_with_features(start: u32, features: Option<[u8; 8]>) -> Self {
        let clock = FakeClock::new(start);
        let stops = Rc::new(Cell::new(0));
        let radio = FakeRadio::new(&clock, stops.clone());
        let mut host = RecHost::new(stops);
        if let Some(features) = features {
            host.features = features;
        }
        host.clock = Some(clock.now.clone());
        let session = Session::new(
            params(),
            false,
            start.wrapping_add(CONNECT_END),
            start,
            [0x11; 12],
            host.local_features(),
        );
        Self {
            clock,
            radio,
            host,
            session,
            rx: DmaBuf::zeroed(),
            tx: DmaBuf::zeroed(),
        }
    }

    fn event(&mut self, finish: u32) -> EventEnd {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            connection_event(
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                &mut self.session,
                &mut self.host,
                finish,
            )
        }
    }

    fn step(&mut self, finish: u32) -> Control {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            step(
                &mut self.session,
                &mut self.host,
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                finish,
            )
        }
    }

    fn step_budget(&mut self, budget: u32) -> Control {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            super::step_budget(
                &mut self.session,
                &mut self.host,
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                budget,
            )
        }
    }
}

fn peer_frame(header: u8, payload: &[u8]) -> Vec<u8> {
    let mut frame = std::vec![header, payload.len() as u8];
    frame.extend_from_slice(payload);
    frame
}

/// An empty LL PDU (LLID 1, length 0).
fn empty_pdu() -> Vec<u8> {
    std::vec![0x01, 0x00]
}

/// A CRC-bad frame with a readable header/length only.
pub(crate) fn bad_crc_frame(header: u8, payload: &[u8]) -> Vec<u8> {
    peer_frame(header, payload)
}

fn close_reason(end: EventEnd) -> Option<u8> {
    match end {
        EventEnd::Close(reason) => Some(reason),
        _ => None,
    }
}

#[test]
fn crc_only_establishes_then_supervision_closes_once_in_order() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let (_, header, crc_trace) = h
        .host
        .traces
        .iter()
        .find(|(kind, _, _)| *kind == 3)
        .expect("CRC-bad RX should be recorded");
    assert_eq!(*header, 0x01);
    assert_eq!(crc_trace & 0x100, 0, "bad CRC bit is clear");
    // Matching AA establishes the link and the Host learns about it once.
    assert_eq!(h.host.connections, 1);
    assert!(h.host.connected);
    assert_eq!(h.radio.sent.len(), 1, "one response to the first bad CRC");
    assert_eq!(h.host.log, std::vec!["connect"]);

    let mut control = Control::Continue;
    for _ in 0..200 {
        control = h.step(FINISH);
        if matches!(control, Control::Closed(_)) {
            break;
        }
        h.radio.push(FakeRadio::missed());
    }
    assert_eq!(control, Control::Closed(0x08), "supervision timeout");
    assert_eq!(h.host.connections, 1, "published exactly once");
    assert_eq!(h.host.closes, std::vec![0x08]);

    // The shared close stops the radio before it publishes the disconnect.
    let stops = h.host.stops_at_close.unwrap();
    assert!(stops >= 1);
    assert_eq!(h.host.log, std::vec!["connect", "adv_off", "disconnect"]);

    // The engine never re-enables advertising by itself. The example only
    // schedules a re-advertise after the Host saw the disconnect.
    let before = h.host.stops.get();
    assert!(!h.host.adv_enabled);
    let _ = before;
    h.host.adv_enabled = true;
    assert!(h.host.adv_enabled);
    assert_eq!(h.host.connections, 1);
}

#[test]
fn trace_marks_crc_good_rx() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let (_, _, crc_trace) = h
        .host
        .traces
        .iter()
        .find(|(kind, _, _)| *kind == 3)
        .expect("CRC-good RX should be recorded");
    assert_ne!(crc_trace & 0x100, 0, "good CRC bit is set");
}

#[test]
fn two_bad_crc_frames_close_the_event_after_one_response() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1, "second bad CRC gets no response");
    let crc_traces: Vec<_> = h
        .host
        .traces
        .iter()
        .filter(|(kind, _, _)| *kind == 3)
        .collect();
    assert_eq!(crc_traces.len(), 2, "both bad RX packets are recorded");
    assert!(crc_traces.iter().all(|(_, _, b)| b & 0x100 == 0));
    assert_eq!(h.host.connections, 1);
    assert_eq!(h.host.closes.len(), 0, "the event ends, the link stays");
}

#[test]
fn bad_good_bad_keeps_the_link_and_answers_each_bad_run() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    // One answer per run of bad frames; the valid PDU in between resets the
    // consecutive-CRC counter without closing the event.
    assert_eq!(h.radio.sent.len(), 3);
    assert_eq!(h.host.connections, 1);
    assert!(h.session.established());
}

/// First event start after one CRC-bad packet whose header declares `air_len`.
fn first_bad_crc_event_start(air_len: u8) -> u32 {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(std::vec![0x21, air_len]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.established());
    // `note_rx_frame` reports the header-inclusive length the header declares.
    assert_eq!(h.host.rx_frames, std::vec![usize::from(air_len) + 2]);
    h.session.event_start_us()
}

#[test]
fn crc_error_anchor_uses_the_header_length_not_the_captured_bytes() {
    // A 2-byte capture declaring 252 moves the anchor 250 payload bytes
    // earlier; using the captured length would make both runs identical.
    let long = first_bad_crc_event_start(252);
    let short = first_bad_crc_event_start(2);
    assert_eq!(
        short.wrapping_sub(long),
        8 * 250,
        "a longer declared packet anchors earlier"
    );
}

#[test]
fn bad_crc_is_not_acknowledged_and_the_valid_retransmission_is() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(std::vec![0x21, 252]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.radio.last_end.expect("RX completion recorded");
    assert_eq!(h.host.stats[8], 1, "CRC error counted");
    assert_eq!(h.host.stats[9], 0, "bad CRC is not an oversize PDU");
    assert!(h.host.log.iter().all(|s| *s != "oversize"));
    assert_eq!(h.radio.sent.len(), 1);
    assert_eq!(
        (h.radio.sent[0][0] >> 2) & 1,
        0,
        "a CRC-bad PDU is not acknowledged"
    );
    assert_eq!(
        h.radio.tx_deadlines[0],
        Some(end.wrapping_add(120)),
        "TX carries the response deadline"
    );

    // The peer retransmits the same SN with a valid CRC: now it is accepted.
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 2);
    assert_eq!(
        (h.radio.sent[1][0] >> 2) & 1,
        1,
        "the valid retransmission is acknowledged"
    );
    assert_eq!(h.host.connections, 1, "still one link");
}

#[test]
fn oversize_crc_ok_frame_is_refused_and_never_establishes() {
    let mut h = Harness::new();
    // Length 252 exceeds the 251-octet plaintext maximum.
    let mut frame = std::vec![0x01, 252];
    frame.extend_from_slice(&[0u8; 252]);
    h.radio.push(FakeRadio::frame(frame));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(!h.session.established());
    assert_eq!(h.host.log.iter().filter(|s| **s == "oversize").count(), 1);
    assert_eq!(h.host.stats[9], 1);
    assert_eq!(h.radio.sent.len(), 0);

    // Establishment was never possible: six intervals after the connect.
    let mut reason = None;
    for _ in 0..200 {
        if let Some(r) = close_reason(h.event(FINISH)) {
            reason = Some(r);
            break;
        }
        h.radio.push(FakeRadio::missed());
    }
    assert_eq!(reason, Some(0x3e), "connection failed, not supervision");
    assert_eq!(h.host.connections, 0);
}

#[test]
fn late_response_still_publishes_and_delivers_the_received_fragment() {
    let mut h = Harness::new();
    // LLID 2 (start), L2CAP payload of 4 octets, CRC valid.
    h.radio.push(FakeRadio::frame(std::vec![
        0x02, 0x04, 0xaa, 0xbb, 0xcc, 0xdd
    ]));
    h.radio.late = true;
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.host.connected, "the link is reported despite Late");
    assert_eq!(h.host.acl_rx.len(), 1, "received fragment is not lost");
    assert_eq!(h.host.acl_rx[0].0, 2);
    assert_eq!(h.host.stats[19], 1, "Late counted");

    // The Late answer does not stall the outer loop: later events still run.
    let events = h.host.stats[16];
    let start = h.session.event_start_us();
    for _ in 0..3 {
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.step(FINISH), Control::Continue);
    }
    assert!(h.host.stats[16] > events, "an event ran after Late");
    assert!(
        h.session.event_start_us().wrapping_sub(start) >= 24 * 1250,
        "the next event start moved on"
    );
    assert_eq!(h.host.acl_rx.len(), 1, "the fragment is delivered once");
    assert_eq!(h.host.stats[24], 0, "no duplicate accepted");
    assert!(
        h.radio.windows_armed.iter().all(|w| *w <= 24 * 1250 * 2),
        "RX windows stay inside the event interval"
    );
}

#[test]
fn late_answer_to_the_first_bad_crc_still_publishes_the_link() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.late = true;
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.established());
    assert_eq!(h.host.connections, 1, "published despite the Late answer");
    assert_eq!(h.radio.sent.len(), 0, "the Late answer never went on air");
    assert_eq!(h.host.stats[19], 1, "Late counted");
    assert_eq!(h.host.stats[8], 1, "the CRC error is still recorded");

    // The outer loop keeps advancing the event anchor.
    let start = h.session.event_start_us();
    for _ in 0..3 {
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.step(FINISH), Control::Continue);
    }
    assert!(h.session.event_start_us().wrapping_sub(start) >= 24 * 1250);
    assert_eq!(h.host.connections, 1, "still one link");
}

#[test]
fn first_publish_backpressure_closes_with_bridge_error() {
    let mut h = Harness::new();
    h.host.reject_connection = true;
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x1f));
    assert_eq!(h.host.connections, 0);
    assert_eq!(h.host.closes.len(), 0, "the caller owns the close");
    assert!(h.host.log.iter().all(|s| *s != "disconnect"));
    // The example's close path then runs the shared stop-first close.
    let stops = h.host.stops.get();
    h.radio.push(FakeRadio::missed());
    assert!(close_session(
        &mut h.host,
        &mut h.radio,
        &h.clock,
        &h.session,
        0x1f
    ));
    assert_eq!(h.host.closes, std::vec![0x1f]);
    assert_eq!(h.host.stops.get(), stops + 1, "radio stopped once");
    assert!(
        h.host.log.iter().all(|s| *s != "disconnect"),
        "a link that never published produces no disconnect event"
    );
    assert_eq!(h.host.stats[63], 1);
    assert_eq!(h.host.after_close, 1);
}

#[test]
fn rf_stop_without_confirmation_does_not_close_or_rearm() {
    let mut h = Harness::new();
    // Force a close path: the peer never answers and supervision expires.
    // Advertising was already taken down by the link.
    h.host.adv_enabled = false;
    h.clock.advance(200_000);
    h.radio.stop_ok = false;
    assert_eq!(h.step(FINISH), Control::StopTimeout);
    assert_eq!(
        h.host.closes.len(),
        0,
        "no disconnect on an unconfirmed stop"
    );
    assert!(!h.host.adv_enabled);
    assert_eq!(h.host.after_close, 0);

    // A later attempt with a confirmed stop closes exactly once.
    h.radio.stop_ok = true;
    assert_eq!(h.step(FINISH), Control::Closed(0x3e));
    assert_eq!(h.host.closes, std::vec![0x3e]);
    assert_eq!(h.host.after_close, 1);
}

#[test]
fn step_restores_the_link_access_address_after_advertising() {
    let mut h = Harness::new();
    // An interleaved advertising fragment leaves its AA/CRC programmed.
    h.radio.set_aa_crc(0x8e89_bed6, 0xaa_aaaa);
    h.radio.push(FakeRadio::missed());
    let _ = h.step(FINISH);
    assert_eq!(h.radio.access_address, 0x1234_5678);
    assert_eq!(h.radio.crc_init, 0x55_5555);
}

#[test]
fn a_link_stops_advertising_once_so_a_second_slot_survives() {
    let mut h = Harness::new_at(20_000);
    h.session.set_advance_owner(AdvanceOwner::Table);
    // First event: the link establishes and stops the advertising that
    // formed it.
    let arm = h.session.conn.rx_start_us();
    h.clock
        .advance(arm.wrapping_sub(100).wrapping_sub(h.clock.now()));
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(FINISH), Control::Continue);
    assert!(!h.host.adv_enabled);
    assert_eq!(h.host.log.iter().filter(|e| **e == "adv_off").count(), 1);

    // The Host re-arms the second slot; later events leave it alone.
    h.host.adv_enabled = true;
    h.session.conn.next_event().unwrap();
    let arm = h.session.conn.rx_start_us();
    h.clock
        .advance(arm.wrapping_sub(100).wrapping_sub(h.clock.now()));
    h.radio.push(FakeRadio::frame(std::vec![0x0d, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(FINISH), Control::Continue);
    assert!(
        h.host.adv_enabled,
        "a live second advertising instance survives the link"
    );
}

#[test]
fn step_skips_missed_events_and_reset_does_not_publish_a_disconnect() {
    let mut h = Harness::new();
    // Three intervals behind: the catch-up path runs before the next event.
    h.clock.advance(90_000);
    assert_eq!(h.step(FINISH), Control::Continue);
    assert!(h.host.skipped >= 1);
    assert!(h.host.idle_gaps <= 1);

    h.host.radio_requests.push_back(RadioRequest::Reset);
    assert_eq!(h.step(FINISH), Control::Reset);
    assert_eq!(h.host.resets, 1);
    assert_eq!(h.host.closes.len(), 0, "Reset is not a disconnect event");
}

#[test]
fn reconnect_uses_a_fresh_session_after_close() {
    let mut h = Harness::new();
    h.clock.advance(200_000);
    assert_eq!(h.step(FINISH), Control::Closed(0x3e));
    assert_eq!(h.host.closes.len(), 1);

    // A second CONNECT_IND builds a new Session; the Host is re-armed only
    // through its own disconnect handling (adv_enabled), never by the engine.
    let now = h.clock.now();
    h.session = Session::new(
        params(),
        false,
        now.wrapping_add(CONNECT_END),
        now,
        [0x22; 12],
        h.host.local_features(),
    );
    h.host.adv_enabled = true;
    h.host.log.clear();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    let mut control = Control::Continue;
    for _ in 0..10 {
        control = h.step(FINISH);
        if h.host.connections == 1 {
            break;
        }
    }
    assert_eq!(control, Control::Continue);
    assert_eq!(h.host.connections, 1);
    assert!(!h.host.adv_enabled, "the new link stops advertising again");
    assert_eq!(h.host.closes.len(), 1);
}

#[test]
fn microsecond_clock_wrap_keeps_the_close_ordered() {
    let clock = FakeClock::new(0xffff_0000);
    let stops = Rc::new(Cell::new(0));
    let mut radio = FakeRadio::new(&clock, stops.clone());
    let mut host = RecHost::new(stops);
    let mut session = Session::new(
        params(),
        false,
        0xffff_0100,
        0xffff_0000,
        [0x33; 12],
        host.local_features(),
    );
    let mut rx = DmaBuf::zeroed();
    let mut tx = DmaBuf::zeroed();
    radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
    let end = unsafe {
        connection_event(
            &mut radio,
            &clock,
            &mut rx,
            &mut tx,
            &mut session,
            &mut host,
            FINISH,
        )
    };
    assert_eq!(end, EventEnd::Continue);
    assert_eq!(host.connections, 1);

    // Wrap past FINISH into a supervision timeout.
    let mut reason = None;
    for _ in 0..200 {
        radio.push(FakeRadio::missed());
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        if let EventEnd::Close(r) = unsafe {
            connection_event(
                &mut radio,
                &clock,
                &mut rx,
                &mut tx,
                &mut session,
                &mut host,
                FINISH,
            )
        } {
            reason = Some(r);
            break;
        }
    }
    assert_eq!(reason, Some(0x08));
    assert!(close_session(&mut host, &mut radio, &clock, &session, 0x08));
    assert_eq!(host.closes, std::vec![0x08]);
}

#[test]
fn close_session_hands_the_radio_back_at_1m() {
    let mut h = Harness::new();
    // The end of a 2M link: the event loop last programmed 2M. Advertising
    // and scanning only run at 1M, so the close must restore it.
    h.radio.set_phy(PhyMode::Rate2m, PhyMode::Rate2m);
    assert!(close_session(
        &mut h.host,
        &mut h.radio,
        &h.clock,
        &h.session,
        0x13
    ));
    assert_eq!(
        h.radio.phys.last(),
        Some(&(PhyMode::Rate1m, PhyMode::Rate1m))
    );
}

#[test]
fn advertising_request_can_keep_a_primed_receiver_until_scan_response() {
    let mut h = Harness::new();
    h.radio.primed = true;
    let mut scan_req = std::vec![0; 14];
    scan_req[0] = 3;
    scan_req[1] = 12;
    h.radio.push(FakeRadio::frame(scan_req));
    let stops = h.host.stops.get();
    // SAFETY: RX storage stays live through the explicit stop below.
    let result = unsafe {
        receive_advertising(
            &mut h.radio,
            &h.clock,
            &mut h.host,
            &mut h.rx,
            CONNECT_END + 10_000,
            FINISH,
            64,
            &mut [0; 2],
        )
    };
    assert!(matches!(result, RxResult::Packet(p) if p.crc_ok && p.len == 14));
    assert_eq!(h.host.stops.get(), stops);
    assert!(h.radio.stop(&h.clock));
}

#[test]
fn receive_reports_two_accessible_bytes_for_a_large_crc_bad_header() {
    for air_len in [252u8, 255] {
        let mut h = Harness::new();
        h.radio.push(FakeRadio::bad_frame(std::vec![0x21, air_len]));
        let mut arm = [0; 2];
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        let result = unsafe {
            receive(
                &mut h.radio,
                &h.clock,
                &mut h.host,
                &mut h.rx,
                CONNECT_END + 10_000,
                FINISH,
                64,
                &mut arm,
            )
        };
        match result {
            RxResult::Packet(packet) => {
                assert_eq!(packet.len, 2, "only the header is accessible");
                assert_eq!(
                    packet.air_len, air_len,
                    "the declared length is kept for the anchor"
                );
                assert!(!packet.crc_ok);
            }
            _ => panic!("expected a CRC-bad packet for air_len {air_len}"),
        }
        assert!(h.host.acl_rx.is_empty(), "nothing is delivered");
        assert_eq!(h.host.rx_frames, std::vec![usize::from(air_len) + 2]);
    }
}

#[test]
fn primed_receive_stops_after_a_crc_good_oversize_pdu() {
    for air_len in [252u8, 255] {
        let mut h = Harness::new();
        h.radio.set_primed(true);
        h.radio.push(FakeRadio::frame(std::vec![0x21, air_len]));
        let stops = h.host.stops.get();
        let mut arm = [0; 2];
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        let result = unsafe {
            receive_window(
                &mut h.radio,
                &h.clock,
                &mut h.host,
                &mut h.rx,
                CONNECT_END + 10_000,
                FINISH,
                64,
                &mut arm,
                RxTurnaround::Response,
                rx_air_limit(false),
            )
        };
        assert!(matches!(result, RxResult::Missed), "air_len {air_len}");
        assert_eq!(h.host.stops.get(), stops + 1, "air_len {air_len} stopped");
        assert_eq!(h.host.stats[9], 1);
    }

    let mut h = Harness::new();
    h.radio.set_primed(true);
    h.radio.set_stop_ok(false);
    h.radio.push(FakeRadio::frame(std::vec![0x21, 252]));
    let stops = h.host.stops.get();
    let mut arm = [0; 2];
    // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
    let result = unsafe {
        receive_window(
            &mut h.radio,
            &h.clock,
            &mut h.host,
            &mut h.rx,
            CONNECT_END + 10_000,
            FINISH,
            64,
            &mut arm,
            RxTurnaround::Response,
            rx_air_limit(false),
        )
    };
    assert!(matches!(result, RxResult::Stopped));
    assert_eq!(h.host.stops.get(), stops + 1);
}

/// First CRC-bad completion is late enough that the old `until` has passed
/// when the next arm is attempted; only the response-updated one still arms.
fn narrow_window_case(start: u32) -> (u32, std::vec::Vec<u32>, usize) {
    // Enough to push the next arm past the original deadline; the refreshed
    // one still leaves room because it is based on the response time.
    const DELAY: u32 = 2800;
    let mut h = Harness::new_at(start);
    let old_until = h.session.conn.rx_complete_end_us();
    h.radio.push(Window {
        frame: Some(std::vec![0x21, 0]),
        crc_ok: false,
        done_delay_us: DELAY,
    });
    h.radio.push(FakeRadio::bad_frame(std::vec![0x21, 0]));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    (old_until, h.radio.rx_entries.clone(), h.radio.sent.len())
}

#[test]
fn refreshed_until_accepts_the_second_bad_crc_after_a_late_first_completion() {
    for start in [0u32, 0xffff_fe00] {
        let (old_until, entries, sent) = narrow_window_case(start);
        assert_eq!(entries.len(), 2, "the second packet is armed and consumed");
        assert!(
            entries[1].wrapping_sub(old_until) < 0x8000_0000,
            "the second arm happens at or after the original deadline"
        );
        assert_eq!(
            sent, 1,
            "the second consecutive CRC-bad packet is not answered"
        );
    }
}

fn queued_data_acl(tag: TxTag) -> TxAcl {
    let mut bytes = [0u8; crate::hci::connection::ACL_DATA_PACKET_LENGTH];
    bytes[..4].copy_from_slice(&[0xde, 0xad, 0xbe, 0xef]);
    TxAcl {
        tag,
        llid: 2,
        len: 4,
        bytes,
    }
}

/// Header with the given peer NESN/SN for an empty PDU.
fn empty_with(nesn: bool, sn: bool) -> Vec<u8> {
    let mut header = 0x01;
    if nesn {
        header |= 0x04;
    }
    if sn {
        header |= 0x08;
    }
    std::vec![header, 0x00]
}

#[test]
fn bad_crc_retransmits_the_outstanding_pdu_and_acks_only_once() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 7);
    h.host.acl_tx.push_back(queued_data_acl(tag));

    // Peer accepts our data PDU but does not acknowledge it yet.
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1);
    let first = h.radio.sent[0].clone();
    assert_eq!(first[0] & 3, 2, "a data PDU was sent");
    assert_eq!(&first[2..6], &[0xde, 0xad, 0xbe, 0xef]);
    assert!(h.host.acked.is_empty(), "not acknowledged yet");

    // A CRC-bad peer PDU whose NESN=1 would acknowledge ours if wrongly
    // trusted: the answer is the same PDU, byte for byte, with the same SN.
    h.radio.push(FakeRadio::bad_frame(std::vec![0x05, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 2);
    assert_eq!(
        h.radio.sent[1], first,
        "retransmission keeps payload and SN"
    );
    assert_eq!(h.host.stats[25], 1, "retransmission counted");
    assert!(h.host.acked.is_empty(), "a CRC error is not an ACK");

    // The peer's next PDU acknowledges the PDU exactly once.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
    assert_eq!(h.host.stats[25], 1, "no new retransmission");

    // A later ACK cannot settle the same buffer again.
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
}

#[cfg(all(
    any(feature = "ll-packet-128", feature = "ch592"),
    not(feature = "ch573-legacy-ll")
))]
#[test]
fn dle_prefetch_survives_missed_rx_without_consuming_the_ack() {
    let mut h = Harness::new_at(u32::MAX - 500);
    let tag = crate::hci::connection::test_tag(0, 1, 8);
    let mut acl = queued_data_acl(tag);
    const LEN: usize = crate::ll::dle::LL_MAX_PLAINTEXT as usize;
    acl.len = LEN;
    acl.bytes[..LEN].fill(0x5a);
    h.host.acl_tx.push_back(acl);
    h.session.link.set_max_payloads(LEN as u16, LEN as u16);

    // No RX means the only opportunity to stage is before the window.
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.pending_host.is_active());
    assert!(!h.session.link.has_outstanding());
    assert!(h.host.acked.is_empty());

    // A control reply still outranks the staged ACL.
    h.session.push_control(ControlPdu::unknown(0xff));
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0][0] & 3, 3);
    assert_eq!(&h.radio.sent[0][2..], &[7, 0xff]);
    assert!(h.session.pending_host.is_active());

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(&h.radio.sent[1][2..], &[0x5a; LEN]);
    assert!(h.host.acked.is_empty());
    assert_eq!(h.host.diag_tx.len(), 1);

    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
}

#[cfg(all(
    any(feature = "ll-packet-128", feature = "ch592"),
    not(feature = "ch573-legacy-ll")
))]
#[test]
fn dle_prefetch_requires_more_than_100_us_before_both_deadlines() {
    for (prepare_left, budget_left, encrypted, staged) in [
        (100, 5000, false, false),
        (101, 5000, false, true),
        (500, 100, false, false),
        (500, 101, false, true),
        (500, 5000, true, false),
    ] {
        let mut h = Harness::new_with_features([u8::from(encrypted), 0, 0, 0, 0, 0, 0, 0]);
        h.session.link.set_max_payloads(124, 124);
        let tag = crate::hci::connection::test_tag(0, 1, 8);
        h.host.acl_tx.push_back(queued_data_acl(tag));
        let prepare = h.session.conn.rx_start_us().wrapping_sub(100);
        let decision = prepare.wrapping_sub(prepare_left);
        // The entry expiration check reads the clock once before prefetch.
        h.clock.now.set(decision.wrapping_sub(h.clock.tick));
        h.radio.push(FakeRadio::missed());
        assert_eq!(
            h.event(decision.wrapping_add(budget_left)),
            EventEnd::Continue
        );
        assert_eq!(h.session.pending_host.is_active(), staged);
        assert_eq!(h.host.acl_tx.is_empty(), staged);
    }
}

#[test]
fn host_tx_diag_reports_the_packet_once_and_not_as_rx() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 8);
    h.host.acl_tx.push_back(queued_data_acl(tag));

    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.host.diag_tx,
        std::vec![(2, std::vec![0xde, 0xad, 0xbe, 0xef])],
        "the whole Host packet, counted once"
    );
    assert!(
        !h.host
            .diag_rx
            .iter()
            .any(|(_, payload, _)| payload == &[0xde, 0xad, 0xbe, 0xef]),
        "TX is not an RX fragment"
    );
}

#[test]
fn late_response_retransmits_the_outstanding_pdu_and_acks_only_once() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 9);
    h.host.acl_tx.push_back(queued_data_acl(tag));

    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let first = h.radio.sent[0].clone();
    assert!(h.host.acked.is_empty());

    // The response is Late: nothing goes on air and the tag stays owned; the
    // peer PDU does not acknowledge it (NESN=0).
    h.radio.late = true;
    h.radio.push(FakeRadio::frame(empty_with(false, true)));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1, "Late response never reached the air");
    assert_eq!(h.host.stats[19], 1);
    assert!(h.host.acked.is_empty(), "Late is not an ACK");

    assert_eq!(h.session.event_counter(), 2, "Late ends the current event");

    // The peer retransmits its SN because it never saw our ACK: our PDU is
    // retransmitted unchanged in the next event.
    h.radio.push(FakeRadio::frame(empty_with(false, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 2);
    let again = &h.radio.sent[1];
    assert_eq!(again[0] & 0x0b, first[0] & 0x0b, "same LLID and SN");
    assert_eq!(&again[2..], &first[2..], "identical payload bytes");
    assert!(h.host.acked.is_empty());

    // The peer's next new PDU acknowledges once.
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
}

#[test]
fn peer_ack_retires_an_acl_received_without_local_tx_done() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 9);
    h.host.acl_tx.push_back(queued_data_acl(tag));
    h.radio.response_unconfirmed = Some(true);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1);
    assert_eq!(&h.radio.sent[0][2..], &[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(h.host.stats[STAT_TX_OK], 0);
    assert_eq!(h.host.stats[STAT_TX_UNCONFIRMED], 1);
    assert!(h.host.acked.is_empty());

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
    assert_eq!(h.radio.sent[1][0] & 0x0b, 0x09, "the next empty uses SN=1");
    assert_eq!(h.radio.sent[1][1], 0);
    assert_eq!(h.host.stats[STAT_RETRANSMIT], 0);
}

#[test]
fn unconfirmed_acl_retries_if_no_valid_peer_ack_arrives() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 9);
    h.host.acl_tx.push_back(queued_data_acl(tag));
    h.radio.response_unconfirmed = Some(false);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    assert_eq!(h.event(FINISH), EventEnd::Continue);

    // The next packet carries an apparent ACK but failed CRC. Retry with
    // the same SN and payload, even if this retry's TX latch is also lost.
    h.radio.response_unconfirmed = Some(true);
    h.radio.push(FakeRadio::bad_frame(empty_with(true, true)));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.host.acked.is_empty());
    assert_eq!(h.radio.sent[0][0] & 0x0b, 2);
    assert_eq!(&h.radio.sent[0][2..], &[0xde, 0xad, 0xbe, 0xef]);

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
    assert_eq!(h.host.stats[STAT_RETRANSMIT], 1);
}

#[test]
fn reconnect_starts_fresh_after_an_unconfirmed_acl_and_supervision_timeout() {
    let mut h = Harness::new();
    let old_tag = crate::hci::connection::test_tag(0, 1, 9);
    h.host.acl_tx.push_back(queued_data_acl(old_tag));
    h.radio.response_unconfirmed = Some(true);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.host.connected);
    assert_eq!(h.radio.sent.len(), 1);
    assert_eq!(h.host.stats[STAT_TX_UNCONFIRMED], 1);
    assert_eq!(h.host.stats[STAT_TX_OK], 0);
    assert!(h.host.acked.is_empty());

    let remaining = h
        .session
        .conn
        .supervision_deadline_us()
        .wrapping_sub(h.clock.now());
    h.clock.advance(remaining);
    assert_eq!(h.step(FINISH), Control::Closed(0x08));
    assert_eq!(h.host.closes, std::vec![0x08]);
    assert!(h.host.acked.is_empty());

    // Start a new link-layer session as the RF owner would after CONNECT_IND.
    let now = h.clock.now();
    h.session = Session::new(
        params(),
        false,
        now.wrapping_add(CONNECT_END),
        now,
        [0x22; 12],
        h.host.local_features(),
    );
    let new_tag = crate::hci::connection::test_tag(0, 2, 9);
    let mut new_acl = queued_data_acl(new_tag);
    new_acl.bytes[..4].copy_from_slice(&[0x11, 0x22, 0x33, 0x44]);
    h.host.acl_tx.push_back(new_acl);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.connections, 2);
    assert_eq!(h.radio.sent[1][0] & 0x0b, 0x02, "new ACL starts at SN=0");
    assert_eq!(&h.radio.sent[1][2..], &[0x11, 0x22, 0x33, 0x44]);
    assert!(h.host.acked.is_empty());

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![new_tag]);
    assert_eq!(h.host.closes, std::vec![0x08]);
}

#[test]
fn a_response_rejected_before_tx_is_not_eligible_for_peer_ack() {
    for error in [
        crate::Error::Late,
        crate::Error::InvalidState,
        crate::Error::Busy,
    ] {
        let mut h = Harness::new();
        let tag = crate::hci::connection::test_tag(0, 1, 9);
        h.host.acl_tx.push_back(queued_data_acl(tag));
        h.radio.tx_error = Some(error);
        h.radio.push(FakeRadio::frame(empty_pdu()));
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        assert!(h.radio.sent.is_empty());

        // An advancing NESN cannot retire an ACL that was never submitted.
        h.radio.push(FakeRadio::frame(empty_with(true, true)));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        assert_eq!(h.radio.sent[0][0] & 0x0b, 2);
        assert_eq!(&h.radio.sent[0][2..], &[0xde, 0xad, 0xbe, 0xef]);
        assert!(h.host.acked.is_empty());

        h.radio.push(FakeRadio::frame(empty_with(true, false)));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        assert_eq!(h.host.acked, std::vec![tag]);
    }
}

#[test]
fn late_response_still_completes_the_acknowledged_host_packet() {
    let mut h = Harness::new();
    let tag = crate::hci::connection::test_tag(0, 1, 10);
    h.host.acl_tx.push_back(queued_data_acl(tag));

    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1, "the data PDU went on air");
    assert!(h.host.acked.is_empty());

    // The peer acknowledges our data PDU (NESN=1), but our response to that
    // packet is Late. The acknowledgement is already final in the LL sequence:
    // the Host packet is complete and its buffer must be released now, or its
    // HCI credit is lost for good.
    h.radio.late = true;
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent.len(), 1, "Late response never reached the air");
    assert_eq!(
        h.host.acked,
        std::vec![tag],
        "acknowledged despite the Late response"
    );

    // Later events cannot complete the same packet twice.
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![tag]);
}

#[test]
fn md_bit_keeps_queued_host_packets_in_the_same_event() {
    let mut h = Harness::new();
    let first = crate::hci::connection::test_tag(0, 1, 11);
    let second = crate::hci::connection::test_tag(0, 1, 12);
    h.host.acl_tx.push_back(queued_data_acl(first));
    h.host.acl_tx.push_back(queued_data_acl(second));

    // One event: the Central's anchor, then its ACK of our first PDU.
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);

    assert_eq!(h.radio.sent.len(), 2, "both packets in one event");
    assert_eq!(h.radio.sent[0][0] & 3, 2, "first data PDU");
    assert_eq!(h.radio.sent[0][0] & 0x10, 0x10, "MD: a second packet waits");
    assert_eq!(h.radio.sent[1][0] & 3, 2, "second data PDU");
    assert_eq!(h.radio.sent[1][0] & 0x10, 0, "MD clear: nothing left");
    assert_eq!(h.host.acked, std::vec![first]);

    // Next event: the Central acknowledges our SN=1 (NESN=0) with its SN=0.
    // The link is idle now: an Empty PDU with MD=0 lets it end the event.
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acked, std::vec![first, second]);
    let empty = h.radio.sent.last().unwrap();
    assert_eq!(empty[0] & 3, 1, "Empty PDU");
    assert_eq!(empty[0] & 0x10, 0);
}

#[test]
fn feature_request_exchange_replies_after_the_empty_ack() {
    let mut h = Harness::new();
    // Central LL_FEATURE_REQ: LLID 3, NESN 0, SN 0.
    let mut req = std::vec![0x03, 9];
    req.extend_from_slice(&[0x08, 0, 0, 0, 0, 0, 0, 0, 0]);
    h.radio.push(FakeRadio::frame(req));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0], std::vec![0x05, 0x00], "empty ack first");

    super::service_control(&mut h.host, &mut h.session, h.clock.now_us());

    // The central accepted our PDU: its next empty PDU is SN 1, NESN 1.
    h.radio.push(FakeRadio::frame(std::vec![0x0d, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let mut rsp = std::vec![0x0b, 9, 0x09]; // LLID 3, NESN 0, SN 1
    rsp.extend_from_slice(&h.host.local_features());
    assert_eq!(h.radio.sent[1], rsp);

    // Unacknowledged: the same PDU goes out byte for byte.
    h.radio.push(FakeRadio::frame(std::vec![0x0d, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[2], rsp);

    // The central accepted our RSP: our next PDU acknowledges SN 0, NESN 0.
    h.radio.push(FakeRadio::frame(std::vec![0x01, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[3], std::vec![0x05, 0x00]);
}

#[test]
fn table_dispatch_at_the_arm_boundary_still_answers_deferred_control() {
    let mut h = Harness::new_at(20_000);
    h.session.set_advance_owner(AdvanceOwner::Table);
    // The scheduler dispatches at `prepare_us`, 100 us before RX arming, so
    // the 4 ms pre-event service pass can never run there.
    let arm = h.session.conn.rx_start_us();
    let delta = arm.wrapping_sub(100).wrapping_sub(h.clock.now());
    assert!(delta < 200_000);
    h.clock.advance(delta);

    let mut req = std::vec![0x03, 9];
    req.extend_from_slice(&[0x08, 0, 0, 0, 0, 0, 0, 0, 0]);
    h.radio.push(FakeRadio::frame(req));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(FINISH), Control::Continue);
    assert_eq!(h.radio.sent.len(), 1, "the event was served, not skipped");
    assert_eq!(h.radio.sent[0], std::vec![0x05, 0x00], "empty ack first");

    // `LinkTable::complete` advances the counter before the next dispatch.
    h.session.conn.next_event().unwrap();
    let arm = h.session.conn.rx_start_us();
    let delta = arm.wrapping_sub(100).wrapping_sub(h.clock.now());
    assert!(delta < 200_000);
    h.clock.advance(delta);

    h.radio.push(FakeRadio::frame(std::vec![0x0d, 0x00]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(FINISH), Control::Continue);
    assert_eq!(h.radio.sent.len(), 2, "the reply waits for the next event");
    let mut rsp = std::vec![0x0b, 9, 0x09];
    rsp.extend_from_slice(&h.host.local_features());
    assert_eq!(h.radio.sent[1], rsp);
}

#[test]
fn host_reply_is_selected_in_the_same_event_and_retransmitted_verbatim() {
    let mut h = Harness::new();
    h.host
        .acl_replies
        .push_back(Some(AclReply::new(2, &[0x11, 0x22]).unwrap()));

    // Central ATT request: LLID 2, SN 0, NESN 0.
    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.host.acl_reply_calls,
        std::vec![(2, std::vec![0xaa, 0xbb])]
    );
    assert_eq!(h.radio.sent.len(), 1, "reply chosen in the same event");
    // LLID 2, SN 0, NESN 1.
    assert_eq!(h.radio.sent[0], std::vec![0x06, 2, 0x11, 0x22]);

    // The same SN is a duplicate: no second Host call, same bytes retransmit.
    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.host.acl_reply_calls.len(),
        1,
        "duplicate is not delivered"
    );
    assert_eq!(h.radio.sent[1], h.radio.sent[0]);

    // The Central acknowledges SN 0 and advances to SN 1.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[2].len(), 2, "an empty PDU");
    assert_eq!(h.radio.sent[2][0] & 3, 1);
    assert_eq!(h.radio.sent[2][1], 0);
}

#[test]
fn a_pending_control_reply_defers_the_acl_reply_to_the_next_event() {
    let mut h = Harness::new();
    h.session.pending_control = Some(ControlPdu::unknown(0xff));
    h.host
        .acl_replies
        .push_back(Some(AclReply::new(2, &[0x44]).unwrap()));

    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        &h.radio.sent[0][2..],
        &[0x07, 0xff],
        "control owns the event"
    );
    assert!(
        h.session.pending_acl_reply.is_some(),
        "the request is held, not lost"
    );

    // The Central acknowledges the control PDU; the held reply goes out.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(&h.radio.sent[1][2..], &[0x44], "reply after contention");
    assert!(h.session.pending_acl_reply.is_none());
    assert_eq!(h.host.acl_reply_calls.len(), 1, "the Host ran once");
}

#[test]
fn an_occupied_reply_slot_backpressures_a_new_request_without_acking_it() {
    let mut h = Harness::new();
    h.session.pending_acl_reply = Some(AclReply::new(2, &[0x33]).unwrap());

    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acl_reply_calls.len(), 0, "not accepted");
    assert_eq!(h.host.stats[31], 1, "rx backpressure counted");
    assert_eq!(&h.radio.sent[0][2..], &[0x33], "only the held reply");
    // NESN 0: the rejected request was not acknowledged.
    assert_eq!(h.radio.sent[0][0] & 4, 0);
}

#[test]
fn a_termination_reply_uses_the_single_termination_state_machine() {
    let mut h = Harness::new();
    h.host
        .acl_replies
        .push_back(Some(AclReply::terminate(0x13)));

    // A non-empty continuation fragment: LLID 1, SN 0.
    h.radio.push(FakeRadio::frame(std::vec![0x01, 1, 0xaa]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.radio.sent[0],
        std::vec![0x07, 2, 2, 0x13],
        "one LL_TERMINATE_IND, LLID 3/NESN 1/SN 0"
    );
    assert!(h.session.pending_acl_reply.is_none(), "no second owner");

    // The Central acknowledges it: the link closes with the Host's reason.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x13));
    assert_eq!(h.host.stats[28], 1, "terminated ack counted");
    assert_eq!(h.host.stats[25], 0, "no retransmission on the ACK");
}

#[test]
fn an_owner_terminate_sends_0x13_and_reports_0x16_to_the_host() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    assert_eq!(h.session.termination_deadline(), None, "not queued yet");

    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0], std::vec![0x07, 2, 2, 0x13], "0x13 on air");
    assert!(h.session.termination_deadline().is_some(), "queued now");

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x16));
}

#[test]
fn a_host_disconnect_outranks_an_owner_terminate_until_the_pdu_is_queued() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    // A later owner request must not take the reason back.
    h.session.request_owner_terminate(&mut h.host, 0);

    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.radio.sent[0],
        std::vec![0x07, 2, 2, 0x14],
        "Host reason on air"
    );

    // Once queued, no request can change it.
    h.session.request_terminate(&mut h.host, 0x15, 0);
    h.session.request_owner_terminate(&mut h.host, 0);
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    // HCI_Disconnect completes with 0x16 locally (Core Vol 4 Part E §7.1.6).
    assert_eq!(h.event(FINISH), EventEnd::Close(0x16));
}

#[test]
fn an_accepted_host_disconnect_after_the_owner_pdu_still_ends_the_link() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0], std::vec![0x07, 2, 2, 0x13]);

    // The PDU is out: the Host's reason cannot replace it, but its disconnect
    // is satisfied by this very close and the Host sees 0x16.
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x16));
    assert_eq!(h.radio.sent.len(), 1, "no second terminate PDU");
}

#[test]
fn an_accepted_host_disconnect_is_ranked_before_the_pdu_is_fixed() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    // Accepted by the HCI layer but not collected by the LL yet.
    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x14 });

    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.radio.sent[0],
        std::vec![0x07, 2, 2, 0x14],
        "the accepted Host reason is not dropped"
    );
    assert_eq!(
        h.host.live_commits, 1,
        "the HCI layer was told the PDU is fixed"
    );
    assert!(h.host.radio_requests.is_empty());

    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x16));
}

#[test]
fn a_reset_request_is_not_taken_by_the_terminate_ranking() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.host.radio_requests.push_back(RadioRequest::Reset);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0], std::vec![0x07, 2, 2, 0x13]);
    assert_eq!(h.host.radio_requests.len(), 1, "Reset still waits for step");
}

#[test]
fn a_running_t_terminate_outlasts_the_budget_cap() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.termination_deadline().is_some());

    // The cap is already reached, the T_terminate is not: keep going.
    let cap = h.clock.now();
    assert_ne!(h.step_budget(cap), Control::Finish);

    // The peer's ACK ends the link with the Host's reason, not the cap.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step_budget(cap), Control::Closed(0x16));
    assert_eq!(h.host.closes, std::vec![0x16]);
}

#[test]
fn an_unacknowledged_terminate_closes_with_0x22_not_the_budget_finish() {
    let mut h = Harness::new();
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.session.termination_deadline().expect("T_terminate runs");
    let cap = h.clock.now();

    // The peer never ACKs: once T_terminate has run out the Host learns that
    // the reason was not confirmed (Core Vol 4 Part E §7.1.6).
    let late = end.wrapping_sub(h.clock.now()).wrapping_add(1);
    h.clock.advance(late);
    assert_eq!(h.step_budget(cap), Control::Closed(0x22));
    assert_eq!(h.host.closes, std::vec![0x22]);
}

#[test]
fn an_rf_slot_boundary_is_not_stretched_by_a_running_t_terminate() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.termination_deadline().is_some());

    // `step` is the scheduler entry: its `finish` is this slot's end, and a
    // T_terminate must not carry the event past it into the next RF user.
    let slot_end = h.clock.now();
    assert_eq!(h.step(slot_end), Control::Finish);
    assert!(h.host.closes.is_empty(), "the session budget did not apply");
}

#[test]
fn a_cap_that_is_reached_before_the_terminate_is_queued_still_closes() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    assert_eq!(h.session.termination_deadline(), None);
    let cap = h.clock.now();
    assert_eq!(h.step_budget(cap), Control::Finish);
}

#[test]
fn the_table_deadline_stays_on_an_unacknowledged_terminate_after_a_valid_packet() {
    let mut h = Harness::new();
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.session.termination_deadline().expect("T_terminate runs");

    // A valid packet without an ACK refreshes supervision past T_terminate.
    h.clock.advance(50_000);
    assert!(h.session.conn.on_rx_anchor(h.clock.now(), 0));
    assert!(crate::ll::conn::time_reached(
        h.session.conn.supervision_deadline_us(),
        end
    ));
    assert_eq!(h.session.event_deadline(), (end, CloseCause::Termination));

    h.clock.advance(end.wrapping_sub(h.clock.now()));
    let now = h.clock.now();
    assert_eq!(h.session.expiration(&mut h.host, now), Some(0x22));
}

#[test]
fn equal_supervision_and_terminate_deadlines_report_the_terminate() {
    let mut h = Harness::new();
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.session.termination_deadline().expect("T_terminate runs");

    // Put the supervision base exactly one timeout before T_terminate ends.
    let timeout_us = u32::from(h.session.conn.params.timeout) * 10_000;
    assert!(h.session.conn.on_rx_anchor(end.wrapping_sub(timeout_us), 0));
    assert_eq!(h.session.conn.supervision_deadline_us(), end);
    assert_eq!(h.session.event_deadline(), (end, CloseCause::Termination));
    h.clock.advance(end.wrapping_sub(h.clock.now()));
    let now = h.clock.now();
    assert_eq!(h.session.expiration(&mut h.host, now), Some(0x22));
}

#[test]
fn a_supervision_timeout_that_runs_out_first_keeps_0x08() {
    let mut h = Harness::new();
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.session.termination_deadline().expect("T_terminate runs");

    // Supervision runs out one microsecond before T_terminate does.
    let timeout_us = u32::from(h.session.conn.params.timeout) * 10_000;
    let base = end.wrapping_sub(timeout_us).wrapping_sub(1);
    assert!(h.session.conn.on_rx_anchor(base, 0));
    let supervision = end.wrapping_sub(1);
    assert_eq!(h.session.conn.supervision_deadline_us(), supervision);
    assert_eq!(
        h.session.event_deadline(),
        (supervision, CloseCause::SupervisionTimeout)
    );

    // Polled late, with both timers gone, the earlier one still names the close.
    h.clock
        .advance(end.wrapping_sub(h.clock.now()).wrapping_add(10));
    let now = h.clock.now();
    assert_eq!(h.session.expiration(&mut h.host, now), Some(0x08));
}

#[test]
fn a_terminate_fixed_in_the_first_event_is_committed_after_the_connection_is_published() {
    let mut h = Harness::new();
    h.session.request_owner_terminate(&mut h.host, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.connections, 1, "first event publishes the link");
    assert_eq!(h.radio.sent[0], std::vec![0x07, 2, 2, 0x13]);
    // The bridge had no handle when the PDU was fixed; it must hear of it
    // once it has one, or it would still accept a Disconnect.
    assert_eq!(h.host.live_commits, 1);
}

#[test]
fn a_protocol_failure_reports_its_own_reason_to_the_host() {
    let mut h = Harness::new();
    h.session.request_terminate(&mut h.host, 0x1e, 0);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.radio.sent[0], std::vec![0x07, 2, 2, 0x1e]);
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x1e));
}

#[test]
fn an_encrypted_owner_terminate_freezes_its_reason_when_the_pdu_is_built() {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    let mut h = Harness::new();
    let session = SessionKey::from_parts(&LTK, &[0x12; 8], &SKDS, &[0x34; 4], &IVS);
    let mut local = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    local.enable_tx();
    local.enable_rx();
    h.session.enc = Some(local);
    h.session.enc_active = true;
    h.session.rx_encrypted = true;

    // Before the PDU is built a Host reason still replaces the owner's.
    h.session.request_owner_terminate(&mut h.host, 0);
    h.session.request_host_terminate(&mut h.host, 0x14, 0);
    assert_eq!(h.session.terminate_requested, Some(0x14));
    assert_eq!(h.session.terminate_report, Some(0x16));

    // Building the ciphertext advances the CCM counter: the reason is final.
    assert!(super::prefetch_encrypted(&mut h.host, &mut h.session).is_none());
    assert_eq!(
        h.session.pending_enc.as_ref().unwrap().terminate,
        Some(0x14)
    );
    h.session.request_host_terminate(&mut h.host, 0x15, 0);
    h.session.request_owner_terminate(&mut h.host, 0);
    assert!(h.session.terminate_requested.is_none(), "no second PDU");
    assert_eq!(h.session.terminate_report, Some(0x16));
}

#[test]
fn a_short_budget_is_stretched_to_one_full_t_terminate() {
    let (timeout, interval) = (500u16, 24u16); // 5 s, 30 ms
    let window = 5_000_000 + 4 * 30_000;
    // An already-expired outer run budget still needs a close window.
    let (at, finish) = super::budget_schedule(1_000, 0, timeout, interval);
    assert_eq!(finish.wrapping_sub(at), window);
    assert_eq!(at, 1_000);
    // A 1 s diagnostic budget would cut the handshake off: stretch it.
    let (at, finish) = super::budget_schedule(1_000, 1_000_000, timeout, interval);
    assert_eq!(finish.wrapping_sub(at), window);
    assert_eq!(at, 1_000, "terminate starts at once");
    // A long budget keeps its length and leaves the full window before the cap.
    let (at, finish) = super::budget_schedule(1_000, 60_000_000, timeout, interval);
    assert_eq!(finish, 60_001_000);
    assert_eq!(finish.wrapping_sub(at), window);
}

#[test]
fn t_terminate_starts_when_the_pdu_is_queued_not_when_it_is_requested() {
    let mut h = Harness::new();
    h.session.request_terminate(&mut h.host, 0x13, 0);
    assert_eq!(h.session.termination_deadline(), None);

    // The request ages before the PDU gets a slot; the window must not count it.
    const AGE_US: u32 = 5_000;
    h.clock.advance(AGE_US);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let end = h.session.termination_deadline().expect("queued");
    let window = u32::from(params().timeout) * 10_000;
    assert!(
        end >= window + AGE_US,
        "counted from the queue, not the request"
    );
}

#[test]
fn the_host_payload_cap_rejects_28_bytes_and_accepts_27() {
    let mut h = Harness::new();
    h.host.payload_limit = 27;

    let mut frame = std::vec![0x02, 28];
    frame.extend_from_slice(&[0u8; 28]);
    h.radio.push(FakeRadio::frame(frame));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[9], 1, "oversize counted once");
    assert_eq!(h.radio.sent.len(), 0, "nothing answered, no ACK");

    // 27 octets is the boundary the Host accepts.
    h.host
        .acl_replies
        .push_back(Some(AclReply::new(2, &[0x55]).unwrap()));
    let mut frame = std::vec![0x02, 27];
    frame.extend_from_slice(&[0x55; 27]);
    h.radio.push(FakeRadio::frame(frame));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[9], 1, "27 bytes is not oversize");
    assert_eq!(h.host.acl_reply_calls.len(), 1);
    assert_eq!(&h.radio.sent[0][2..], &[0x55]);
}

#[test]
fn host_capture_timeout_bounds_a_stalled_completion() {
    fn elapsed(capture: Option<u32>) -> u32 {
        let mut h = Harness::new();
        h.host.capture_timeout = capture;
        h.radio.stall_capture = true;
        h.radio.push(FakeRadio::frame(empty_pdu()));
        let start = h.clock.now();
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        h.clock.now().wrapping_sub(start)
    }
    let default = elapsed(None);
    let configured = elapsed(Some(700));
    let delta = configured.wrapping_sub(default);
    // The engine default is `allowance + 64`; only the wait differs here.
    assert!((280..=340).contains(&delta), "delta was {delta}");
}

#[test]
fn host_rearm_window_sets_the_post_exchange_until() {
    let mut h = Harness::new();
    h.host.rearm = Some(500);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.radio.windows_armed.len() >= 2, "a second window is armed");
    let window = h.radio.windows_armed[1];
    assert!((980..=1000).contains(&window), "window was {window}");
}

#[test]
fn encryption_requests_take_the_unsupported_path_without_the_feature_bit() {
    let mut h = Harness::new();
    assert_eq!(h.session.pending_enc_req, None);

    // LL_ENC_REQ (0x03) is a valid 23-octet control PDU.
    let mut req = std::vec![0x03, 23];
    req.extend_from_slice(&[0x03; 23]);
    h.radio.push(FakeRadio::frame(req));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(&h.radio.sent[0][2..], &[0x07, 0x03], "LL_UNKNOWN_RSP");
    assert!(h.session.pending_enc_req.is_none());
    assert_eq!(h.host.sec[2], 0, "no ENC_REQ statistics");

    // LL_START_ENC_REQ (0x05) is answered the same way.
    h.radio.push(FakeRadio::frame(std::vec![0x0f, 1, 0x05]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(&h.radio.sent[1][2..], &[0x07, 0x05], "LL_UNKNOWN_RSP");
    assert_eq!(h.host.sec[6], 0, "no START_ENC statistics");
}

#[test]
fn encryption_requests_are_hoisted_when_the_feature_bit_is_set() {
    let mut h = Harness::new();
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    h.host.features = features;
    h.session = Session::new(params(), false, CONNECT_END, 0, [0x11; 12], features);

    let mut req = std::vec![0x03, 23];
    req.extend_from_slice(&[0x03; 23]);
    h.radio.push(FakeRadio::frame(req));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.pending_enc_req.is_some(), "hoisted for AES");
    assert_eq!(h.radio.sent[0], std::vec![0x05, 0x00], "empty ack");
    assert_eq!(h.host.sec[2], 1, "ENC_REQ counted");
}

#[test]
fn an_encryption_start_holds_an_unsent_control_pdu() {
    let mut h = Harness::new();
    let mut req = [0u8; 23];
    req[0] = 0x03; // LL_ENC_REQ
    h.session.start.on_enc_req(&req, [0; 8], [0; 4]).unwrap();
    h.session.enc_rsp_at = 1;
    h.session.pending_control = Some(ControlPdu::length_req(
        h.session.control.data_length.local_params(),
    ));

    let _ = h.step(FINISH);

    let held = h.session.deferred_control_tx.expect("LL_LENGTH_REQ held");
    assert_eq!(held.as_bytes()[0], 0x14);
    let rsp = h.session.pending_control.expect("LL_ENC_RSP queued");
    assert_eq!(rsp.as_bytes()[0], 0x04);

    // Once the procedure is gone, the held PDU gets the slot back.
    h.session.start.abort();
    h.session.enc_rsp_queued = false;
    h.session.enc_rsp_at = 0;
    h.session.pending_control = None;
    super::service_pending(&mut h.host, &mut h.session, h.clock.now());
    let restored = h.session.pending_control.expect("held PDU restored");
    assert_eq!(restored.as_bytes()[0], 0x14);
    assert!(h.session.deferred_control_tx.is_none());
}

#[test]
fn feature_request_suppression_keeps_the_control_queue_empty() {
    fn pending_after(allowed: bool) -> bool {
        let mut h = Harness::new();
        h.host.feature_request_allowed = allowed;
        h.radio.push(FakeRadio::frame(empty_pdu()));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        assert!(h.session.established());
        // Settle our empty reply so the link is idle.
        let _ = h.session.link.on_rx(0x0d, &[], true, true);
        assert!(!h.session.link.has_outstanding());
        super::service_dle(&mut h.host, &mut h.session);
        h.session.pending_control.is_some()
    }
    assert!(pending_after(true), "the default still starts the exchange");
    assert!(!pending_after(false), "suppressed for this Host");
}

#[test]
fn a_host_data_length_request_starts_on_a_polled_link() {
    let mut h = Harness::new();
    // The central polls every event, so our empty response is still
    // unacknowledged between events; DLE must still start.
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.link.has_outstanding());
    h.host.length_requests.push_back((251, 2120));
    super::service_dle(&mut h.host, &mut h.session);
    let pdu = h.session.pending_control.expect("LL_LENGTH_REQ queued");
    assert_eq!(pdu.as_bytes()[0], 0x14);
    assert_eq!(h.session.length_req_tx, 1);
}

#[test]
fn a_data_length_request_waits_for_an_accepted_encryption_start() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);

    // LL_ENC_REQ accepted in this event; it is parsed on the next step.
    h.session.pending_enc_req = Some([0; 23]);
    h.session.enc_rsp_at = h.clock.now().wrapping_add(10_000);
    h.host.length_requests.push_back((251, 2120));
    super::service_dle(&mut h.host, &mut h.session);

    assert!(h.session.pending_control.is_none(), "enters no procedure");
    assert_eq!(h.host.length_requests.len(), 1, "request stays queued");
    assert_eq!(h.session.length_req_tx, 0, "nothing marked as sent");
}

#[test]
fn a_second_data_length_request_waits_for_the_outstanding_response() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);

    h.host.length_requests.push_back((251, 2120));
    super::service_dle(&mut h.host, &mut h.session);
    assert!(h.session.control.data_length.awaiting_rsp());

    // The first request is on air; a second Host command must not overlap.
    h.session.pending_control = None;
    h.host.length_requests.push_back((64, 1_000));
    super::service_dle(&mut h.host, &mut h.session);
    assert!(h.session.pending_control.is_none(), "no second exchange");
    assert_eq!(
        h.host.length_requests.len(),
        1,
        "second request stays queued"
    );
    assert_eq!(h.session.length_req_tx, 1);

    // The response arrives; the queued command now starts its own exchange.
    h.session.control.data_length.clear_awaiting_rsp();
    super::service_dle(&mut h.host, &mut h.session);
    let pdu = h.session.pending_control.expect("second LL_LENGTH_REQ");
    assert_eq!(pdu.as_bytes()[0], 0x14);
    assert_eq!(h.session.length_req_tx, 2);
    assert!(h.host.length_requests.is_empty());
}

#[test]
fn a_remote_terminate_drops_a_held_reply_and_closes() {
    let mut h = Harness::new();
    h.session.pending_acl_reply = Some(AclReply::new(2, &[0x66]).unwrap());

    // LL_TERMINATE_IND (0x02) from the Central: LLID 3, SN 0.
    h.radio
        .push(FakeRadio::frame(std::vec![0x03, 2, 0x02, 0x13]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Close(0x13));
    assert_eq!(h.radio.sent.len(), 1, "only the acknowledge PDU");
    assert_eq!(h.radio.sent[0][..2], [0x05, 0], "empty PDU with NESN 1");
    assert!(h.host.traces.contains(&(3, 0x03, 0x305)));
    assert!(h.session.pending_acl_reply.is_none());
}

#[test]
fn a_remote_terminate_survives_a_late_ack() {
    let mut h = Harness::new();
    h.session.pending_acl_reply = Some(AclReply::new(2, &[0x66]).unwrap());
    // The acknowledge cannot go on air in this event.
    h.radio.late = true;
    h.radio
        .push(FakeRadio::frame(std::vec![0x03, 2, 0x02, 0x13]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0, "not acknowledged yet");
    assert!(h.host.traces.contains(&(3, 0x03, 0x105)));

    // The first event left its spare window queued; start this event clean.
    h.radio.windows.clear();
    h.radio
        .push(FakeRadio::frame(std::vec![0x03, 2, 0x02, 0x13]));
    assert_eq!(h.event(FINISH), EventEnd::Close(0x13));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
    assert_eq!(h.radio.sent.len(), 1, "the late PDU was retransmitted");
    assert_eq!(h.radio.sent[0][0] & 3, 1, "empty PDU, not a held reply");
}

#[test]
fn an_unconfirmed_terminate_ack_keeps_the_link_open_after_valid_and_bad_crc_rx() {
    let mut h = Harness::new();
    let terminate = std::vec![0x03, 2, 0x02, 0x13];

    h.radio.response_unconfirmed = Some(false);
    h.radio.push(FakeRadio::frame(terminate.clone()));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.session.remote_terminate.map(|terminate| terminate.reason),
        Some(0x13)
    );
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);

    h.radio.response_unconfirmed = Some(false);
    h.radio.push(FakeRadio::bad_frame(terminate));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.session.remote_terminate.map(|terminate| terminate.reason),
        Some(0x13)
    );
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);
    assert_eq!(h.host.stats[STAT_TX_UNCONFIRMED], 2);
    assert_eq!(
        h.session.event_counter(),
        2,
        "failed responses end their events"
    );

    // A different peer SN cannot displace the pending terminate ACK.
    h.radio.push(FakeRadio::frame(empty_with(false, true)));
    assert_eq!(h.event(FINISH), EventEnd::Close(0x13));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
    assert_eq!(h.radio.sent, std::vec![std::vec![0x05, 0]]);
}

#[test]
fn an_unconfirmed_response_advances_a_self_run_event_once() {
    for crc_ok in [true, false] {
        let mut h = Harness::new();
        let prepare = h.session.conn.rx_start_us().wrapping_sub(100);
        h.clock.advance(prepare.wrapping_sub(h.clock.now()));
        h.radio.response_unconfirmed = Some(false);
        h.radio.push(if crc_ok {
            FakeRadio::frame(empty_pdu())
        } else {
            FakeRadio::bad_frame(empty_pdu())
        });

        assert_eq!(h.step_budget(FINISH), Control::Continue);
        assert_eq!(h.session.event_counter(), 1);
        assert_eq!(h.host.stats[STAT_EVENTS], 1);
        assert_eq!(h.radio.windows_armed.len(), 1);
        assert_eq!(h.host.stats[STAT_TX_UNCONFIRMED], 1);
    }
}

#[test]
fn an_unconfirmed_response_and_failed_stop_prevent_close_and_rearm() {
    let mut h = Harness::new();
    h.radio.primed = true;
    h.radio.response_unconfirmed = Some(false);
    h.radio.stop_ok = false;
    h.radio
        .push(FakeRadio::frame(std::vec![0x03, 2, 0x02, 0x13]));

    assert_eq!(h.event(FINISH), EventEnd::Stopped);
    assert_eq!(h.radio.windows_armed.len(), 1);
    assert_eq!(h.radio.stops.get(), 1);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);
    assert!(h.host.closes.is_empty());
}

#[test]
fn a_crc_error_retransmission_closes_a_pending_terminate() {
    let mut h = Harness::new();
    h.session.pending_acl_reply = Some(AclReply::new(2, &[0x66]).unwrap());
    h.radio.late = true;
    h.radio
        .push(FakeRadio::frame(std::vec![0x03, 2, 0x02, 0x13]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0, "not acknowledged yet");

    // The central retransmits, but this packet's CRC is bad; the ACK still
    // leaves and must close the link instead of waiting for supervision.
    h.radio.windows.clear();
    h.radio
        .push(FakeRadio::bad_frame(std::vec![0x03, 2, 0x02, 0x13]));
    assert_eq!(h.event(FINISH), EventEnd::Close(0x13));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
fn full_dle_peripheral(encrypted: bool) -> (Harness, Encryption<Aes128>) {
    let mut h = Harness::new_at_with_features(
        u32::MAX - 500,
        Some(crate::ll::ctrl::feature_bits(&[
            crate::ll::ctrl::FEATURE_LE_2M_PHY,
            crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
            crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        ])),
    );
    let key = SessionKey::from_parts(&[1; 16], &[2; 8], &[3; 8], &[4; 4], &[5; 4]);
    let mut peer = Encryption::new(key.clone(), EncRole::Central, Aes128::new(key.key()));
    if encrypted {
        peer.enable_tx();
        peer.enable_rx();
        let mut local = Encryption::new(key.clone(), EncRole::Peripheral, Aes128::new(key.key()));
        local.enable_rx();
        local.enable_tx();
        h.session.enc = Some(local);
        h.session.enc_active = true;
        h.session.rx_encrypted = true;
    }
    let length = &mut h.session.control.data_length;
    let params = length.local_params();
    assert_eq!((params.max_tx_octets, params.max_rx_octets), (251, 251));
    length.on_peer_length(params);
    h.session.apply_data_length(&mut h.host);
    (h, peer)
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
mod phy_dle {
    use super::*;

    fn session(encrypted: bool, time: u16) -> (Harness, Encryption<Aes128>) {
        let (mut h, peer) = full_dle_peripheral(encrypted);
        let data = &mut h.session.control.data_length;
        let mut params = data.local_params();
        params.max_tx_time = time;
        params.max_rx_time = time;
        data.on_peer_length(params);
        h.session.apply_data_length(&mut h.host);
        (h, peer)
    }

    fn indicate(h: &mut Harness, tx: u8, rx: u8) {
        let s = &mut h.session;
        let [lo, hi] = s.conn.event_counter().wrapping_add(1).to_le_bytes();
        s.control
            .on_pdu(&mut s.conn, &[0x18, rx, tx, lo, hi], LOCAL_VERSION)
            .unwrap();
        s.apply_data_length(&mut h.host);
    }

    fn exchange(h: &mut Harness, nesn: bool, sn: bool) {
        h.radio.push(FakeRadio::frame(empty_with(nesn, sn)));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
    }

    // Drive the whole step, including encrypted control dispatch and prefetch.
    fn event(h: &mut Harness, frame: Option<Vec<u8>>) {
        let before = h.session.conn.event_counter();
        if let Some(frame) = frame {
            h.radio.push(FakeRadio::frame(frame));
        }
        h.radio.push(FakeRadio::missed());
        for _ in 0..6 {
            assert_eq!(h.step(FINISH), Control::Continue);
            if h.session.conn.event_counter() != before {
                assert_eq!(h.session.conn.event_counter(), before + 1);
                return;
            }
        }
        panic!("no event");
    }

    fn encrypted_control(
        peer: &mut Encryption<Aes128>,
        nesn: bool,
        sn: bool,
        pdu: &[u8],
    ) -> Vec<u8> {
        let header = peer_header(3, nesn, sn);
        let mut wire = [0; MAX_ENCRYPTED];
        let n = peer.encrypt(header, pdu, &mut wire).unwrap();
        peer_frame(header, &wire[..n])
    }

    fn start_2m(received_at: u16, time: u16) -> (Harness, Encryption<Aes128>) {
        let (mut h, mut peer) = full_dle_peripheral(true);
        let data = &mut h.session.control.data_length;
        let mut params = data.local_params();
        params.max_rx_time = time;
        params.max_tx_time = time;
        data.on_peer_length(params);
        data.mark_requested();
        h.session.apply_data_length(&mut h.host);
        let req = encrypted_control(&mut peer, false, false, &[0x16, 2, 2]);
        event(&mut h, Some(req));
        event(&mut h, Some(empty_with(true, true)));
        let rsp = h.radio.sent.last().unwrap();
        check_plain(&mut peer, rsp, 3, &[0x17, 3, 3]);
        let ind = encrypted_control(&mut peer, false, false, &[0x18, 2, 2, 8, 0]);
        for _ in 2..received_at {
            event(&mut h, None);
        }
        event(&mut h, Some(ind));
        for _ in received_at + 1..8 {
            event(&mut h, None);
        }
        assert_eq!(h.session.conn.event_counter(), 8);
        assert_eq!(h.session.control.phy_invalid, 0);
        assert_eq!(h.session.conn.tx_phy(), PhyMode::Rate2m);
        assert_eq!(h.session.conn.rx_phy(), PhyMode::Rate2m);
        (h, peer)
    }

    #[test]
    fn encrypted_ind_first_received_one_event_before_instant() {
        // Miss the first five transmissions of the IND with Instant 8.
        let (mut h, _) = start_2m(7, 1064);
        assert_eq!(h.session.control.phy_ind_counter, 7);
        assert_eq!(h.session.link.rx_max_payload(), 255);
        assert_eq!(h.session.conn.rx_complete_allowance_us(), 1064);
        event(&mut h, Some(empty_with(true, true)));
        assert_eq!(
            h.radio.phys.last(),
            Some(&(PhyMode::Rate2m, PhyMode::Rate2m))
        );
        assert_eq!(h.host.phy_events, [(0, 2, 2)]);
    }

    fn check_plain(peer: &mut Encryption<Aes128>, frame: &[u8], llid: u8, expected: &[u8]) {
        let mut plain = [0; MAX_PLAINTEXT];
        assert_eq!(frame[0] & 3, llid);
        let n = peer.decrypt(frame[0], &frame[2..], &mut plain).unwrap();
        assert_eq!(&plain[..n], expected);
    }

    #[test]
    fn dle_reduction_preserves_prefetched_ciphertext_and_limits_new_fragments() {
        for time in [1064, 2120] {
            check_prefetched_acl(time);
        }
    }

    fn check_prefetched_acl(time: u16) {
        let (mut h, mut peer) = start_2m(2, time);
        let tags = [9, 10, 11].map(|serial| crate::hci::connection::test_tag(0, 1, serial));
        let mut a = queued_data_acl(tags[0]);
        a.len = 20;
        let mut b = queued_data_acl(tags[1]);
        b.len = 251;
        b.bytes.fill(0x5a);
        h.host.acl_tx.extend([a, b]);
        event(&mut h, Some(empty_with(true, true)));
        check_plain(&mut peer, h.radio.sent.last().unwrap(), 2, &a.bytes[..20]);

        // NAK A while B is prefetched. The peer lowers MaxRxOctets from
        // 251 to 150 before B gets its first transmission.
        let mut params = h.session.control.data_length.local_params();
        params.max_rx_time = time;
        params.max_tx_time = time;
        params.max_rx_octets = 150;
        let pdu = ControlPdu::length_req(params);
        let req = encrypted_control(&mut peer, true, false, pdu.as_bytes());
        event(&mut h, Some(req));
        assert_eq!(h.radio.sent.last().unwrap()[1], 24);
        assert!(h.host.acked.is_empty());
        assert_eq!(h.session.link.tx_max_payload(), 154);
        assert_eq!(h.session.tx_reservation_octets(), 255);
        let prepared = h.session.pending_enc.as_ref().unwrap().bytes;

        event(&mut h, Some(empty_with(false, true)));
        assert_eq!(h.host.acked, tags[..1]);
        let first = h.radio.sent.last().unwrap().clone();
        assert_eq!(&first[2..], &prepared);
        assert_eq!(h.session.tx_reservation_octets(), 255);
        event(&mut h, Some(empty_with(false, true)));
        assert_eq!(h.radio.sent.last().unwrap(), &first);
        assert_eq!(h.host.acked, tags[..1]);
        check_plain(&mut peer, &first, 2, &b.bytes);

        event(&mut h, Some(empty_with(true, false)));
        assert_eq!(h.host.acked, tags[..2]);
        assert_eq!(h.session.tx_reservation_octets(), 154);
        let rsp = ControlPdu::length_rsp(h.session.control.data_length.local_params());
        check_plain(&mut peer, h.radio.sent.last().unwrap(), 3, rsp.as_bytes());

        // C is new. Split it at the reduced limit and retire its credit once.
        let mut c = queued_data_acl(tags[2]);
        c.len = 251;
        h.host.acl_tx.push_back(c);
        event(&mut h, Some(empty_with(false, true)));
        check_plain(&mut peer, h.radio.sent.last().unwrap(), 2, &c.bytes[..150]);
        event(&mut h, Some(empty_with(true, false)));
        check_plain(&mut peer, h.radio.sent.last().unwrap(), 1, &c.bytes[150..]);
        assert_eq!(h.host.acked, tags[..2]);
        event(&mut h, Some(empty_with(false, true)));
        assert_eq!(h.host.acked, tags);
        assert_eq!(h.session.enc.as_ref().unwrap().tx_counter(), 6);
        assert_eq!(peer.rx_counter(), 6);
    }

    #[test]
    fn both_directions_change_independently_at_the_instant() {
        for time in [1064, 2120] {
            for encrypted in [false, true] {
                let (mut h, _) = session(encrypted, time);
                let full = if encrypted { 255 } else { 251 };
                let slow = if time == 1064 { 123 } else { full };
                let mut limits = (slow, slow);
                for (tx, rx, next) in [
                    (2, 2, (full, full)),
                    (1, 1, (slow, slow)),
                    (0, 2, (slow, full)),
                    (2, 1, (full, slow)),
                    (1, 0, (slow, slow)),
                ] {
                    indicate(&mut h, tx, rx);
                    let s = &h.session;
                    assert_eq!((s.link.tx_max_payload(), s.link.rx_max_payload()), limits);
                    exchange(&mut h, false, false);
                    let s = &h.session;
                    assert_eq!((s.link.tx_max_payload(), s.link.rx_max_payload()), next);
                    assert_eq!(s.conn.rx_max_payload(), next.1);
                    let x = s.x1_snapshot();
                    assert_eq!((x.tx_octets, x.rx_octets), next);
                    assert_eq!((x.tx_time, x.rx_time), (time, time));
                    assert_eq!(
                        s.conn.rx_complete_allowance_us(),
                        match s.conn.rx_phy() {
                            PhyMode::Rate2m => 44 + 4 * u32::from(next.1),
                            _ => 80 + 8 * u32::from(next.1),
                        }
                    );
                    exchange(&mut h, false, false);
                    limits = next;
                }
            }
        }
    }

    #[test]
    fn asymmetric_table_window_uses_new_rx_and_tx_times_before_dispatch() {
        let (mut h, _) = session(false, 1064);
        indicate(&mut h, 1, 2);
        let mut l = SessionLink::new(h.session);
        l.advance_one().unwrap();
        let c = &l.session.conn;
        assert_eq!(c.rx_max_payload(), 251);
        assert_eq!(c.rx_complete_allowance_us(), 1048);
        let window = l.window();
        assert_eq!(
            window
                .reservation_end_us
                .wrapping_sub(c.rx_complete_end_us()),
            1064 + EVENT_TAIL_US
        );
        assert_eq!(window.min_service_us, 44 + 1064 + EVENT_TAIL_US);
    }

    #[test]
    fn full_rx_fits_only_after_the_switch_including_mic() {
        for encrypted in [false, true] {
            let (mut h, mut peer) = session(encrypted, 1064);
            let payload = [0x55; 251];
            let header = peer_header(2, false, false);
            let frame = if encrypted {
                let mut wire = [0; MAX_ENCRYPTED];
                assert_eq!(peer.encrypt(header, &payload, &mut wire).unwrap(), 255);
                peer_frame(header, &wire)
            } else {
                peer_frame(header, &payload)
            };
            let at = h.session.conn.event_start_us();
            assert!(!h.session.conn.on_rx_anchor(at + 1064, frame[1]));
            indicate(&mut h, 0, 2);
            h.radio.push(FakeRadio::missed());
            assert_eq!(h.event(FINISH), EventEnd::Continue);
            h.radio.push(FakeRadio::frame(frame));
            h.radio.push(FakeRadio::missed());
            assert_eq!(h.event(FINISH), EventEnd::Continue);
            assert_eq!(finish_deferred(&mut h.host, &mut h.session), None);
            assert_eq!(h.host.acl_rx, std::vec![(2, payload.to_vec())]);
            assert_eq!(h.session.link.tx_max_payload(), 123);
        }
    }

    #[test]
    fn tx_limit_tracks_the_possible_phys_until_the_indication() {
        let (mut h, _) = session(false, 1064);
        indicate(&mut h, 2, 2);
        exchange(&mut h, false, false);
        exchange(&mut h, false, false);
        for (local_tx, peer_rx, expected) in [(3, 1, 123), (3, 2, 251), (2, 3, 251)] {
            let s = &mut h.session;
            s.control.start_phy_request(local_tx, 2).unwrap();
            assert_eq!(s.tx_fragment_limit(), if local_tx == 3 { 123 } else { 251 });
            indicate(&mut h, 0, 0);
            let s = &mut h.session;
            assert_eq!(s.tx_fragment_limit(), 251);
            s.control
                .on_pdu(&mut s.conn, &[0x16, 2, peer_rx], LOCAL_VERSION)
                .unwrap();
            assert_eq!(s.tx_fragment_limit(), expected);
            indicate(&mut h, 0, 0);
            assert_eq!(h.session.tx_fragment_limit(), 251);
        }
        // During encryption setup RX can require a MIC before TX does.
        h.session.rx_encrypted = true;
        h.session.apply_data_length(&mut h.host);
        assert_eq!(h.session.link.rx_max_payload(), 255);
        assert_eq!(h.session.link.tx_max_payload(), 251);
    }

    #[test]
    fn phy_changes_preserve_retries_and_credits_in_both_directions() {
        for encrypted in [false, true] {
            check_retry(encrypted, true);
            check_retry(encrypted, false);
        }
    }

    fn check_retry(encrypted: bool, downshift: bool) {
        let (mut h, mut peer) = session(encrypted, 1064);
        if downshift {
            indicate(&mut h, 2, 2);
            // Report the first Instant before receiving another IND.
            for _ in 0..2 {
                h.radio.push(FakeRadio::missed());
                assert_eq!(h.event(FINISH), EventEnd::Continue);
            }
        }
        let (before, after, fragments) = if downshift {
            (PhyMode::Rate2m, PhyMode::Rate1m, 3)
        } else {
            (PhyMode::Rate1m, PhyMode::Rate2m, 2)
        };

        let tag = crate::hci::connection::test_tag(0, 1, 9);
        let mut acl = queued_data_acl(tag);
        acl.len = 251;
        for (i, b) in acl.bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        let expected = acl.bytes;
        h.host.acl_tx.push_back(acl);
        stage_next_host_acl(&mut h.host, &mut h.session.pending_host);
        indicate(&mut h, if downshift { 1 } else { 2 }, 0);
        // The first attempt precedes the Instant. A duplicate causes
        // a retry of the same payload on the new PHY.
        let mut got = Vec::new();
        for (i, (nesn, sn)) in [
            (false, false),
            (false, false),
            (true, true),
            (false, false),
            (true, true),
        ]
        .into_iter()
        .take(fragments + 2)
        .enumerate()
        {
            assert_eq!(prefetch_encrypted(&mut h.host, &mut h.session), None);
            exchange(&mut h, nesn, sn);
            let frame = h.radio.sent.last().unwrap();
            let tx = if i == 0 { before } else { after };
            assert_eq!(h.radio.phys.last(), Some(&(tx, before)));
            assert_eq!(h.host.acked.len(), usize::from(i == fragments + 1));
            if i == 1 {
                // Prefetch can change MD (bit 4) while the SN, Length,
                // encrypted payload and MIC must survive the Instant.
                let first = &h.radio.sent[0];
                assert_eq!(frame[0] & !0x10, first[0] & !0x10);
                assert_eq!(&frame[1..], &first[1..]);
            } else if i <= fragments {
                assert_eq!(frame[0] & 3, if i == 0 { 2 } else { 1 });
                if downshift {
                    assert!(frame[1] <= 123);
                }
                if encrypted {
                    let mut plain = [0; 251];
                    let n = peer.decrypt(frame[0], &frame[2..], &mut plain).unwrap();
                    got.extend_from_slice(&plain[..n]);
                } else {
                    got.extend_from_slice(&frame[2..]);
                }
            }
        }
        assert_eq!(h.radio.sent[0][1], 123);
        assert_eq!(got, expected);
        assert_eq!(h.host.acked, [tag]);
        if encrypted {
            assert_eq!(
                h.session.enc.as_ref().unwrap().tx_counter(),
                fragments as u64
            );
        }
    }
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
#[test]
fn ch592_full_dle_encrypted_tx_retries_one_pdu_and_returns_one_credit() {
    let (mut h, mut peer) = full_dle_peripheral(true);
    let tag = crate::hci::connection::test_tag(0, 1, 9);
    let mut acl = queued_data_acl(tag);
    acl.bytes.fill(0x5a);
    acl.len = 251;
    h.host.acl_tx.push_back(acl);
    for (i, (nesn, sn)) in [(false, false), (false, false), (true, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        assert_eq!(prefetch_encrypted(&mut h.host, &mut h.session), None);
        h.radio.push(FakeRadio::frame(empty_with(nesn, sn)));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        assert_eq!(h.session.enc.as_ref().unwrap().tx_counter(), 1);
        assert_eq!(h.host.acked.len(), usize::from(i >= 2));
    }
    let first = &h.radio.sent[0];
    assert_eq!(first[0] & 3, 2);
    assert_eq!(first[1], 255);
    assert_eq!(&h.radio.sent[1], first);
    assert_eq!(h.radio.sent[2][1], 0);
    assert_eq!(h.host.acked, [tag]);
    let mut plain = [0; 251];
    assert_eq!(
        peer.decrypt(first[0], &first[2..], &mut plain).unwrap(),
        251
    );
    assert_eq!(plain, [0x5a; 251]);
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
#[test]
fn ch592_full_dle_receives_251_octets_with_or_without_a_mic() {
    for encrypted in [false, true] {
        let (mut h, mut peer) = full_dle_peripheral(encrypted);
        let plaintext = [0x5a; 251];
        let header = peer_header(2, false, false);
        let frame = if encrypted {
            let mut wire = [0; MAX_ENCRYPTED];
            assert_eq!(peer.encrypt(header, &plaintext, &mut wire).unwrap(), 255);
            peer_frame(header, &wire)
        } else {
            peer_frame(header, &plaintext)
        };
        h.radio.push(FakeRadio::frame(frame));
        h.radio.push(FakeRadio::missed());
        for _ in 0..10 {
            assert_eq!(h.step(FINISH), Control::Continue);
            if !h.host.acl_rx.is_empty() {
                break;
            }
        }
        assert_eq!(h.host.capacity_requests, [251]);
        assert_eq!(h.host.acl_rx, std::vec![(2, plaintext.to_vec())]);
        assert_eq!(h.host.stats[STAT_INVALID_PDU], 0);
    }
}

#[test]
fn an_encrypted_remote_terminate_closes_once_its_ack_is_sent() {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    let mut h = Harness::new();
    let session = SessionKey::from_parts(&LTK, &[0x12; 8], &SKDS, &[0x34; 4], &IVS);
    let mut local = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    local.enable_tx();
    local.enable_rx();
    h.session.enc = Some(local);
    h.session.enc_active = true;
    h.session.rx_encrypted = true;

    // Retrying our outstanding Empty PDU still refreshes its NESN. The
    // encrypted terminate is parsed after that response has completed.
    h.session.link.queue(1, &[]).unwrap();
    h.session.link.note_tx_attempt();
    let mut peer = Encryption::new(
        session.clone(),
        EncRole::Central,
        Aes128::new(session.key()),
    );
    peer.enable_tx();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let len = peer.encrypt(0x03, &[0x02, 0x13], &mut wire).unwrap();
    let mut frame = std::vec![peer_header(3, false, false), len as u8];
    frame.extend_from_slice(&wire[..len]);
    h.radio.push(FakeRadio::frame(frame));
    h.radio.push(FakeRadio::missed());
    let mut control = Control::Continue;
    for _ in 0..10 {
        control = h.step(FINISH);
        if control != Control::Continue {
            break;
        }
    }
    // No further Central PDU is required: the peer stops after the ACK.
    assert_eq!(control, Control::Closed(0x13));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
    assert_eq!(h.radio.sent.len(), 1, "empty PDU carried the ACK");
    assert_eq!(h.host.stats[STAT_RETRANSMIT], 1);
    assert_eq!(h.radio.sent[0], [0x05, 0]);
}

#[test]
fn an_encrypted_remote_terminate_waits_for_a_late_ack() {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    let mut h = Harness::new();
    let session = SessionKey::from_parts(&LTK, &[0x12; 8], &SKDS, &[0x34; 4], &IVS);
    let mut local = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    local.enable_tx();
    local.enable_rx();
    h.session.enc = Some(local);
    h.session.enc_active = true;
    h.session.rx_encrypted = true;

    let mut peer = Encryption::new(
        session.clone(),
        EncRole::Central,
        Aes128::new(session.key()),
    );
    peer.enable_tx();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let len = peer.encrypt(0x03, &[0x02, 0x13], &mut wire).unwrap();
    let mut frame = std::vec![peer_header(3, false, false), len as u8];
    frame.extend_from_slice(&wire[..len]);
    // The acknowledge cannot go on air in this event.
    h.radio.late = true;
    h.radio.push(FakeRadio::frame(frame.clone()));
    h.radio.push(FakeRadio::missed());
    let mut control = Control::Continue;
    for _ in 0..10 {
        control = h.step(FINISH);
        if h.host.stats[STAT_RX_PDUS] > 0 {
            break;
        }
    }
    assert_eq!(control, Control::Continue);
    assert_eq!(
        h.session.remote_terminate.map(|terminate| terminate.reason),
        Some(0x13)
    );
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0, "not acknowledged yet");

    // Queued traffic must wait: only the ACK continuation may go out. The
    // empty ACK staged by the terminate event is consumed first, so this is
    // the state where a fresh prefetch would otherwise take the ACL.
    h.session.pending_enc = None;
    h.host
        .acl_tx
        .push_back(queued_data_acl(crate::hci::connection::test_tag(0, 1, 7)));
    assert!(super::prefetch_encrypted(&mut h.host, &mut h.session).is_none());
    assert!(h.session.pending_enc.is_none());
    assert!(!h.session.pending_host.is_active());
    assert_eq!(h.host.acl_tx.len(), 1, "the ACL was not taken");

    // The Central resends its terminate; this response carries the ACK.
    h.radio.windows.clear();
    h.radio.push(FakeRadio::frame(frame));
    h.radio.push(FakeRadio::missed());
    for _ in 0..10 {
        control = h.step(FINISH);
        if control != Control::Continue {
            break;
        }
    }
    assert_eq!(control, Control::Closed(0x13));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
}

#[test]
fn establishment_limit_closes_at_the_configured_event_and_counts_once() {
    let mut h = Harness::new();
    h.host.establishment_limit = Some(6);
    let mut control = Control::Continue;
    for _ in 0..40 {
        if h.session.event_counter() == 6 {
            break;
        }
        control = h.step(FINISH);
        assert_eq!(control, Control::Continue);
    }
    assert_eq!(h.session.event_counter(), 6);
    assert_eq!(h.host.stats[30], 0, "events below the limit are allowed");
    let mut control = Control::Continue;
    for _ in 0..8 {
        control = h.step(FINISH);
        if control != Control::Continue {
            break;
        }
    }
    assert_eq!(control, Control::Closed(0x3e));
    assert_eq!(h.host.stats[30], 1, "counted once");
    assert_eq!(h.host.closes, std::vec![0x3e]);
    assert_eq!(h.host.stats[37], 0x3e, "close reason recorded");
}

#[test]
fn establishment_limit_catches_up_without_arming_a_forbidden_event() {
    let mut h = Harness::new();
    h.host.establishment_limit = Some(6);
    for _ in 0..40 {
        if h.session.event_counter() == 5 {
            break;
        }
        assert_eq!(h.step(FINISH), Control::Continue);
    }
    assert_eq!(h.session.event_counter(), 5);
    let arms = h.radio.windows_armed.len();

    // One delayed step skips events past the limit via the catch-up loop.
    h.clock.advance(35_000);
    assert_eq!(h.step(FINISH), Control::Continue);
    assert_eq!(h.radio.windows_armed.len(), arms, "no RX armed");
    assert_eq!(h.host.stats[30], 0);

    assert_eq!(h.step(FINISH), Control::Closed(0x3e));
    assert_eq!(h.host.stats[30], 1);
}

#[test]
fn an_established_link_never_trips_the_establishment_limit() {
    let mut h = Harness::new();
    h.host.establishment_limit = Some(6);
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.established());
    for _ in 0..10 {
        h.step(FINISH);
    }
    assert!(h.session.event_counter() >= 6);
    assert_eq!(h.host.stats[30], 0);
    assert!(h.host.closes.is_empty());
}

#[test]
fn the_run_budget_wins_over_the_establishment_limit() {
    let mut h = Harness::new();
    h.host.establishment_limit = Some(6);
    for _ in 0..40 {
        if h.session.event_counter() == 6 {
            break;
        }
        assert_eq!(h.step(FINISH), Control::Continue);
    }
    let now = h.clock.now();
    assert_eq!(h.step(now), Control::Finish);
    assert_eq!(h.host.stats[30], 0, "no establishment failure counted");
    assert!(h.host.closes.is_empty());
}

#[test]
fn establishment_limit_does_not_publish_when_the_stop_fails() {
    let mut h = Harness::new();
    h.host.establishment_limit = Some(6);
    for _ in 0..40 {
        if h.session.event_counter() == 6 {
            break;
        }
        assert_eq!(h.step(FINISH), Control::Continue);
    }
    h.radio.stop_ok = false;
    let mut control = Control::Continue;
    for _ in 0..8 {
        control = h.step(FINISH);
        if control != Control::Continue {
            break;
        }
    }
    assert_eq!(control, Control::StopTimeout);
    assert_eq!(h.host.stats[30], 1);
    assert!(h.host.closes.is_empty(), "no disconnect published");
    assert!(h.host.after_close == 0);
}

#[test]
fn an_encryption_capable_session_never_captures_acl_replies() {
    let mut h = Harness::new();
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    h.host.features = features;
    h.session = Session::new(params(), false, CONNECT_END, 0, [0x11; 12], features);
    h.host
        .acl_replies
        .push_back(Some(AclReply::new(2, &[0x77]).unwrap()));

    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.acl_reply_calls.len(), 0, "hook not consulted");
    assert!(h.session.pending_acl_reply.is_none());
}

#[test]
fn a_non_late_tx_error_keeps_the_reply_for_retransmission() {
    let mut h = Harness::new();
    h.host
        .acl_replies
        .push_back(Some(AclReply::new(2, &[0x88]).unwrap()));
    h.radio.tx_error = Some(crate::Error::Timeout);

    // A failed response ends the event early; do not queue another window.
    h.radio
        .push(FakeRadio::frame(std::vec![0x02, 2, 0xaa, 0xbb]));
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[20], 1, "tx_err counted");
    assert_eq!(h.host.stats[19], 0, "not Late");
    assert_eq!(h.radio.sent.len(), 0, "nothing went on air");
    assert!(h.session.link.has_outstanding());

    // The peer's next PDU does not acknowledge it: the reply retransmits.
    h.radio.push(FakeRadio::frame(empty_with(false, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(&h.radio.sent[0][2..], &[0x88]);
    assert_eq!(h.host.acl_reply_calls.len(), 1, "business ran once");

    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    // The acknowledged reply advanced our SN: the response is a fresh PDU.
    assert_eq!(h.radio.sent[1][0] & 8, 8, "SN advanced after the ACK");
    assert_eq!(h.host.stats[25], 1, "retransmitted exactly once");
}

#[test]
fn maximum_length_frames_never_reach_the_host() {
    for len in [251usize, 252, 255] {
        let mut h = Harness::new();
        h.host
            .acl_replies
            .push_back(Some(AclReply::new(2, &[0x01]).unwrap()));
        let mut frame = std::vec![0x02, len as u8];
        frame.extend_from_slice(&[0xaa; 255][..len]);
        h.radio.push(FakeRadio::frame(frame));
        assert_eq!(h.event(FINISH), EventEnd::Continue, "len {len}");
        assert_eq!(h.host.acl_reply_calls.len(), 0, "len {len}");
        assert_eq!(h.host.stats[9], 1, "len {len} counted invalid");
    }
}

#[test]
fn a_crc_bad_maximum_length_header_only_establishes() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(std::vec![0x01, 255]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.established());
    assert_eq!(h.host.stats[8], 1, "crc error counted");
    assert_eq!(h.host.stats[9], 0, "not an invalid PDU");
}

#[test]
fn table_owner_advances_the_event_counter_exactly_once() {
    let mut h = Harness::new();
    h.session.set_advance_owner(AdvanceOwner::Table);
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    let before = h.session.event_counter();
    let mut served = false;
    for _ in 0..10 {
        assert_eq!(h.step(FINISH), Control::Continue);
        served |= h.session.take_event_served();
    }
    assert!(served, "the event body ran");
    assert_eq!(
        h.session.event_counter(),
        before,
        "the engine must not advance in table mode"
    );

    let mut link = SessionLink::new(h.session);
    link.advance_one().unwrap();
    assert_eq!(link.session.event_counter(), before.wrapping_add(1));
    assert!(!link.session.take_event_served(), "advance is not an event");
}

#[test]
fn self_owner_still_advances_and_reports_the_event() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    let before = h.session.event_counter();
    let mut served = false;
    for _ in 0..10 {
        assert_eq!(h.step(FINISH), Control::Continue);
        served |= h.session.take_event_served();
    }
    assert!(served);
    assert_ne!(
        h.session.event_counter(),
        before,
        "self mode advances inside step"
    );
}

#[test]
fn advance_one_publishes_a_queued_connection_update() {
    let mut h = Harness::new();
    h.session.set_advance_owner(AdvanceOwner::Table);
    h.radio.push(FakeRadio::bad_frame(bad_crc_frame(0x01, &[])));
    let mut served = false;
    for _ in 0..10 {
        assert_eq!(h.step(FINISH), Control::Continue);
        served |= h.session.take_event_served();
    }
    assert!(served);

    let mut link = SessionLink::new(h.session);
    let next = link.session.event_counter().wrapping_add(1);
    link.session.update_instant = Some((next, true));
    link.session.update_report = None;
    link.advance_one().unwrap();
    assert_eq!(link.session.event_counter(), next);
    assert!(
        link.session.update_report.is_some(),
        "the table-owned advance must publish the update"
    );
}

#[test]
fn session_link_window_is_ordered_inside_the_table_budget() {
    let h = Harness::new();
    let now = h.clock.now();
    let link = SessionLink::new(h.session);
    let window = link.window();
    assert!(window.prepare_us <= window.latest_start_us);
    assert!(window.latest_start_us <= window.reservation_end_us);
    assert!(window.min_service_us <= window.reservation_end_us.wrapping_sub(window.prepare_us));
    assert_eq!(window.event, link.session.event_counter());
    assert_eq!(window.channel, link.session.channel());
    assert!(link.expiry(now).is_none());

    let expiry = link
        .expiry(window.deadline_us)
        .expect("the deadline is reported once reached");
    assert_eq!(expiry.at_us, window.deadline_us);
    assert_eq!(expiry.cause, window.deadline_cause);
    assert_eq!(expiry.reason, window.deadline_reason);
}

#[test]
fn table_mode_advance_applies_the_phy_on_the_instant_event() {
    let features = crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_2M_PHY]);
    let mut h = Harness::new_with_features(features);
    h.session.set_advance_owner(AdvanceOwner::Table);
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.conn.established());

    // The table owner, not the engine, advances to the Instant.
    let instant = h.session.conn.event_counter() + 6;
    let [lo, hi] = instant.to_le_bytes();
    h.session
        .control
        .on_pdu(&mut h.session.conn, &[0x18, 2, 2, lo, hi], LOCAL_VERSION)
        .unwrap();

    let mut link = SessionLink::new(h.session);
    for _ in 0..5 {
        link.advance_one().unwrap();
    }
    assert_eq!(link.session.conn.tx_phy(), PhyMode::Rate1m, "not yet");
    link.advance_one().unwrap();
    assert_eq!(link.session.conn.tx_phy(), PhyMode::Rate2m);
    assert_eq!(link.session.conn.rx_phy(), PhyMode::Rate2m);

    // The report and the radio switch belong to the Instant's event.
    h.radio.push(FakeRadio::missed());
    let mut control = Control::Continue;
    for _ in 0..5 {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        control = unsafe {
            step(
                &mut link.session,
                &mut h.host,
                &mut h.radio,
                &h.clock,
                &mut h.rx,
                &mut h.tx,
                FINISH,
            )
        };
        if !h.host.phy_events.is_empty() {
            break;
        }
    }
    assert_eq!(control, Control::Continue);
    assert_eq!(
        h.radio.phys.last(),
        Some(&(PhyMode::Rate2m, PhyMode::Rate2m))
    );
    assert_eq!(h.host.phy_events, std::vec![(0, 2, 2)]);
}

#[test]
fn table_mode_never_advances_during_the_late_catch_up() {
    let mut h = Harness::new();
    h.session.set_advance_owner(AdvanceOwner::Table);
    h.clock.advance(90_000);
    let before = h.session.event_counter();
    let _ = h.step(FINISH);
    assert_eq!(
        h.session.event_counter(),
        before,
        "table mode must leave catching up to Skipped"
    );
}

// ---------------------------------------------------------------------------
// X3.5 Central engine (CP). The table owns advancement in production, so the
// harness mirrors `LinkTable::complete` with an explicit `advance_one`.
// ---------------------------------------------------------------------------

struct CentralHarness {
    clock: FakeClock,
    radio: FakeRadio,
    host: RecHost,
    link: CentralLink<crate::crypto::aes::Aes128>,
    rx: DmaBuf<RX_DMA_MIN>,
    tx: DmaBuf<MAX_PDU>,
    /// SN of our next TX; the peer's NESN acknowledges it.
    tx_sn: bool,
    /// SN the next peer PDU must carry.
    peer_sn: bool,
}

impl CentralHarness {
    fn new_at(start: u32) -> Self {
        Self::new_with_features_at(
            start,
            crate::ll::ctrl::feature_bits(&[
                crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
                crate::ll::ctrl::FEATURE_LE_CSA2,
            ]),
        )
    }

    fn new_with_features_at(start: u32, features: [u8; 8]) -> Self {
        let clock = FakeClock::new(start);
        let stops = Rc::new(Cell::new(0));
        let radio = FakeRadio::new(&clock, stops.clone());
        let mut host = RecHost::new(stops);
        host.clock = Some(clock.now.clone());
        host.features = features;
        let link = CentralLink::new(params(), start.wrapping_add(CONNECT_END), start, features);
        Self {
            clock,
            radio,
            host,
            link,
            rx: DmaBuf::zeroed(),
            tx: DmaBuf::zeroed(),
            tx_sn: false,
            peer_sn: false,
        }
    }

    fn new_encrypted_at(start: u32) -> Self {
        Self::new_with_features_at(
            start,
            crate::ll::ctrl::feature_bits(&[
                crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
                crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
                crate::ll::ctrl::FEATURE_LE_CSA2,
            ]),
        )
    }

    /// Push one peer PDU with the tracked NESN/SN and step once. The peer
    /// acknowledges our TX and its own SN advances.
    fn exchange(&mut self, llid: u8, payload: &[u8]) -> Control {
        let frame = peer_frame(peer_header(llid, !self.tx_sn, self.peer_sn), payload);
        self.radio.push(FakeRadio::frame(frame));
        let control = self.step();
        self.tx_sn = !self.tx_sn;
        self.peer_sn = !self.peer_sn;
        control
    }

    /// Move the fake clock to an absolute time.
    fn advance_to(&self, at: u32) {
        let now = self.clock.now();
        self.clock.advance(at.wrapping_sub(now));
    }

    fn prepare(&self) -> u32 {
        self.link.window().prepare_us
    }

    fn event(&mut self) -> EventEnd {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            central::connection_event(
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                &mut self.link,
                &mut self.host,
                FINISH,
            )
        }
    }

    fn step(&mut self) -> Control {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            central::step(
                &mut self.link,
                &mut self.host,
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                FINISH,
            )
        }
    }

    fn step_budget(&mut self, budget: u32) -> Control {
        // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
        unsafe {
            central::step_budget(
                &mut self.link,
                &mut self.host,
                &mut self.radio,
                &self.clock,
                &mut self.rx,
                &mut self.tx,
                budget,
            )
        }
    }

    /// The table advances the counter before the next dispatch.
    fn complete(&mut self) {
        self.link.advance_one().unwrap();
        self.advance_to(self.prepare());
    }
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
#[test]
fn central_discards_oversize_plaintext_without_establishing_or_acknowledging() {
    for len in 252..=255 {
        let mut h = CentralHarness::new_at(0);
        h.link.negotiate_full_length(&mut h.host);
        h.advance_to(h.prepare());
        let deadline = h.link.conn.supervision_deadline_us();
        let header = peer_header(2, true, false);
        h.radio
            .push(FakeRadio::frame(peer_frame(header, &std::vec![0x55; len])));
        assert_eq!(h.event(), EventEnd::Continue);
        assert!(h.host.log.contains(&"oversize"));
        assert_eq!(h.host.stats[STAT_INVALID_PDU], 1);
        assert_eq!(h.host.stats[STAT_EMPTY_EVENTS], 1);
        assert!(!h.link.conn.established());
        assert_eq!(h.link.conn.supervision_deadline_us(), deadline);
        assert_eq!(h.host.connections, 0);
        assert!(h.host.capacity_requests.is_empty());
        // The same SN and NESN must work on the next valid frame.
        h.complete();
        h.radio
            .push(FakeRadio::frame(peer_frame(header, &[0x5a; 251])));
        assert_eq!(h.event(), EventEnd::Continue);
        assert_eq!(h.radio.sent[1], h.radio.sent[0]);
        assert_eq!(h.host.connections, 1);
        assert_eq!(h.host.acl_rx, std::vec![(2, std::vec![0x5a; 251])]);
        // Once established, the same miss must not refresh supervision
        // or acknowledge our next transmission either.
        h.complete();
        let deadline = h.link.conn.supervision_deadline_us();
        let header = peer_header(2, false, true);
        h.radio
            .push(FakeRadio::frame(peer_frame(header, &std::vec![0; len])));
        assert_eq!(h.event(), EventEnd::Continue);
        assert_eq!(h.link.conn.supervision_deadline_us(), deadline);
        assert_eq!(h.host.stats[STAT_INVALID_PDU], 2);
        h.complete();
        h.radio.push(FakeRadio::frame(peer_frame(header, &[42])));
        assert_eq!(h.event(), EventEnd::Continue);
        assert_eq!(h.radio.sent[3], h.radio.sent[2]);
        assert_eq!(h.host.capacity_requests, [251, 1]);
        assert_eq!(h.host.acl_rx[1], (2, std::vec![42]));
        assert_eq!(h.host.stats[STAT_SUPERVISION], 0);
    }
}

#[cfg(feature = "ch592")]
#[test]
fn central_bad_crc_oversize_header_keeps_the_scheduled_anchor() {
    let mut h = CentralHarness::new_at(0);
    h.link.negotiate_full_length(&mut h.host);
    h.advance_to(h.prepare());
    let start = h.link.conn.event_start_us();
    h.radio.push(FakeRadio::bad_frame(std::vec![0x06, 255]));
    assert_eq!(h.event(), EventEnd::Continue);
    assert!(h.link.conn.established());
    assert_eq!(h.host.stats[STAT_FIRST_ANCHOR_US], start);
    assert_eq!(h.host.stats[STAT_CRC_ERR], 1);
    assert_eq!(h.host.stats[STAT_INVALID_PDU], 0);
    assert!(h.host.capacity_requests.is_empty());
    h.complete();
    assert_eq!(
        h.link.conn.event_start_us(),
        start + u32::from(params().interval) * 1250
    );
    assert_eq!(h.exchange(2, &[42]), Control::Continue);
    assert_eq!(h.host.acl_rx, std::vec![(2, std::vec![42])]);
}

#[cfg(all(feature = "ch592", not(hci_packet_128)))]
#[test]
fn central_accepts_255_encrypted_octets_with_251_bytes_of_host_capacity() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = establish_encryption(&mut h);
    h.link.negotiate_full_length(&mut h.host);
    h.complete();
    let mut wire = [0; 255];
    assert_eq!(peer.encrypt(2, &[0x5a; 251], &mut wire).unwrap(), 255);
    assert_eq!(h.exchange(2, &wire), Control::Continue);
    assert_eq!(h.host.capacity_requests, [251]);
    assert_eq!(h.host.acl_rx, std::vec![(2, std::vec![0x5a; 251])]);
}

#[test]
fn central_publishes_on_the_first_peer_reply_and_records_the_anchor() {
    let mut h = CentralHarness::new_at(0);
    let event_start = h.link.conn.event_start_us();
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));

    assert_eq!(h.event(), EventEnd::Continue);
    assert_eq!(h.radio.sent, std::vec![std::vec![0x01, 0x00]]);
    assert_eq!(
        h.radio.tx_deadlines[0],
        Some(event_start.wrapping_sub(ARM_LEAD_US)),
        "the anchor is the TX start; the table dispatches earlier"
    );
    assert_eq!(h.host.connections, 1);
    assert_eq!(h.host.published.len(), 1);
    assert_eq!(h.host.published[0].role, crate::ll::Role::Central);
    assert_eq!(h.host.published[0].interval, params().interval);
    assert_eq!(h.host.stats[STAT_EVENTS], 1);
    assert_eq!(h.host.stats[STAT_FIRST_ANCHOR], 1);
    assert_eq!(h.host.stats[STAT_FIRST_ANCHOR_US], event_start);
    assert_eq!(h.host.stats[STAT_TX_OK], 1);
    assert_eq!(h.host.acked, std::vec![], "no Host ACL was in flight");
}

#[test]
fn central_starts_dle_once_the_peer_features_arrive() {
    let mut h = CentralHarness::new_at(0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    assert!(h.link.take_event_served());
    assert_eq!(h.host.connections, 1);

    // The peer answers with LL_FEATURE_RSP (bit 5 = DLE).
    h.complete();
    let mut rsp = std::vec![0x0b, 9, 0x09];
    rsp.extend_from_slice(&h.host.features);
    h.radio.push(FakeRadio::frame(rsp));
    assert_eq!(h.step(), Control::Continue);
    assert!(h.host.stats[STAT_CONTROL_RX] >= 1);

    // The post-event service queued LL_LENGTH_REQ for the next event.
    h.complete();
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    let sent = h.radio.sent.last().expect("a frame was sent");
    assert_eq!(sent[0] & 3, 3, "LL control PDU");
    assert_eq!(sent[2], 0x14, "LL_LENGTH_REQ");
}

#[test]
fn central_termination_closes_on_the_peer_ack() {
    let mut h = CentralHarness::new_at(0);
    // Keep the feature exchange out of the way so the terminate PDU owns the
    // next TX slot.
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);

    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x14 });
    h.complete();
    h.radio.push(FakeRadio::frame(empty_with(false, true)));
    // The Host reason goes on air; the local Host sees 0x16 (Vol 4 Part E §7.1.6).
    assert_eq!(h.step(), Control::Closed(0x16));
    let sent = h.radio.sent.last().unwrap();
    assert_eq!(sent[0] & 3, 3);
    assert_eq!(&sent[2..], &[0x02, 0x14], "LL_TERMINATE_IND");
    assert_eq!(h.host.closes, std::vec![0x16]);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
    assert_eq!(h.host.after_close, 1);
}

#[test]
fn central_traces_terminate_retries_without_crediting_crc_or_stale_nesn() {
    let mut h = CentralHarness::new_at(u32::MAX - 500);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x13 });

    let ack = empty_with(false, true);
    let stale = empty_with(true, true);
    for reply in [
        FakeRadio::missed(),
        FakeRadio::bad_frame(ack.clone()),
        FakeRadio::frame(stale.clone()),
    ] {
        h.complete();
        h.radio.push(reply);
        assert_eq!(h.step(), Control::Continue);
        assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);
    }
    h.complete();
    h.radio.push(FakeRadio::frame(ack.clone()));
    assert_eq!(h.step(), Control::Closed(0x16));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
    let tx = h.radio.sent[1][0];
    let responses: Vec<_> = h
        .host
        .traces
        .iter()
        .filter(|&&(kind, _, _)| kind == central::TRACE_TERMINATE_RX)
        .map(|&(_, header, status)| (header, status))
        .collect();
    assert_eq!(
        responses,
        [
            (tx, 0),
            (tx, 1 | u32::from(ack[0]) << 8),
            (tx, 2 | u32::from(stale[0]) << 8),
            // Accepting the stale-NESN packet changes our NESN, not our SN.
            (tx ^ 4, 2 | u32::from(ack[0]) << 8),
        ]
    );
}

#[test]
fn central_lost_only_terminate_response_expires_supervision_without_ack() {
    let mut h = CentralHarness::new_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x13 });
    loop {
        h.complete();
        h.radio.push(FakeRadio::missed());
        match h.step() {
            Control::Continue => assert!(h.radio.sent.len() < 500),
            end => {
                assert_eq!(end, Control::Closed(0x08));
                break;
            }
        }
    }
    assert!(h.radio.sent.len() > 2);
    assert_eq!(&h.radio.sent[1][2..], &[2, 0x13]);
    assert!(h.radio.sent[1..].iter().all(|p| p == &h.radio.sent[1]));
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);
    assert_eq!(h.host.stats[STAT_SUPERVISION], 1);
    assert_eq!(
        h.host
            .traces
            .iter()
            .filter(|&&(kind, _, b)| kind == central::TRACE_TERMINATE_RX && b == 0)
            .count(),
        h.radio.sent.len() - 1
    );
}

#[test]
fn central_missed_events_close_establishment_with_0x3e() {
    let mut h = CentralHarness::new_at(0);
    let mut control = Control::Continue;
    for _ in 0..8 {
        h.advance_to(h.prepare());
        control = h.step();
        if matches!(control, Control::Closed(_)) {
            break;
        }
        h.complete();
    }
    assert_eq!(control, Control::Closed(0x3e));
    assert_eq!(h.host.connections, 0);
    assert_eq!(h.host.stats[STAT_CONNECT_FAIL], 1);
    assert_eq!(h.host.stats[STAT_EMPTY_EVENTS], 6);
}

#[test]
fn central_late_transmit_is_counted_and_never_publishes() {
    let mut h = CentralHarness::new_at(0);
    h.advance_to(h.prepare());
    h.radio.late = true;
    assert_eq!(h.step(), Control::Continue);
    assert_eq!(h.host.stats[STAT_TX_LATE], 1);
    assert_eq!(h.host.connections, 0);
    assert!(h.radio.sent.is_empty());
}

#[test]
fn central_window_reports_supervision_until_termination_starts() {
    let mut h = CentralHarness::new_at(0);
    let window = h.link.window();
    assert_eq!(window.deadline_cause, CloseCause::EstablishmentTimeout);
    assert_eq!(window.latest_start_us, h.link.conn.event_start_us());
    assert_eq!(
        window.prepare_us.wrapping_add(PREPARE_LEAD_US),
        window.latest_start_us
    );
    assert!(
        PREPARE_LEAD_US > ARM_LEAD_US,
        "the dispatch lead must leave room for the pre-TX setup"
    );
    assert_eq!(window.validate(window.prepare_us), Ok(()));
    assert!(h.link.expiry(window.prepare_us).is_none());
    let expiry = h.link.expiry(window.deadline_us).expect("deadline reached");
    assert_eq!(expiry.cause, CloseCause::EstablishmentTimeout);
    assert_eq!(expiry.reason, 0x3e);

    // Keep the feature exchange from owning the TX slot the terminate needs.
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    h.complete();
    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x13 });
    // T_terminate starts once LL_TERMINATE_IND is queued, not at the request.
    assert_eq!(
        h.link.window().deadline_cause,
        CloseCause::SupervisionTimeout
    );
    assert_eq!(h.link.termination_deadline_us(), None);
    h.advance_to(h.prepare());
    let queued_at = h.clock.now_us();
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    let end = h.link.termination_deadline_us().expect("queued");
    assert!(end.wrapping_sub(queued_at) >= u32::from(params().timeout) * 10_000);
}

#[test]
fn cp_link_forwards_the_scheduled_contract_of_either_role() {
    let stops = Rc::new(Cell::new(0));
    let host = RecHost::new(stops);
    let features = host.local_features();
    let mut link: CpLink<crate::crypto::aes::Aes128> =
        CpLink::central(CentralLink::new(params(), CONNECT_END, 0, features));
    let before = link.window();
    let base = link.as_central().unwrap().window();
    #[cfg(all(feature = "ch592", feature = "dual-link"))]
    assert_eq!(
        before.latest_start_us,
        base.latest_start_us.wrapping_sub(300)
    );
    #[cfg(not(all(feature = "ch592", feature = "dual-link")))]
    assert_eq!(before, base);
    assert_eq!(before.validate(before.prepare_us), Ok(()));
    assert!(link.expiry(0).is_none());
    link.advance_one().unwrap();
    let after = link.window();
    assert_eq!(after.event, before.event.wrapping_add(1));
    assert_eq!(
        after.prepare_us.wrapping_sub(before.prepare_us),
        u32::from(params().interval) * 1250
    );
    assert!(!link.take_event_served());
    assert!(link.as_central().is_some());
    assert!(link.as_session().is_none());

    // Only the small CH592 dual-role build adds switching margins.
    let session = Session::new(params(), false, CONNECT_END, 0, [0x11; 12], features);
    let reference: SessionLink<crate::crypto::aes::Aes128> = SessionLink::new(Session::new(
        params(),
        false,
        CONNECT_END,
        0,
        [0x11; 12],
        features,
    ));
    let mut link: CpLink<crate::crypto::aes::Aes128> = CpLink::peripheral(session);
    #[cfg(not(all(feature = "ch592", feature = "dual-link")))]
    assert_eq!(link.window(), reference.window());
    #[cfg(all(feature = "ch592", feature = "dual-link"))]
    {
        let rx = reference.session.conn.rx_start_us();
        let cp = link.window();
        assert_eq!(cp.validate(cp.prepare_us), Ok(()));
        assert_eq!(rx.wrapping_sub(cp.prepare_us), 500);
        assert_eq!(rx.wrapping_sub(cp.latest_start_us), 300);
        assert_eq!(
            cp.reservation_end_us
                .wrapping_sub(reference.window().reservation_end_us),
            1_800
        );
        assert_eq!(cp.deadline_us, reference.window().deadline_us);
    }
    assert_eq!(link.window().event, reference.window().event);
    link.advance_one().unwrap();
    assert_eq!(
        link.window().event,
        reference.window().event.wrapping_add(1)
    );
    assert!(link.as_session().is_some());
    assert!(link.as_central().is_none());
}

#[cfg(not(single_link))]
#[test]
fn a_two_slot_table_dispatches_cp_links_by_their_windows() {
    let stops = Rc::new(Cell::new(0));
    let host = RecHost::new(stops);
    let features = host.local_features();
    let mut table = LinkTable::<CpLink<crate::crypto::aes::Aes128>, 2>::new(300);
    let early = table
        .insert(CpLink::central(CentralLink::new(
            params(),
            CONNECT_END,
            0,
            features,
        )))
        .unwrap();
    let late = table
        .insert(CpLink::central(CentralLink::new(
            params(),
            CONNECT_END + 60_000,
            0,
            features,
        )))
        .unwrap();
    assert_eq!((early.slot(), late.slot()), (0, 1));
    let early_window = table.link(early).unwrap().window();
    let late_window = table.link(late).unwrap().window();
    assert!(early_window.prepare_us < late_window.prepare_us);

    let Decision::Run { ticket, .. } = table.select(early_window.prepare_us, FINISH) else {
        panic!("expected the earlier link to run");
    };
    assert_eq!(ticket.id(), early);
    table.begin(ticket, early_window.prepare_us).unwrap();

    // Each slot advances on its own window.
    table.link_mut(early).unwrap().advance_one().unwrap();
    let advanced = table.link(early).unwrap().window();
    assert_eq!(advanced.event, early_window.event.wrapping_add(1));
    assert_eq!(table.link(late).unwrap().window().event, late_window.event);
}

/// Frame header for a peer PDU: LLID, NESN and SN.
fn peer_header(llid: u8, nesn: bool, sn: bool) -> u8 {
    llid | if nesn { 0x04 } else { 0 } | if sn { 0x08 } else { 0 }
}

fn enable_request() -> crate::hci::runner::EnableEncryption {
    crate::hci::runner::EnableEncryption {
        handle: 1,
        rand: [0; 8],
        ediv: 0,
        ltk: [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ],
    }
}

#[test]
fn central_start_procedure_encrypts_the_link_and_carries_data() {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert_eq!(h.host.connections, 1);

    // The Host asks for encryption with the LTK embedded in 0x2019.
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    let mut enc_rsp = std::vec![0x04];
    enc_rsp.extend_from_slice(&SKDS);
    enc_rsp.extend_from_slice(&IVS);
    assert_eq!(h.exchange(3, &enc_rsp), Control::Continue);
    let enc_req = h.radio.sent.last().unwrap().clone();
    assert_eq!(enc_req[0] & 3, 3, "LL control PDU");
    assert_eq!(enc_req[2], 0x03, "LL_ENC_REQ");
    assert_eq!(&enc_req[3..11], &[0; 8], "LESC rand");
    assert_eq!(&enc_req[11..13], &[0, 0], "LESC ediv");
    let skdm: [u8; 8] = enc_req[13..21].try_into().unwrap();
    let ivm: [u8; 4] = enc_req[21..25].try_into().unwrap();

    // Central derives the session key directly from 0x2019 without emitting
    // the Peripheral-only LE LTK Request event (§7.7.65.5 / §7.8.24).
    assert!(h.host.ltk_requests.is_empty());
    assert!(!h.link.encrypted());

    // The Peripheral's plaintext LL_START_ENC_REQ releases the precomputed response.
    h.complete();
    assert_eq!(h.exchange(3, &[0x05]), Control::Continue);
    assert_eq!(h.radio.sent.last().unwrap()[0] & 3, 1, "empty PDU only");
    assert!(!h.link.encrypted());

    // The next event sends the encrypted LL_START_ENC_RSP; the peer answers
    // with its own encrypted response, which arms the session.
    let session = SessionKey::from_parts(&LTK, &skdm, &SKDS, &ivm, &IVS);
    let mut peer = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    peer.enable_tx();
    peer.enable_rx();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let mut plain = [0u8; MAX_PLAINTEXT];
    let len = peer.encrypt(0x03, &[0x06], &mut wire).unwrap();
    let start_rsp = wire[..len].to_vec();

    // A Host ACL queued now is encrypted in the same gap that arms the link.
    let tag = crate::hci::connection::test_tag(0, 1, 9);
    h.host.acl_tx.push_back(queued_data_acl(tag));
    h.complete();
    assert_eq!(h.exchange(3, &start_rsp), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[0] & 3, 3, "encrypted control PDU");
    assert_eq!(sent[1] as usize, len, "ciphertext plus MIC");
    assert_eq!(peer.decrypt(0x03, &sent[2..], &mut plain).unwrap(), 1);
    assert_eq!(plain[0], 0x06);
    assert!(h.link.encrypted());
    assert_eq!(h.link.procedure_deadline_us(), None);
    assert_eq!(h.host.enc_changes, std::vec![(1, 0, 1)]);
    assert_eq!(h.host.sec[SEC_ENC_REQ], 1);
    assert_eq!(h.host.sec[SEC_ENC_RSP], 1);
    assert_eq!(h.host.sec[SEC_LTK_REQUEST], 0);
    assert_eq!(h.host.sec[SEC_LTK_REPLY], 0);
    assert_eq!(h.host.sec[SEC_PREPARED], 1);
    assert_eq!(h.host.sec[SEC_START_REQ], 1);
    assert_eq!(h.host.sec[SEC_START_RSP], 1);
    assert_eq!(h.host.sec[SEC_ENCRYPTED_RX], 1);
    assert_eq!(h.host.sec[SEC_ACTIVE], 1);

    // Host data leaves encrypted and keeps its tag until the peer acks it.
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[0] & 3, 2, "LLID 2 data");
    let n = peer.decrypt(0x02, &sent[2..], &mut plain).unwrap();
    assert_eq!(&plain[..n], &[0xde, 0xad, 0xbe, 0xef]);
    assert_eq!(h.host.acked, std::vec![tag]);
}

#[test]
fn central_start_handles_immediate_start_enc_req_after_enc_rsp() {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    let mut enc_rsp = std::vec![0x04];
    enc_rsp.extend_from_slice(&SKDS);
    enc_rsp.extend_from_slice(&IVS);
    assert_eq!(h.exchange(3, &enc_rsp), Control::Continue);
    let enc_req = h.radio.sent.last().unwrap().clone();
    let skdm: [u8; 8] = enc_req[13..21].try_into().unwrap();
    let ivm: [u8; 4] = enc_req[21..25].try_into().unwrap();

    // The peer sends LL_START_ENC_REQ on the very next event; the Central is
    // already prepared from the 0x2019 LTK and stages LL_START_ENC_RSP in the
    // post-event gap without touching the Host.
    h.complete();
    assert_eq!(h.exchange(3, &[0x05]), Control::Continue);
    assert!(h.host.ltk_requests.is_empty());
    assert!(
        h.radio
            .sent
            .iter()
            .all(|pdu| pdu.len() < 3 || pdu[2] != 0x07),
        "LL_START_ENC_REQ is not answered as unknown"
    );
    assert!(!h.link.encrypted());

    let session = SessionKey::from_parts(&LTK, &skdm, &SKDS, &ivm, &IVS);
    let mut peer = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    peer.enable_tx();
    peer.enable_rx();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let mut plain = [0u8; MAX_PLAINTEXT];
    let len = peer.encrypt(0x03, &[0x06], &mut wire).unwrap();
    let start_rsp = wire[..len].to_vec();

    h.complete();
    assert_eq!(h.exchange(3, &start_rsp), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[0] & 3, 3, "encrypted control PDU");
    assert_eq!(peer.decrypt(0x03, &sent[2..], &mut plain).unwrap(), 1);
    assert_eq!(plain[0], 0x06);
    assert!(h.link.encrypted());
    assert_eq!(h.host.enc_changes, std::vec![(1, 0, 1)]);
    assert_eq!(h.host.sec[SEC_START_REQ], 1);
    assert_eq!(h.host.sec[SEC_START_RSP], 1);
    assert_eq!(h.host.sec[SEC_ACTIVE], 1);
}

#[test]
fn central_start_rejects_before_the_feature_bit() {
    let mut h = CentralHarness::new_at(0);
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert_eq!(h.host.enc_changes, std::vec![(1, 0x11, 0)]);
    assert_eq!(h.host.ltk_requests.len(), 0);
}

#[test]
fn central_schedules_the_host_connection_update() {
    let mut h = CentralHarness::new_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));
    h.complete();
    // The request is taken in this event's gap; nothing is armed yet.
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    // The next event arms and sends it, so the instant counts from here.
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[2], 0x00, "LL_CONNECTION_UPDATE_IND");
    assert_eq!(sent[3], 1, "win size");
    assert_eq!(u16::from_le_bytes([sent[4], sent[5]]), 0, "win offset");
    assert_eq!(u16::from_le_bytes([sent[6], sent[7]]), 0x0018, "interval");
    assert_eq!(u16::from_le_bytes([sent[8], sent[9]]), 0, "latency");
    assert_eq!(u16::from_le_bytes([sent[10], sent[11]]), 0x0190, "timeout");
    assert_eq!(
        u16::from_le_bytes([sent[12], sent[13]]),
        h.link.conn.event_counter().wrapping_add(6),
        "instant counts from the event that carries the PDU"
    );

    assert!(h.host.updates.is_empty());
    for _ in 0..7 {
        h.complete();
        assert_eq!(h.exchange(1, &[]), Control::Continue);
    }
    assert_eq!(h.host.updates, std::vec![(0, 0x0018, 0, 0x0190)]);
    assert_eq!(h.link.conn.params.interval, 0x0018);
}

#[test]
fn central_retries_a_refused_update_completion() {
    let mut h = CentralHarness::new_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    // The HCI layer accepted these parameters but the link rejects the timing
    // (100 ms supervision cannot cover 4 * 30 ms). Both the failure report and
    // its retry are refused, so the completion must be retained.
    let current = (
        0x1f,
        h.link.conn.params.interval,
        h.link.conn.params.latency,
        h.link.conn.params.timeout,
    );
    h.host.update_request = Some((0x0018, 0x0018, 4, 0x000a));
    h.host.update_refusals = 2;
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert!(h.host.updates.is_empty());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert_eq!(h.host.updates, std::vec![current]);
}

fn peer_conn_param_req() -> [u8; 24] {
    let mut req = [0u8; 24];
    req[0] = 0x0f;
    req[1..3].copy_from_slice(&0x0018u16.to_le_bytes());
    req[3..5].copy_from_slice(&0x0028u16.to_le_bytes());
    req[7..9].copy_from_slice(&0x0190u16.to_le_bytes());
    req[9] = 0x10; // 20 ms preferred periodicity: 32 ms fits in 24..40.
    req[10..12].copy_from_slice(&7u16.to_le_bytes());
    req[12..24].fill(0xff);
    req
}

#[test]
fn central_answers_a_peer_parameters_request_with_an_update_ind() {
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    let mut h = CentralHarness::new_with_features_at(0, features);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(3, &peer_conn_param_req()), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[2], 0x00, "LL_CONNECTION_UPDATE_IND, not RSP");
    assert_eq!(sent[3], 1, "win size");
    assert_eq!(u16::from_le_bytes([sent[6], sent[7]]), 0x0020);
    assert_eq!(u16::from_le_bytes([sent[8], sent[9]]), 0);
    assert_eq!(u16::from_le_bytes([sent[10], sent[11]]), 0x0190);
    assert_eq!(
        u16::from_le_bytes([sent[12], sent[13]]),
        h.link.conn.event_counter().wrapping_add(6)
    );
    assert!(h.host.updates.is_empty());

    for _ in 0..7 {
        h.complete();
        assert_eq!(h.exchange(1, &[]), Control::Continue);
    }
    assert_eq!(h.host.updates, std::vec![(0, 0x0020, 0, 0x0190)]);
    assert_eq!(h.link.conn.params.interval, 0x0020);
}

#[test]
fn central_rejects_an_out_of_range_peer_parameters_request() {
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    let mut h = CentralHarness::new_with_features_at(0, features);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    let mut req = peer_conn_param_req();
    req[1..3].copy_from_slice(&5u16.to_le_bytes());
    assert_eq!(h.exchange(3, &req), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(&sent[2..5], &[0x11, 0x0f, 0x1e]);
    assert!(h.host.updates.is_empty());
    assert_eq!(h.link.conn.params.interval, 0x0018);
}

#[test]
fn central_reports_unknown_for_a_peer_parameters_request_without_the_feature() {
    let mut h = CentralHarness::new_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(3, &peer_conn_param_req()), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(&sent[2..4], &[0x07, 0x0f]);
}

#[test]
fn central_rejects_a_peer_parameters_request_while_an_update_is_active() {
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    let mut h = CentralHarness::new_with_features_at(0, features);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(3, &peer_conn_param_req()), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert_eq!(h.radio.sent.last().unwrap()[2], 0x00);

    h.complete();
    assert_eq!(h.exchange(3, &peer_conn_param_req()), Control::Continue);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert_eq!(&h.radio.sent.last().unwrap()[2..5], &[0x11, 0x0f, 0x23]);
}

#[test]
fn central_answers_an_encrypted_peer_parameters_request_with_an_update_ind() {
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ,
        crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
        crate::ll::ctrl::FEATURE_LE_DATA_LENGTH_EXTENSION,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    let mut h = CentralHarness::new_with_features_at(0, features);
    let mut peer = establish_encryption(&mut h);
    h.complete();
    assert!(exchange_plain(&mut h, &mut peer).is_empty());

    let req = peer_conn_param_req();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let len = peer.encrypt(0x03, &req, &mut wire).unwrap();
    let mut frame = std::vec![peer_header(3, !h.tx_sn, h.peer_sn), len as u8];
    frame.extend_from_slice(&wire[..len]);
    h.complete();
    h.radio.windows.clear();
    h.radio.push(FakeRadio::frame(frame));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(), Control::Continue);
    h.tx_sn = !h.tx_sn;
    h.peer_sn = !h.peer_sn;

    h.complete();
    let plain = exchange_plain(&mut h, &mut peer);
    assert_eq!(plain[0], 0x00, "encrypted LL_CONNECTION_UPDATE_IND");
    assert_eq!(u16::from_le_bytes([plain[4], plain[5]]), 0x0020);
    assert_eq!(u16::from_le_bytes([plain[6], plain[7]]), 0);
    assert_eq!(u16::from_le_bytes([plain[8], plain[9]]), 0x0190);
    assert_eq!(
        u16::from_le_bytes([plain[10], plain[11]]),
        h.link.conn.event_counter().wrapping_add(6)
    );
}

/// Stop just before the Central queues its encrypted LL_START_ENC_RSP.
fn central_ready_for_start_rsp(h: &mut CentralHarness) -> Encryption<Aes128> {
    const LTK: [u8; 16] = [
        0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e,
        0x0f,
    ];
    const SKDS: [u8; 8] = [0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f];
    const IVS: [u8; 4] = [0x55, 0x66, 0x77, 0x88];

    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let initial_deadline = h.link.procedure_deadline_us().unwrap();
    h.complete();
    let mut enc_rsp = std::vec![0x04];
    enc_rsp.extend_from_slice(&SKDS);
    enc_rsp.extend_from_slice(&IVS);
    assert_eq!(h.exchange(3, &enc_rsp), Control::Continue);
    let enc_req = h.radio.sent.last().unwrap().clone();
    let skdm: [u8; 8] = enc_req[13..21].try_into().unwrap();
    let ivm: [u8; 4] = enc_req[21..25].try_into().unwrap();
    h.complete();
    assert_eq!(h.exchange(3, &[0x05]), Control::Continue);
    assert_eq!(h.link.procedure_deadline_us(), Some(initial_deadline));

    let session = SessionKey::from_parts(&LTK, &skdm, &SKDS, &ivm, &IVS);
    let mut peer = Encryption::new(
        session.clone(),
        EncRole::Peripheral,
        Aes128::new(session.key()),
    );
    peer.enable_tx();
    peer.enable_rx();
    peer
}

/// Complete the start procedure and hand back the peer cipher.
fn establish_encryption(h: &mut CentralHarness) -> Encryption<Aes128> {
    let mut peer = central_ready_for_start_rsp(h);
    let mut wire = [0u8; MAX_ENCRYPTED];
    let len = peer.encrypt(0x03, &[0x06], &mut wire).unwrap();
    let start_rsp = wire[..len].to_vec();
    h.complete();
    assert_eq!(h.exchange(3, &start_rsp), Control::Continue);
    // The link's encrypted response burns peer RX counter 0.
    let sent = h.radio.sent.last().unwrap().clone();
    let mut plain = [0u8; MAX_PLAINTEXT];
    assert_eq!(peer.decrypt(sent[0], &sent[2..], &mut plain).unwrap(), 1);
    assert_eq!(plain[0], 0x06);
    assert!(h.link.encrypted());
    peer
}

/// Advance to the gap before the next event: services run there, and the
/// event itself follows in the same pass.
fn arm_before_event(h: &mut CentralHarness) {
    h.link.advance_one().unwrap();
    h.advance_to(h.prepare().wrapping_sub(5_000));
}

/// Step one encrypted event and decode the PDU the link sent with it. Empty
/// PDUs carry no MIC and do not consume the RX counter.
fn exchange_plain(h: &mut CentralHarness, peer: &mut Encryption<Aes128>) -> std::vec::Vec<u8> {
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    if sent[1] == 0 {
        return std::vec::Vec::new();
    }
    let mut plain = [0u8; MAX_PLAINTEXT];
    let n = peer.decrypt(sent[0], &sent[2..], &mut plain).unwrap();
    plain[..n].to_vec()
}

#[test]
fn central_encrypted_update_keeps_six_events_from_the_pre_event_pass() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = establish_encryption(&mut h);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));

    // Take the request in a gap, where the staging pass already ran.
    h.complete();
    assert!(exchange_plain(&mut h, &mut peer).is_empty());

    // Pre-event pass: the update is encrypted and staged for this event.
    arm_before_event(&mut h);
    assert_eq!(h.step(), Control::Continue);

    h.advance_to(h.prepare());
    let plain = exchange_plain(&mut h, &mut peer);
    assert_eq!(plain[0], 0x00, "LL_CONNECTION_UPDATE_IND");
    let instant = u16::from_le_bytes([plain[10], plain[11]]);
    assert_eq!(
        instant,
        h.link.conn.event_counter().wrapping_add(6),
        "six events from the sending event"
    );
}

#[test]
fn central_encrypted_update_staged_after_the_event_still_keeps_six() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = establish_encryption(&mut h);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));

    // This event's body sends an empty PDU; the gap takes the request.
    h.complete();
    assert!(exchange_plain(&mut h, &mut peer).is_empty());
    // The next gap stages it, knowing the PDU waits for the next event.
    h.complete();
    assert!(exchange_plain(&mut h, &mut peer).is_empty());
    h.complete();
    let plain = exchange_plain(&mut h, &mut peer);
    assert_eq!(plain[0], 0x00, "LL_CONNECTION_UPDATE_IND");
    let instant = u16::from_le_bytes([plain[10], plain[11]]);
    assert_eq!(
        instant,
        h.link.conn.event_counter().wrapping_add(6),
        "a PDU staged after the event is stamped for the next one"
    );
}

#[test]
fn central_update_and_dle_request_share_a_pass_without_loss() {
    let mut h = CentralHarness::new_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    h.host.length_requests.push_back((27, 1_000));
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));
    h.complete();
    // This event's body predates both requests; the gap takes them.
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.complete();
    // The length request owns this event; the update waits, still armed for
    // the event that carries it.
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[2], 0x14, "LL_LENGTH_REQ");
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(sent[2], 0x00, "LL_CONNECTION_UPDATE_IND");
    assert_eq!(
        u16::from_le_bytes([sent[12], sent[13]]),
        h.link.conn.event_counter().wrapping_add(6)
    );
}

#[test]
fn central_peer_reject_reports_failure_without_encrypting() {
    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    // LL_REJECT_IND with PIN or Key Missing.
    h.complete();
    assert_eq!(h.exchange(3, &[0x0d, 0x06]), Control::Continue);
    assert_eq!(h.host.enc_changes, std::vec![(1, 0x06, 0)]);
    assert_eq!(h.link.procedure_deadline_us(), None);
    assert!(!h.link.encrypted());
}

#[test]
fn central_answers_a_peer_terminate_with_an_empty_pdu_and_closes() {
    let mut h = CentralHarness::new_at(0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);

    // LL_TERMINATE_IND (0x02, reason) acknowledging our previous PDU.
    h.complete();
    h.radio
        .push(FakeRadio::frame(std::vec![0x0b, 2, 0x02, 0x13]));
    assert_eq!(h.step(), Control::Closed(0x13));
    assert_eq!(
        h.radio.sent.last().unwrap(),
        &std::vec![0x01, 0x00],
        "empty PDU acknowledges the peer's terminate"
    );
    assert_eq!(h.host.closes, std::vec![0x13]);
}

#[test]
fn central_encrypted_terminate_closes_on_the_next_ack() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = establish_encryption(&mut h);
    // Acknowledge the empty PDU left outstanding by the start procedure.
    h.complete();
    assert!(exchange_plain(&mut h, &mut peer).is_empty());

    // The Peripheral's encrypted LL_TERMINATE_IND arrives after this event's
    // TX, so the deferred path cannot ACK it in the same event.
    let mut wire = [0u8; MAX_ENCRYPTED];
    let len = peer.encrypt(0x03, &[0x02, 0x13], &mut wire).unwrap();
    let mut frame = std::vec![peer_header(3, !h.tx_sn, h.peer_sn), len as u8];
    frame.extend_from_slice(&wire[..len]);
    h.complete();
    h.radio.windows.clear();
    h.radio.push(FakeRadio::frame(frame.clone()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(), Control::Continue);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 0);

    // The Peripheral has closed and sends nothing; the first fresh TX still
    // carries the ACK and closes the link with the peer's reason.
    h.complete();
    h.radio.windows.clear();
    assert_eq!(h.step(), Control::Closed(0x13));
    assert_eq!(h.host.closes, std::vec![0x13]);
    assert_eq!(h.host.stats[STAT_TERMINATED_ACK], 1);
}

#[test]
fn central_host_disconnect_outranks_a_protocol_failure_until_the_pdu_is_built() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let _peer = establish_encryption(&mut h);
    h.link.request_terminate(0x1e, 0);
    h.host
        .radio_requests
        .push_back(RadioRequest::Disconnect { reason: 0x14 });

    // The accepted Disconnect is ranked first: its reason is the one built.
    assert!(central::prefetch_encrypted(&mut h.host, &mut h.link).is_none());
    assert_eq!(
        h.link.terminate_state(),
        (None, Some(0x16), Some(0x14)),
        "Host reason on air, 0x16 to the Host"
    );
    assert_eq!(h.host.commits, 1);
}

#[test]
fn central_encrypted_protocol_failure_keeps_its_own_report_once_built() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let _peer = establish_encryption(&mut h);
    h.link.request_terminate(0x1e, 0);
    assert!(central::prefetch_encrypted(&mut h.host, &mut h.link).is_none());
    assert_eq!(h.link.terminate_state(), (None, None, Some(0x1e)));
    assert_eq!(h.host.commits, 1, "the HCI layer was told it is fixed");

    // A Disconnect that slipped past the HCI check cannot relabel the link:
    // the air reason stays 0x1e, so the local report must stay 0x1e too.
    h.link.request_host_terminate(0x14, 0);
    assert_eq!(h.link.terminate_state(), (None, None, Some(0x1e)));
}

#[test]
fn central_terminate_fixed_in_the_first_event_is_committed_after_publish() {
    let mut h = CentralHarness::new_at(0);
    h.link.request_host_terminate(0x14, 0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    assert_eq!(h.host.connections, 1);
    assert_eq!(&h.radio.sent[0][2..], &[0x02, 0x14], "Host reason on air");
    // The terminate was queued before the first reply published the link.
    assert_eq!(h.host.live_commits, 1);
}

#[test]
fn central_unacknowledged_terminate_closes_with_0x22_after_the_budget() {
    let mut h = CentralHarness::new_at(0);
    h.link.request_host_terminate(0x14, 0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    let end = h.link.termination_deadline_us().expect("T_terminate runs");
    let cap = h.clock.now();

    let late = end.wrapping_sub(h.clock.now()).wrapping_add(1);
    h.clock.advance(late);
    assert_eq!(h.step_budget(cap), Control::Closed(0x22));
    assert_eq!(h.host.closes, std::vec![0x22]);
}

#[test]
fn central_table_deadline_stays_on_an_unacknowledged_terminate_after_a_valid_packet() {
    use crate::ll::sched::ScheduledLink;
    let mut h = CentralHarness::new_at(0);
    h.link.request_host_terminate(0x14, 0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    let end = h.link.termination_deadline_us().expect("T_terminate runs");

    // A later valid packet without an ACK pushes supervision past T_terminate.
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    let window = h.link.window();
    assert_eq!(window.deadline_cause, CloseCause::Termination);
    assert_eq!(window.deadline_us, end);
    assert_eq!(window.deadline_reason, 0x22);

    h.clock.advance(end.wrapping_sub(h.clock.now()));
    let expiry = h
        .link
        .expiry(h.clock.now())
        .expect("expires at the deadline");
    assert_eq!(
        (expiry.cause, expiry.reason),
        (CloseCause::Termination, 0x22)
    );
}

#[test]
fn central_supervision_timeout_that_runs_out_first_keeps_0x08() {
    use crate::ll::sched::ScheduledLink;
    let mut h = CentralHarness::new_at(0);
    h.link.request_host_terminate(0x14, 0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    let end = h.link.termination_deadline_us().expect("T_terminate runs");

    // The terminate was queued after the last valid packet and the peer went
    // silent: supervision runs out one microsecond before T_terminate does.
    let timeout_us = u32::from(h.link.conn.params.timeout) * 10_000;
    let base = end.wrapping_sub(timeout_us).wrapping_sub(1);
    assert!(h.link.conn.on_rx(base, 0, true));
    let supervision = end.wrapping_sub(1);
    assert_eq!(h.link.conn.supervision_deadline_us(), supervision);
    let window = h.link.window();
    assert_eq!(window.deadline_cause, CloseCause::SupervisionTimeout);
    assert_eq!(window.deadline_us, supervision);
    assert_eq!(window.deadline_reason, 0x08);

    h.clock
        .advance(end.wrapping_sub(h.clock.now()).wrapping_add(10));
    assert_eq!(h.step_budget(h.clock.now()), Control::Closed(0x08));
    assert_eq!(h.host.closes, std::vec![0x08]);
}

#[test]
fn central_slot_boundary_is_not_stretched_by_a_running_t_terminate() {
    let mut h = CentralHarness::new_at(0);
    h.link.request_host_terminate(0x14, 0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(false, false)));
    assert_eq!(h.event(), EventEnd::Continue);
    assert!(h.link.termination_deadline_us().is_some());

    let slot_end = h.clock.now();
    // SAFETY: FakeRadio never touches memory after stop; buffers outlive the call.
    let control = unsafe {
        central::step(
            &mut h.link,
            &mut h.host,
            &mut h.radio,
            &h.clock,
            &mut h.rx,
            &mut h.tx,
            slot_end,
        )
    };
    assert_eq!(control, Control::Finish);
    assert!(h.host.closes.is_empty());
}

#[test]
fn central_without_the_encryption_bit_answers_ll_enc_req_with_unknown_rsp() {
    let mut h = CentralHarness::new_at(0);
    h.advance_to(h.prepare());
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);

    // LL_ENC_REQ arrives; the engine must not fake LL_ENC_RSP.
    h.complete();
    let mut req = std::vec![0x0b, 23, 0x03];
    req.extend_from_slice(&[0x11; 22]);
    h.radio.push(FakeRadio::frame(req));
    assert_eq!(h.step(), Control::Continue);

    h.complete();
    h.radio.push(FakeRadio::frame(empty_with(true, false)));
    assert_eq!(h.step(), Control::Continue);
    let sent = h.radio.sent.last().unwrap();
    assert_eq!(&sent[2..4], &[0x07, 0x03], "LL_UNKNOWN_RSP for 0x03");
    assert!(h.host.closes.is_empty());
}

#[cfg(not(single_link))]
#[test]
fn a_two_slot_table_dispatches_one_peripheral_and_one_central() {
    let stops = Rc::new(Cell::new(0));
    let host = RecHost::new(stops);
    let features = host.local_features();
    type Table = LinkTable<CpLink<crate::crypto::aes::Aes128>, 2>;
    let mut storage = core::mem::MaybeUninit::<Table>::uninit();
    // SAFETY: the fixture owns the complete slot, as in the static RF task.
    let table = unsafe {
        Table::new_in_place(storage.as_mut_ptr(), 300);
        storage.assume_init_mut()
    };
    assert!(table.is_empty());
    let peripheral = table
        .insert(CpLink::peripheral(Session::new(
            params(),
            false,
            CONNECT_END,
            0,
            [0x11; 12],
            features,
        )))
        .unwrap();
    let central = table
        .insert(CpLink::central(CentralLink::new(
            params(),
            CONNECT_END + 60_000,
            0,
            features,
        )))
        .unwrap();
    assert_eq!((peripheral.slot(), central.slot()), (0, 1));
    assert!(table.link(peripheral).unwrap().as_session().is_some());
    assert!(table.link(central).unwrap().as_central().is_some());

    let early = table.link(peripheral).unwrap().window();
    let late = table.link(central).unwrap().window();
    assert!(early.prepare_us < late.prepare_us);
    let Decision::Run { ticket, .. } = table.select(early.prepare_us, FINISH) else {
        panic!("expected the peripheral to run first");
    };
    assert_eq!(ticket.id(), peripheral);
    table.begin(ticket, early.prepare_us).unwrap();
    table
        .complete(
            ticket,
            EventOutcome::Done {
                consumed_event: true,
                idle_at_us: early.prepare_us,
            },
        )
        .unwrap();
    let advanced = table.link(peripheral).unwrap().window();
    assert_eq!(advanced.event, early.event.wrapping_add(1));
    assert_eq!(table.link(central).unwrap().window().event, late.event);
}

#[test]
fn phy_request_leaves_once_and_switches_the_radio_at_the_instant() {
    let features = crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_2M_PHY]);
    let mut h = Harness::new_with_features(features);

    // Establish on 1M.
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.conn.established());

    // The Host asks for 2M. The request waits in the control slot even though
    // our empty response is still outstanding.
    h.host.phy_requests.push_back((2, 2));
    service_phy(&mut h.host, &mut h.session);
    assert_eq!(h.session.control.phy_req_tx, 1);
    assert!(h.session.pending_control.is_some());

    // The peer acknowledges; LL_PHY_REQ leaves with that event.
    h.radio.push(FakeRadio::frame(empty_with(true, true)));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(
        h.radio.sent.last().map(|p| &p[2..]),
        Some(&[0x16, 2, 2][..]),
        "LL_PHY_REQ"
    );

    // LL_PHY_RSP is parsed after the response window and leaves the request
    // waiting for the Central's IND. The header acks our REQ (NESN 1, SN 0).
    h.radio
        .push(FakeRadio::frame(std::vec![0x07, 3, 0x17, 2, 2]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    let now = h.clock.now_us();
    service_control(&mut h.host, &mut h.session, now);
    assert_eq!(h.session.control.phy_rsp_rx, 1);
    assert_eq!(h.host.phy_events, std::vec![], "not complete yet");

    // The Central's IND applies six events later, not in its own event.
    let instant = h.session.conn.event_counter() + 6;
    let [lo, hi] = instant.to_le_bytes();
    h.radio
        .push(FakeRadio::frame(std::vec![0x0f, 5, 0x18, 2, 2, lo, hi]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.control.phy_update_rx, 1);
    assert_eq!(
        h.radio.phys.last(),
        Some(&(PhyMode::Rate1m, PhyMode::Rate1m)),
        "still 1M before the Instant"
    );

    for _ in 0..6 {
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
    }

    assert_eq!(
        h.radio.phys.last(),
        Some(&(PhyMode::Rate2m, PhyMode::Rate2m))
    );
    assert_eq!(h.host.phy_events, std::vec![(0, 2, 2)], "one completion");
    assert_eq!(h.session.control.phy_changes, 1);
}

#[test]
fn phy_request_is_ended_when_the_feature_bit_is_off() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert!(h.session.conn.established());

    h.host.phy_requests.push_back((2, 2));
    service_phy(&mut h.host, &mut h.session);
    assert!(h.session.pending_control.is_none(), "no LL_PHY_REQ");
    assert_eq!(h.session.control.phy_req_tx, 0);
    assert_eq!(h.host.phy_events, std::vec![(0x11, 1, 1)]);
}

#[test]
fn set_phy_prefs_seeds_the_link_preferences() {
    let features = crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_2M_PHY]);
    let mut h = Harness::new_with_features(features);
    // LE Set Default PHY seeds each new link before it runs; the responder
    // path (LL_PHY_RSP) then carries these masks.
    h.session.set_phy_prefs(1, 1);
    assert_eq!(
        (h.session.control.phy_pref_tx, h.session.control.phy_pref_rx),
        (1, 1)
    );
    // Out-of-range bits are masked, not stored raw.
    h.session.set_phy_prefs(0x07, 0x05);
    assert_eq!(
        (h.session.control.phy_pref_tx, h.session.control.phy_pref_rx),
        (3, 1)
    );
}

#[test]
fn host_update_starts_the_connection_parameters_request() {
    let features = crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ,
        crate::ll::ctrl::FEATURE_LE_CSA2,
    ]);
    let mut h = Harness::new_with_features(features);
    h.session.conn.on_rx_anchor(CONNECT_END + 200, 2);
    h.session.control.peer_features = Some(features);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));

    assert_eq!(service_update(&mut h.host, &mut h.session, 1_000), None);
    // Only the Central may send LL_CONNECTION_UPDATE_IND.
    assert!(h.session.update_instant.is_none());
    let pdu = h
        .session
        .pending_control
        .take()
        .expect("parameter request queued");
    let bytes = pdu.as_bytes();
    assert_eq!(bytes.len(), 24);
    assert_eq!(bytes[0], 0x0f, "LL_CONNECTION_PARAM_REQ");
    assert_eq!(u16::from_le_bytes([bytes[1], bytes[2]]), 0x0018);
    assert_eq!(u16::from_le_bytes([bytes[3], bytes[4]]), 0x0028);
    assert_eq!(u16::from_le_bytes([bytes[5], bytes[6]]), 0);
    assert_eq!(u16::from_le_bytes([bytes[7], bytes[8]]), 0x0190);
    assert_eq!(bytes[9], 0, "no preferred periodicity");
    // Unused anchor offsets stay 0xFFFF.
    assert!(bytes[12..24].chunks_exact(2).all(|o| o == [0xff, 0xff]));
}

#[test]
fn host_update_without_the_peer_feature_completes_unsupported() {
    let features =
        crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ]);
    let mut h = Harness::new_with_features(features);
    h.session.conn.on_rx_anchor(CONNECT_END + 200, 2);
    // The Central's feature set lacks the procedure.
    h.session.control.peer_features = Some([0; 8]);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));

    assert_eq!(service_update(&mut h.host, &mut h.session, 1_000), None);
    assert!(h.session.pending_control.is_none());
    assert!(h.session.update_instant.is_none());
    let p = h.session.conn.params;
    assert_eq!(
        h.session.update_report,
        Some((0x1a, p.interval, p.latency, p.timeout))
    );
}

#[test]
fn a_rejected_parameters_request_completes_with_the_ll_reason() {
    let features =
        crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ]);
    let mut h = Harness::new_with_features(features);
    h.session.conn.on_rx_anchor(CONNECT_END + 200, 2);
    h.session.control.peer_features = Some(features);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));
    assert_eq!(service_update(&mut h.host, &mut h.session, 1_000), None);
    let _ = h.session.pending_control.take();

    // The Central rejects LL_CONNECTION_PARAM_REQ with 0x3B.
    let action = h
        .session
        .control
        .on_pdu(&mut h.session.conn, &[0x11, 0x0f, 0x3b], LOCAL_VERSION)
        .unwrap();
    assert_eq!(action, ControlAction::None);
    assert_eq!(service_update(&mut h.host, &mut h.session, 2_000), None);
    let p = h.session.conn.params;
    assert_eq!(
        h.session.update_report,
        Some((0x3b, p.interval, p.latency, p.timeout))
    );
}

#[test]
fn a_silent_central_times_out_the_parameters_request() {
    let features =
        crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ]);
    let mut h = Harness::new_with_features(features);
    h.session.conn.on_rx_anchor(CONNECT_END + 200, 2);
    h.session.control.peer_features = Some(features);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));
    assert_eq!(service_update(&mut h.host, &mut h.session, 1_000), None);
    let _ = h.session.pending_control.take();

    assert_eq!(
        service_update(&mut h.host, &mut h.session, 30_001_000),
        None
    );
    let p = h.session.conn.params;
    assert_eq!(
        h.session.update_report,
        Some((0x1f, p.interval, p.latency, p.timeout))
    );
    assert!(!h.session.control.conn_param_busy());
}

#[test]
fn a_second_host_update_during_the_procedure_is_disallowed() {
    let features =
        crate::ll::ctrl::feature_bits(&[crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ]);
    let mut h = Harness::new_with_features(features);
    h.session.conn.on_rx_anchor(CONNECT_END + 200, 2);
    h.session.control.peer_features = Some(features);
    h.host.update_request = Some((0x0018, 0x0028, 0, 0x0190));
    assert_eq!(service_update(&mut h.host, &mut h.session, 1_000), None);
    let _ = h.session.pending_control.take();

    h.host.update_request = Some((0x0024, 0x0024, 0, 0x0190));
    assert_eq!(service_update(&mut h.host, &mut h.session, 2_000), None);
    let p = h.session.conn.params;
    assert_eq!(
        h.session.update_report,
        Some((0x0c, p.interval, p.latency, p.timeout))
    );
}

#[cfg(control_fifo_2)]
#[test]
fn second_control_pdu_queues_without_backpressure() {
    let mut h = Harness::new();
    let first = ControlPdu::unknown(0xfe);
    let second = ControlPdu::unknown(0xfd);
    h.session.push_control(first);
    assert!(h.session.has_control_room());
    h.session.push_control(second);
    assert!(!h.session.has_control_room());

    assert_eq!(
        h.session.pop_control().unwrap().as_bytes(),
        first.as_bytes()
    );
    assert!(h.session.has_control_room());
    assert_eq!(
        h.session.pop_control().unwrap().as_bytes(),
        second.as_bytes()
    );
    assert!(h.session.pop_control().is_none());
}

#[test]
fn deferrable_control_guards_past_and_blocked_instants() {
    let counter = 100u16;
    let make_conn_update = |instant: u16| {
        let mut pdu = [0u8; 12];
        pdu[0] = 0x00;
        pdu[10..12].copy_from_slice(&instant.to_le_bytes());
        pdu
    };
    let conn_update_future = make_conn_update(counter.wrapping_add(2));
    assert!(super::deferrable_control(
        &conn_update_future,
        counter,
        true
    ));
    assert!(!super::deferrable_control(
        &conn_update_future,
        counter,
        false
    ));
    assert!(!super::deferrable_control(
        &make_conn_update(counter.wrapping_add(1)),
        counter,
        true
    ));
    assert!(!super::deferrable_control(
        &make_conn_update(counter.wrapping_sub(1)),
        counter,
        true
    ));
    assert!(super::deferrable_control(
        &make_conn_update(counter.wrapping_add(0x7ffe)),
        counter,
        true
    ));
    assert!(!super::deferrable_control(
        &make_conn_update(counter.wrapping_add(0x7fff)),
        counter,
        true
    ));

    let mut chan_map = [0u8; 8];
    chan_map[0] = 0x01;
    chan_map[6..8].copy_from_slice(&counter.wrapping_add(2).to_le_bytes());
    assert!(super::deferrable_control(&chan_map, counter, true));
    assert!(!super::deferrable_control(&chan_map, counter, false));
    chan_map[6..8].copy_from_slice(&counter.wrapping_sub(2).to_le_bytes());
    assert!(!super::deferrable_control(&chan_map, counter, true));
    chan_map[6..8].copy_from_slice(&counter.wrapping_add(0x7ffe).to_le_bytes());
    assert!(super::deferrable_control(&chan_map, counter, true));
    chan_map[6..8].copy_from_slice(&counter.wrapping_add(0x7fff).to_le_bytes());
    assert!(!super::deferrable_control(&chan_map, counter, true));
}

#[test]
fn review92_update_reaches_host() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 0, 0, 32, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    for _ in 0..200 {
        assert_eq!(h.step(FINISH), Control::Continue);
        if h.session.conn.event_counter() >= 7 {
            break;
        }
    }
    assert!(h.session.conn.event_counter() >= 7);
    assert_eq!(h.session.conn.params.interval, 32);
    assert_eq!(h.host.updates, std::vec![(0, 32, 0, 200)]);
}

#[test]
fn review92_invalid_map_instant() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(std::vec![
        3, 8, 1, 3, 0, 0, 0, 0, 255, 127
    ]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.conn.event_counter(), 1);
    let now = h.clock.now();
    let _ = service_control(&mut h.host, &mut h.session, now);
    assert_eq!(
        h.session.terminate_requested.or(h.session.terminating),
        Some(0x28)
    );
}

#[test]
fn deferred_connection_update_commits_when_event_skipped() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 0, 0, 32, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.conn.event_counter(), 1);
    assert_eq!(h.session.update_instant, Some((6, true)));

    // Jump the clock across Instant 6 so `step_inner`'s missed-event catch-up
    // advances over the update Instant without running `run_event`.
    let jump = h.session.conn.rx_start_us().wrapping_add(6 * 30_000);
    h.clock.now.set(jump);
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(jump.wrapping_add(100_000)), Control::Continue);
    assert!(h.session.conn.event_counter() >= 7);
    assert_eq!(h.session.conn.params.interval, 32);
    assert_eq!(h.host.updates, std::vec![(0, 32, 0, 200)]);
}

#[test]
fn control_queue_full_backpressures_update_without_losing_pending_reply() {
    let mut h = Harness::new();
    while h.session.has_control_room() {
        h.session.push_control(ControlPdu::unknown(0xfe));
    }
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 0, 0, 32, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.host.stats[31], 1);
    assert!(h.session.update_instant.is_none());
    assert_eq!(&h.radio.sent[0][2..], &[0x07, 0xfe]);
}

#[test]
fn connection_update_at_current_instant_notifies_host_immediately() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 0, 0, 32, 0, 0, 0, 200, 0, 0, 0
    ]));
    h.radio.push(FakeRadio::missed());
    for _ in 0..200 {
        assert_eq!(h.step(FINISH), Control::Continue);
        if h.session.conn.event_counter() >= 1 && !h.host.updates.is_empty() {
            break;
        }
    }
    assert!(h.session.conn.event_counter() >= 1);
    assert_eq!(h.session.conn.params.interval, 32);
    assert!(h.session.update_instant.is_none());
    assert_eq!(h.host.updates, std::vec![(0, 32, 0, 200)]);
}

#[test]
fn anchor_point_move_does_not_notify_host() {
    let mut h = Harness::new();
    h.session.control.local_features[0] |= 1 << crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ;
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 2, 0, 24, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.update_instant, Some((6, false)));

    // Overlapping Host update must be blocked until the silent anchor move's Instant lands.
    h.host.update_request = Some((24, 40, 0, 200));
    let now = h.clock.now();
    assert_eq!(
        super::service_update(&mut h.host, &mut h.session, now),
        None
    );
    assert!(!h.session.control.conn_param_busy());

    for _ in 0..200 {
        assert_eq!(h.step(FINISH), Control::Continue);
        if h.session.conn.event_counter() >= 7 {
            break;
        }
    }
    assert!(h.session.conn.event_counter() >= 7);
    assert_eq!(h.session.conn.params.interval, 24);
    assert!(h.session.update_instant.is_none());
    assert!(h.host.updates.is_empty());
}

#[test]
fn host_initiated_unchanged_connection_update_still_notifies_host() {
    let mut h = Harness::new();
    h.session.control.local_features[0] |= 1 << crate::ll::ctrl::FEATURE_LE_CONNECTION_PARAM_REQ;
    h.session
        .control
        .start_conn_param_request(
            crate::ll::ctrl::ConnParamParams {
                interval_min: 24,
                interval_max: 40,
                latency: 0,
                timeout: 200,
            },
            h.clock.now(),
        )
        .unwrap();
    assert!(h.session.control.conn_param_busy());

    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 2, 0, 24, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    for _ in 0..200 {
        assert_eq!(h.step(FINISH), Control::Continue);
        if h.session.conn.event_counter() >= 7 && !h.host.updates.is_empty() {
            break;
        }
    }
    assert!(h.session.conn.event_counter() >= 7);
    assert_eq!(h.session.conn.params.interval, 24);
    assert!(h.session.update_instant.is_none());
    assert_eq!(h.host.updates, std::vec![(0, 24, 0, 200)]);
}

#[test]
fn skipped_update_instant_after_supervision_expiry_does_not_notify_host() {
    let mut h = Harness::new();
    h.radio.push(FakeRadio::frame(std::vec![
        3, 12, 0, 1, 0, 0, 32, 0, 0, 0, 200, 0, 6, 0
    ]));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.update_instant, Some((6, true)));

    // Jump past both supervision timeout (200 * 10 ms = 2s) and Instant 6.
    let expired = h
        .session
        .conn
        .supervision_deadline_us()
        .wrapping_add(100_000);
    h.clock.now.set(expired);
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.step(expired.wrapping_add(100_000)), Control::Closed(0x08));
    assert!(h.host.updates.is_empty());
}

#[test]
fn unwritten_tx_acl_slot_leaves_pending_host_inactive() {
    struct NoopTxHost(RecHost);
    impl LinkHost for NoopTxHost {
        type Aes = crate::crypto::aes::Aes128;
        fn local_features(&self) -> [u8; 8] {
            self.0.local_features()
        }
        fn new_aes(&mut self, key: &[u8; 16]) -> Self::Aes {
            self.0.new_aes(key)
        }
        fn fill_random(&mut self, out: &mut [u8]) {
            self.0.fill_random(out);
        }
        fn take_encryption_request(&mut self) -> Option<crate::hci::runner::EnableEncryption> {
            self.0.take_encryption_request()
        }
        fn take_connection_update(&mut self) -> Option<(u16, u16, u16, u16)> {
            self.0.take_connection_update()
        }
        fn stat_inc(&mut self, slot: usize) {
            self.0.stat_inc(slot);
        }
        fn stat_put(&mut self, slot: usize, value: u32) {
            self.0.stat_put(slot, value);
        }
        fn stat_get(&self, slot: usize) -> u32 {
            self.0.stat_get(slot)
        }
        fn sec_inc(&mut self, slot: usize) {
            self.0.sec_inc(slot);
        }
        fn sec_put(&mut self, slot: usize, value: u32) {
            self.0.sec_put(slot, value);
        }
        fn sec_error(&mut self, reason: u8) {
            self.0.sec_error(reason);
        }
        fn trace(&mut self, n: u32, k: u32, e: u16, c: u8, h: u8, l: u8, a: u32, b: u32) {
            self.0.trace(n, k, e, c, h, l, a, b);
        }
        fn diag_acl_raw(&mut self, llid: u8, payload: &[u8], ciphertext: bool) {
            self.0.diag_acl_raw(llid, payload, ciphertext);
        }
        fn diag_acl_plain(&mut self, llid: u8, payload: &[u8]) {
            self.0.diag_acl_plain(llid, payload);
        }
        fn diag_control_opcode(&mut self, opcode: u8) {
            self.0.diag_control_opcode(opcode);
        }
        fn note_bad_pdu(&mut self, header: u8, len: usize) {
            self.0.note_bad_pdu(header, len);
        }
        fn note_rx_frame(&mut self, len: usize) {
            self.0.note_rx_frame(len);
        }
        fn note_rx_oversize(&mut self) {
            self.0.note_rx_oversize();
        }
        fn note_start_req_queued(&mut self) {
            self.0.note_start_req_queued();
        }
        fn note_start_rsp_queued(&mut self) {
            self.0.note_start_rsp_queued();
        }
        fn diag_skipped_event(&mut self) {
            self.0.diag_skipped_event();
        }
        fn can_receive_acl(&mut self, llid: u8, len: usize) -> bool {
            self.0.can_receive_acl(llid, len)
        }
        fn receive_acl(&mut self, llid: u8, payload: &[u8]) -> bool {
            self.0.receive_acl(llid, payload)
        }
        fn take_tx_acl(&mut self) -> Option<TxAcl> {
            None
        }
        fn take_tx_acl_into(&mut self, _out: &mut crate::hci::connection::TxAclSlot<'_>) {
            // Intentionally leave `out` unwritten.
        }
        fn ack_tx(&mut self, tag: crate::hci::connection::TxTag) -> bool {
            self.0.ack_tx(tag)
        }
        fn is_connected(&self) -> bool {
            self.0.is_connected()
        }
        fn publish_connection(&mut self, info: &mut ConnectionInfo) -> bool {
            self.0.publish_connection(info)
        }
        fn disable_adv(&mut self) {
            self.0.disable_adv();
        }
        fn connection_closed(&mut self, reason: u8) {
            self.0.connection_closed(reason);
        }
        fn encryption_change(&mut self, handle: u16, status: u8, enabled: u8) {
            self.0.encryption_change(handle, status, enabled);
        }
        fn connection_updated(&mut self, s: u8, i: u16, l: u16, t: u16) -> bool {
            self.0.connection_updated(s, i, l, t)
        }
        fn data_length_change(&mut self, tx_o: u16, tx_t: u16, rx_o: u16, rx_t: u16) -> bool {
            self.0.data_length_change(tx_o, tx_t, rx_o, rx_t)
        }
        fn take_data_length_request(&mut self) -> Option<(u16, u16)> {
            self.0.take_data_length_request()
        }
        fn take_phy_request(&mut self) -> Option<(u8, u8)> {
            self.0.take_phy_request()
        }
        fn take_radio_request(&mut self) -> Option<crate::hci::connection::RadioRequest> {
            self.0.take_radio_request()
        }
        fn publish_x1(&mut self, snapshot: &X1Snapshot) {
            self.0.publish_x1(snapshot);
        }
        fn idle_gap(&mut self, deadline: u32, until: u32) {
            self.0.idle_gap(deadline, until);
        }
        fn after_close(&mut self) {
            self.0.after_close();
        }
        fn on_reset(&mut self) {
            self.0.on_reset();
        }
        fn on_disconnect_request(&mut self, reason: u8) {
            self.0.on_disconnect_request(reason);
        }
        fn take_ltk_reply(&mut self) -> Option<crate::hci::runner::LtkReply> {
            self.0.take_ltk_reply()
        }
        fn push_ltk_request(&mut self, rand: [u8; 8], ediv: u16) -> bool {
            self.0.push_ltk_request(rand, ediv)
        }
        fn pre_iteration(&mut self) {
            self.0.pre_iteration();
        }
    }

    let mut host = NoopTxHost(RecHost::new(Rc::new(Cell::new(0))));
    let mut slot = super::PendingHostSlot::empty();
    assert!(!slot.stage(&mut host));
    assert!(!slot.is_active());
    assert!(slot.as_mut().is_none());
}

#[path = "../../../examples/ch58x-common/probe_tx.rs"]
mod probe_tx;

#[test]
fn probe_tx_failed_stop_blocks_sequence_update_and_retry() {
    use probe_tx::ProbeTx;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    for error in [crate::Error::Timeout, crate::Error::Busy] {
        let clock = FakeClock::new(0);
        let mut radio = FakeRadio::new(&clock, Rc::new(Cell::new(0)));
        radio.set_stop_ok(false);
        radio.tx_error = Some(error);
        let mut frame = [0, 1, 0];
        let halted = catch_unwind(AssertUnwindSafe(|| {
            for seq in 1..=2 {
                frame[2] = seq;
                let _ = radio.tx_or_park(&clock, &frame, None);
            }
        }));
        assert!(halted.is_err());
        assert_eq!(radio.stops.get(), 1);
        assert_eq!(frame[2], 1);
        assert_eq!(radio.tx_channels.len(), 1);
    }
}

#[test]
fn probe_tx_only_needs_idle_confirmation_for_possible_dma() {
    use crate::Error;
    use probe_tx::ProbeTx;

    let clock = FakeClock::new(0);
    let mut radio = FakeRadio::new(&clock, Rc::new(Cell::new(0)));
    for error in [Error::Timeout, Error::Busy, Error::Late] {
        radio.tx_error = Some(error);
        assert_eq!(radio.tx_or_park(&clock, &[0, 0], Some(500)), Err(error));
    }
    assert_eq!(radio.tx_or_park(&clock, &[0, 0], None), Ok(()));
    assert_eq!(radio.stops.get(), 2);
    assert_eq!(radio.sent.len(), 1);
    assert_eq!(radio.tx_deadlines, [Some(500), Some(500), Some(500), None]);
}

#[path = "../../../examples/ch592-central/src/advertise.rs"]
mod advertise;

impl CentralHarness {
    fn advertise(
        &mut self,
        soft: &mut crate::hci::SoftRunner,
        next: &mut u32,
        random: impl FnOnce(&mut crate::hci::SoftRunner) -> u32,
        stats: &advertise::Stats,
    ) -> Result<Option<(ConnectParams, u32)>, advertise::StopFailed> {
        let mut advertiser = advertise::Advertiser {
            radio: &mut self.radio,
            clock: &self.clock,
            rx: &mut self.rx,
            tx: &mut self.tx,
            stats,
        };
        // SAFETY: the harness owns both buffers and stops testing on StopFailed.
        unsafe {
            advertiser.event(
                soft,
                self.clock.now(),
                next,
                random,
                crate::hci::NoopExtras::<Aes128>::default,
            )
        }
    }
}

#[test]
fn cp_advertising_draws_once_per_due_event_across_wrap() {
    let mut h = CentralHarness::new_at(u32::MAX - 500);
    let mut soft = crate::hci::SoftRunner::new();
    soft.ll.adv.channel_map = 0b101;
    soft.ll.adv.interval_slots = 160;
    let stats = advertise::Stats::new();
    let mut next = h.clock.now();
    h.advertise(&mut soft, &mut next, |_| panic!("disabled"), &stats)
        .unwrap();
    soft.ll.adv.enabled = true;
    let mut draws = 0;
    for (random, delay) in [(0, 0), (10_000, 10_000), (10_001, 0), (65_535, 5_529)] {
        h.clock.advance(17); // Actual dispatch, potentially after the deadline.
        let start = h.clock.now();
        h.advertise(
            &mut soft,
            &mut next,
            |_| {
                draws += 1;
                random
            },
            &stats,
        )
        .unwrap();
        assert_eq!(next, start.wrapping_add(100_000 + delay));
        assert_eq!(h.radio.tx_channels, [37, 39]);
        h.radio.tx_channels.clear();
        h.advance_to(next.wrapping_sub(1));
        h.advertise(&mut soft, &mut next, |_| panic!("early"), &stats)
            .unwrap();
        assert!(h.radio.tx_channels.is_empty());
        h.clock.advance(1);
    }
    assert_eq!(draws, 4);
    assert!(stats.clean());
}

#[test]
fn cp_advertising_keeps_tx_faults_after_a_later_connection() {
    use crate::Error::{Late, Timeout};
    use core::sync::atomic::Ordering::Relaxed;
    for (tx_error, response_error, unconfirmed, expected) in [
        (Some(Timeout), None, None, [0, 1, 0]),
        (Some(Late), None, None, [1, 0, 0]),
        (None, Some(Late), None, [1, 0, 0]),
        (None, Some(Timeout), None, [0, 1, 0]),
        (None, None, Some(true), [0, 0, 1]),
        (None, None, None, [0, 0, 0]),
    ] {
        let mut h = CentralHarness::new_at(0);
        let mut soft = crate::hci::SoftRunner::new();
        soft.ll.adv.enabled = true;
        soft.ll.adv.channel_map = 1;
        soft.ll.adv.own_addr = [0xc0; 6];
        soft.ll.adv.random_addr = true;
        let stats = advertise::Stats::new();
        let mut next = 0;
        h.radio.set_primed(true);
        h.radio.tx_error = tx_error;
        h.radio.response_error = response_error;
        h.radio.response_unconfirmed = unconfirmed;
        if tx_error.is_none() {
            let mut scan = connect_pdu()[..14].to_vec();
            scan[..2].copy_from_slice(&[0x83, 12]);
            h.radio.push(FakeRadio::frame(scan));
        }
        assert!(h
            .advertise(&mut soft, &mut next, |_| 0, &stats)
            .unwrap()
            .is_none());
        assert_eq!(h.radio.stops.get(), 1);
        assert_eq!(h.radio.response.is_some(), tx_error.is_none());
        if unconfirmed.is_some() {
            let end = h.radio.response.unwrap().2;
            assert!(h.radio.last_stop_us.wrapping_sub(end) >= 150 + 80 + 8 * 6 + 8);
        }
        h.advance_to(next);
        h.radio.push(FakeRadio::frame(connect_pdu().to_vec()));
        assert!(h
            .advertise(&mut soft, &mut next, |_| 0, &stats)
            .unwrap()
            .is_some());
        assert_eq!(h.radio.stops.get(), 2);
        assert_eq!(
            [
                stats.late.load(Relaxed),
                stats.errors.load(Relaxed),
                stats.unconfirmed.load(Relaxed)
            ],
            expected
        );
        assert_eq!(stats.clean(), expected == [0; 3]);
    }
}

#[test]
fn cp_advertising_failed_stop_blocks_the_next_channel() {
    let mut h = CentralHarness::new_at(0);
    let mut soft = crate::hci::SoftRunner::new();
    soft.ll.adv.enabled = true;
    h.radio.tx_error = Some(crate::Error::Timeout);
    h.radio.set_stop_ok(false);
    assert!(h
        .advertise(&mut soft, &mut 0, |_| 0, &advertise::Stats::new())
        .is_err());
    assert_eq!(h.radio.tx_channels, [37]);
}

#[path = "../../../examples/ch592-central/src/initiate.rs"]
mod initiate;

impl CentralHarness {
    fn initiate(&mut self) -> initiate::Outcome<'_> {
        let peer = params();
        let mut adv = std::vec![u8::from(peer.peer_random) << 6, 6];
        adv.extend_from_slice(&peer.peer_addr);
        self.radio.set_primed(true);
        self.radio.push(FakeRadio::frame(adv));
        // Stale data from the other role.
        self.tx.0.fill(0xa5);
        // SAFETY: the harness keeps both buffers through stop. A failed
        // stop ends the test without further RF calls.
        unsafe {
            initiate::window(
                &mut self.radio,
                &self.clock,
                &mut self.host,
                &mut self.rx,
                &mut self.tx,
                Some((&peer, ([0xc0; 6], true))),
                self.clock.now_us().wrapping_add(15_000),
            )
        }
    }
}

#[test]
fn shared_tx_is_rebuilt_before_initiating_and_expired_windows_do_not_arm() {
    let mut h = CentralHarness::new_at(u32::MAX - 50);
    let until = h.clock.now();
    // SAFETY: the harness owns the buffers through stop.
    let result = unsafe {
        initiate::window(
            &mut h.radio,
            &h.clock,
            &mut h.host,
            &mut h.rx,
            &mut h.tx,
            None,
            until,
        )
    };
    assert!(matches!(result, initiate::Outcome::Idle));
    assert!(h.radio.windows_armed.is_empty());
    assert!(matches!(h.initiate(), initiate::Outcome::Submitted { .. }));
    let mut expected = [0; 36];
    params()
        .build_connect_ind(&mut expected, [0xc0; 6], true)
        .unwrap();
    assert_eq!(h.radio.sent[0], expected);
    assert_eq!(h.radio.stops.get(), 1);
}

#[test]
fn submitted_connect_ind_uses_air_end_and_waits_for_peer() {
    for delivered in [false, true] {
        let mut h = CentralHarness::new_at(u32::MAX - 350);
        h.radio.response_unconfirmed = Some(delivered);
        let initiate::Outcome::Submitted {
            end,
            confirmed,
            elapsed,
        } = h.initiate()
        else {
            panic!("a submitted CONNECT_IND cannot be retried as a scan miss");
        };
        assert!(!confirmed && elapsed < 502);
        let (_, request, rx_end, stops) = h.radio.response.unwrap();
        assert_eq!((request, stops), (rx_end, 0));
        assert_eq!(h.radio.stops.get(), 1);
        assert_eq!(end, rx_end.wrapping_add(502));
        assert!(h.clock.now().wrapping_sub(end) < 20);
        assert_eq!(h.radio.sent.len(), usize::from(delivered));
        h.link = CentralLink::new(params(), end, h.clock.now(), [0; 8]);
        if delivered {
            h.advance_to(h.prepare());
            h.radio.push(FakeRadio::frame(empty_with(true, false)));
            assert_eq!(h.step(), Control::Continue);
            assert_eq!(h.host.connections, 1);
            assert_eq!(h.host.stats[STAT_FIRST_ANCHOR], 1);
        } else {
            let mut result = Control::Continue;
            for _ in 0..8 {
                h.advance_to(h.prepare());
                result = h.step();
                if result != Control::Continue {
                    break;
                }
                h.complete();
            }
            assert_eq!(result, Control::Closed(0x3e));
            assert_eq!(h.host.connections, 0);
            assert_eq!(h.host.stats[STAT_EMPTY_EVENTS], 6);
        }
    }
}

#[test]
fn initiating_late_is_retryable_but_failed_stop_is_terminal() {
    let mut h = CentralHarness::new_at(0);
    h.radio.late = true;
    assert!(matches!(h.initiate(), initiate::Outcome::Late));
    assert_eq!(h.radio.stops.get(), 1);
    assert!(h.radio.sent.is_empty());
    h.radio.response_unconfirmed = Some(true);
    h.radio.set_stop_ok(false);
    assert!(matches!(h.initiate(), initiate::Outcome::StopFailed));
    assert_eq!(h.radio.stops.get(), 2);
}

#[path = "../../../examples/ch582-ext-scan/src/window.rs"]
mod scanner_window;

#[test]
fn scanner_delivers_scratch_only_after_completion_and_requires_idle() {
    for (complete, idle) in [(true, true), (false, true), (true, false), (false, false)] {
        let mut h = CentralHarness::new_at(0);
        h.radio.defer_copy = true;
        h.radio.set_stop_ok(idle);
        let frame = std::vec![7, 2, 1, 0];
        h.radio.push(if complete {
            FakeRadio::frame(frame.clone())
        } else {
            FakeRadio::missed()
        });
        // SAFETY: the test owns the backing buffer, including on a failed
        // stop where we return without reading or reusing it.
        unsafe { h.radio.rx_basic(&h.clock, &mut h.rx.0, 500).unwrap() };
        let result = scanner_window::finish(&mut h.radio, &h.clock, 250);
        assert_eq!(h.radio.stops.get(), 1);
        assert_eq!(result.is_some(), idle);
        if let Some(window) = result {
            assert_eq!((window.completed, window.crc_ok), (complete, complete));
            assert_eq!((window.rssi, window.captured_at), (0, 0));
            if complete {
                assert_eq!(&h.rx.0[..4], &frame);
            } else {
                assert_eq!(&h.rx.0[..4], &[0; 4]);
            }
        }
    }
}

#[test]
fn passive_window_reports_and_stops_without_initiating() {
    let mut h = CentralHarness::new_at(0);
    h.radio.set_primed(true);
    h.radio
        .push(FakeRadio::frame(std::vec![0, 6, 1, 2, 3, 4, 5, 6]));
    // SAFETY: the harness holds both buffers through the confirmed stop.
    let outcome = unsafe {
        initiate::window(
            &mut h.radio,
            &h.clock,
            &mut h.host,
            &mut h.rx,
            &mut h.tx,
            None,
            15_000,
        )
    };
    let initiate::Outcome::Report(pdu, rssi) = outcome else {
        panic!()
    };
    assert_eq!(pdu.adv_a(), Some(&[1, 2, 3, 4, 5, 6]));
    assert_eq!(rssi, 0);
    assert_eq!(h.radio.stops.get(), 1);
    assert!(h.radio.sent.is_empty());
}

// Each new poll acknowledges the previous response. A step can stop at
// the idle-gap boundary, so keep stepping until this event runs or closes.
fn peripheral_poll(h: &mut Harness, control: Option<&[u8]>) -> Control {
    let sent = h.radio.sent.len();
    let bit = sent % 2 != 0;
    let frame = match control {
        Some(payload) => peer_frame(peer_header(3, bit, bit), payload),
        None => empty_with(bit, bit),
    };
    h.radio.push(FakeRadio::frame(frame));
    h.radio.push(FakeRadio::missed());
    for _ in 0..6 {
        let result = h.step(FINISH);
        if result != Control::Continue {
            return result;
        }
        if h.radio.sent.len() > sent {
            assert_eq!(h.radio.sent[sent][0] & 8 != 0, bit);
            return result;
        }
    }
    panic!("no response to poll");
}

#[test]
fn peripheral_procedure_timeout_despite_empty_polls() {
    for opcode in [0x0e, 0x14] {
        let mut h = Harness::new();
        if opcode == 0x14 {
            h.host.length_requests.push_back((251, 2120));
        }
        assert_eq!(peripheral_poll(&mut h, None), Control::Continue);
        assert_eq!(peripheral_poll(&mut h, None), Control::Continue);
        assert_eq!(h.radio.sent[1][2], opcode);
        let end = h.session.control.procedure_deadline_us().unwrap();
        assert_eq!(end, h.radio.last_end.unwrap() + 40_000_000);
        for _ in 0..1500 {
            if peripheral_poll(&mut h, None) != Control::Continue {
                break;
            }
        }
        assert_eq!(h.host.closes, [0x22]);
        assert!(h.clock.now().wrapping_sub(end) < 100);
        assert_eq!(h.host.stats[STAT_SUPERVISION], 0);
        assert_eq!(h.host.stats[STAT_TERMINATION_EXPIRED], 0);
    }
}

#[test]
fn central_procedure_timeout_despite_empty_polls() {
    for opcode in [0x08, 0x14, 0x03] {
        let mut h = CentralHarness::new_encrypted_at(0);
        h.host.feature_request_allowed = opcode == 0x08;
        if opcode == 0x14 {
            h.host.length_requests.push_back((251, 2120));
        }
        h.advance_to(h.prepare());
        assert_eq!(h.exchange(1, &[]), Control::Continue);
        if opcode == 0x03 {
            h.host.enable_request = Some(enable_request());
        }
        let mut sent = None;
        for _ in 0..1500 {
            let window = h.link.window();
            if window.deadline_cause == CloseCause::ProcedureTimeout {
                let end = window.deadline_us;
                assert_eq!(h.link.procedure_deadline_us(), Some(end));
                assert!(h.link.expiry(end.wrapping_sub(1)).is_none());
                assert_eq!(h.link.expiry(end).unwrap().reason, 0x22);
            }
            h.complete();
            match h.exchange(1, &[]) {
                Control::Continue => {}
                Control::Closed(0x22) => break,
                other => panic!("unexpected {other:?}"),
            }
            let frame = h.radio.sent.last().unwrap();
            if frame[0] & 3 == 3 {
                assert_eq!(frame[2], opcode);
                assert!(sent.replace(h.clock.now()).is_none());
            }
        }
        assert_eq!(h.host.closes, [0x22]);
        let elapsed = h.clock.now().wrapping_sub(sent.unwrap());
        assert!((39_969_000..40_031_000).contains(&elapsed), "{elapsed}");
        assert_eq!(h.host.stats[STAT_SUPERVISION], 0);
        assert_eq!(h.host.stats[STAT_TERMINATION_EXPIRED], 0);
    }
}

#[test]
fn procedure_expiry_at_clock_wrap_and_reconnect() {
    // Make T_PRT land exactly on zero. A valid anchor near the deadline
    // keeps supervision alive and exercises the table's wrap-safe comparison.
    let start = 0u32.wrapping_sub(40_000_000);
    let mut h = Harness::new_at(start);
    h.session.control.control_queued(0x0e, start);
    h.session.conn = PeripheralConnection::new(params(), u32::MAX - 10_000, false);
    assert!(h.session.conn.on_rx_anchor(u32::MAX - 5_000, 0));
    let link = SessionLink::new(h.session);
    assert_eq!(link.window().deadline_cause, CloseCause::ProcedureTimeout);
    assert!(link.expiry(u32::MAX).is_none());
    assert_eq!(link.expiry(0).unwrap().reason, 0x22);
    h.session = link.session;
    h.clock.now.set(0);
    h.radio.stop_ok = false;
    assert_eq!(h.step(FINISH), Control::StopTimeout);
    assert!(h.host.closes.is_empty());
    h.radio.stop_ok = true;
    assert_eq!(h.step(FINISH), Control::Closed(0x22));
    assert_eq!(h.host.closes, [0x22]);

    let now = h.clock.now();
    h.session = Session::new(
        params(),
        false,
        now + CONNECT_END,
        now,
        [0; 12],
        h.host.features,
    );
    h.radio.push(FakeRadio::frame(empty_pdu()));
    h.radio.push(FakeRadio::missed());
    assert_eq!(h.event(FINISH), EventEnd::Continue);
    assert_eq!(h.session.event_deadline().1, CloseCause::SupervisionTimeout);
    assert!(h.host.connected);
}

fn peripheral_awaiting_start_rsp() -> Harness {
    let mut h = Harness::new_with_features(crate::ll::ctrl::feature_bits(&[
        crate::ll::ctrl::FEATURE_LE_ENCRYPTION,
    ]));
    h.host.feature_request_allowed = false;
    let mut req = [0; 23];
    req[0] = 0x03;
    assert_eq!(peripheral_poll(&mut h, Some(&req)), Control::Continue);
    let mut deadline = h.session.control.procedure_deadline_us().unwrap();
    for expected in [0x04, 0x05] {
        for _ in 0..4 {
            assert_eq!(peripheral_poll(&mut h, None), Control::Continue);
            if h.radio.sent.last().unwrap()[0] & 3 == 3 {
                break;
            }
        }
        assert_eq!(h.radio.sent.last().unwrap()[2], expected);
        let next = h.session.control.procedure_deadline_us().unwrap();
        assert_eq!(next, h.radio.last_end.unwrap() + 40_000_000);
        assert!(next > deadline);
        deadline = next;
        if expected == 0x04 {
            h.host.ltk_reply = Some(LtkReply::Key([0x55; 16]));
        }
    }
    h
}

#[test]
fn peripheral_encryption_wait_restarts_on_each_fresh_control() {
    let mut h = peripheral_awaiting_start_rsp();
    let end = h.session.control.procedure_deadline_us().unwrap();
    for _ in 0..1500 {
        if peripheral_poll(&mut h, None) != Control::Continue {
            break;
        }
    }
    assert_eq!(h.host.closes, [0x22]);
    assert!(h.clock.now().wrapping_sub(end) < 100);
}

#[test]
fn peripheral_authenticated_start_rsp_stops_the_timer() {
    let mut h = peripheral_awaiting_start_rsp();
    let key = SessionKey::from_parts(&[0x55; 16], &[0; 8], &[0x11; 8], &[0; 4], &[0x11; 4]);
    let engine = Aes128::new(key.key());
    let mut peer = Encryption::new(key, EncRole::Central, engine);
    peer.enable_tx();
    let mut wire = [0; MAX_ENCRYPTED];
    let len = peer.encrypt(3, &[0x06], &mut wire).unwrap();
    assert_eq!(
        peripheral_poll(&mut h, Some(&wire[..len])),
        Control::Continue
    );
    assert_eq!(h.session.control.procedure_deadline_us(), None);
    assert_eq!(peripheral_poll(&mut h, None), Control::Continue);
    assert!(h.session.enc_active);
    assert_eq!(h.session.control.procedure_deadline_us(), None);
}

#[test]
fn peripheral_feature_response_must_arrive_before_the_deadline() {
    fn receive(end: Option<u32>) -> (EventEnd, Harness) {
        let mut h = Harness::new();
        if let Some(at) = end {
            h.session
                .control
                .control_queued(0x0e, at.wrapping_sub(40_000_000));
        }
        let rsp = ControlPdu::feature_rsp([0; 8]);
        h.radio
            .push(FakeRadio::frame(peer_frame(3, rsp.as_bytes())));
        h.radio.push(FakeRadio::missed());
        (h.event(FINISH), h)
    }
    // Calibrate the simulated packet end. Parsing runs after the empty ACK.
    let end = receive(None).1.radio.last_end.unwrap();
    let (result, h) = receive(Some(end + 1));
    assert_eq!(result, EventEnd::Continue);
    assert_eq!(h.session.control.procedure_deadline_us(), None);
    assert_eq!(receive(Some(end)).0, EventEnd::Close(0x22));
}

#[test]
fn peripheral_dle_response_cancels_timeout_after_a_retry() {
    let mut h = Harness::new();
    let req = h.session.control.length_request();
    h.session.push_control(req);
    let rsp = ControlPdu::length_rsp(h.session.control.data_length.local_params());
    let mut exchange = |frame| {
        h.radio.push(FakeRadio::frame(frame));
        h.radio.push(FakeRadio::missed());
        assert_eq!(h.event(FINISH), EventEnd::Continue);
        h.session.control.procedure_deadline_us()
    };
    let at = exchange(empty_pdu()).unwrap();
    // Duplicate SN and unchanged NESN force retransmission.
    assert_eq!(exchange(empty_pdu()), Some(at));
    assert_eq!(exchange(peer_frame(0x0f, rsp.as_bytes())), None);
    assert!(!h.session.control.data_length.awaiting_rsp());
    assert!(h.session.control.data_length.negotiated());
}

#[test]
fn central_encrypted_dle_arms_on_queue_and_stops_on_authenticated_response() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = establish_encryption(&mut h);
    h.host.length_requests.push_back((64, 1000));
    for _ in 0..2 {
        h.complete();
        assert!(exchange_plain(&mut h, &mut peer).is_empty());
        assert_eq!(h.link.procedure_deadline_us(), None);
    }
    h.complete();
    let mut req = exchange_plain(&mut h, &mut peer);
    assert_eq!(req[0], 0x14);
    assert!(h.link.procedure_deadline_us().is_some());
    req[0] = 0x15;
    let mut wire = [0; MAX_ENCRYPTED];
    let len = peer.encrypt(3, &req, &mut wire).unwrap();
    h.complete();
    assert_eq!(h.exchange(3, &wire[..len]), Control::Continue);
    assert_eq!(h.link.procedure_deadline_us(), None);
}

#[test]
fn central_procedure_timeout_waits_for_the_final_encrypted_response() {
    let mut h = CentralHarness::new_encrypted_at(0);
    let mut peer = central_ready_for_start_rsp(&mut h);
    let initial = h.link.procedure_deadline_us().unwrap();
    h.complete();
    assert_eq!(exchange_plain(&mut h, &mut peer), [0x06]);
    let restarted = h.link.procedure_deadline_us().unwrap();
    assert!(restarted > initial);
    for _ in 0..1500 {
        h.complete();
        if h.exchange(1, &[]) != Control::Continue {
            break;
        }
        assert_eq!(h.link.procedure_deadline_us(), Some(restarted));
    }
    assert_eq!(h.host.closes, [0x22]);
    assert!(h.clock.now().wrapping_sub(restarted) < 30_000);
    assert!(h.host.enc_changes.is_empty());
}

#[test]
fn central_unknown_encryption_request_releases_the_procedure() {
    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    let deadline = h.link.procedure_deadline_us().unwrap();
    h.complete();
    assert_eq!(h.exchange(3, &[0x07, 0x14]), Control::Continue);
    assert_eq!(h.link.procedure_deadline_us(), Some(deadline));
    h.complete();
    assert_eq!(h.exchange(3, &[0x07, 0x03]), Control::Continue);
    assert_eq!(h.link.procedure_deadline_us(), None);
    assert_eq!(h.host.enc_changes, [(1, 0x1a, 0)]);
}

// Count completed wipes on this test thread without retaining any key material.
std::thread_local! {
    static LTK_WIPES: Cell<usize> = const { Cell::new(0) };
    static EXPECTED_WIPE_SLOT: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
}

pub(super) fn record_ltk_wipe(key: &[u8; 16]) {
    assert!(key.iter().all(|&b| b == 0));
    if let Some((start, end)) = EXPECTED_WIPE_SLOT.get() {
        let addr = key.as_ptr().addr();
        assert!(
            start <= addr && addr + key.len() <= end,
            "wiped a temporary"
        );
    }
    LTK_WIPES.set(LTK_WIPES.get() + 1);
}

#[test]
fn central_drops_pending_ltk_and_queued_enable_in_place() {
    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    let before = LTK_WIPES.get();
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert!(h.link.has_pending_ltk());
    assert_eq!(LTK_WIPES.get(), before + 1, "consumed enable request");

    // The first procedure still owns the link, so the second request waits.
    h.host.enable_request = Some(enable_request());
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert!(h.host.enable_request.is_none());
    // Verify both wipes happen in the scheduler slot while it is still live.
    let mut links = crate::ll::sched::LinkTable::<_, 1>::new(0);
    let id = links.insert(CpLink::central(h.link)).unwrap();
    let slot = links.link(id).unwrap();
    let start = core::ptr::from_ref(slot).addr();
    EXPECTED_WIPE_SLOT.set(Some((start, start + core::mem::size_of_val(slot))));
    let before_drop = LTK_WIPES.get();
    links.discard(id).unwrap();
    EXPECTED_WIPE_SLOT.set(None);
    assert_eq!(LTK_WIPES.get(), before_drop + 2);
}

#[test]
fn central_reject_ind_clears_pending_ltk_and_allows_retry() {
    let mut h = CentralHarness::new_encrypted_at(0);
    h.host.feature_request_allowed = false;
    h.advance_to(h.prepare());
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    // First attempt: Host enables encryption with LTK A, peer rejects with LL_REJECT_IND (0x06).
    let mut req_a = enable_request();
    req_a.ltk = [0xaa; 16];
    h.host.enable_request = Some(req_a);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);
    assert!(h.link.has_pending_ltk());
    h.complete();
    let before = LTK_WIPES.get();
    assert_eq!(h.exchange(3, &[0x0d, 0x06]), Control::Continue);
    assert!(!h.link.has_pending_ltk());
    assert_eq!(LTK_WIPES.get(), before + 1);
    assert_eq!(h.link.procedure_deadline_us(), None);
    assert_eq!(h.host.enc_changes, [(1, 0x06, 0)]);

    // Second attempt: Host retries with LTK B and the peer accepts; encryption succeeds with LTK B.
    let mut req_b = enable_request();
    let ltk_b = [0xbb; 16];
    req_b.ltk = ltk_b;
    h.host.enable_request = Some(req_b);
    h.complete();
    assert_eq!(h.exchange(1, &[]), Control::Continue);

    const SKDS: [u8; 8] = [0x21; 8];
    const IVS: [u8; 4] = [0x31; 4];
    let mut enc_rsp = [0u8; 13];
    enc_rsp[0] = 0x04;
    enc_rsp[1..9].copy_from_slice(&SKDS);
    enc_rsp[9..13].copy_from_slice(&IVS);
    h.complete();
    assert!(h.link.has_pending_ltk());
    let before = LTK_WIPES.get();
    assert_eq!(h.exchange(3, &enc_rsp), Control::Continue);
    assert!(!h.link.has_pending_ltk());
    assert_eq!(LTK_WIPES.get(), before + 1);
    let enc_req = h.radio.sent.last().unwrap().clone();
    let skdm: [u8; 8] = enc_req[13..21].try_into().unwrap();
    let ivm: [u8; 4] = enc_req[21..25].try_into().unwrap();
    h.complete();
    assert_eq!(h.exchange(3, &[0x05]), Control::Continue);

    let session = SessionKey::from_parts(&ltk_b, &skdm, &SKDS, &ivm, &IVS);
    let mut peer = Encryption::new(
        session.clone(),
        crate::ll::enc::EncRole::Peripheral,
        crate::crypto::Aes128::new(session.key()),
    );
    peer.enable_tx();
    peer.enable_rx();
    let mut wire = [0u8; MAX_ENCRYPTED];
    let mut plain = [0u8; MAX_PLAINTEXT];
    let len = peer.encrypt(0x03, &[0x06], &mut wire).unwrap();
    h.complete();
    assert_eq!(h.exchange(3, &wire[..len]), Control::Continue);
    let sent = h.radio.sent.last().unwrap().clone();
    assert_eq!(peer.decrypt(0x03, &sent[2..], &mut plain).unwrap(), 1);
    assert_eq!(plain[0], 0x06);
    assert_eq!(h.host.enc_changes, [(1, 0x06, 0), (1, 0x00, 1)]);
    assert!(h.link.encrypted());
}

#[test]
fn central_zeroize_key_wipes_all_bytes() {
    let mut key = [0x5au8; 16];
    crate::ll::link::central::zeroize_key(&mut key);
    assert_eq!(key, [0u8; 16]);
}
