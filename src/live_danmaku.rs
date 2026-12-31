use std::collections::VecDeque;
use std::time::Instant;

use crate::ui::layout_danmaku;

pub const LIVE_DM_MAX_ON_SCREEN: usize = 24;

#[derive(Clone, Debug)]
pub struct LiveDmItem {
    pub t: f64,
    pub text: String,
    pub w: f32,
    pub lane: usize,
    pub travel: f64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LiveDmStats {
    pub pushed: u64,
    pub admitted: u64,
    pub dropped_full: u64,
    pub dropped_cap: u64,
    pub on_screen: usize,
    pub max_on_screen: usize,
    pub lanes: usize,
}

pub struct LiveDanmaku {
    start: Instant,
    pending: VecDeque<(f64, String)>,
    items: Vec<LiveDmItem>,
    cfg: Option<(usize, u32, u32, u32)>,
    stats: LiveDmStats,
}

impl LiveDanmaku {
    pub fn new() -> Self {
        LiveDanmaku {
            start: Instant::now(),
            pending: VecDeque::new(),
            items: Vec::new(),
            cfg: None,
            stats: LiveDmStats::default(),
        }
    }

    pub fn clear(&mut self) {
        self.start = Instant::now();
        self.pending.clear();
        self.items.clear();
        self.cfg = None;
        self.stats = LiveDmStats::default();
    }

    pub fn now(&self) -> f64 {
        self.start.elapsed().as_secs_f64()
    }

    fn quantize(t: f64) -> f64 {
        (t * 1000.0).round() / 1000.0
    }

    pub fn push(&mut self, text: &str) {
        let t = Self::quantize(self.now());
        self.push_at(text, t);
    }

    fn push_at(&mut self, text: &str, t: f64) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        self.stats.pushed += 1;
        self.pending.push_back((t, text.to_string()));
    }

    pub fn has_activity(&self) -> bool {
        if !self.pending.is_empty() {
            return true;
        }
        let now = self.now();
        self.items.iter().any(|it| it.t <= now && now <= it.t + it.travel)
    }

    pub fn items(&self) -> &[LiveDmItem] {
        &self.items
    }

    pub fn stats(&self) -> LiveDmStats {
        self.stats
    }

    pub fn reconcile(&mut self, lanes: usize, base: f32, sw: f32, speed: f32) {
        let now = self.now();
        self.reconcile_at(now, lanes, base, sw, speed);
    }

    fn source_list(items: &[LiveDmItem]) -> Vec<(u64, String)> {
        items
            .iter()
            .map(|it| ((it.t * 1000.0).round() as u64, it.text.clone()))
            .collect()
    }

    fn relayout(&mut self, lanes: usize, base: f32, sw: f32, speed: f32) {
        let old = std::mem::take(&mut self.items);
        let src = Self::source_list(&old);
        let slots = layout_danmaku(&src, lanes, base, sw, speed);
        self.items = slots
            .into_iter()
            .map(|s| {
                let o = &old[s.idx];
                LiveDmItem {
                    t: o.t,
                    text: o.text.clone(),
                    w: s.w,
                    lane: s.lane,
                    travel: s.travel,
                }
            })
            .collect();
    }

    fn reconcile_at(&mut self, now: f64, lanes: usize, base: f32, sw: f32, speed: f32) {
        let lanes = lanes.clamp(1, 16);
        let base = base.max(4.0);
        let sw = sw.max(64.0);
        let speed = speed.max(1.0);
        self.items.retain(|it| now <= it.t + it.travel);
        let cfg = (lanes, base.to_bits(), sw.to_bits(), speed.to_bits());
        if self.cfg != Some(cfg) {
            if !self.items.is_empty() {
                self.relayout(lanes, base, sw, speed);
            }
            self.cfg = Some(cfg);
        }
        self.stats.lanes = lanes;
        if !self.pending.is_empty() {
            let pending: Vec<(f64, String)> = self.pending.drain(..).collect();
            for (pt, text) in pending {
                if now - pt > 20.0 {
                    continue;
                }
                if self.items.len() >= LIVE_DM_MAX_ON_SCREEN {
                    self.stats.dropped_cap += 1;
                    continue;
                }
                let mut src = Self::source_list(&self.items);
                let ms = (pt * 1000.0).round() as u64;
                src.push((ms, text.clone()));
                let last = src.len() - 1;
                let slots = layout_danmaku(&src, lanes, base, sw, speed);
                if slots.iter().any(|s| s.idx == last) {
                    let old = std::mem::take(&mut self.items);
                    let mut next = Vec::with_capacity(slots.len());
                    for s in slots {
                        if s.idx == last {
                            next.push(LiveDmItem {
                                t: ms as f64 / 1000.0,
                                text: text.clone(),
                                w: s.w,
                                lane: s.lane,
                                travel: s.travel,
                            });
                        } else {
                            let o = &old[s.idx];
                            next.push(LiveDmItem {
                                t: o.t,
                                text: o.text.clone(),
                                w: s.w,
                                lane: s.lane,
                                travel: s.travel,
                            });
                        }
                    }
                    self.items = next;
                    self.stats.admitted += 1;
                } else {
                    self.stats.dropped_full += 1;
                }
            }
        }
        let on = self.items.iter().filter(|it| now <= it.t + it.travel).count();
        self.stats.on_screen = on;
        if on > self.stats.max_on_screen {
            self.stats.max_on_screen = on;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn push_many(d: &mut LiveDanmaku, texts: &[String], t: f64) {
        for s in texts {
            d.push_at(s, t);
        }
    }

    #[test]
    fn push_clear_roundtrip() {
        let mut d = LiveDanmaku::new();
        d.push("  ");
        d.push("666");
        d.push("主播好");
        d.reconcile_at(0.1, 2, 18.0, 900.0, 150.0);
        assert_eq!(d.stats().pushed, 2);
        assert_eq!(d.stats().admitted, 2);
        assert_eq!(d.items().len(), 2);
        assert_eq!(d.items()[0].text, "666");
        d.clear();
        assert_eq!(d.items().len(), 0);
        assert_eq!(d.stats(), LiveDmStats::default());
        assert!(!d.has_activity());
    }

    #[test]
    fn lane_full_drops_instead_of_overlapping() {
        let mut d = LiveDanmaku::new();
        let batch: Vec<String> = (0..5).map(|i| format!("msg{i}")).collect();
        push_many(&mut d, &batch, 0.0);
        d.reconcile_at(0.05, 2, 18.0, 900.0, 150.0);
        assert_eq!(d.items().len(), 2);
        let s = d.stats();
        assert_eq!(s.pushed, 5);
        assert_eq!(s.admitted, 2);
        assert_eq!(s.dropped_full, 3);
        assert_eq!(s.dropped_cap, 0);
        assert_eq!(s.max_on_screen, 2);
        let a = &d.items()[0];
        let b = &d.items()[1];
        assert_ne!(a.lane, b.lane);
    }

    #[test]
    fn lane_spacing_rejects_second_item_on_busy_lane() {
        let mut d = LiveDanmaku::new();
        d.push_at("666", 0.0);
        d.push_at("777", 0.1);
        d.push_at("888", 0.2);
        d.reconcile_at(0.2, 2, 18.0, 900.0, 150.0);
        assert_eq!(d.items().len(), 2);
        assert_eq!(d.stats().dropped_full, 1);
        assert_eq!(d.stats().dropped_cap, 0);
    }

    #[test]
    fn on_screen_cap_drops_and_offscreen_frees_capacity() {
        let mut d = LiveDanmaku::new();
        let first: Vec<String> = (0..16).map(|i| format!("a{i}")).collect();
        push_many(&mut d, &first, 0.0);
        d.reconcile_at(0.05, 16, 18.0, 4000.0, 150.0);
        assert_eq!(d.items().len(), 16);
        let second: Vec<String> = (0..8).map(|i| format!("b{i}")).collect();
        push_many(&mut d, &second, 1.0);
        d.reconcile_at(1.05, 16, 18.0, 4000.0, 150.0);
        assert_eq!(d.items().len(), LIVE_DM_MAX_ON_SCREEN);
        assert_eq!(d.stats().max_on_screen, LIVE_DM_MAX_ON_SCREEN);
        let third: Vec<String> = (0..4).map(|i| format!("c{i}")).collect();
        push_many(&mut d, &third, 1.2);
        d.reconcile_at(1.25, 16, 18.0, 4000.0, 150.0);
        assert_eq!(d.items().len(), LIVE_DM_MAX_ON_SCREEN);
        assert_eq!(d.stats().dropped_cap, 4);
        assert_eq!(d.stats().dropped_full, 0);
        d.reconcile_at(40.0, 16, 18.0, 4000.0, 150.0);
        assert_eq!(d.items().len(), 0);
        assert_eq!(d.stats().on_screen, 0);
        d.push_at("after", 40.5);
        d.reconcile_at(40.6, 16, 18.0, 4000.0, 150.0);
        assert_eq!(d.items().len(), 1);
        assert_eq!(d.stats().admitted, 25);
    }

    #[test]
    fn resize_relayouts_existing_items() {
        let mut d = LiveDanmaku::new();
        let batch: Vec<String> = (0..3).map(|i| format!("弹幕{i}")).collect();
        push_many(&mut d, &batch, 0.0);
        push_many(&mut d, &batch, 1.0);
        d.reconcile_at(1.05, 3, 18.0, 800.0, 150.0);
        let before: Vec<usize> = d.items().iter().map(|it| it.lane).collect();
        let travel_before = d.items()[0].travel;
        assert_eq!(before, vec![0, 1, 2, 0, 1, 2]);
        d.reconcile_at(1.1, 3, 18.0, 1500.0, 150.0);
        let after: Vec<usize> = d.items().iter().map(|it| it.lane).collect();
        assert_eq!(after, vec![0, 1, 2, 0, 1, 2]);
        assert!(d.items()[0].travel > travel_before);
        d.reconcile_at(1.2, 2, 18.0, 1500.0, 150.0);
        assert_eq!(d.items().len(), 4);
    }
}
