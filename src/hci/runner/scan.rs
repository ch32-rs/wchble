use super::*;

impl SoftRunner {
    pub fn scan_state(&self) -> ScanState {
        self.scan
    }

    /// Monotonic generation incremented whenever legacy scanning transitions
    /// from disabled to enabled.
    pub fn scan_enable_generation(&self) -> u32 {
        self.scan_enable_gen
    }

    pub fn ext_scan_state(&self) -> ExtScanState {
        self.ext_scan
    }

    pub(super) fn flush_pending_scan_timeout(&mut self) -> bool {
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

    pub fn adv_reports_dropped(&self) -> u32 {
        self.adv_reports_dropped
    }

    /// §4.3.3: a directed advertisement is ignored unless TargetA is this
    /// scanner's address, or an RPA the local IRK resolves.
    pub(super) fn directed_to_self(&self, pdu: &ll_scan::Pdu<'_>) -> bool {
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

    /// Check a directed TargetA against the selected public (0) or random (1)
    /// local address, including resolution with the advertiser's local IRK.
    /// Call after stopping RX, as resolution can require AES.
    pub fn directed_target_matches(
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
    pub(super) fn scan_device(&self, random: bool, addr: [u8; 6]) -> (u8, [u8; 6], bool) {
        if random && self.privacy.enabled() {
            if let Some((kind, identity)) = self.privacy.resolve(addr) {
                return (kind, identity, true);
            }
        }
        (u8::from(random), addr, false)
    }

    /// Queue one HCI Advertising Report for a CRC-valid legacy PDU.
    /// Returns false when scanning, filtering or the event queue rejects it.
    pub fn push_adv_report(&mut self, pdu: &ll_scan::Pdu<'_>, rssi: i8) -> bool {
        if !self.scan.enabled || !self.bridge.le_event_enabled(2) {
            return false;
        }
        let event_type = match pdu.pdu_type() {
            ll_scan::PduType::AdvInd => 0x00,
            ll_scan::PduType::AdvDirectInd if pdu.payload().len() == 12 => 0x01,
            ll_scan::PduType::AdvScanInd => 0x02,
            ll_scan::PduType::AdvNonconnInd => 0x03,
            ll_scan::PduType::ScanRsp => 0x04,
            _ => return false,
        };
        let adv_a = match pdu.adv_a() {
            Some(addr) => *addr,
            None => return false,
        };
        // Advertising Report Data excludes AdvA; ADV_DIRECT_IND carries none.
        let data: &[u8] = match pdu.pdu_type() {
            ll_scan::PduType::AdvInd
            | ll_scan::PduType::AdvScanInd
            | ll_scan::PduType::AdvNonconnInd
            | ll_scan::PduType::ScanRsp => pdu.payload().get(6..).unwrap_or(&[]),
            _ => &[],
        };
        if pdu.pdu_type() == ll_scan::PduType::AdvDirectInd && !self.directed_to_self(pdu) {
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
        let mut parameters = [0u8; 2 + 10 + ll_scan::MAX_LEGACY_ADV_PAYLOAD];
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
    pub fn push_ext_adv_report(&mut self, report: &ll_scan::ExtReport<'_>) -> bool {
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

    pub(super) fn set_scan_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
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
    pub(super) fn set_ext_scan_params(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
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
    pub(super) fn set_ext_scan_enable(&mut self, params: &[u8]) -> Result<&'static [u8], u8> {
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
}
