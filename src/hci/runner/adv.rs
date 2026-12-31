use super::*;

impl SoftRunner {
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

    pub(super) fn set_adv_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
        if self.ll.adv.enabled {
            return Err(HCI_COMMAND_DISALLOWED);
        }
        let min = u16::from_le_bytes([params[0], params[1]]);
        let max = u16::from_le_bytes([params[2], params[3]]);
        if !(0x20..=0x4000).contains(&min) || !(min..=0x4000).contains(&max) {
            return Err(HCI_INVALID_PARAMETERS);
        }
        // This RF owner supports ADV_IND, own address type 0..=3, and a
        // nonempty primary advertising channel map.
        if params[4] != 0 || params[5] > 3 || params[13] == 0 || params[13] & !7 != 0 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let policy = params[14];
        if self.empty_scan_filter_required {
            if policy > 3 {
                return Err(HCI_INVALID_PARAMETERS);
            }
            if policy != 1 {
                return Err(HCI_UNSUPPORTED_FEATURE);
            }
        } else if !matches!(policy, 0 | 2) {
            return Err(HCI_INVALID_PARAMETERS);
        }
        self.ll.adv.interval_slots = min;
        self.ll.adv.channel_map = params[13];
        self.privacy.set_filter_policy(policy);
        self.adv_own_addr_type = params[5];
        self.privacy.set_own_addr_type(params[5]);
        self.sync_adv_addr(false);
        Ok(&[])
    }

    /// `LE Set Extended Advertising Parameters` (Core 7.8.53). X2a accepts
    /// only set 0, non-connectable and non-scannable (Core 7.8.53):
    /// handle(1) props(2) int_min(3) int_max(3) map(1) own(1) peer(1)
    /// peer_addr(6) filter(1) tx_power(1) primary_phy(1) max_skip(1)
    /// secondary_phy(1) adv_sid(1) scan_req_notify(1) = 25 octets.
    pub(super) fn set_ext_adv_params(&mut self, p: &[u8]) -> (u8, u8) {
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
    pub(super) fn roll_ext_did(&mut self) {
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
    pub(super) fn set_ext_adv_data(&mut self, p: &[u8]) -> u8 {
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
    pub(super) fn set_ext_scan_rsp_data(&mut self, p: &[u8]) -> u8 {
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
    pub(super) fn set_ext_adv_enable(&mut self, p: &[u8]) -> u8 {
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
    pub(super) fn set_periodic_adv_params(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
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
    pub(super) fn set_periodic_adv_data(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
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
    pub(super) fn roll_periodic_did(&mut self) {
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
    pub(super) fn set_periodic_adv_enable(&mut self, p: &[u8]) -> Result<&'static [u8], u8> {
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
        // The train owns its DID. Only a disabled -> enabled transition
        // creates a new train, with independent AA, CRCInit and counter.
        if !self.ll.periodic.enabled {
            let previous = self.ll.periodic.access_addr;
            let aa = (0..64)
                .map(|_| self.rand_u32())
                .find(|&aa| aa != previous && crate::ll::conn::valid_access_address(aa))
                .ok_or(HCI_HARDWARE_FAILURE)?;
            self.ll.periodic.access_addr = aa;
            self.ll.periodic.crc_init = self.rand_u32() & 0x00ff_ffff;
            self.ll.periodic.event_counter = 0;
        }
        let ext = &self.ll.ext_adv;
        let periodic = &mut self.ll.periodic;
        periodic.adv_sid = ext.adv_sid;
        periodic.include_adi = p[0] & 0x02 != 0;
        periodic.own_addr = ext.own_addr;
        periodic.random_addr = ext.random_addr;
        periodic.enabled = true;
        Ok(&[])
    }

    /// `LE Remove Advertising Set`.
    pub(super) fn remove_adv_set(&mut self, p: &[u8]) -> u8 {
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
    pub(super) fn clear_adv_sets(&mut self, p: &[u8]) -> u8 {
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
    pub(super) fn set_adv_set_random_addr(&mut self, p: &[u8]) -> u8 {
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
}
