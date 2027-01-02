//! Legacy ADV_IND timing for the CH585 GATT radio loops.
#[cfg(test)]
use crate as wchble;
use wchble::ll::{adv::AdvState, conn::time_reached};

pub struct AdvSchedule {
    pub next_us: u32,
    rng: u32,
}

impl AdvSchedule {
    pub fn new(now: u32) -> Self {
        Self {
            next_us: now,
            rng: now | 1,
        }
    }

    /// A reservation can be queued early. Its lead time is part of the wait
    /// until the target, never an additional delay after the target.
    pub fn window_start(&self, now: u32, lead_us: u32) -> Option<u32> {
        if time_reached(now, self.next_us) {
            Some(now)
        } else if self.next_us.wrapping_sub(now) <= lead_us {
            Some(self.next_us)
        } else {
            None
        }
    }

    /// A missed CP scan must leave the pending advertising deadline intact,
    /// and a missed advertising opportunity must not postpone scanning.
    pub fn retry_cp(&mut self, now: u32, scan: bool, next_scan: &mut u32) {
        let deadline = if scan { next_scan } else { &mut self.next_us };
        *deadline = now.wrapping_add(1_000);
    }

    /// Call once immediately before the event's first TX. The normal loop
    /// visits every enabled channel, PP and CP close after a single channel.
    fn begin_legacy(&mut self, adv: &AdvState, start_us: u32) {
        // Same lightweight xorshift32 as PeripheralRunner. Keep this separate
        // from the controller's security RNG and outside the TX/RX turnaround.
        self.rng ^= self.rng << 13;
        self.rng ^= self.rng >> 17;
        self.rng ^= self.rng << 5;
        self.next_us = start_us.wrapping_add(adv.event_interval_us(self.rng as u16));
    }

    pub fn begin_sweep(&mut self, adv: &AdvState, start_us: u32) -> impl Iterator<Item = u8> {
        self.begin_legacy(adv, start_us);
        adv.channels()
    }

    pub fn begin_fragment(&mut self, adv: &AdvState, start_us: u32, index: &mut u8) -> u8 {
        self.begin_legacy(adv, start_us);
        for _ in 0..3 {
            let channel = 37 + *index;
            *index = (*index + 1) % 3;
            if adv.channel_map & (1 << (channel - 37)) != 0 {
                return channel;
            }
        }
        37
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Aes128;
    use crate::ll::link::{tests::params, Session, SessionLink};
    use crate::ll::sched::{
        BackgroundKind, BackgroundWindow, Decision, EventOutcome, LinkTable, ScheduledLink,
        MAX_LINKS,
    };

    #[test]
    fn delay_includes_both_endpoints_across_wrap() {
        // Seeds whose first xorshift sample yields the two endpoint delays.
        for (seed, delay) in [(8_961, 0), (11_469, 10_000)] {
            for interval_slots in [0x20, 0x4000] {
                let adv = AdvState {
                    interval_slots,
                    ..AdvState::default()
                };
                let mut schedule = AdvSchedule::new(seed);
                let start = u32::MAX - 500;
                assert_eq!(schedule.begin_sweep(&adv, start).count(), 3);
                let due = start.wrapping_add(adv.interval_us() + delay);
                assert_eq!(schedule.next_us, due);
                assert_eq!(schedule.window_start(due - 1, 0), None);
                assert_eq!(schedule.window_start(due, 0), Some(due));
            }
        }
    }

    #[test]
    fn peripheral_sweep_draws_once_regardless_of_channel_count_or_rx_time() {
        let mut sweep = AdvSchedule::new(0);
        let mut fragment = AdvSchedule::new(0);
        let mut index = 0;
        let mut delays = [false; 10];
        for round in 0..1_000 {
            let adv = AdvState {
                channel_map: if round % 2 == 0 { 0b111 } else { 0b010 },
                ..AdvState::default()
            };
            let start = sweep.next_us;
            let mut now = start;
            let channels = sweep.begin_sweep(&adv, start);
            fragment.begin_fragment(&adv, start, &mut index);
            let mut seen = 0;
            for channel in channels {
                seen |= 1 << (channel - 37);
                // Vary airtime, receive windows and scan responses.
                now = now.wrapping_add(300 + (round * 103 + u32::from(channel)) % 900);
                assert_eq!(sweep.next_us, fragment.next_us);
                assert_eq!(sweep.window_start(now, 0), None);
            }
            assert_eq!(seen, adv.channel_map);
            let delay = sweep.next_us.wrapping_sub(start) - adv.interval_us();
            assert!(delay <= 10_000);
            delays[(delay / 1000).min(9) as usize] = true;
        }
        assert!(delays.into_iter().all(|seen| seen));
    }

    #[test]
    fn pp_reserves_ahead_but_anchors_each_fragment_at_dispatch() {
        let adv = AdvState {
            channel_map: 0b101,
            ..AdvState::default()
        };
        let mut schedule = AdvSchedule::new(u32::MAX - 500);
        let mut links = LinkTable::<SessionLink<Aes128>, MAX_LINKS>::new(300);
        let mut index = 0;
        for (channel, duration) in [(37, 420), (39, 880), (37, 730)] {
            let target = schedule.next_us;
            let now = target.wrapping_sub(10_000);
            assert_eq!(schedule.window_start(now - 1, 10_000), None);
            let start_us = schedule.window_start(now, 10_000).unwrap();
            assert_eq!(start_us, target);
            let window = BackgroundWindow {
                kind: BackgroundKind::Advertising,
                start_us,
                end_us: start_us.wrapping_add(900),
                exit_us: 1_000,
                priority: 0,
            };
            links.insert_background(window, now).unwrap();
            let finish = target.wrapping_add(50_000);
            assert!(
                matches!(links.select(now, finish), Decision::Idle { until_us } if until_us == target)
            );
            let actual = target.wrapping_add(35);
            let Decision::RunBackground { ticket, .. } = links.select(actual, finish) else {
                panic!("expected an advertising grant");
            };
            links.begin_background(ticket, actual).unwrap();
            assert_eq!(schedule.begin_fragment(&adv, actual, &mut index), channel);
            let expected = actual.wrapping_add(adv.event_interval_us(schedule.rng as u16));
            links
                .complete_background(
                    ticket,
                    EventOutcome::Done {
                        consumed_event: false,
                        idle_at_us: actual.wrapping_add(duration),
                    },
                )
                .unwrap();
            assert_eq!(schedule.next_us, expected);
        }
        assert_eq!(links.overruns(), 0);
    }

    #[test]
    fn a_due_fragment_yields_to_connection_preparation() {
        for exit_us in [1_000, 160] {
            let link = SessionLink::new(Session::<Aes128>::new(
                params(),
                false,
                20_000,
                20_000,
                [0; 12],
                [0; 8],
            ));
            let prepare = link.window().prepare_us;
            let mut links = LinkTable::<_, MAX_LINKS>::new(300);
            links.insert(link).unwrap();
            let now = prepare - 500;
            let schedule = AdvSchedule::new(now);
            let start_us = schedule.window_start(now, 0).unwrap();
            links
                .insert_background(
                    BackgroundWindow {
                        kind: BackgroundKind::Advertising,
                        start_us,
                        end_us: start_us + 900,
                        exit_us,
                        priority: 0,
                    },
                    now,
                )
                .unwrap();
            assert_eq!(
                links.select(now, 100_000),
                Decision::Idle { until_us: prepare }
            );
            assert!(matches!(
                links.select(prepare, 100_000),
                Decision::Run { .. }
            ));
        }
    }

    #[test]
    fn cp_retries_only_the_missed_job_and_draws_on_actual_tx() {
        let adv = AdvState::default();
        let mut schedule = AdvSchedule::new(u32::MAX - 250);
        let mut index = 0;
        let mut next_scan = 0;
        let start = schedule.next_us;
        assert_eq!(schedule.begin_fragment(&adv, start, &mut index), 37);
        let pending = schedule.next_us;
        let rng = schedule.rng;
        schedule.retry_cp(start.wrapping_add(100), true, &mut next_scan);
        assert_eq!(next_scan, start.wrapping_add(1_100));
        assert_eq!(schedule.next_us, pending);
        schedule.retry_cp(pending, false, &mut next_scan);
        assert_eq!(next_scan, start.wrapping_add(1_100));
        assert_eq!(schedule.window_start(pending + 999, 0), None);
        assert_eq!(schedule.rng, rng);
        let actual = pending + 1_270;
        assert_eq!(schedule.window_start(actual, 0), Some(actual));
        assert_eq!(schedule.begin_fragment(&adv, actual, &mut index), 38);
        assert_ne!(schedule.rng, rng);
        assert_eq!(
            schedule.next_us,
            actual + adv.event_interval_us(schedule.rng as u16)
        );
    }
}
