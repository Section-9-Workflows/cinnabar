//! Measures actual frame work without changing its scheduling.
use std::{collections::BTreeMap, time::Duration};
use web_time::Instant;

pub(super) struct Timings {
    last: Instant,
    report_at: Instant,
    frames: u64,
    stages: BTreeMap<&'static str, (Duration, Duration)>,
}

impl Timings {
    pub(super) fn new() -> Self {
        let now = Instant::now();
        Self {
            last: now,
            report_at: now,
            frames: 0,
            stages: BTreeMap::new(),
        }
    }

    pub(super) fn begin(&mut self) {
        self.last = Instant::now();
        self.frames += 1;
    }

    pub(super) fn mark(&mut self, name: &'static str) {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last);
        self.last = now;
        let (total, peak) = self.stages.entry(name).or_default();
        *total += elapsed;
        *peak = (*peak).max(elapsed);
    }

    pub(super) fn report(&mut self) {
        if self.report_at.elapsed() < Duration::from_secs(5) {
            return;
        }
        for (stage, (total, peak)) in &self.stages {
            tracing::info!(
                stage,
                mean_ms = total.as_secs_f64() * 1000. / self.frames.max(1) as f64,
                peak_ms = peak.as_secs_f64() * 1000.,
                "Native frame work"
            );
        }
        self.stages.clear();
        self.frames = 0;
        self.report_at = Instant::now();
    }
}
