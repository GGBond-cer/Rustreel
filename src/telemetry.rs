//! P2-2: stage-level latency windows (decode wait / optical flow / synthesis / present)
//! and the pending-seek UI snapshot. Pure data structures so they can be unit-tested
//! without spinning up D3D11 or a decoder.
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::time::{Duration, Instant};

pub const STAGE_WINDOW: usize = 240;

#[derive(Clone, Debug)]
pub struct StageWindow {
    q: VecDeque<f32>,
}

impl Default for StageWindow {
    fn default() -> Self {
        Self {
            q: VecDeque::with_capacity(STAGE_WINDOW),
        }
    }
}

impl StageWindow {
    pub fn push(&mut self, ms: f32) {
        if !ms.is_finite() || ms < 0.0 {
            return;
        }
        if self.q.len() >= STAGE_WINDOW {
            self.q.pop_front();
        }
        self.q.push_back(ms);
    }

    pub fn count(&self) -> usize {
        self.q.len()
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.q.is_empty()
    }

    #[cfg(test)]
    pub fn max(&self) -> f32 {
        self.q.iter().copied().fold(0.0f32, f32::max)
    }

    fn sorted(&self) -> Vec<f32> {
        let mut v: Vec<f32> = self.q.iter().copied().collect();
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        v
    }

    fn pct_sorted(v: &[f32], p: f32) -> f32 {
        if v.is_empty() {
            0.0
        } else {
            let i = (((v.len() - 1) as f32) * p).round() as usize;
            v[i.min(v.len() - 1)]
        }
    }

    pub fn p50(&self) -> f32 {
        let v = self.sorted();
        Self::pct_sorted(&v, 0.50)
    }

    pub fn p95(&self) -> f32 {
        let v = self.sorted();
        Self::pct_sorted(&v, 0.95)
    }


    pub fn to_json(&self) -> Value {
        let v = self.sorted();
        let r = |x: f32| ((x * 100.0).round()) / 100.0;
        json!({
            "count": v.len(),
            "p50": r(Self::pct_sorted(&v, 0.50)),
            "p95": r(Self::pct_sorted(&v, 0.95)),
            "max": r(*v.last().unwrap_or(&0.0)),
        })
    }
}

#[derive(Clone, Debug, Default)]
pub struct StageMetrics {
    pub decode_wait: StageWindow,
    pub flow: StageWindow,
    pub synth: StageWindow,
    pub present: StageWindow,
}

impl StageMetrics {
    pub fn to_json(&self) -> Value {
        json!({
            "window": STAGE_WINDOW,
            "decode_wait_ms": self.decode_wait.to_json(),
            "flow_ms": self.flow.to_json(),
            "synth_ms": self.synth.to_json(),
            "present_ms": self.present.to_json(),
        })
    }
}

/// Snapshot of an in-flight seek: keeps the progress bar and time readout at
/// the requested target instead of snapping back to the last presented frame
/// while the decoder is still catching up.
#[derive(Clone, Copy, Debug)]
pub struct SeekSnapshot {
    pub target_s: f64,
    pub started: Instant,
}

impl SeekSnapshot {
    pub fn new(target_s: f64) -> Self {
        Self {
            target_s: target_s.max(0.0),
            started: Instant::now(),
        }
    }

    pub fn display_pos_s(&self, dur_s: f64) -> f64 {
        if dur_s > 0.0 {
            self.target_s.clamp(0.0, dur_s)
        } else {
            self.target_s.max(0.0)
        }
    }

    /// Resolve once the decoder actually reaches the requested target, or after
    /// a safety timeout so a failed seek cannot pin the progress bar forever.
    pub fn settled(&self, pts_s: f64, elapsed: Duration) -> bool {
        elapsed >= Duration::from_millis(3000) || pts_s + 0.25 >= self.target_s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_window_percentiles() {
        let mut w = StageWindow::default();
        for i in 1..=100 {
            w.push(i as f32);
        }
        assert_eq!(w.count(), 100);
        assert!((w.p50() - 50.0).abs() < 1.01);
        assert!((w.p95() - 95.0).abs() < 1.01);
        assert_eq!(w.max(), 100.0);
    }

    #[test]
    fn stage_window_keeps_latest_samples_and_rejects_bad_values() {
        let mut w = StageWindow::default();
        w.push(f32::NAN);
        w.push(-1.0);
        assert!(w.is_empty());
        for i in 0..(STAGE_WINDOW + 10) {
            w.push(i as f32);
        }
        assert_eq!(w.count(), STAGE_WINDOW);
        assert_eq!(w.max(), (STAGE_WINDOW + 9) as f32);
    }

    #[test]
    fn seek_snapshot_holds_target_until_frame_arrives() {
        let snap = SeekSnapshot::new(42.0);
        assert!((snap.display_pos_s(100.0) - 42.0).abs() < 1e-9);
        assert!((snap.display_pos_s(30.0) - 30.0).abs() < 1e-9);
        assert!(!snap.settled(12.0, Duration::from_millis(100)));
        assert!(snap.settled(41.8, Duration::from_millis(100)));
        assert!(snap.settled(42.5, Duration::from_millis(100)));
        assert!(snap.settled(0.0, Duration::from_millis(3100)));
    }

    #[test]
    fn stage_metrics_json_has_all_four_buckets() {
        let mut m = StageMetrics::default();
        m.decode_wait.push(1.5);
        m.flow.push(2.5);
        m.synth.push(0.8);
        m.present.push(0.4);
        let v = m.to_json();
        for k in ["decode_wait_ms", "flow_ms", "synth_ms", "present_ms"] {
            assert_eq!(v[k]["count"], 1);
            assert!(v[k]["p50"].as_f64().unwrap() > 0.0);
            assert!(v[k]["p95"].is_number());
        }
    }
}