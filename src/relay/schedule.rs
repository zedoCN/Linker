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
    max_age: Duration,
    state: Mutex<Credit>,
}

struct Credit {
    policy: Policy,
    used: u64,
    available: f64,
    realtime: f64,
    updated: Instant,
    waiting: usize,
}

impl Budget {
    pub(crate) fn new(policy: Policy) -> Self {
        let burst = Self::burst(policy);
        Self {
            max_age: policy.max_age,
            state: Mutex::new(Credit {
                policy,
                used: 0,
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
        (self.state.lock().expect("relay credit").policy.rate as usize / 200).clamp(1, 8192)
    }

    pub(crate) fn max_age(&self) -> Duration {
        self.max_age
    }

    fn refill(&self, credit: &mut Credit, now: Instant) {
        let bytes =
            now.duration_since(credit.updated).as_secs_f64() * f64::from(credit.policy.rate);
        let cap = Self::burst(credit.policy);
        credit.available = (credit.available + bytes).min(cap);
        credit.realtime =
            (credit.realtime + bytes * f64::from(credit.policy.priority) / 100.).min(cap);
        credit.updated = now;
    }

    // A client updates this between select! iterations, cancelling any previous
    // wait. A zero rate disables client pacing. Relay rates are always positive.
    pub(crate) fn configure(&self, rate: u32, priority: u8) {
        let mut credit = self.state.lock().expect("relay credit");
        self.refill(&mut credit, Instant::now());
        let was_off = credit.policy.rate == 0;
        credit.policy.rate = rate;
        credit.policy.priority = priority;
        let cap = Self::burst(credit.policy);
        credit.available = if was_off {
            cap
        } else {
            credit.available.min(cap)
        };
        credit.realtime = if priority == 0 {
            0.
        } else {
            credit.realtime.min(cap)
        };
        credit.waiting = 0;
    }

    pub(crate) fn used(&self) -> u64 {
        self.state.lock().expect("relay credit").used
    }

    // Exactly one reliable writer per direction. Recheck on wake: a datagram may
    // have used part of the credit while the reliable stream was sleeping.
    pub(crate) async fn reliable(&self, bytes: usize) {
        loop {
            let wait = {
                let mut credit = self.state.lock().expect("relay credit");
                self.refill(&mut credit, Instant::now());
                if credit.policy.rate == 0 {
                    return;
                }
                // A block queued before switching from unlimited can exceed
                // the new burst. Charge the entire block and repay the debt.
                let need = (bytes as f64).min(Self::burst(credit.policy));
                let missing = need - credit.available;
                if missing <= 0. {
                    credit.available -= bytes as f64;
                    credit.used = credit.used.wrapping_add(bytes as u64);
                    credit.waiting = 0;
                    return;
                }
                credit.waiting = bytes;
                Duration::from_secs_f64(missing / f64::from(credit.policy.rate))
            };
            sleep(wait).await;
        }
    }

    pub(crate) fn datagram(&self, bytes: usize) -> bool {
        let mut credit = self.state.lock().expect("relay credit");
        self.refill(&mut credit, Instant::now());
        credit.policy.rate == 0 || credit.spend_datagram(bytes)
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
        self.used = self.used.wrapping_add(bytes as u64);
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
