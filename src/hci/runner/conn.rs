use super::*;

impl SoftRunner {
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

    pub fn pending_connect(&self) -> Option<CreateConnRequest> {
        self.pending_connect
    }

    /// Monotonic generation of the current [`Self::pending_connect`] request.
    /// Increments on every accepted `LE Create Connection` so callers can
    /// distinguish a cancel + identical-parameter retry from the old attempt.
    pub fn pending_connect_generation(&self) -> u32 {
        self.pending_connect_gen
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

    /// True when address resolution is enabled and Network Privacy Mode forbids
    /// accepting a raw identity address from `(kind, addr)` (Core Vol 6 Part B §4.7).
    pub fn blocks_identity(&self, kind: u8, addr: [u8; 6]) -> bool {
        self.privacy.enabled() && self.privacy.blocks_identity(kind, addr)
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
        for pass in 0..2 {
            for slot in 0..MAX_LINKS as u8 {
                if pass == 0 && self.is_slot_establishing(slot) {
                    continue;
                }
                let bridge = self.bridge_slot_mut(slot);
                if bridge.is_connected() || bridge.is_disconnecting() || bridge.is_resetting() {
                    continue;
                }
                return bridge.connection_failed(status).is_ok();
            }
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

    pub(super) fn create_connection(&mut self, params: &[u8]) -> u8 {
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
        // §7.8.12: policy 1 ignores both Peer_Address_Type and Peer_Address.
        if filter_policy > 1
            || (filter_policy == 0 && peer_kind > 3)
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
        self.pending_connect_gen = self.pending_connect_gen.wrapping_add(1);
        self.pending_connect = Some(CreateConnRequest {
            peer_addr,
            // Core Vol 4 Part E §7.8.12 also permits identity types from
            // legacy Hosts. Match the identity by its public/random bit and
            // apply the resolving list's privacy mode at advertisement time.
            peer_random: peer_kind & 1 != 0,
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
    pub(super) fn connection_update_command(&mut self, params: &[u8]) -> u8 {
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

    pub(super) fn set_default_phy_command(&mut self, all_phys: u8, tx: u8, rx: u8) -> u8 {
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
    pub(super) fn set_phy_command(&mut self, params: &[u8]) -> u8 {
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

    pub(super) fn enable_encryption(&mut self, params: &[u8]) -> u8 {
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
