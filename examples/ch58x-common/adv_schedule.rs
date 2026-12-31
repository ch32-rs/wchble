//! Schedule for the fixture's two 160 ms intervals. Times are TX starts.
#[cfg(test)]
use crate as wchble;
use wchble::ll::adv::{ExtAdvState, PeriodicAdvState};

pub const INTERVAL: u32 = 160_000;
const SPACING: u32 = 600;
// Aim halfway into the final 30 µs AuxPtr window.
const AUX: u32 = 3 * SPACING + 15;

pub struct Schedule {
    pub first: u32,
    pub sync: Option<u32>,
}

impl Schedule {
    pub fn new(first: u32, periodic: bool) -> Self {
        Self {
            first,
            sync: periodic.then(|| first.wrapping_add(80_010)),
        }
    }

    pub fn next(&self) -> u32 {
        self.sync
            .filter(|&s| (s.wrapping_sub(self.first) as i32) < 0)
            .unwrap_or(self.first)
    }

    pub fn aux(&self) -> u32 {
        self.first.wrapping_add(AUX)
    }

    pub fn primary(
        &self,
        ext: &ExtAdvState,
        channel: u8,
        aux: u8,
        out: &mut [u8],
    ) -> Option<(u32, usize)> {
        let start = self.first.wrapping_add(u32::from(channel - 37) * SPACING);
        let len = ext.build_adv_ext_ind_at(out, aux, self.aux().wrapping_sub(start))?;
        Some((start, len))
    }

    pub fn sync_info(&self, train: &mut PeriodicAdvState) -> Option<[u8; 18]> {
        train.sync_offset_us = self.sync?.wrapping_sub(self.aux());
        train.sync_info()
    }

    pub fn advance_sync(&mut self, train: &mut PeriodicAdvState) {
        self.sync = self.sync.map(|s| s.wrapping_add(train.interval_us()));
        train.packet_sent();
    }

    pub fn advance_adv(&mut self, random: u32) {
        let base = self.first.wrapping_add(INTERVAL);
        let Some(sync) = self.sync else {
            self.first = base.wrapping_add(random % 10_001);
            return;
        };
        // At dispatch, sync is the next fixed anchor after this event.
        // Reserve 3 ms after each periodic packet start and 5 ms before
        // it (three primaries plus AUX and radio turnaround). Ten evenly
        // spaced candidates span more than the excluded 8 ms.
        let phase = sync.wrapping_sub(self.first);
        for i in 0..10 {
            let delay = (random % 9_900 + i * 990) % 9_900;
            let until = (phase + INTERVAL - delay) % INTERVAL;
            // Center SyncInfo's 30 µs window as well as the AuxPtr windows.
            let adjust = until % 30;
            if (5_000..=INTERVAL - 3_000).contains(&(until - adjust)) {
                self.first = base.wrapping_add(delay + adjust);
                return;
            }
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ll::{scan::Pdu, sync::SyncInfo};

    #[test]
    fn all_primaries_target_one_aux_and_periodic_anchors_do_not_drift() {
        let ext = ExtAdvState {
            enabled: true,
            ..Default::default()
        };
        let mut train = PeriodicAdvState {
            enabled: true,
            interval_slots: 128,
            ..Default::default()
        };
        let mut plan = Schedule::new(u32::MAX - 1_000, true);
        let anchor = plan.sync.unwrap();
        let mut random = 7u32;
        let mut delays = [false; 10];
        for round in 0..2_000 {
            while plan.next() != plan.first {
                assert_eq!(
                    plan.next(),
                    anchor.wrapping_add(u32::from(train.event_counter) * INTERVAL)
                );
                plan.advance_sync(&mut train);
            }
            let channel = ExtAdvState::aux_channel(round);
            for ch in 37..=39 {
                let mut buf = [0; 9];
                let (at, n) = plan.primary(&ext, ch, channel, &mut buf).unwrap();
                let ptr = Pdu::parse(&buf[..n], true)
                    .unwrap()
                    .ext_header()
                    .unwrap()
                    .aux_ptr
                    .unwrap();
                assert_eq!(ptr.channel, channel);
                assert!(ptr.offset_us() >= 136 + 300);
                assert_eq!(at.wrapping_add(ptr.offset_us() + 15), plan.aux());
            }
            let info = SyncInfo::parse(&plan.sync_info(&mut train).unwrap());
            assert_eq!(info.event_counter, train.event_counter);
            assert_eq!(
                plan.aux().wrapping_add(info.offset_us() + 15),
                plan.sync.unwrap()
            );
            assert!((5_000..=157_000).contains(&plan.sync.unwrap().wrapping_sub(plan.first)));
            let first = plan.first;
            random = random.wrapping_mul(1664525).wrapping_add(1013904223);
            plan.advance_adv(random);
            let delay = plan.first.wrapping_sub(first) - INTERVAL;
            assert!(delay <= 10_000);
            delays[delay as usize / 1000] = true;
        }
        assert!(delays.iter().all(|&seen| seen));
    }

    #[test]
    fn ordinary_event_has_independent_delay_and_no_train() {
        let mut plan = Schedule::new(500, false);
        for random in [0, 10_000, 10_001, u32::MAX] {
            let first = plan.first;
            plan.advance_adv(random);
            assert_eq!(plan.next() - first, INTERVAL + random % 10_001);
            assert_eq!(plan.sync, None);
        }
    }
}
