use super::*;

impl SoftRunner {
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

    /// Any radio role that conflicts with starting DTM.
    pub(super) fn radio_busy_for_dtm(&self) -> bool {
        self.any_connected() || self.any_establishing() || self.radio_needs_reset_ack()
    }

    pub(super) fn le_receiver_test(
        &mut self,
        rf_channel: u8,
        phy: u8,
    ) -> Result<&'static [u8], u8> {
        if !ll_dtm::phy_supported(phy) {
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        let Some(ble_channel) = ll_dtm::rf_channel_to_ble(rf_channel) else {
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

    pub(super) fn le_transmitter_test(
        &mut self,
        rf_channel: u8,
        length: u8,
        payload_type: u8,
        phy: u8,
    ) -> Result<&'static [u8], u8> {
        if !ll_dtm::phy_supported(phy) {
            return Err(HCI_UNSUPPORTED_FEATURE);
        }
        if payload_type > 7 {
            return Err(HCI_INVALID_PARAMETERS);
        }
        let Some(ble_channel) = ll_dtm::rf_channel_to_ble(rf_channel) else {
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

    pub(super) fn le_test_end(&mut self) -> Result<[u8; 2], u8> {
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
}
