//! Bounded per-attempt samples and summaries.
use serde::{Deserialize, Serialize};

const MAX_POINTS: usize = 1800;

#[derive(Default, Deserialize, Serialize)]
pub struct Profile {
    pub partial: bool,
    pub points: Vec<Point>,
    level: u32,
    tail_samples: usize,
    rss_samples: u64,
    rss_total: u64,
}

#[derive(Deserialize, Serialize)]
pub struct Point {
    #[serde(rename = "t")]
    pub elapsed_seconds: f64,
    #[serde(rename = "r")]
    pub peak_rss_bytes: Option<u64>,
    #[serde(rename = "p")]
    pub peak_elapsed_seconds: Option<f64>,
    #[serde(rename = "rs")]
    pub rss_seconds: f64,
    #[serde(rename = "c")]
    pub cpu_seconds: f64,
    #[serde(rename = "cs")]
    pub cpu_coverage_seconds: f64,
}

impl Point {
    fn merge(&mut self, next: Self) {
        self.elapsed_seconds = next.elapsed_seconds;
        if next.peak_rss_bytes > self.peak_rss_bytes {
            self.peak_rss_bytes = next.peak_rss_bytes;
            self.peak_elapsed_seconds = next.peak_elapsed_seconds;
        }
        self.rss_seconds += next.rss_seconds;
        self.cpu_seconds += next.cpu_seconds;
        self.cpu_coverage_seconds += next.cpu_coverage_seconds;
    }

    pub fn mean_cpus(&self) -> Option<f64> {
        (self.cpu_coverage_seconds > 0.0).then(|| self.cpu_seconds / self.cpu_coverage_seconds)
    }
}

#[derive(Serialize)]
pub struct Summary {
    pub mean_rss_bytes: Option<f64>,
    pub peak_rss_bytes: Option<u64>,
    pub peak_elapsed_seconds: Option<f64>,
    pub peak_runtime_percent: Option<f64>,
    pub mean_cpus: Option<f64>,
    pub rss_coverage_seconds: f64,
    pub seconds_at_90_percent: Option<f64>,
    pub seconds_at_75_percent: Option<f64>,
    pub runtime_percent_at_90_percent: Option<f64>,
    pub runtime_percent_at_75_percent: Option<f64>,
    pub downsampled: bool,
}

impl Profile {
    pub fn observe(&mut self, elapsed: f64, duration: f64, rss: Option<u64>, cpu: Option<f64>) {
        if duration <= 0.0 || (rss.is_none() && cpu.is_none()) {
            return;
        }
        if let Some(rss) = rss {
            self.rss_samples += 1;
            self.rss_total += rss;
        }
        let point = Point {
            elapsed_seconds: elapsed,
            peak_rss_bytes: rss,
            peak_elapsed_seconds: rss.map(|_| elapsed),
            rss_seconds: rss.map_or(0.0, |_| duration),
            cpu_seconds: cpu.unwrap_or_default(),
            cpu_coverage_seconds: cpu.map_or(0.0, |_| duration),
        };
        if self.tail_samples == 1 << self.level && self.points.len() == MAX_POINTS {
            let mut points = std::mem::take(&mut self.points).into_iter();
            while let Some(mut first) = points.next() {
                first.merge(points.next().unwrap());
                self.points.push(first);
            }
            self.level += 1;
            self.tail_samples *= 2;
        }
        if self.points.is_empty() || self.tail_samples == 1 << self.level {
            self.points.push(point);
            self.tail_samples = 1;
        } else {
            self.points.last_mut().unwrap().merge(point);
            self.tail_samples += 1;
        }
    }

    pub fn has_rss(&self) -> bool {
        self.rss_samples > 0
    }

    pub fn summary(&self, runtime: f64) -> Summary {
        let peak = self
            .points
            .iter()
            .rev()
            .max_by_key(|point| point.peak_rss_bytes);
        let peak_rss_bytes = peak.and_then(|point| point.peak_rss_bytes);
        let peak_elapsed_seconds = peak.and_then(|point| point.peak_elapsed_seconds);
        let threshold = |fraction: f64| {
            peak_rss_bytes.map(|peak| {
                self.points
                    .iter()
                    .filter(|point| {
                        point
                            .peak_rss_bytes
                            .is_some_and(|rss| rss as f64 >= fraction * peak as f64)
                    })
                    .map(|point| point.rss_seconds)
                    .sum()
            })
        };
        let seconds_at_90_percent = threshold(0.90);
        let seconds_at_75_percent = threshold(0.75);
        let runtime_percent = |seconds: Option<f64>| {
            seconds
                .filter(|_| runtime > 0.0)
                .map(|seconds| 100.0 * seconds / runtime)
        };
        let cpu_seconds: f64 = self.points.iter().map(|point| point.cpu_seconds).sum();
        let cpu_coverage: f64 = self
            .points
            .iter()
            .map(|point| point.cpu_coverage_seconds)
            .sum();
        Summary {
            mean_rss_bytes: self
                .has_rss()
                .then(|| self.rss_total as f64 / self.rss_samples as f64),
            peak_rss_bytes,
            peak_elapsed_seconds,
            peak_runtime_percent: peak_elapsed_seconds
                .filter(|_| runtime > 0.0)
                .map(|elapsed| 100.0 * elapsed / runtime),
            mean_cpus: (cpu_coverage > 0.0).then(|| cpu_seconds / cpu_coverage),
            rss_coverage_seconds: self.points.iter().map(|point| point.rss_seconds).sum(),
            seconds_at_90_percent,
            seconds_at_75_percent,
            runtime_percent_at_90_percent: runtime_percent(seconds_at_90_percent),
            runtime_percent_at_75_percent: runtime_percent(seconds_at_75_percent),
            downsampled: self.level > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downsampling_preserves_peak_time_and_weighted_cpu() {
        let mut profile = Profile::default();
        for second in 1..=10_000 {
            let rss = if second == 123 { 1000 } else { 100 };
            profile.observe(second as f64, 1.0, Some(rss), Some(2.0));
            assert!(profile.points.len() <= MAX_POINTS);
        }
        profile.observe(10_002.0, 2.0, None, Some(8.0));
        let summary = profile.summary(10_002.0);
        assert_eq!(summary.peak_rss_bytes, Some(1000));
        assert_eq!(summary.peak_elapsed_seconds, Some(123.0));
        assert_eq!(summary.rss_coverage_seconds, 10_000.0);
        assert_eq!(summary.mean_cpus, Some(20_008.0 / 10_002.0));
    }
}
