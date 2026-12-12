//! Hysteria's Brutal congestion control for quinn (xray `congestion/brutal`).
//!
//! Brutal sends at a fixed rate whatever the loss, raised by the measured loss so that the
//! delivered rate stays at the target: rate = bps / ack rate, with the ack rate taken over the
//! last 5 seconds (at least 50 samples, at most compensated down to 0.8).
//!
//! As in hysteria, packets are paced at exactly `bps / ack_rate`, through the
//! `Controller::pacing_rate` hook of the vendored quinn-proto (quinn itself paces at 1.25
//! windows per RTT), and the window is twice the rate over the RTT. The window only caps what
//! is in flight; here it also covers the peer's ACK delay: `2 * bps * (rtt + 25 ms) /
//! ack_rate`. hysteria's `2 * bps * rtt` stalls whenever the client holds an ACK longer than
//! the path RTT (loopback measured 0.10-0.23 of the rate at 50 Mbps).

use std::any::Any;
use std::sync::Arc;
use std::time::{Duration, Instant};

use quinn_proto::congestion::{Controller, ControllerFactory};

const SLOT_COUNT: u64 = 5;
const MIN_SAMPLE_COUNT: u64 = 50;
const MIN_ACK_RATE: f64 = 0.8;
/// The window before the first RTT sample (quic-go's in hysteria).
const NO_RTT_WINDOW: u64 = 10240;
/// hysteria's `congestionWindowMultiplier`: the pacer, not the window, sets the rate.
const WINDOW_MULTIPLIER: f64 = 2.0;
/// The default `max_ack_delay` of QUIC (RFC 9000 18.2), added to the RTT for the window.
const ACK_DELAY_ALLOWANCE: Duration = Duration::from_millis(25);

/// Builds a Brutal controller sending at `bytes_per_second`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BrutalConfig {
    pub bytes_per_second: u64,
}

impl ControllerFactory for BrutalConfig {
    fn build(self: Arc<Self>, now: Instant, current_mtu: u16) -> Box<dyn Controller> {
        Box::new(Brutal::new(self.bytes_per_second, now, current_mtu))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct Slot {
    second: u64,
    acked: u64,
    lost: u64,
}

#[derive(Debug, Clone)]
struct Brutal {
    bps: u64,
    mtu: u64,
    rtt: Duration,
    start: Instant,
    slots: [Slot; SLOT_COUNT as usize],
    ack_rate: f64,
}

impl Brutal {
    fn new(bps: u64, now: Instant, mtu: u16) -> Self {
        Self {
            bps,
            mtu: u64::from(mtu),
            rtt: Duration::ZERO,
            start: now,
            slots: [Slot::default(); SLOT_COUNT as usize],
            ack_rate: 1.0,
        }
    }

    fn slot(&mut self, now: Instant) -> &mut Slot {
        // Seconds count from 1 so that an unused slot (second 0) is never current.
        let second = now.saturating_duration_since(self.start).as_secs() + 1;
        let slot = &mut self.slots[(second % SLOT_COUNT) as usize];
        if slot.second != second {
            *slot = Slot {
                second,
                acked: 0,
                lost: 0,
            };
        }
        slot
    }

    fn update_ack_rate(&mut self, now: Instant) {
        let current = now.saturating_duration_since(self.start).as_secs() + 1;
        let oldest = current.saturating_sub(SLOT_COUNT);
        let (acked, lost) = self
            .slots
            .iter()
            .filter(|slot| slot.second != 0 && slot.second >= oldest)
            .fold((0, 0), |(acked, lost), slot| {
                (acked + slot.acked, lost + slot.lost)
            });
        self.ack_rate = if acked + lost < MIN_SAMPLE_COUNT {
            1.0
        } else {
            (acked as f64 / (acked + lost) as f64).max(MIN_ACK_RATE)
        };
    }
}

impl Controller for Brutal {
    fn on_ack(
        &mut self,
        now: Instant,
        _sent: Instant,
        _bytes: u64,
        _app_limited: bool,
        rtt: &quinn_proto::RttEstimator,
    ) {
        self.rtt = rtt.get();
        self.slot(now).acked += 1;
    }

    fn on_end_acks(
        &mut self,
        now: Instant,
        _in_flight: u64,
        _app_limited: bool,
        _largest_packet_num_acked: Option<u64>,
    ) {
        self.update_ack_rate(now);
    }

    fn on_congestion_event(
        &mut self,
        now: Instant,
        _sent: Instant,
        _is_persistent_congestion: bool,
        lost_bytes: u64,
    ) {
        // quinn reports lost bytes, hysteria counts lost packets.
        let packets = lost_bytes.div_ceil(self.mtu.max(1)).max(1);
        self.slot(now).lost += packets;
        self.update_ack_rate(now);
    }

    fn on_mtu_update(&mut self, new_mtu: u16) {
        self.mtu = u64::from(new_mtu);
    }

    fn window(&self) -> u64 {
        if self.rtt.is_zero() {
            return NO_RTT_WINDOW;
        }
        let in_flight_time = (self.rtt + ACK_DELAY_ALLOWANCE).as_secs_f64();
        let window = self.bps as f64 * in_flight_time * WINDOW_MULTIPLIER / self.ack_rate;
        (window as u64).max(self.mtu)
    }

    fn pacing_rate(&self) -> Option<u64> {
        Some((self.bps as f64 / self.ack_rate) as u64)
    }

    fn clone_box(&self) -> Box<dyn Controller> {
        Box::new(self.clone())
    }

    fn initial_window(&self) -> u64 {
        NO_RTT_WINDOW
    }

    fn into_any(self: Box<Self>) -> Box<dyn Any> {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_and_pacing_rate_follow_the_rate_raised_by_measured_loss() {
        let start = Instant::now();
        let mut brutal = Brutal::new(1_000_000, start, 1200);
        assert_eq!(brutal.window(), NO_RTT_WINDOW);
        assert_eq!(brutal.pacing_rate(), Some(1_000_000));
        // Twice the rate over RTT + 25 ms of ACK delay.
        brutal.rtt = Duration::from_millis(100);
        assert_eq!(brutal.window(), 250_000);

        // Too few samples: no compensation.
        let now = start + Duration::from_millis(500);
        for _ in 0..30 {
            brutal.slot(now).acked += 1;
        }
        brutal.on_congestion_event(now, now, false, 1200 * 10);
        assert_eq!(brutal.ack_rate, 1.0);

        // 90 acked, 10 lost: 0.9.
        for _ in 0..60 {
            brutal.slot(now).acked += 1;
        }
        brutal.on_end_acks(now, 0, false, None);
        assert!((brutal.ack_rate - 0.9).abs() < 1e-9, "{}", brutal.ack_rate);
        assert!(
            brutal.window().abs_diff(277_777) <= 1,
            "{}",
            brutal.window()
        );
        assert_eq!(brutal.pacing_rate(), Some(1_111_111));

        // Heavy loss is compensated only down to 0.8.
        brutal.on_congestion_event(now, now, false, 1200 * 200);
        assert_eq!(brutal.ack_rate, MIN_ACK_RATE);
        assert!(
            brutal.window().abs_diff(312_500) <= 1,
            "{}",
            brutal.window()
        );
        assert!(brutal.pacing_rate().unwrap().abs_diff(1_250_000) <= 1);

        // Samples older than five seconds no longer count.
        let later = start + Duration::from_secs(7);
        brutal.on_end_acks(later, 0, false, None);
        assert_eq!(brutal.ack_rate, 1.0);
    }

    #[test]
    fn window_covers_ack_delay_and_at_least_one_packet() {
        // Loopback: the RTT is negligible, the window is the ACK-delay allowance.
        let mut brutal = Brutal::new(6_553_600, Instant::now(), 1200);
        brutal.rtt = Duration::from_micros(100);
        assert!(
            brutal.window().abs_diff(328_990) <= 1,
            "{}",
            brutal.window()
        );
        let mut slow = Brutal::new(10_000, Instant::now(), 1200);
        slow.rtt = Duration::from_micros(100);
        assert_eq!(slow.window(), 1200);
        slow.on_mtu_update(1400);
        assert_eq!(slow.window(), 1400);
    }

    /// quinn's other controllers keep the window-derived pacing.
    #[test]
    fn only_brutal_sets_a_pacing_rate() {
        let now = Instant::now();
        for factory in [
            Arc::new(quinn_proto::congestion::CubicConfig::default())
                as Arc<dyn ControllerFactory + Send + Sync>,
            Arc::new(quinn_proto::congestion::BbrConfig::default()),
            Arc::new(quinn_proto::congestion::NewRenoConfig::default()),
        ] {
            assert_eq!(factory.build(now, 1200).pacing_rate(), None);
        }
        let brutal = Arc::new(BrutalConfig {
            bytes_per_second: 13_107_200,
        });
        assert_eq!(brutal.build(now, 1200).pacing_rate(), Some(13_107_200));
    }
}
