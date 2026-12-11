use std::time::Duration;

use serde::Serialize;

use crate::relay::WireCounters;

pub(crate) const PROBE_INTERVAL: Duration = Duration::from_millis(500);
pub(crate) const WINDOW_PROBES: u8 = 5;
pub(crate) const REQUIRED_WINDOWS: u8 = 2;
pub(crate) const QUIC_COOLDOWN: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkQualityState {
    #[default]
    Disabled,
    Observing,
    Degraded,
    CoolingDown,
    ProbingQuic,
    Switching,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkQualityCause {
    ProbeTimeouts,
    QuicLoss,
    HighRtt,
    HighJitter,
}

impl LinkQualityCause {
    pub(crate) fn fallback_reason(self) -> &'static str {
        match self {
            Self::ProbeTimeouts => "QUIC 探测反复超时，已切换到 TCP/TLS",
            Self::QuicLoss => "QUIC 丢包持续偏高，已切换到 TCP/TLS",
            Self::HighRtt => "QUIC 往返延迟持续升高，已切换到 TCP/TLS",
            Self::HighJitter => "QUIC 往返延迟持续波动，已切换到 TCP/TLS",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct LinkQualitySnapshot {
    pub state: LinkQualityState,
    pub probes: u8,
    pub consecutive_windows: u8,
    pub window: Option<LinkQualityWindow>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct LinkQualityWindow {
    pub probe_samples: u8,
    pub probe_timeouts: u8,
    pub sent_packets: Option<u64>,
    pub lost_packets: Option<u64>,
    pub loss_percent: Option<f64>,
    pub median_rtt_ms: Option<f64>,
    pub jitter_ms: Option<f64>,
    pub cause: Option<LinkQualityCause>,
}

pub(crate) struct ProbeWindow {
    initial: WireCounters,
    rtts: Vec<f64>,
    pub(crate) probes: u8,
}

impl ProbeWindow {
    pub(crate) fn new(initial: WireCounters) -> Self {
        Self {
            initial,
            rtts: Vec::with_capacity(WINDOW_PROBES.into()),
            probes: 0,
        }
    }

    pub(crate) fn record(&mut self, rtt: Option<Duration>) -> bool {
        self.probes += 1;
        if let Some(rtt) = rtt {
            self.rtts.push(rtt.as_micros() as f64 / 1000.0);
        }
        self.probes == WINDOW_PROBES
    }

    pub(crate) fn finish(mut self, current: WireCounters) -> LinkQualityWindow {
        let sent_packets = current
            .sent_packets
            .zip(self.initial.sent_packets)
            .and_then(|(end, start)| end.checked_sub(start));
        let lost_packets = current
            .lost_packets
            .zip(self.initial.lost_packets)
            .and_then(|(end, start)| end.checked_sub(start));
        let loss_percent = sent_packets.zip(lost_packets).and_then(|(sent, lost)| {
            (sent > 0).then(|| 100.0 * lost.min(sent) as f64 / sent as f64)
        });
        let mut diffs = self
            .rtts
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).abs())
            .collect::<Vec<_>>();
        // One isolated RTT spike can inflate two adjacent differences.
        diffs.sort_unstable_by(f64::total_cmp);
        let jitter_ms = diffs.get(diffs.len().saturating_sub(1) / 2).copied();
        let probe_samples = self.rtts.len() as u8;
        LinkQualityWindow {
            probe_samples,
            probe_timeouts: self.probes - probe_samples,
            sent_packets,
            lost_packets,
            loss_percent,
            median_rtt_ms: median(&mut self.rtts),
            jitter_ms,
            cause: None,
        }
    }
}

impl LinkQualityWindow {
    pub(crate) fn classify(&mut self, baseline_ms: Option<f64>) {
        self.cause = if self.probe_timeouts >= 2 {
            Some(LinkQualityCause::ProbeTimeouts)
        } else if self.has_loss(24, 6, 20.0) || self.has_loss(200, 8, 3.5) {
            Some(LinkQualityCause::QuicLoss)
        } else if self.probe_samples >= 4
            && self
                .median_rtt_ms
                .zip(baseline_ms)
                .is_some_and(|(rtt, baseline)| {
                    rtt >= 150.0 && rtt >= baseline * 2.0 && rtt >= baseline + 100.0
                })
        {
            Some(LinkQualityCause::HighRtt)
        } else if self.probe_samples == WINDOW_PROBES
            && self.jitter_ms.is_some_and(|jitter| jitter >= 100.0)
        {
            Some(LinkQualityCause::HighJitter)
        } else {
            None
        };
    }

    fn has_loss(&self, min_sent: u64, min_lost: u64, min_percent: f64) -> bool {
        self.sent_packets.is_some_and(|sent| sent >= min_sent)
            && self.lost_packets.is_some_and(|lost| lost >= min_lost)
            && self.loss_percent.is_some_and(|loss| loss >= min_percent)
    }

    pub(crate) fn healthy_for_recovery(&self, baseline_ms: f64) -> bool {
        let max_rtt_ms = 120.0_f64.max(baseline_ms * 1.5).max(baseline_ms + 50.0);
        self.probe_samples == WINDOW_PROBES
            && self.median_rtt_ms.is_some_and(|rtt| rtt <= max_rtt_ms)
            && self.jitter_ms.is_some_and(|jitter| jitter <= 40.0)
            && self.lost_packets.is_some_and(|lost| lost <= 1)
    }
}

fn median(samples: &mut [f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable_by(f64::total_cmp);
    let middle = samples.len() / 2;
    Some((samples[(samples.len() - 1) / 2] + samples[middle]) / 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counters(sent: u64, lost: u64) -> WireCounters {
        WireCounters {
            sent: 0,
            received: 0,
            sent_packets: Some(sent),
            lost_packets: Some(lost),
        }
    }

    fn window(samples: [Option<u64>; 5], sent: u64, lost: u64) -> LinkQualityWindow {
        let mut window = ProbeWindow::new(counters(1_000, 120));
        for sample in samples {
            window.record(sample.map(Duration::from_millis));
        }
        let mut current = window.finish(counters(1_000 + sent, 120 + lost));
        current.classify(Some(50.0));
        current
    }

    #[test]
    fn requires_enough_loss_samples_and_ignores_one_rtt_spike() {
        assert_eq!(window([Some(50); 5], 15, 10).cause, None);
        assert_eq!(window([Some(50); 5], 100, 12).cause, None);
        assert_eq!(window([Some(50); 5], 300, 6).cause, None);
        assert_eq!(
            window([Some(50), Some(50), Some(600), Some(50), Some(50)], 100, 0).cause,
            None
        );
        assert_eq!(
            window([Some(50); 5], 24, 6).cause,
            Some(LinkQualityCause::QuicLoss)
        );
        assert_eq!(
            window([Some(50); 5], 300, 15).cause,
            Some(LinkQualityCause::QuicLoss)
        );
    }

    #[test]
    fn separates_relative_delay_jitter_and_probe_timeouts() {
        assert_eq!(
            window([Some(180); 5], 24, 0).cause,
            Some(LinkQualityCause::HighRtt)
        );
        assert_eq!(
            window([Some(50), Some(180), Some(50), Some(180), Some(50)], 24, 0).cause,
            Some(LinkQualityCause::HighJitter)
        );
        assert_eq!(
            window([Some(50), None, Some(50), None, Some(50)], 24, 0).cause,
            Some(LinkQualityCause::ProbeTimeouts)
        );
        assert_eq!(
            window([Some(50), None, Some(50), Some(50), Some(50)], 24, 0).cause,
            None
        );
    }

    #[test]
    fn recovery_requires_every_probe_and_applies_stricter_limits() {
        assert!(window([Some(75); 5], 15, 1).healthy_for_recovery(50.0));
        assert!(!window([Some(125); 5], 15, 0).healthy_for_recovery(50.0));
        assert!(!window([Some(75); 5], 15, 2).healthy_for_recovery(50.0));
        assert!(
            !window([Some(75), None, Some(75), Some(75), Some(75)], 15, 0)
                .healthy_for_recovery(50.0)
        );
    }
}
