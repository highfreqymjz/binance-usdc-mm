//! Censored likelihood for the model's conditional service allocation.
use mm_core::control::model::{ConditionalServiceLaw, ServiceCondition, ServiceRow, truncated_service_mean};
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct IntervalCount {
    lower: u64,
    upper: u64,
    count: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cohort {
    fitted: ServiceRow,
    intervals: Vec<IntervalCount>,
}

const SERVICE_SAMPLE_VERSION: u32 = 1;

#[derive(Clone, Serialize, Deserialize)]
#[serde(try_from = "StoredServiceCalibration")]
pub(super) struct ServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    pub revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredServiceCalibration {
    sample_version: u32,
    cohorts: Vec<Cohort>,
    revision: u64,
    resource_omissions: u64,
    inconsistent: u64,
}

impl Default for ServiceCalibration {
    fn default() -> Self {
        Self { sample_version: SERVICE_SAMPLE_VERSION, cohorts: Vec::new(), revision: 0,
            resource_omissions: 0, inconsistent: 0 }
    }
}

impl TryFrom<StoredServiceCalibration> for ServiceCalibration {
    type Error = &'static str;

    fn try_from(stored: StoredServiceCalibration) -> Result<Self, Self::Error> {
        if stored.sample_version != SERVICE_SAMPLE_VERSION {
            return Err("service calibration sample version mismatch");
        }
        let mut previous_condition = None;
        for cohort in &stored.cohorts {
            let condition = cohort.fitted.condition;
            if condition.ordinary_lots == 0
                || condition.ordinary_lots > (1u64 << 53)
                || condition.order_lots == 0
                || condition.side > 1
                || !cohort.fitted.allocation_probability.is_finite()
                || !(0.0..=1.0).contains(&cohort.fitted.allocation_probability)
                || previous_condition.is_some_and(|previous| previous >= condition)
            {
                return Err("invalid conditional service cohort");
            }
            previous_condition = Some(condition);

            let mut observations = 0u64;
            let mut censored = 0u64;
            let mut seen_intervals = std::collections::BTreeSet::new();
            for interval in &cohort.intervals {
                if interval.lower > interval.upper
                    || interval.upper > condition.ordinary_lots
                    || interval.count == 0
                    || !seen_intervals.insert((interval.lower, interval.upper))
                {
                    return Err("invalid conditional service interval");
                }
                observations = observations.checked_add(interval.count)
                    .ok_or("conditional service observation count overflow")?;
                if interval.upper > interval.lower {
                    censored = censored.checked_add(interval.count)
                        .ok_or("conditional service censor count overflow")?;
                }
            }
            if observations != cohort.fitted.observations
                || censored != cohort.fitted.censored
                || observations == 0
            {
                return Err("conditional service cohort counts do not match its intervals");
            }
        }
        Ok(Self {
            sample_version: stored.sample_version,
            cohorts: stored.cohorts,
            revision: stored.revision,
            resource_omissions: stored.resource_omissions,
            inconsistent: stored.inconsistent,
        })
    }
}

impl ServiceCalibration {
    pub fn law(&self) -> ConditionalServiceLaw {
        ConditionalServiceLaw { rows: self.cohorts.iter().map(|cohort| cohort.fitted.clone()).collect() }
    }

    pub fn observations(&self) -> u64 {
        self.cohorts.iter().map(|cohort| cohort.fitted.observations).fold(0, u64::saturating_add)
    }

    pub fn observations_for(&self, condition: ServiceCondition) -> u64 {
        self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition)
            .ok().map_or(0, |index| self.cohorts[index].fitted.observations)
    }

    pub fn observe(&mut self, condition: ServiceCondition, filled: u64, work_limit: usize, byte_limit: usize) {
        let n = condition.ordinary_lots;
        if n == 0 || n > (1u64 << 53) || condition.order_lots == 0 || filled > n || filled > condition.order_lots {
            self.inconsistent = self.inconsistent.saturating_add(1);
            return;
        }
        let upper = if filled == condition.order_lots { n } else { filled };
        let key = self.cohorts.binary_search_by_key(&condition, |cohort| cohort.fitted.condition);
        let intervals = key.ok().map(|index| &self.cohorts[index].intervals);
        let duplicate = intervals.and_then(|rows| rows.iter().position(|row| (row.lower, row.upper) == (filled, upper)));
        let cost = intervals.into_iter().flatten().try_fold(0usize, |total, row| {
            total.checked_add(usize::try_from(row.upper - row.lower + 1).ok()?)
        }).and_then(|cost| cost.checked_add(if duplicate.is_some() { 0 } else { usize::try_from(upper - filled + 1).ok()? }))
            .and_then(|cost| cost.checked_mul(64));
        let bytes = self.cohorts.iter().try_fold(0usize, |total, cohort| {
            total.checked_add(std::mem::size_of::<Cohort>())?.checked_add(cohort.intervals.len().checked_mul(std::mem::size_of::<IntervalCount>())?)
        }).and_then(|size| size.checked_add(std::mem::size_of::<Cohort>() + std::mem::size_of::<IntervalCount>()))
            .and_then(|size| size.checked_mul(2));
        if cost.is_none_or(|cost| cost > work_limit) || bytes.is_none_or(|bytes| bytes > byte_limit) {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        // Admit allocations before modifying the fitted cohort. A failed
        // allocation must leave both its likelihood and revision untouched.
        if key.is_err() && self.cohorts.try_reserve(1).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        if let Ok(index) = key {
            if duplicate.is_none() && self.cohorts[index].intervals.try_reserve(1).is_err() {
                self.resource_omissions = self.resource_omissions.saturating_add(1);
                return;
            }
        }
        let mut new_intervals = Vec::new();
        if key.is_err() && new_intervals.try_reserve_exact(1).is_err() {
            self.resource_omissions = self.resource_omissions.saturating_add(1);
            return;
        }
        let index = match key {
            Ok(index) => index,
            Err(index) => {
                self.cohorts.insert(index, Cohort {
                    fitted: ServiceRow { condition, allocation_probability: 0.0, observations: 0, censored: 0 },
                    intervals: new_intervals,
                });
                index
            }
        };
        let cohort = &mut self.cohorts[index];
        match duplicate {
            Some(index) => cohort.intervals[index].count = cohort.intervals[index].count.saturating_add(1),
            None => cohort.intervals.push(IntervalCount { lower: filled, upper, count: 1 }),
        }
        cohort.fitted.observations = cohort.fitted.observations.saturating_add(1);
        cohort.fitted.censored = cohort.fitted.censored.saturating_add(u64::from(upper > filled));
        // The censored-binomial score in logit(p) is E[S | interval] - np.
        // Its sign brackets the maximum of this log-concave likelihood.
        let mut low = 0.0;
        let mut high = 1.0;
        for _ in 0..64 {
            let p = low + (high - low) / 2.0;
            if p == low || p == high { break; }
            let score: f64 = cohort.intervals.iter().map(|row| row.count as f64
                * (truncated_service_mean(n, p, row.lower, row.upper) - n as f64 * p)).sum();
            if score > 0.0 { low = p; } else { high = p; }
        }
        cohort.fitted.allocation_probability = if cohort.intervals.iter().all(|row| row.lower == 0) { 0.0 }
            else if cohort.intervals.iter().all(|row| row.upper == n) { 1.0 }
            else { low + (high - low) / 2.0 };
        self.revision = self.revision.saturating_add(1);
    }
}
