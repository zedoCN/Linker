//! One token bucket per encrypted circuit and direction, shared by both transports.
use std::{sync::Mutex, time::Duration};
use tokio::time::{Instant, sleep};

use crate::relay_datagram::MAX_FRAME;

#[derive(Clone, Copy)]
pub(crate) struct Policy {
    pub rate: u32,
    pub priority: u8,
    pub max_age: Duration,
}

pub(crate) struct Budget {
    policy: Policy,
    state: Mutex<Credit>,
}

struct Credit {
    available: f64,
    realtime: f64,
    updated: Instant,
    waiting: usize,
}

impl Budget {
    pub(crate) fn new(policy: Policy) -> Self {
        let burst = Self::burst(policy);
        Self {
            policy,
            state: Mutex::new(Credit {
                available: burst,
                realtime: if policy.priority == 0 { 0. } else { burst },
                updated: Instant::now(),
                waiting: 0,
            }),
        }
    }

    fn burst(policy: Policy) -> f64 {
        (f64::from(policy.rate) * 0.01).clamp(MAX_FRAME as f64, 32_768.)
    }

    pub(crate) fn chunk(&self) -> usize {
        (self.policy.rate as usize / 200).clamp(1, 8192)
    }

    pub(crate) fn max_age(&self) -> Duration {
        self.policy.max_age
    }

    fn refill(&self, credit: &mut Credit, now: Instant) {
        let bytes = now.duration_since(credit.updated).as_secs_f64() * f64::from(self.policy.rate);
        let cap = Self::burst(self.policy);
        credit.available = (credit.available + bytes).min(cap);
        credit.realtime =
            (credit.realtime + bytes * f64::from(self.policy.priority) / 100.).min(cap);
        credit.updated = now;
    }

    // Exactly one reliable writer per direction. Recheck on wake: a datagram may
    // have used part of the credit while the reliable stream was sleeping.
    pub(crate) async fn reliable(&self, bytes: usize) {
        debug_assert!(bytes as f64 <= Self::burst(self.policy));
        loop {
            let wait = {
                let mut credit = self.state.lock().expect("relay credit");
                self.refill(&mut credit, Instant::now());
                let missing = bytes as f64 - credit.available;
                if missing <= 0. {
                    credit.available -= bytes as f64;
                    credit.waiting = 0;
                    return;
                }
                credit.waiting = bytes;
                Duration::from_secs_f64(missing / f64::from(self.policy.rate))
            };
            sleep(wait).await;
        }
    }

    pub(crate) fn datagram(&self, bytes: usize) -> bool {
        let mut credit = self.state.lock().expect("relay credit");
        self.refill(&mut credit, Instant::now());
        credit.spend_datagram(bytes)
    }
}

impl Credit {
    fn spend_datagram(&mut self, bytes: usize) -> bool {
        let size = bytes as f64;
        // Idle bandwidth belongs to either class. When TCP is waiting, UDP
        // can jump the queue only within its priority share. Charge the SAME
        // bucket, allowing at most one packet of debt to absorb timer jitter.
        let spare = self.available >= size + self.waiting as f64;
        if !spare && (self.realtime < size || self.available < 0.) {
            return false;
        }
        self.available -= size;
        self.realtime = (self.realtime - size).max(0.);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn budget(priority: u8) -> Budget {
        Budget::new(Policy {
            rate: 100_000,
            priority,
            max_age: Duration::from_millis(50),
        })
    }

    #[test]
    fn spare_capacity_is_shared_and_priority_cannot_create_unbounded_credit() {
        for share in [0, 60] {
            let b = budget(share);
            let mut credit = b.state.lock().unwrap();
            credit.waiting = 500;
            credit.available = 700.;
            assert!(credit.spend_datagram(100));
            assert_eq!(credit.spend_datagram(500), share != 0);
            credit.realtime = 0.;
            credit.available = 500.;
            assert!(!credit.spend_datagram(500));
            credit.waiting = 0;
            assert!(credit.spend_datagram(500));
        }
    }

    #[tokio::test]
    async fn tcp_and_udp_use_one_rate_not_two() {
        let b = budget(60);
        let started = Instant::now();
        for _ in 0..40 {
            assert!(b.datagram(400));
            b.reliable(600).await;
        }
        // 40,000 bytes at 100k/s minus one initial burst and one packet of debt.
        assert!(started.elapsed() >= Duration::from_millis(310));
    }
}
