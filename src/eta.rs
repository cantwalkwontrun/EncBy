// Language: en-GB
//! Measured, phase-local estimates. Bounds describe observed rate variation,
//! not a statistical confidence interval or a guarantee of completion time.
use std::collections::VecDeque;

const WARM_UP_SECONDS: f64 = 15.0;
const RECENT_SECONDS: f64 = 30.0;
const STALL_SECONDS: f64 = 15.0;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Estimate {
    pub seconds: f64,
    pub lower_seconds: f64,
    pub upper_seconds: f64,
    pub confidence: &'static str,
}

#[derive(Clone, Copy, Debug)]
struct Observation {
    elapsed: f64,
    completed: f64,
}

/// The caller supplies an active monotonic clock, excluding paused time.
/// Reuse only for comparable work in one phase; create a new estimator when
/// units, the total or the processing stage changes.
#[derive(Clone, Debug, Default)]
pub struct Estimator {
    samples: VecDeque<Observation>,
    first: Option<Observation>,
    last: Option<Observation>,
    last_advance: f64,
    advances: usize,
    total: f64,
    context: Option<u64>,
}
impl Estimator {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// A changed CPU budget, worker count or other throughput context needs
    /// fresh observations. The active clock may continue from the prior phase.
    pub fn update_for_context(
        &mut self,
        context: u64,
        active_elapsed: f64,
        completed: f64,
        total: f64,
    ) -> Option<Estimate> {
        if self.context != Some(context) {
            self.reset();
        }
        self.context = Some(context);
        let estimate = self.update(active_elapsed, completed, total);
        self.context = Some(context);
        estimate
    }

    pub fn update(&mut self, active_elapsed: f64, completed: f64, total: f64) -> Option<Estimate> {
        if !active_elapsed.is_finite()
            || !completed.is_finite()
            || !total.is_finite()
            || active_elapsed < 0.0
            || completed < 0.0
            || total <= 0.0
        {
            *self = Self::default();
            return None;
        }
        let sample = Observation {
            elapsed: active_elapsed,
            completed: completed.min(total),
        };
        let reset = self.last.is_some_and(|previous| {
            sample.elapsed < previous.elapsed
                || sample.completed < previous.completed
                || total != self.total
        });
        if reset {
            *self = Self::default();
        }
        self.total = total;
        if self.first.is_none() {
            self.first = Some(sample);
            self.last_advance = active_elapsed;
            self.samples.push_back(sample);
        }
        if self
            .last
            .is_some_and(|previous| sample.completed > previous.completed)
        {
            self.advances = self.advances.saturating_add(1);
            self.last_advance = active_elapsed;
        }
        self.last = Some(sample);
        // Bound memory independently of the producer's refresh frequency.
        if self
            .samples
            .back()
            .is_none_or(|previous| sample.elapsed - previous.elapsed >= 0.25)
        {
            self.samples.push_back(sample);
        }
        while self.samples.len() > 2
            && self
                .samples
                .get(1)
                .is_some_and(|old| sample.elapsed - old.elapsed >= RECENT_SECONDS)
        {
            self.samples.pop_front();
        }
        let first = self.first?;
        let age = sample.elapsed - first.elapsed;
        if sample.elapsed - self.last_advance >= STALL_SECONDS
            || age < WARM_UP_SECONDS
            || self.advances < 4
        {
            return None;
        }
        let recent = *self.samples.front()?;
        let overall_rate = (sample.completed - first.completed) / age;
        let recent_rate = (sample.completed - recent.completed) / (sample.elapsed - recent.elapsed);
        if !overall_rate.is_finite()
            || !recent_rate.is_finite()
            || overall_rate <= 0.0
            || recent_rate <= 0.0
        {
            return None;
        }
        let overall_cost = 1.0 / overall_rate;
        let recent_cost = 1.0 / recent_rate;
        // Blend seconds per unit rather than units per second. A sustained
        // slowdown has more influence than the earlier fast part of a file.
        let recent_weight = if recent_cost > overall_cost {
            0.85
        } else {
            0.65
        };
        let cost = recent_weight * recent_cost + (1.0 - recent_weight) * overall_cost;
        let remaining = (total - sample.completed).max(0.0);
        // Reaching the reported timestamp does not prove that muxing, stream
        // drains or readback have finished. Only the caller confirms completion.
        if remaining == 0.0 {
            return None;
        }
        let variation = (recent_cost / overall_cost).max(overall_cost / recent_cost);
        let confidence = if age >= 90.0 && variation <= 1.15 {
            "High"
        } else if age >= 45.0 && variation <= 1.4 {
            "Moderate"
        } else {
            "Low"
        };
        let margin = match confidence {
            "High" => 0.1,
            "Moderate" => 0.2,
            _ => 0.35,
        };
        let estimate = Estimate {
            seconds: remaining * cost,
            lower_seconds: remaining * recent_cost.min(overall_cost).min(cost) * (1.0 - margin),
            upper_seconds: remaining * recent_cost.max(overall_cost).max(cost) * (1.0 + margin),
            confidence,
        };
        if [
            estimate.seconds,
            estimate.lower_seconds,
            estimate.upper_seconds,
        ]
        .into_iter()
        .all(|value| value.is_finite() && value >= 0.0 && value <= i64::MAX as f64)
        {
            Some(estimate)
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warms_up_before_a_measured_constant_rate_and_narrows_its_range() {
        let mut estimator = Estimator::default();
        for elapsed in 0..15 {
            assert!(
                estimator
                    .update(elapsed as f64, elapsed as f64 * 2.0, 400.0)
                    .is_none()
            );
        }
        let early = estimator.update(15.0, 30.0, 400.0).unwrap();
        assert!((early.seconds - 185.0).abs() < 0.001);
        assert_eq!(early.confidence, "Low");
        let mut stable = early;
        for elapsed in 16..=100 {
            stable = estimator
                .update(elapsed as f64, elapsed as f64 * 2.0, 400.0)
                .unwrap();
        }
        assert_eq!(stable.confidence, "High");
        assert!((stable.seconds - 100.0).abs() < 0.001);
        assert!(
            (stable.upper_seconds / stable.lower_seconds)
                < early.upper_seconds / early.lower_seconds
        );
    }

    #[test]
    fn recent_sustained_slowdown_outweighs_fast_early_work() {
        let mut estimator = Estimator::default();
        for elapsed in 0..=60 {
            estimator.update(elapsed as f64, elapsed as f64 * 4.0, 1000.0);
        }
        let mut slow = None;
        for elapsed in 61..=100 {
            slow = estimator.update(elapsed as f64, 240.0 + (elapsed - 60) as f64, 1000.0);
        }
        let slow = slow.unwrap();
        let naive = 100.0 * (1000.0 - 280.0) / 280.0;
        assert!(slow.seconds > naive * 2.0);
        assert!(slow.seconds > 600.0 && slow.seconds < 720.0);
        assert!(slow.upper_seconds >= 720.0);
        assert_eq!(slow.confidence, "Low");
    }

    #[test]
    fn a_stall_drops_the_estimate_and_recovery_is_measured() {
        let mut estimator = Estimator::default();
        for elapsed in 0..=40 {
            estimator.update(elapsed as f64, elapsed as f64, 200.0);
        }
        assert!(estimator.update(54.0, 40.0, 200.0).is_some());
        assert!(estimator.update(55.0, 40.0, 200.0).is_none());
        assert!(estimator.update(60.0, 40.0, 200.0).is_none());
        assert!(estimator.update(61.0, 41.0, 200.0).is_some());
    }

    #[test]
    fn pause_exclusion_uses_active_clock_and_regression_restarts_warmup() {
        let mut estimator = Estimator::default();
        for elapsed in 0..=20 {
            estimator.update(elapsed as f64, elapsed as f64, 200.0);
        }
        let before = estimator.update(20.0, 20.0, 200.0).unwrap();
        // A long real pause makes no difference when active time is unchanged.
        assert_eq!(estimator.update(20.0, 20.0, 200.0), Some(before));
        assert!(estimator.update(0.0, 0.0, 200.0).is_none());
        assert!(estimator.update(20.0, 1.0, 200.0).is_none());
        assert!(estimator.update(21.0, 1.0, 400.0).is_none());
    }

    #[test]
    fn nonfinite_invalid_and_sparse_updates_never_invent_an_eta() {
        for (elapsed, done, total) in [
            (f64::NAN, 1.0, 100.0),
            (10.0, f64::INFINITY, 100.0),
            (10.0, 1.0, 0.0),
            (-1.0, 1.0, 100.0),
            (20.0, -1.0, 100.0),
        ] {
            assert!(Estimator::default().update(elapsed, done, total).is_none());
        }
        let mut sparse = Estimator::default();
        sparse.update(0.0, 0.0, 100.0);
        assert!(sparse.update(60.0, 1.0, 100.0).is_none());
    }

    #[test]
    fn changed_throughput_context_relearns_without_reusing_the_old_rate() {
        let mut estimator = Estimator::default();
        for elapsed in 0..=30 {
            estimator.update_for_context(1, elapsed as f64, elapsed as f64 * 4.0, 1000.0);
        }
        assert!(
            estimator
                .update_for_context(1, 30.0, 120.0, 1000.0)
                .is_some()
        );
        assert!(
            estimator
                .update_for_context(2, 31.0, 121.0, 1000.0)
                .is_none()
        );
        for elapsed in 32..46 {
            assert!(
                estimator
                    .update_for_context(2, elapsed as f64, 90.0 + elapsed as f64, 1000.0)
                    .is_none()
            );
        }
        let slower = estimator
            .update_for_context(2, 46.0, 136.0, 1000.0)
            .unwrap();
        assert!((slower.seconds - 864.0).abs() < 0.001);
    }

    #[test]
    fn explicit_reset_removes_prior_bounds_and_needs_a_new_warm_up() {
        let mut estimator = Estimator::default();
        for elapsed in 0..=30 {
            estimator.update(elapsed as f64, elapsed as f64, 100.0);
        }
        estimator.reset();
        assert!(estimator.update(30.0, 30.0, 100.0).is_none());
        assert!(estimator.update(44.0, 44.0, 100.0).is_none());
    }
}
