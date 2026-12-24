//! Geometric circle detection over relative pointer motion.
//!
//! Parameters and arithmetic are identical to `PointerCircleDetector.swift`, so a
//! gesture that bypasses a guarded Mac also bypasses a guarded PC.

#[derive(Debug, Clone)]
struct Configuration {
    minimum_width: f64,
    minimum_height: f64,
    minimum_duration: f64,
    maximum_duration: f64,
    maximum_idle_gap: f64,
    maximum_closure_ratio: f64,
    minimum_area_ratio: f64,
    minimum_path_ratio: f64,
    maximum_path_ratio: f64,
    minimum_sample_count: usize,
}

impl Default for Configuration {
    fn default() -> Self {
        Self {
            minimum_width: 120.0,
            minimum_height: 120.0,
            minimum_duration: 0.2,
            maximum_duration: 3.0,
            maximum_idle_gap: 0.35,
            maximum_closure_ratio: 0.4,
            minimum_area_ratio: 0.2,
            minimum_path_ratio: 1.2,
            maximum_path_ratio: 6.0,
            minimum_sample_count: 12,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    x: f64,
    y: f64,
    timestamp: f64,
}

#[derive(Debug, Clone, Copy)]
struct Metrics {
    sample_count: usize,
    duration: f64,
    width: f64,
    height: f64,
    closure_ratio: f64,
    area_ratio: f64,
    path_ratio: f64,
}

/// Timestamps are seconds on any monotonic clock.
#[derive(Debug, Clone, Default)]
pub struct PointerCircleDetector {
    configuration: Configuration,
    samples: Vec<Sample>,
    current_x: f64,
    current_y: f64,
    last_motion_at: Option<f64>,
}

impl PointerCircleDetector {
    /// Feeds one relative motion and returns whether it completed a circle.
    pub fn observe(&mut self, delta_x: f64, delta_y: f64, timestamp: f64) -> bool {
        if delta_x == 0.0 && delta_y == 0.0 {
            return false;
        }

        if let Some(last) = self.last_motion_at
            && (timestamp < last || timestamp - last > self.configuration.maximum_idle_gap)
        {
            self.reset_path();
        }

        if self.samples.is_empty() {
            self.push_sample(timestamp);
        }
        self.current_x += delta_x;
        self.current_y += delta_y;
        self.last_motion_at = Some(timestamp);
        self.push_sample(timestamp);
        self.discard_expired_samples(timestamp);

        let Some(metrics) = self.calculate_metrics() else {
            return false;
        };
        let is_circle = self.is_circle(&metrics);
        if is_circle {
            self.reset_path();
        }
        is_circle
    }

    fn is_circle(&self, metrics: &Metrics) -> bool {
        let limits = &self.configuration;
        metrics.sample_count >= limits.minimum_sample_count
            && metrics.duration >= limits.minimum_duration
            && metrics.width >= limits.minimum_width
            && metrics.height >= limits.minimum_height
            && metrics.closure_ratio <= limits.maximum_closure_ratio
            && metrics.area_ratio >= limits.minimum_area_ratio
            && metrics.path_ratio >= limits.minimum_path_ratio
            && metrics.path_ratio <= limits.maximum_path_ratio
    }

    fn push_sample(&mut self, timestamp: f64) {
        self.samples.push(Sample {
            x: self.current_x,
            y: self.current_y,
            timestamp,
        });
    }

    fn discard_expired_samples(&mut self, timestamp: f64) {
        let cutoff = timestamp - self.configuration.maximum_duration;
        if let Some(first_valid) = self.samples.iter().position(|s| s.timestamp >= cutoff) {
            self.samples.drain(..first_valid);
        }
    }

    fn calculate_metrics(&self) -> Option<Metrics> {
        let (first, last) = (self.samples.first()?, self.samples.last()?);
        if self.samples.len() < 3 {
            return None;
        }

        let (mut minimum_x, mut maximum_x) = (first.x, first.x);
        let (mut minimum_y, mut maximum_y) = (first.y, first.y);
        for sample in &self.samples {
            minimum_x = minimum_x.min(sample.x);
            maximum_x = maximum_x.max(sample.x);
            minimum_y = minimum_y.min(sample.y);
            maximum_y = maximum_y.max(sample.y);
        }
        let width = maximum_x - minimum_x;
        let height = maximum_y - minimum_y;
        if width <= 0.0 || height <= 0.0 {
            return None;
        }

        let mut path_length = 0.0;
        let mut twice_signed_area = 0.0;
        for pair in self.samples.windows(2) {
            let (start, end) = (pair[0], pair[1]);
            path_length += (end.x - start.x).hypot(end.y - start.y);
            twice_signed_area += start.x * end.y - end.x * start.y;
        }
        twice_signed_area += last.x * first.y - first.x * last.y;

        let closure_distance = (last.x - first.x).hypot(last.y - first.y);
        Some(Metrics {
            sample_count: self.samples.len(),
            duration: last.timestamp - first.timestamp,
            width,
            height,
            closure_ratio: closure_distance / width.min(height),
            area_ratio: twice_signed_area.abs() / 2.0 / (width * height),
            path_ratio: path_length / (width + height),
        })
    }

    fn reset_path(&mut self) {
        self.samples.clear();
        self.current_x = 0.0;
        self.current_y = 0.0;
        self.last_motion_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::f64::consts::PI;

    fn feed_arc(
        detector: &mut PointerCircleDetector,
        radius: f64,
        radians: f64,
        start_time: f64,
    ) -> bool {
        const STEPS: usize = 64;
        let (mut previous_x, mut previous_y) = (0.0, 0.0);
        let mut detected = false;
        for step in 1..=STEPS {
            let angle = radians * step as f64 / STEPS as f64;
            let x = radius * angle.cos() - radius;
            let y = radius * angle.sin();
            detected |= detector.observe(
                x - previous_x,
                y - previous_y,
                start_time + step as f64 * 0.015,
            );
            (previous_x, previous_y) = (x, y);
        }
        detected
    }

    #[test]
    fn defaults_match_macos() {
        let c = Configuration::default();
        assert_eq!((c.minimum_width, c.minimum_height), (120.0, 120.0));
        assert_eq!((c.minimum_duration, c.maximum_duration), (0.2, 3.0));
        assert_eq!((c.maximum_idle_gap, c.maximum_closure_ratio), (0.35, 0.4));
        assert_eq!(
            (
                c.minimum_area_ratio,
                c.minimum_path_ratio,
                c.maximum_path_ratio
            ),
            (0.2, 1.2, 6.0)
        );
        assert_eq!(c.minimum_sample_count, 12);
    }

    #[test]
    fn detects_clockwise_and_counterclockwise_circles() {
        for direction in [-1.0, 1.0] {
            let mut detector = PointerCircleDetector::default();
            assert!(feed_arc(&mut detector, 150.0, direction * 2.0 * PI, 0.0));
        }
    }

    #[test]
    fn rejects_straight_and_backtracking_swipes() {
        let mut straight = PointerCircleDetector::default();
        let mut backtracking = PointerCircleDetector::default();
        for index in 0..80 {
            let at = f64::from(index) * 0.02;
            assert!(!straight.observe(10.0, 0.0, at));
            let delta = if index < 40 { 10.0 } else { -10.0 };
            assert!(!backtracking.observe(delta, 0.0, at));
        }
    }

    #[test]
    fn rejects_an_open_arc() {
        let mut detector = PointerCircleDetector::default();
        assert!(!feed_arc(&mut detector, 150.0, 1.5 * PI, 0.0));
    }

    #[test]
    fn rejects_a_circle_that_is_too_small() {
        let mut detector = PointerCircleDetector::default();
        assert!(!feed_arc(&mut detector, 50.0, 2.0 * PI, 0.0));
    }

    #[test]
    fn idle_gap_starts_a_new_gesture() {
        let mut detector = PointerCircleDetector::default();
        feed_arc(&mut detector, 150.0, PI, 0.0);
        assert!(!feed_arc(&mut detector, 150.0, PI, 2.0));
    }

    #[test]
    fn a_completed_circle_does_not_immediately_repeat() {
        let mut detector = PointerCircleDetector::default();
        assert!(feed_arc(&mut detector, 150.0, 2.0 * PI, 0.0));
        assert!(!detector.observe(1.0, 1.0, 0.97));
    }
}
