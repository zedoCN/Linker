//! Local, per-member traffic control. No policy data is exchanged with the peer.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::time::Duration;

const MAX_KIB: u32 = u32::MAX / 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrafficPolicy {
    /// Fixed rate, or upper bound when adaptation is enabled.
    pub uplink_kib: Option<u32>,
    pub adaptive: Option<Adaptive>,
    pub udp_priority: u8,
    /// Eligible uncompressed TCP read size. Zero keeps FIFO order.
    pub interactive_bytes: u16,
}

impl Default for TrafficPolicy {
    fn default() -> Self {
        Self {
            uplink_kib: None,
            adaptive: None,
            udp_priority: 60,
            interactive_bytes: 0,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Adaptive {
    pub min_kib: u32,
    pub start_kib: u32,
    pub target_ms: u16,
}

impl Default for Adaptive {
    fn default() -> Self {
        Self {
            min_kib: 32,
            start_kib: 256,
            target_ms: 35,
        }
    }
}

impl TrafficPolicy {
    pub(crate) fn validate(&self) -> Result<()> {
        ensure!(
            self.uplink_kib.is_none_or(|v| (32..=MAX_KIB).contains(&v)),
            "每成员上行限速须为 32 到 4194303 KiB/s"
        );
        ensure!(self.udp_priority <= 90, "UDP 优先份额须为 0 到 90%");
        ensure!(
            self.interactive_bytes <= 2048,
            "交互优先块上限须为 0 到 2048 字节"
        );
        if let Some(a) = self.adaptive {
            ensure!(
                (32..=a.start_kib).contains(&a.min_kib) && a.start_kib <= self.ceiling(),
                "自动调速需满足 32 ≤ 最低 ≤ 起始 ≤ 上限（KiB/s）"
            );
            ensure!(
                (5..=500).contains(&a.target_ms),
                "排队目标须为 5 到 500 毫秒"
            );
        }
        Ok(())
    }

    fn ceiling(self) -> u32 {
        self.uplink_kib.unwrap_or(8192)
    }

    pub(crate) fn initial(self) -> u32 {
        self.adaptive
            .map_or(self.uplink_kib.unwrap_or(0), |a| a.start_kib)
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    #[default]
    Sampling,
    Idle,
    Increase,
    Hold,
    Decrease,
    Timeout,
}

#[derive(Clone, Copy, Default, Serialize)]
pub struct Feedback {
    pub decision: Decision,
    pub queue_ms: Option<u64>,
    pub delivered_kib_s: Option<u64>,
}

pub(crate) struct Controller {
    policy: TrafficPolicy,
    pub rate: u32,
    baseline: Option<Duration>,
    high: bool,
    growth_wait: Duration,
    cruising: bool,
    last_peer: Option<(u64, tokio::time::Instant)>,
    pub feedback: Feedback,
}

impl Controller {
    pub(crate) fn new(policy: TrafficPolicy) -> Self {
        Self {
            policy,
            rate: policy.initial(),
            baseline: None,
            high: false,
            growth_wait: Duration::ZERO,
            cruising: false,
            last_peer: None,
            feedback: Feedback::default(),
        }
    }

    pub(crate) fn configure(&mut self, next: TrafficPolicy) {
        if self.policy.adaptive != next.adaptive || self.policy.uplink_kib != next.uplink_kib {
            *self = Self::new(next);
        } else {
            self.policy = next;
        }
    }

    // The authenticated peer reports raw delivered bytes, including decompressed
    // data. This is a goodput estimate, never a trusted sending allowance.
    pub(crate) fn peer_report(&mut self, bytes: u64, now: tokio::time::Instant) {
        self.feedback.delivered_kib_s =
            self.last_peer.replace((bytes, now)).and_then(|(last, at)| {
                let elapsed = now.duration_since(at);
                if !(Duration::from_millis(100)..=Duration::from_secs(3)).contains(&elapsed) {
                    return None;
                }
                Some(
                    (bytes.checked_sub(last)? as f64 / elapsed.as_secs_f64() / 1024.).round()
                        as u64,
                )
            });
    }

    pub(crate) fn sample(&mut self, rtt: Option<Duration>, sent: u64, elapsed: Duration) {
        let Some(auto) = self.policy.adaptive else {
            return;
        };
        let target = Duration::from_millis(auto.target_ms.into());
        let queue = rtt.map(|rtt| {
            let base = self.baseline.get_or_insert(rtt);
            *base = (*base).min(rtt);
            rtt.saturating_sub(*base)
        });
        let draining = queue
            .zip(self.feedback.queue_ms)
            .is_some_and(|(delay, last)| delay.as_millis() + 5 < u128::from(last));
        self.feedback.queue_ms = queue.map(|q| q.as_millis() as u64);
        let utilization =
            sent as f64 / (self.rate as f64 * 1024. * elapsed.as_secs_f64().max(0.001));
        let high = queue.is_none_or(|q| q > target);
        self.feedback.decision = if elapsed < Duration::from_millis(100) {
            Decision::Sampling
        } else if utilization < 0.35 {
            Decision::Idle
        } else if high && !draining && (self.high || queue.is_none_or(|q| q >= target * 2)) {
            self.rate = (self.rate * 3 / 4).max(auto.min_kib);
            self.growth_wait = Duration::from_secs(2);
            self.cruising = true;
            if queue.is_some() {
                Decision::Decrease
            } else {
                Decision::Timeout
            }
        } else if !self.growth_wait.is_zero() {
            self.growth_wait = self.growth_wait.saturating_sub(elapsed);
            Decision::Hold
        } else if utilization >= 0.8
            && queue.is_some_and(|q| q <= target / 2)
            && self.rate < self.policy.ceiling()
        {
            let step = if self.cruising {
                (self.rate / 32).max(4)
            } else {
                (self.rate / 8).max(8)
            };
            self.rate = (self.rate + step).min(self.policy.ceiling());
            self.growth_wait = Duration::from_millis(750);
            Decision::Increase
        } else {
            Decision::Hold
        };
        self.high = high && utilization >= 0.35;
        if rtt.is_none() {
            self.feedback.delivered_kib_s = None;
            self.last_peer = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_or_restarted_peer_counters_have_no_goodput_sample() {
        let mut control = Controller::new(TrafficPolicy::default());
        let now = tokio::time::Instant::now();
        control.peer_report(1024, now);
        assert_eq!(control.feedback.delivered_kib_s, None);
        control.peer_report(2048, now + Duration::from_millis(250));
        assert_eq!(control.feedback.delivered_kib_s, Some(4));
        control.peer_report(0, now + Duration::from_secs(1));
        assert_eq!(control.feedback.delivered_kib_s, None);
        control.peer_report(2048, now + Duration::from_secs(5));
        assert_eq!(control.feedback.delivered_kib_s, None);
    }

    #[test]
    fn rejects_invalid_policies_and_preserves_manual_mode() {
        let p = TrafficPolicy::default();
        assert_eq!(p.initial(), 0);
        assert_eq!(
            TrafficPolicy {
                uplink_kib: Some(420),
                ..p
            }
            .initial(),
            420
        );
        for bad in [
            TrafficPolicy {
                udp_priority: 91,
                ..p
            },
            TrafficPolicy {
                interactive_bytes: 2049,
                ..p
            },
            TrafficPolicy {
                uplink_kib: Some(MAX_KIB + 1),
                ..p
            },
            TrafficPolicy {
                adaptive: Some(Adaptive::default()),
                uplink_kib: Some(128),
                ..p
            },
            TrafficPolicy {
                adaptive: Some(Adaptive {
                    min_kib: 300,
                    ..Default::default()
                }),
                ..p
            },
            TrafficPolicy {
                adaptive: Some(Adaptive {
                    target_ms: 1,
                    ..Default::default()
                }),
                ..p
            },
        ] {
            assert!(bad.validate().is_err());
        }
    }
    #[test]
    fn grows_only_under_load_and_distinguishes_a_spike_from_congestion() {
        let policy = TrafficPolicy {
            adaptive: Some(Adaptive::default()),
            uplink_kib: Some(280),
            ..Default::default()
        };
        let mut c = Controller::new(policy);
        let second = Duration::from_secs(1);
        let fast = Some(Duration::from_millis(100));
        let slow = Some(Duration::from_millis(140));
        let load = 300 * 1024;
        c.sample(fast, 0, second);
        assert_eq!(c.rate, 256);
        c.sample(fast, load, second);
        assert_eq!(c.rate, 280);
        c.sample(slow, load, second);
        assert_eq!(c.rate, 280);
        c.sample(slow, load, second);
        assert_eq!(c.rate, 210);
        c.configure(TrafficPolicy {
            udp_priority: 0,
            ..policy
        });
        for _ in 0..2 {
            c.sample(fast, load, second);
            assert_eq!(c.rate, 210);
        }
        c.sample(fast, load, second);
        assert!(c.rate > 210);
        for _ in 0..12 {
            c.sample(None, load, second);
        }
        assert_eq!(c.rate, 32);
        assert_eq!(c.feedback.decision, Decision::Timeout);
        c.configure(TrafficPolicy::default());
        assert_eq!(c.rate, 0);
        assert_eq!(c.feedback.queue_ms, None);
    }
}
