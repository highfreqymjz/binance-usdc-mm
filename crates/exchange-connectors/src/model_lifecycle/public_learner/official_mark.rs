//! Official-Mark observations on their actual discrete update clock. The
//! conditional coordinates come from the public QR-Hawkes filter. Fitted
//! moments and their subsequent scores remain estimates until future state,
//! clock and omitted-path coverage can qualify an economic risk enclosure.
use super::*;
use mm_core::control::interval::Interval;
use mm_core::control::mark_risk::MarkReceiptPair;
use mm_core::control::model::MarketLaw;

const COORDINATES: usize = 5;
const RESPONSES: usize = 3;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    record_sequence: u64,
    receive_ns: u64,
    price_atoms: i64,
    /// The Mark's venue precision below the atom (`OfficialMark::residual`);
    /// absent where the venue gave none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    residual: Option<mm_core::facts::SubAtoms>,
    epoch: u64,
    connection: Option<u32>,
    market_basis_sha256: String,
    coordinates: [f64; COORDINATES],
}
impl Observation {
    fn exact_atoms(&self) -> Result<i128> {
        mm_core::facts::exact_atoms(self.price_atoms, self.residual)
    }
}

/// The change between two exact Official Marks (`OfficialMark::exact_atoms`)
/// in ticks of `tick` price atoms.
fn change_ticks(after: i128, before: i128, tick: i64) -> Result<f64> {
    let denominator = i128::from(tick)
        .checked_mul(10_i128.pow(u32::from(mm_core::facts::MARK_EXACT_SCALE)))
        .filter(|denominator| *denominator > 0)
        .ok_or("Official-Mark tick unit is invalid")?;
    let change = after.checked_sub(before).ok_or("Official-Mark change overflow")?;
    Ok(change as f64 / denominator as f64)
}

/// QR sufficient statistics for E[(elapsed seconds, signed ticks, ticks²)|x].
/// Every row uses coordinates known at the preceding Official-Mark receipt.
/// The unregularized information starts empty and rank failure stays explicit.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConditionalMoments {
    rows: u64,
    triangular: [[f64; COORDINATES]; COORDINATES],
    transformed: [[f64; RESPONSES]; COORDINATES],
    residual_cross: [[f64; RESPONSES]; RESPONSES],
}

impl ConditionalMoments {
    fn observe(&mut self, mut x: [f64; COORDINATES], mut y: [f64; RESPONSES]) -> Result<()> {
        for column in 0..COORDINATES {
            let pivot = self.triangular[column][column].hypot(x[column]);
            if pivot == 0.0 { continue }
            let cosine = self.triangular[column][column] / pivot;
            let sine = x[column] / pivot;
            self.triangular[column][column] = pivot;
            for entry in column + 1..COORDINATES {
                let prior = self.triangular[column][entry];
                self.triangular[column][entry] = cosine * prior + sine * x[entry];
                x[entry] = cosine * x[entry] - sine * prior;
            }
            for response in 0..RESPONSES {
                let prior = self.transformed[column][response];
                self.transformed[column][response] = cosine * prior + sine * y[response];
                y[response] = cosine * y[response] - sine * prior;
            }
        }
        for row in 0..RESPONSES {
            for column in 0..RESPONSES {
                self.residual_cross[row][column] += y[row] * y[column];
            }
        }
        if self.triangular.iter().flatten().chain(self.transformed.iter().flatten())
            .chain(self.residual_cross.iter().flatten())
            .any(|value| !value.is_finite())
        {
            return Err("Official-Mark conditional information overflow".into());
        }
        self.rows = self.rows.checked_add(1).ok_or("Official-Mark sample count overflow")?;
        Ok(())
    }

    /// The regression on its identified coordinate subspace. The rows of
    /// the triangular factor with their transformed responses are a
    /// sufficient data set: R'R = X'X and R'z = X'y. Coordinates enter in
    /// order, intercept first; one whose re-triangularized pivot is
    /// negligible next to the factor's scale lies, on the observed rows, in
    /// the span of those already entered and is not identified. Its
    /// coefficient is zero and the law does not condition on it. Without an
    /// identified intercept (no observed row) there is no law. With the
    /// intercept alone the law is the renewal estimate ΣdM²/Σdt of the local
    /// variance rate: an estimate, not a bound.
    fn identified(&self, reference_disabled: bool) -> Option<([bool; COORDINATES], [[f64; RESPONSES]; COORDINATES])> {
        if self.rows == 0 { return None }
        let scale = self.triangular.iter().flatten().map(|x| x.abs()).fold(0.0, f64::max);
        let tolerance = scale * f64::EPSILON * COORDINATES as f64;
        let mut active: Vec<usize> = Vec::with_capacity(COORDINATES);
        for column in 0..COORDINATES {
            if column == 2 && reference_disabled { continue }
            active.push(column);
            let (triangular, _) = self.restricted(&active);
            let last = active.len() - 1;
            if !(triangular[last][last] > tolerance) {
                active.pop();
            }
        }
        if active.first() != Some(&0) { return None }
        let (triangular, transformed) = self.restricted(&active);
        let mut solved = [[0.0; RESPONSES]; COORDINATES];
        for row in (0..active.len()).rev() {
            for response in 0..RESPONSES {
                let cross = (row + 1..active.len()).map(|entry| triangular[row][entry] * solved[entry][response]).sum::<f64>();
                solved[row][response] = (transformed[row][response] - cross) / triangular[row][row];
            }
        }
        let mut identified = [false; COORDINATES];
        let mut coefficients = [[0.0; RESPONSES]; COORDINATES];
        for (row, &column) in active.iter().enumerate() {
            identified[column] = true;
            coefficients[column] = solved[row];
        }
        if reference_disabled {
            // The instance has no reference stream. This coordinate is structurally zero.
            identified[2] = true;
        }
        coefficients.iter().flatten().all(|x| x.is_finite()).then_some((identified, coefficients))
    }

    /// The triangular factor and transformed responses of the regression on
    /// `columns`, re-triangularized from the full factor by Givens rotations.
    fn restricted(&self, columns: &[usize]) -> ([[f64; COORDINATES]; COORDINATES], [[f64; RESPONSES]; COORDINATES]) {
        let width = columns.len();
        let mut triangular = [[0.0_f64; COORDINATES]; COORDINATES];
        let mut transformed = [[0.0_f64; RESPONSES]; COORDINATES];
        for row in 0..COORDINATES {
            let mut x = [0.0; COORDINATES];
            for (index, &column) in columns.iter().enumerate() {
                x[index] = self.triangular[row][column];
            }
            let mut y = self.transformed[row];
            for column in 0..width {
                let pivot = triangular[column][column].hypot(x[column]);
                if pivot == 0.0 { continue }
                let cosine = triangular[column][column] / pivot;
                let sine = x[column] / pivot;
                triangular[column][column] = pivot;
                for entry in column + 1..width {
                    let prior = triangular[column][entry];
                    triangular[column][entry] = cosine * prior + sine * x[entry];
                    x[entry] = cosine * x[entry] - sine * prior;
                }
                for response in 0..RESPONSES {
                    let prior = transformed[column][response];
                    transformed[column][response] = cosine * prior + sine * y[response];
                    y[response] = cosine * y[response] - sine * prior;
                }
            }
        }
        (triangular, transformed)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProspectiveMoments {
    observations: u64,
    unsupported_predictions: u64,
    #[serde(default, skip_serializing_if = "is_zero")]
    censored_intervals: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unsupported_observed: Option<UnsupportedObservedMoments>,
    residual_sum: [f64; RESPONSES],
    residual_square_sum: [f64; RESPONSES],
    observed_sum: [f64; RESPONSES],
    predicted_sum: [f64; RESPONSES],
    last_sequence: Option<u64>,
}

fn is_zero(value: &u64) -> bool { *value == 0 }

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnsupportedObservedMoments {
    count: u64,
    elapsed_seconds: f64,
    squared_ticks: f64,
}

impl UnsupportedObservedMoments {
    fn merge(&mut self, other: &Self) -> Result<()> {
        self.count = self.count.checked_add(other.count)
            .ok_or("Official-Mark unsupported observation count overflow")?;
        self.elapsed_seconds += other.elapsed_seconds;
        self.squared_ticks += other.squared_ticks;
        Ok(())
    }
}

impl ProspectiveMoments {
    fn validate(&self) -> Result<()> {
        if self.residual_sum.iter().chain(&self.residual_square_sum)
            .chain(&self.observed_sum).chain(&self.predicted_sum).any(|value| !value.is_finite())
            || self.residual_square_sum.iter().any(|value| *value < 0.0)
            || self.observed_sum[0] < 0.0 || self.observed_sum[2] < 0.0
            || self.predicted_sum[0] < 0.0 || self.predicted_sum[2] < 0.0
            || (self.observations == 0 && self.unsupported_predictions == 0) != self.last_sequence.is_none()
            || self.unsupported_observed.as_ref().is_some_and(|observed| {
                observed.count == 0 || observed.count > self.unsupported_predictions
                    || !observed.elapsed_seconds.is_finite() || observed.elapsed_seconds < 0.0
                    || !observed.squared_ticks.is_finite() || observed.squared_ticks < 0.0
            })
        {
            return Err("invalid Official-Mark prospective statistics".into());
        }
        Ok(())
    }

    fn observe(&mut self, prediction: Option<[f64; RESPONSES]>, observed: [f64; RESPONSES], sequence: u64) -> Result<()> {
        self.last_sequence = Some(sequence);
        let Some(prediction) = prediction else {
            self.unsupported_predictions = self.unsupported_predictions.checked_add(1)
                .ok_or("Official-Mark unsupported prediction count overflow")?;
            self.unsupported_observed.get_or_insert_with(Default::default).merge(&UnsupportedObservedMoments {
                count: 1,
                elapsed_seconds: observed[0],
                squared_ticks: observed[2],
            })?;
            return Ok(());
        };
        self.observations = self.observations.checked_add(1).ok_or("Official-Mark score count overflow")?;
        for index in 0..RESPONSES {
            let error = observed[index] - prediction[index];
            self.residual_sum[index] += error;
            self.residual_square_sum[index] += error * error;
            self.observed_sum[index] += observed[index];
            self.predicted_sum[index] += prediction[index];
        }
        if self.residual_sum.iter().chain(&self.residual_square_sum)
            .chain(&self.observed_sum).chain(&self.predicted_sum).any(|x| !x.is_finite())
        {
            return Err("Official-Mark prospective score overflow".into());
        }
        Ok(())
    }
}

/// The score test of a frozen law on the rows it predicted after its cut.
/// Per response r with prediction error e = y − ŷ(x), the triangular factor
/// R and z with RᵀR = Σ e² x xᵀ and Rᵀz = Σ e x, over the coordinates the law
/// conditions on: ‖z‖² = Sᵀ V⁻¹ S, the score S = Σ e x of the law's own
/// least-squares criterion against its heteroskedasticity-robust variance
/// V. While the law holds, E[e | x] = 0 and ‖z‖² is asymptotically χ² on
/// the coordinates the rows identify.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScoreTest {
    triangular: [[[f64; COORDINATES]; COORDINATES]; RESPONSES],
    transformed: [[f64; COORDINATES]; RESPONSES],
}

impl ScoreTest {
    fn observe(&mut self, x: &[f64; COORDINATES], identified: &[bool; COORDINATES], error: &[f64; RESPONSES]) -> Result<()> {
        for response in 0..RESPONSES {
            let mut row: [f64; COORDINATES] = std::array::from_fn(|column| {
                if identified[column] { error[response] * x[column] } else { 0.0 }
            });
            let mut unit = 1.0;
            let (triangular, transformed) = (&mut self.triangular[response], &mut self.transformed[response]);
            for column in 0..COORDINATES {
                let pivot = triangular[column][column].hypot(row[column]);
                if pivot == 0.0 { continue }
                let cosine = triangular[column][column] / pivot;
                let sine = row[column] / pivot;
                triangular[column][column] = pivot;
                for entry in column + 1..COORDINATES {
                    let prior = triangular[column][entry];
                    triangular[column][entry] = cosine * prior + sine * row[entry];
                    row[entry] = cosine * row[entry] - sine * prior;
                }
                let prior = transformed[column];
                transformed[column] = cosine * prior + sine * unit;
                unit = cosine * unit - sine * prior;
            }
        }
        if self.triangular.iter().flatten().flatten().chain(self.transformed.iter().flatten()).any(|value| !value.is_finite()) {
            return Err("Official-Mark score test overflow".into());
        }
        Ok(())
    }

    /// Whether some response refutes the law at `confidence`, Bonferroni
    /// over the responses. Checked again as rows arrive, the χ² quantile
    /// is a refreeze heuristic, not a test level (`public_learner` module
    /// documentation). A coordinate whose pivot is negligible next to
    /// the factor's scale is not identified by the rows and leaves the test.
    fn refutes(&self, confidence: f64) -> Result<bool> {
        let level = 1.0 - (1.0 - confidence) / RESPONSES as f64;
        for (triangular, transformed) in self.triangular.iter().zip(&self.transformed) {
            let scale = triangular.iter().flatten().map(|value| value.abs()).fold(0.0, f64::max);
            let tolerance = scale * f64::EPSILON * COORDINATES as f64;
            let (statistic, degrees) = (0..COORDINATES)
                .filter(|&column| triangular[column][column] > tolerance)
                .fold((0.0, 0), |(statistic, degrees), column| {
                    (statistic + transformed[column] * transformed[column], degrees + 1)
                });
            if degrees > 0 && statistic > mm_core::joint::statistics::chi_squared_quantile(level, degrees)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

#[cfg(test)]
mod score_test_tests {
    use super::{COORDINATES, ScoreTest};

    #[test]
    fn score_test_rejects_a_biased_law_and_keeps_an_unbiased_one() {
        let identified = [true, true, false, false, false];
        let mut unbiased = ScoreTest::default();
        let mut biased = ScoreTest::default();
        for index in 0..400 {
            let x: [f64; COORDINATES] = [1.0, (index % 7) as f64 - 3.0, 0.0, 0.0, 0.0];
            let sign = if index % 2 == 0 { 1.0 } else { -1.0 };
            unbiased.observe(&x, &identified, &[sign, -sign, sign]).unwrap();
            biased.observe(&x, &identified, &[sign + 0.5, -sign, sign]).unwrap();
        }
        assert!(!unbiased.refutes(0.99).unwrap());
        assert!(biased.refutes(0.99).unwrap());
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenMoments {
    sha256: String,
    conditioning_history_sha256: String,
    training_information_sha256: String,
    coordinate_support: [[f64; 2]; COORDINATES],
    market_basis_sha256: String,
    trained_through_sequence: u64,
    training_rows: u64,
    /// Coordinates the law conditions on.
    identified: [bool; COORDINATES],
    coefficients: [[f64; RESPONSES]; COORDINATES],
    prospective: ProspectiveMoments,
    /// The score test of this law on the rows it predicted.
    departure: ScoreTest,
}

impl FrozenMoments {
    /// Identity of a frozen law.
    fn identity(
        market_basis_sha256: &str, conditioning_history_sha256: &str, training_information_sha256: &str,
        coordinate_support: [[f64; 2]; COORDINATES], trained_through_sequence: u64, training_rows: u64,
        identified: [bool; COORDINATES], coefficients: [[f64; RESPONSES]; COORDINATES],
    ) -> Result<String> {
        fingerprint(&("official-mark-discrete-conditional-moments-v5",
            market_basis_sha256, conditioning_history_sha256, training_information_sha256,
            coordinate_support, trained_through_sequence, training_rows, identified, coefficients))
    }
}

/// Prediction at an actual receipt, before the next response is observed.
#[derive(Serialize)]
struct ConditionalPrediction<'a> {
    law_sha256: &'a str,
    conditioned_at_sequence: u64,
    conditioned_at_receive_ns: u64,
    source_epoch: u64,
    source_connection: Option<u32>,
    expected_update_seconds: f64,
    expected_change_ticks: f64,
    expected_change_ticks_squared: f64,
}

/// Range of the frozen regression over its observed coordinate box, before
/// sampling error or future-state coverage is considered.
#[derive(Serialize)]
struct FittedMomentRanges {
    expected_update_seconds: Interval,
    expected_change_ticks: Interval,
    expected_change_ticks_squared: Interval,
    moment_constraints_certified_throughout: bool,
}

impl FrozenMoments {
    /// The fitted moments at `x`, inside the observed box of the identified
    /// coordinates, when they are those of a renewal: E[dt] > 0 and
    /// E[dM²] ≥ E[dM]².
    fn predict(&self, x: &[f64; COORDINATES]) -> Option<[f64; RESPONSES]> {
        if x.iter().zip(&self.coordinate_support).zip(&self.identified)
            .any(|((value, [lower, upper]), identified)| *identified && (value < lower || value > upper))
        {
            return None;
        }
        let result: [f64; RESPONSES] = std::array::from_fn(|response| {
            x.iter().zip(&self.coefficients).map(|(x, coefficient)| x * coefficient[response]).sum()
        });
        (result.iter().all(|x| x.is_finite()) && result[0] > 0.0
            && result[2] >= result[1] * result[1]).then_some(result)
    }

    fn fitted_ranges(&self) -> Result<FittedMomentRanges> {
        let mut bounds = [Interval::point(0.0); RESPONSES];
        for ((&[lower, upper], coefficients), identified) in
            self.coordinate_support.iter().zip(&self.coefficients).zip(&self.identified)
        {
            if !identified { continue }
            let coordinate = Interval::new(lower, upper)?;
            for (bound, &coefficient) in bounds.iter_mut().zip(coefficients) {
                *bound = bound.add(coordinate.scale(coefficient)?)?;
            }
        }
        let [elapsed, change, squared] = bounds;
        // E[Z²] - E[Z]² is concave for these affine fits. Its minimum
        // is attained at a vertex of the box, including degenerate axes.
        let mut constraints_certified = elapsed.lower >= 0.0;
        for vertex in 0..(1usize << COORDINATES) {
            let mut mean = Interval::point(0.0);
            let mut second_moment = Interval::point(0.0);
            for (axis, (support, coefficients)) in self.coordinate_support.iter().zip(&self.coefficients).enumerate() {
                if !self.identified[axis] { continue }
                let coordinate = Interval::point(support[(vertex >> axis) & 1]);
                mean = mean.add(coordinate.scale(coefficients[1])?)?;
                second_moment = second_moment.add(coordinate.scale(coefficients[2])?)?;
            }
            constraints_certified &= second_moment.sub(mean.mul(mean)?)?.lower >= 0.0;
        }
        Ok(FittedMomentRanges {
            expected_update_seconds: elapsed,
            expected_change_ticks: change,
            expected_change_ticks_squared: squared,
            moment_constraints_certified_throughout: constraints_certified,
        })
    }
}

/// The forgetting rate of the Mark update law's receipt pairs (final
/// design §12: one η per block, chosen by the forward score of the
/// predictions it forms), the one member of its block. Each candidate η
/// keeps its own discounted copy of the law's sufficient statistics: the
/// pairs N, their seconds S and each closing basis's pairs n_b, with their
/// η-derivatives. Each new pair is first scored by every copy's law —
/// the exponential clock λ = N/S on its duration d and the basis share
/// p_b = n_b/N on its basis: ℓ = −ln λ + λd − ln p_b — and that forward
/// loss moves η (`ForgettingRate::learn`); then it joins every copy.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptForgetting {
    forgetting: mm_core::learning::ForgettingRate,
    copies: [ReceiptCopy; mm_core::learning::CANDIDATES],
    discounted_ns: Option<u64>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptCopy {
    pairs: mm_core::learning::Discounted,
    seconds: mm_core::learning::Discounted,
    /// (basis, its discounted pairs), by basis.
    bases: Vec<(i128, mm_core::learning::Discounted)>,
}

/// The block's one member.
const RECEIPT_MEMBER: u64 = 0;

impl ReceiptCopy {
    fn discount(&mut self, rho: f64, seconds: f64) {
        self.pairs.discount(rho, seconds);
        self.seconds.discount(rho, seconds);
        for (_, count) in &mut self.bases {
            count.discount(rho, seconds);
        }
        // A basis whose weight underflowed no longer carries the law.
        self.bases.retain(|(_, count)| count.value > 0.0);
    }

    /// The forward label of a pair of `duration` seconds closing at `basis`
    /// under this copy: (∂ℓ/∂η, Gauss–Newton curvature, ℓ along the
    /// first-order path in η). None before the copy holds a pair.
    fn label(&self, duration: f64, basis: Option<i128>) -> Option<(f64, f64, impl Fn(f64) -> f64 + use<>)> {
        let (n, dn, s, ds) = (self.pairs.value, self.pairs.d_value, self.seconds.value, self.seconds.d_value);
        if !(n > 0.0 && s > 0.0) {
            return None;
        }
        let rate = n / s;
        let d_rate = (dn * s - n * ds) / (s * s);
        // The basis part only where the copy gives the basis mass: a new
        // basis has no finite forward loss and moves no η.
        let share = basis.and_then(|basis| self.bases.iter().find(|(held, _)| *held == basis))
            .map(|(_, count)| (count.value, count.d_value)).filter(|(count, _)| *count > 0.0);
        let mut gradient = (duration - 1.0 / rate) * d_rate;
        let mut information = (d_rate / rate).powi(2);
        if let Some((count, d_count)) = share {
            let p = count / n;
            let d_p = (d_count * n - count * dn) / (n * n);
            gradient -= d_p / p;
            if p < 1.0 {
                information += d_p * d_p / (p * (1.0 - p));
            }
        }
        let loss = move |step: f64| {
            let (n, s) = (n + step * dn, s + step * ds);
            if !(n > 0.0 && s > 0.0) {
                return f64::INFINITY;
            }
            let rate = n / s;
            let basis = share.map_or(0.0, |(count, d_count)| {
                let count = count + step * d_count;
                if count > 0.0 { -(count / n).ln() } else { f64::INFINITY }
            });
            -rate.ln() + rate * duration + basis
        };
        (gradient.is_finite() && information.is_finite()).then_some((gradient, information, loss))
    }

    fn add(&mut self, duration: f64, basis: Option<i128>) {
        self.pairs.add(1.0);
        self.seconds.add(duration);
        if let Some(basis) = basis {
            match self.bases.binary_search_by_key(&basis, |(held, _)| *held) {
                Ok(index) => self.bases[index].1.add(1.0),
                Err(index) => self.bases.insert(index, (basis, mm_core::learning::Discounted { value: 1.0, d_value: 0.0 })),
            }
        }
    }
}

impl ReceiptForgetting {
    /// Score `pair` by every copy, learn η from it, then add it.
    fn observe(&mut self, pair: &MarkReceiptPair) -> Result<()> {
        let now_ns = pair.receive_ns[1];
        let (duration, basis) = (pair.seconds(), pair.basis()?);
        let elapsed = self.discounted_ns.filter(|last| now_ns > *last).map(|last| (now_ns - last) as f64 / 1e9);
        for (candidate, copy) in self.copies.iter_mut().enumerate() {
            self.forgetting.project(candidate, RECEIPT_MEMBER, now_ns);
            if let Some(seconds) = elapsed {
                let rho = self.forgetting.rho(candidate, seconds);
                if rho.is_finite() {
                    copy.discount(rho, seconds);
                }
            }
        }
        self.discounted_ns = Some(self.discounted_ns.map_or(now_ns, |last| last.max(now_ns)));
        let labels: [_; mm_core::learning::CANDIDATES] = std::array::from_fn(|candidate| self.copies[candidate].label(duration, basis));
        self.forgetting.learn(RECEIPT_MEMBER, now_ns, std::array::from_fn(|candidate| {
            labels[candidate].as_ref().map(|(gradient, information, loss)| mm_core::learning::CandidateLabel {
                gradient: *gradient, information: *information, loss,
            })
        }));
        for (candidate, copy) in self.copies.iter_mut().enumerate() {
            copy.add(duration, basis);
            // Identifiable while it retains more than one pair's weight.
            self.forgetting.register(candidate, RECEIPT_MEMBER, now_ns, copy.pairs, copy.pairs.value);
        }
        Ok(())
    }

    fn per_second(&self) -> f64 {
        self.forgetting.published_per_second(RECEIPT_MEMBER)
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct Learning {
    /// Committed cut enclosing all accumulated statistics: the checkpoint
    /// or solve snapshot cut; recovery skips rows already consumed.
    through: Option<CoreWatermark>,
    last_observation_sequence: Option<u64>,
    previous: Option<Observation>,
    market_basis_sha256: Option<String>,
    moments: ConditionalMoments,
    coordinate_support: Option<[[f64; 2]; COORDINATES]>,
    frozen: Option<FrozenMoments>,
    completed_scores: ProspectiveMoments,
    completed_laws_sha256: Option<String>,
    conditioning_history_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    receipt_pairs: std::collections::VecDeque<MarkReceiptPair>,
    /// η of the Mark update law's pairs (`ReceiptForgetting`).
    receipt_forgetting: ReceiptForgetting,
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    depth_transitions: std::collections::VecDeque<mm_core::joint::response::DepthTransition>,
    #[serde(default, skip_serializing_if = "std::collections::VecDeque::is_empty")]
    trade_marks: std::collections::VecDeque<mm_core::joint::response::PublicTradeMark>,
    trade_coverage_from_ms: Option<u64>,
    trade_clock: Option<(u64, u64, u64)>,
    observed_updates: u64,
    baseline_updates: u64,
    covered_increments: u64,
    uncovered_updates: u64,
    coverage_breaks: u64,
    observed_seconds: f64,
    realized_ticks_squared: f64,
    /// Conditional event marks of the public aggressive trades (#407 K1).
    trade_impacts: TradeImpacts,
    /// The open response interval of each level and the last receipt of the
    /// run. Transient: a restart opens new intervals.
    #[serde(skip)]
    response_open: Vec<OpenInterval>,
    #[serde(skip)]
    response_last_ns: Option<u64>,
    /// Prospective score of the response under the market law
    /// `response_scored_sha256`, by level. Restarts with the market law.
    response_scored_sha256: Option<String>,
    response_levels: Vec<ResponseLevel>,
    /// Receipt clock the level sums were last discounted to.
    response_discounted_ns: Option<u64>,
    last_missing: Option<String>,
}

/// Conditional marks of the public aggregate trades, by aggressor, from the
/// observed stream (final design §5 K1: the d and G of the response).
///
/// Event node (final design §5: a trade and the quote change it causes are
/// one event, never two). The trade and quote streams arrive in no common
/// order, but both carry the exchange transaction time. The node of trade n
/// is every trade of its aggressor in its exchange millisecond T_n (a sweep
/// prints several); its quote outcome is the bookTicker change inside that
/// millisecond, from the last quote with T < T_n to the last with T ≤ T_n.
/// It is formed once both streams have passed T_n, so a quote that
/// reaches us before or after the trades is attributed the same way.
/// - Price mark: the node's mid change is attributed once, to its trade at
///   the price nearest the touch it met (the lowest price a buyer lifted,
///   the highest a seller hit; the first of them in receipt order on a
///   tie). A sweep takes the touch first, so an order resting at the touch
///   is served by that trade and bears the node's change (final design §5:
///   the price and the ordinary quantity of one node are one joint mark).
///   The deeper trades carry zero (a structural assumption: the quotes do
///   not order the trades of a node, their prices do). The J of a run sum
///   to the mid changes at trade milliseconds, each counted once.
/// - Touch outcome: every trade of the node shares whether the best bid or
///   ask changed in its millisecond. That change is a transition of the
///   node, not a touch shift: the execution statistics leave those
///   milliseconds out of their touch-shift counts, and the kernel takes it
///   from these frequencies (`QuantityImpact::touch_change`).
/// Clocks (final design §2: event time and receipt time are not
/// interchangeable). The exchange time only decides which quote change
/// belongs to which node: the receipt order of two connections decides
/// nothing (§2). Every duration of the law, the Hawkes intensities and
/// compensators included, stays on the local receipt clock, where the
/// node is the receipt of its trades. Its quote change, received on another
/// connection, is placed at that same receipt time: the declared
/// approximation, not measured here.
///
/// A millisecond with trades of both aggressors has one quote change that
/// cannot be split between them, and so has one with a trade lacking its
/// ordinary quantity: none of its trades gets a mark or an outcome (each
/// with nq still counts as service). A trade or quote without its exchange
/// time ends the run. The mid is that of the bookTicker stream.
/// d = E[J | aggressor] is the sample mean over attributed trades.
///
/// Memory mark. g_n = q/(q + mark_scale) of the installed law's channel,
/// the strength with which trade n excites the Hawkes memory; ḡ is its
/// sample mean over the same events, the conditional expected memory jump
/// per event (in units of β).
///
/// Quantity. Every trade with an ordinary quantity nq counts toward the
/// frequency of its class (`mm_core::joint::response::ClassKey`: nq under the
/// installed law's mark categories, with a category of nq = 0), whether or
/// not its node is attributed: the class frequencies are the service
/// quantity law, unselected. It counts at its receipt (the conditional
/// class law forecasts it against the weights before it); its marks join
/// when its node is formed, so a class first seen has its frequency and no
/// marks until then (`QuantityImpact::marked`). The marks and the touch
/// outcome are kept by the same class, so the published law is the joint
/// one of the service quantity, the price and memory marks and the touch
/// transition. A class whose trades all lie in nodes without an
/// identifiable owner keeps its frequency without marks
/// (`QuantityImpact::marked`). A trade without nq, or with a quantity
/// outside every category, has no class.
///
/// Prospective error. Before a J joins its category's sums it is compared
/// with the category's mean so far (the forecast the law would have made of
/// it): (Σw, Σw e, Σw e²) of e = J − mean are kept beside the sums. A J
/// whose category holds less than one unit of attributed weight has no
/// forecast and is not scored.
///
/// Forgetting. Every sum is a discounted one: before a trade or quote is
/// observed all sums decay by exp(−κ·Δt) over the receipt time since the
/// last discount (the Σw² used for the effective sample size by its
/// square), with κ the forgetting rate the public Hawkes estimator learns
/// from the forward likelihood of this same trade stream. Without a learned
/// κ nothing decays. The sample means are discounted means, so a category
/// is a class while any of its weight remains.
///
/// A node the quote stream does not pass on the same run (a coverage
/// break, a model change) gets no mark; its trades still count as service.
/// The sums restart when the market observation basis (channels, mark
/// scales, decays) changes.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct TradeImpacts {
    /// The trades of the run whose millisecond the quote stream has not
    /// passed yet, and the quote stream as far as they need it: kept with
    /// the checkpoint, so a run continued from it forms their nodes.
    open: std::collections::VecDeque<OpenTrade>,
    /// BookTicker observations back to one entry before the oldest open trade.
    quotes: std::collections::VecDeque<TouchQuote>,
    quote_ms: Option<u64>,
    trade_ms: Option<u64>,
    /// A discarded partial millisecond cannot later become a singleton.
    #[serde(default)]
    censored_trade_ms: Option<u64>,
    market_basis_sha256: Option<String>,
    /// [aggressor sell, aggressor buy][class category] = `Sum` entries, J
    /// and e in ticks; categories are `ClassKey`'s: nq = 0, the law's bins in
    /// order, its tail.
    sums: [Vec<[f64; SUMS]>; 2],
    /// Sparse counts indexed by total and ordinary quantity class.
    #[serde(default)]
    joint_sums: [Vec<JointTradeSum>; 2],
    /// Receipt clock the sums were last discounted to.
    discounted_ns: Option<u64>,
    /// The forgetting rate of the batch being observed. Transient.
    #[serde(skip)]
    forgetting_rate: Option<f64>,
    /// [aggressor sell, aggressor buy]: the conditional class law of the
    /// side's trades given the visible state
    /// (`mm_core::joint::online::ConditionalClassLaw`), over the `ClassKey`
    /// categories, and (Σw, Σw ln p, Σw ln p_frequency) of its prospective
    /// score, discounted like the sums.
    class_laws: [Option<mm_core::joint::online::ConditionalClassLaw>; 2],
    class_scores: [[f64; 3]; 2],
    /// The baseline covariates of the market state before the batch being
    /// observed: the state each of its trades arrives in. Transient.
    #[serde(skip)]
    features_before: Option<Vec<f64>>,
    /// The ordered identification stream since the last drain
    /// (`drain_identified_events`): services, best moves and breaks in
    /// exchange-time node order. Transient: bounded by the drain cycle,
    /// each event admitted only if its allocation succeeds.
    #[serde(skip)]
    identified_events: Vec<IdentifiedEvent>,
    /// Best moves `(ms, resting side, new best ticks)` not yet placed: a
    /// move is placed once every node before its millisecond is settled,
    /// and after the nodes of its own millisecond (the quote reports the
    /// state after them).
    #[serde(skip)]
    pending_moves: std::collections::VecDeque<(u64, usize, i64)>,
    /// The latest millisecond whose best moves were placed while no node
    /// was open (a quiet stretch). A node settled at or before it would
    /// follow a move it preceded: the stream breaks there instead.
    #[serde(skip)]
    moves_placed_through_ms: Option<u64>,
    /// The (bid, ask) ticks of the latest accepted quote, for best moves.
    #[serde(skip)]
    last_best: Option<(i64, i64)>,
    /// An event could not be allocated: the stream owes a Break before the
    /// next event it admits.
    #[serde(skip)]
    pending_break: bool,
    #[serde(skip)]
    identified_services_refused: u64,
    /// Lone prints at the unchanged touch whose millisecond carried no
    /// quote: the after-state is unobserved, so they are not identified.
    #[serde(skip)]
    identified_without_quote: u64,
}

/// One element of the ordered identification stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::model_lifecycle) enum IdentifiedEvent {
    Service(IdentifiedService),
    /// Trades were dropped or the run ended (an interrupt, a market basis
    /// change, a refused observation, an overflow, a refused allocation):
    /// no block may span it.
    Break,
    /// The resting best of `resting_side` moved to `price_ticks`.
    BestMoved { resting_side: usize, price_ticks: i64 },
}

/// One aggregate trade that alone formed its quote node, at the resting
/// best, with that best unchanged and the touch quantities observed on both
/// sides of the node: the venue's own service of the resting touch queue,
/// identified without allocation or inference.
///
/// Ordinary and RPI: only the ordinary quantity `nq` is carried. The RPI
/// part of the print (q − nq) executed against RPI orders, which are not in
/// the BookTicker queue, so it is no service of the displayed touch and is
/// excluded here, never inferred from q. Confounding: the touch quantities
/// are the BookTicker's own before and at the node's millisecond; additions
/// in that millisecond mask service and cancellations look like it, so the
/// fall of the touch is not attributed to the print beyond what the
/// consumer declares (`mm_core::joint::service_base`). Native identity: the
/// venue's aggregate trade id and the individual trade ids it covers, so a
/// second trade stream (raw trades) can be reconciled with this one by
/// identity rather than by totals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::model_lifecycle) struct IdentifiedService {
    /// Exchange transaction time, ms.
    pub transaction_ms: u64,
    /// Local receipt time of the trade, ns.
    pub receive_ns: u64,
    /// The resting side served: 0 the bids (a seller), 1 the asks (a buyer).
    pub resting_side: usize,
    /// The resting best, unchanged through the node, in price ticks.
    pub price_ticks: i64,
    /// Ordinary-order quantity of the print (`nq`) in whole contract lots
    /// (venue quantity atoms ÷ lot, the same lots the Hawkes classes use).
    pub ordinary_lots: i64,
    /// The venue's aggregate trade id (Binance aggTrade `a`).
    pub aggregate_trade_id: u64,
    /// The individual trade ids the aggregate covers (aggTrade `f`, `l`),
    /// when the venue reported them.
    pub trade_ids: Option<(u64, u64)>,
    /// The resting side's BookTicker quantity before and at the node, in
    /// quantity atoms as the venue published them.
    pub touch_before_atoms: i64,
    pub touch_after_atoms: i64,
}

/// The first three fields retain the checkpoint's (ms, bid, ask) layout.
#[derive(Clone, Copy, Serialize, Deserialize)]
struct TouchQuote(u64, i64, i64, #[serde(default)] Option<[i64; 2]>, #[serde(default)] bool);

/// Entries of one category's discounted sums (`TradeImpacts::sums`). w is
/// a trade's weight: 1 at its receipt, decaying with the forgetting rate.
/// Every trade with nq is counted at its receipt (the service quantity
/// law); its marks join when its node is attributed, with the weight the
/// trade has by then, so a mark never weighs more than its trade.
const SUMS: usize = 14;
/// Σw, Σw² of the classed trades.
const WEIGHT: usize = 0;
const WEIGHT_SQUARED: usize = 1;
/// Σw g, Σw (nq − the category's lower bound) lots.
const STRENGTH: usize = 2;
const LOTS: usize = 3;
/// Σw, Σw² of the attributed trades; Σw J, Σw J².
const JUMP_WEIGHT: usize = 4;
const JUMP_WEIGHT_SQUARED: usize = 5;
const JUMP: usize = 6;
const JUMP_SQUARED: usize = 7;
/// Σw of the scored forecasts, Σw e, Σw e².
const SCORED: usize = 8;
const ERROR: usize = 9;
const ERROR_SQUARED: usize = 10;
/// Σw of the trades with a touch outcome, of those whose node changed the
/// touch, of those whose node held another trade.
const TOUCHED: usize = 11;
const CHANGED: usize = 12;
const SHARED: usize = 13;
/// Whether the host's memory admission refuses growth now (the observer
/// reads a memory shortage, or no current reading): the supports below and
/// the open attribution window then do not grow, the rule the public
/// window follows. No count of entries is fixed in advance.
fn memory_short() -> bool {
    matches!(
        super::super::resource_pressure::host_shortage(),
        Some(super::super::background::Shortage::Memory | super::super::background::Shortage::Unobserved)
    )
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct JointTradeSum {
    total: usize,
    ordinary: Option<usize>,
    sums: [f64; SUMS],
    #[serde(default)]
    aligned_marks: Vec<(mm_core::joint::response::AlignedTradeMark, f64)>,
    #[serde(default)]
    quantity_weights: Vec<(i64, f64)>,
    #[serde(default)]
    unresolved_quantity_weight: Option<f64>,
}

impl JointTradeSum {
    fn observe_quantity(&mut self, lots: i64, weight: f64) {
        let unresolved = self.unresolved_quantity_weight.get_or_insert(self.sums[WEIGHT]);
        match self.quantity_weights.binary_search_by_key(&lots, |entry| entry.0) {
            Ok(index) => self.quantity_weights[index].1 += weight,
            // Under a memory shortage a new quantity is not tracked: its
            // weight stays unresolved, never renormalized away.
            Err(_) if memory_short() => *unresolved += weight,
            Err(index) => self.quantity_weights.insert(index, (lots, weight)),
        }
    }

    fn observe_aligned(&mut self, mark: mm_core::joint::response::AlignedTradeMark, weight: f64) {
        if weight == 0.0 {
            return;
        }
        match self.aligned_marks.binary_search_by_key(&mark, |entry| entry.0) {
            Ok(index) => self.aligned_marks[index].1 += weight,
            Err(index) => {
                let mut index = index;
                // Under a memory shortage the support does not grow: the
                // weakest mark leaves for a heavier one.
                if !self.aligned_marks.is_empty() && memory_short() {
                    let (weakest, &(_, held)) = self.aligned_marks.iter().enumerate()
                        .min_by(|a, b| a.1.1.total_cmp(&b.1.1)).expect("full mark support");
                    if weight < held {
                        return;
                    }
                    self.aligned_marks.remove(weakest);
                    index -= usize::from(weakest < index);
                }
                self.aligned_marks.insert(index, (mark, weight));
            }
        }
    }
}

/// The start of one covered interval between two consecutive Official Mark
/// receipts, for the prospective score of the memory response
/// (`ResponseScore`): the Hawkes memory and the external touch mid at the
/// receipt, and the operator of the response installed in Core at that
/// receipt, which makes the forecast of the interval. Transient.
///
/// Intervals of 1, 2, 4, … consecutive receipts are scored (`ResponseLevel`
/// m spans 2^m): a level exists once the one below it has completed an
/// interval no longer than half the response horizon L, so the lengths run
/// as far as the covered runs and L allow and no length is chosen.
#[derive(Clone)]
struct ResponseAnchor {
    /// L of the response installed at the receipt, seconds.
    maximum_seconds: f64,
    receive_ns: u64,
    epoch: u64,
    connection: Option<u32>,
    market_parameters_sha256: String,
    operator: std::sync::Arc<mm_core::joint::response::ResponseOperator>,
    beta: Vec<f64>,
    memory: Vec<Vec<f64>>,
    doubled_mid_ticks: i64,
}

/// The open interval of one level and the receipts it has spanned.
#[derive(Clone)]
struct OpenInterval {
    start: ResponseAnchor,
    receipts: u64,
}

/// Sums over the completed intervals of one length (`ResponseScore`).
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponseLevel {
    /// Σw and Σw² of the intervals; every sum below is weighted alike.
    weight: f64,
    weight_squared: f64,
    seconds: f64,
    /// Σ y², Σ (y − f)².
    realized_squared: f64,
    error_squared: f64,
    /// Σ δ, Σ δ² of δ = (y − f)² − y².
    excess: f64,
    excess_squared: f64,

}

impl ResponseLevel {
    fn finite(&self) -> bool {
        [self.weight, self.weight_squared, self.seconds, self.realized_squared, self.error_squared, self.excess, self.excess_squared]
            .iter().all(|value| value.is_finite())
    }

    fn score(&self, level: usize) -> Option<mm_core::joint::response::ResponseScore> {
        if !(self.weight > 0.0 && self.weight_squared > 0.0) {
            return None;
        }
        let n = self.weight;
        let effective = mm_core::joint::response::effective_observations(self.weight, self.weight_squared);
        let excess = self.excess / n;
        Some(mm_core::joint::response::ResponseScore {
            receipts: 1u64.checked_shl(u32::try_from(level).ok()?)?,
            weight: n,
            effective_intervals: effective,
            seconds: self.seconds / n,
            realized_ticks_squared: self.realized_squared / n,
            error_ticks_squared: self.error_squared / n,
            excess_ticks_squared: excess,
            excess_second_moment: self.excess_squared / n,
        })
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenTrade {
    side: usize,
    /// Class category of the ordinary quantity; None for a trade without
    /// one, which leaves its node without a mark or outcome.
    category: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    total_category: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    aligned_quantities: Option<(i64, Option<i64>, i64)>,
    /// Weight at the current discount clock.
    joint_weight: f64,
    /// Price, atoms: the node's mark goes to its trade nearest the touch.
    price: i64,
    /// Exchange transaction time of the trade, ms.
    ms: u64,
    /// Local receipt time of the trade, ns.
    receive_ns: u64,
    /// The venue's aggregate trade id.
    trade_id: u64,
    /// The individual trade ids the aggregate covers, when reported.
    #[serde(deserialize_with = "Option::deserialize")]
    trade_ids: Option<(u64, u64)>,
}

impl TradeImpacts {
    /// The identification stream since the previous call, in order; the
    /// buffer is emptied.
    pub(in crate::model_lifecycle) fn drain_identified_events(&mut self) -> Vec<IdentifiedEvent> {
        std::mem::take(&mut self.identified_events)
    }

    /// Events whose record could not be allocated since the checkpoint was
    /// loaded (each also owes a Break in the stream).
    pub(in crate::model_lifecycle) fn identified_services_refused(&self) -> u64 {
        self.identified_services_refused
    }

    /// Lone prints at the unchanged touch whose millisecond had no quote.
    pub(in crate::model_lifecycle) fn identified_without_quote(&self) -> u64 {
        self.identified_without_quote
    }

    /// Admit one event, after the Break a refused allocation owes.
    fn push_event(&mut self, event: IdentifiedEvent) {
        let needed = 1 + usize::from(self.pending_break);
        if self.identified_events.try_reserve(needed).is_err() {
            self.identified_services_refused = self.identified_services_refused.saturating_add(1);
            self.pending_break = true;
            return;
        }
        if std::mem::take(&mut self.pending_break) {
            self.identified_events.push(IdentifiedEvent::Break);
        }
        self.identified_events.push(event);
    }

    /// Trades were dropped: the moves not yet placed belong to the broken
    /// run, and no block may span the break.
    fn break_identification(&mut self) {
        self.pending_moves.clear();
        self.moves_placed_through_ms = None;
        self.last_best = None;
        self.push_event(IdentifiedEvent::Break);
    }

    /// No node is open: nothing known waits for the held moves, so they are
    /// placed now rather than held through a stretch without trades. Held
    /// moves are therefore bounded by the open attribution window (at most
    /// two per retained quote, which `settle` bounds and clears with a
    /// Break), not by a separate cap.
    fn place_moves_when_quiet(&mut self) {
        if self.open.is_empty()
            && let Some(&(latest, _, _)) = self.pending_moves.back()
        {
            self.place_moves_before(latest.saturating_add(1));
            self.moves_placed_through_ms = self.moves_placed_through_ms.max(Some(latest));
        }
    }

    /// A node at or before a millisecond whose best moves were placed while
    /// quiet would follow a move it preceded: the stream breaks first.
    fn guard_node_order(&mut self, ms: u64) {
        if self.moves_placed_through_ms.is_some_and(|placed| ms <= placed) {
            self.push_event(IdentifiedEvent::Break);
            self.moves_placed_through_ms = None;
        }
    }

    /// Place the best moves of milliseconds before `ms`.
    fn place_moves_before(&mut self, ms: u64) {
        while let Some(&(move_ms, resting_side, price_ticks)) = self.pending_moves.front() {
            if move_ms >= ms {
                break;
            }
            self.pending_moves.pop_front();
            self.push_event(IdentifiedEvent::BestMoved { resting_side, price_ticks });
        }
    }

    /// Record `trade` when it alone formed its node at the resting best,
    /// the best unchanged and the touch quantities observed before and at
    /// the node's own millisecond.
    fn record_identified_service(&mut self, trade: &OpenTrade, before: TouchQuote, at: TouchQuote) {
        let Some((_, Some(ordinary_lots), price)) = trade.aligned_quantities else { return };
        let side = trade.side;
        let (Some(quantities_before), Some(quantities_at)) = (before.3, at.3) else { return };
        if side > 1 {
            return;
        }
        let (best_before, best_at) = if side == 0 { (before.1, at.1) } else { (before.2, at.2) };
        if price != best_before {
            return;
        }
        if at.0 != trade.ms {
            self.identified_without_quote = self.identified_without_quote.saturating_add(1);
            return;
        }
        if best_at != best_before {
            return;
        }
        self.push_event(IdentifiedEvent::Service(IdentifiedService {
            transaction_ms: trade.ms, receive_ns: trade.receive_ns, resting_side: side, price_ticks: best_before,
            ordinary_lots, aggregate_trade_id: trade.trade_id, trade_ids: trade.trade_ids,
            touch_before_atoms: quantities_before[side], touch_after_atoms: quantities_at[side],
        }));
    }

    fn joint_sum(&mut self, trade: OpenTrade) -> Option<&mut JointTradeSum> {
        let total = trade.total_category?;
        let classes = &mut self.joint_sums[trade.side];
        let key = (total, trade.category);
        let index = match classes.binary_search_by_key(&key, |class| (class.total, class.ordinary)) {
            Ok(index) => index,
            Err(index) => {
                classes.insert(index, JointTradeSum {
                    total, ordinary: trade.category, sums: [0.0; SUMS], aligned_marks: Vec::new(),
                    quantity_weights: Vec::new(), unresolved_quantity_weight: None,
                });
                index
            }
        };
        Some(&mut classes[index])
    }

    fn interrupt(&mut self, discarded_trade_ms: Option<u64>) {
        self.break_identification();
        self.censored_trade_ms = self.censored_trade_ms.max(self.trade_ms).max(discarded_trade_ms);
        self.open.clear();
        self.quotes.clear();
        self.quote_ms = None;
        self.trade_ms = None;
        self.features_before = None;
    }

    fn sum(&mut self, side: usize, category: usize) -> &mut [f64; SUMS] {
        let sums = &mut self.sums[side];
        if sums.len() <= category {
            sums.resize(category + 1, [0.0; SUMS]);
        }
        &mut sums[category]
    }

    /// Discount every sum to the receipt time `receive_ns` (`Forgetting`).
    /// Receipts of the two streams interleave out of order by little: a
    /// receipt before the last discount decays nothing.
    fn discount(&mut self, receive_ns: u64, forgetting_rate: Option<f64>) {
        self.forgetting_rate = forgetting_rate.filter(|rate| rate.is_finite() && *rate > 0.0);
        if let (Some(rate), Some(last)) = (self.forgetting_rate, self.discounted_ns)
            && let Some(elapsed) = receive_ns.checked_sub(last).filter(|ns| *ns > 0)
        {
            let decay = (-rate * elapsed as f64 / 1e9).exp();
            for trade in &mut self.open {
                trade.joint_weight *= decay;
            }
            for class in self.joint_sums.iter_mut().flatten() {
                for value in &mut class.sums {
                    *value *= decay;
                }
                for (_, weight) in &mut class.aligned_marks {
                    *weight *= decay;
                }
                for (_, weight) in &mut class.quantity_weights {
                    *weight *= decay;
                }
                if let Some(weight) = &mut class.unresolved_quantity_weight {
                    *weight *= decay;
                }
            }
            for sum in self.sums.iter_mut().flatten() {
                for (index, value) in sum.iter_mut().enumerate() {
                    *value *= if matches!(index, WEIGHT_SQUARED | JUMP_WEIGHT_SQUARED) { decay * decay } else { decay };
                }
                // A weight whose square has left the normal range of binary64
                // no longer has an effective count: the category's trades are
                // forgotten together rather than kept with Σw > 0, Σw² = 0.
                if (sum[WEIGHT] > 0.0 && sum[WEIGHT_SQUARED] < f64::MIN_POSITIVE)
                    || (sum[JUMP_WEIGHT] > 0.0 && sum[JUMP_WEIGHT_SQUARED] < f64::MIN_POSITIVE)
                {
                    *sum = [0.0; SUMS];
                }
            }
            for scores in &mut self.class_scores {
                scores.iter_mut().for_each(|value| *value *= decay);
            }
            for law in self.class_laws.iter_mut().flatten() {
                law.discount(decay);
            }
        }
        self.discounted_ns = Some(self.discounted_ns.map_or(receive_ns, |last| last.max(receive_ns)));
    }

    /// The weight now of a trade received at `receive_ns`.
    fn weight_of(&self, receive_ns: u64) -> f64 {
        match (self.forgetting_rate, self.discounted_ns.and_then(|now| now.checked_sub(receive_ns))) {
            (Some(rate), Some(age)) => (-rate * age as f64 / 1e9).exp(),
            _ => 1.0,
        }
    }

    /// One committed bookTicker at exchange time `ms`.
    fn observe_quote(&mut self, ticker: &mm_core::facts::Ticker, ms: Option<u64>, tick: i64, forgetting_rate: Option<f64>) {
        let Some(ms) = ms.filter(|ms| {
            tick > 0 && ticker.bid > 0 && ticker.ask > ticker.bid
                && ticker.bid % tick == 0 && ticker.ask % tick == 0
                && self.quote_ms.is_none_or(|last| *ms >= last)
        }) else {
            self.interrupt(None);
            return;
        };
        self.discount(ticker.receive_ns, forgetting_rate);
        let (bid, ask) = (ticker.bid / tick, ticker.ask / tick);
        let quantities = (ticker.bid_quantity > 0 && ticker.ask_quantity > 0)
            .then_some([ticker.bid_quantity, ticker.ask_quantity]);
        self.quote_ms = Some(ms);
        if let Some((last_bid, last_ask)) = self.last_best {
            for (resting_side, before, after) in [(0, last_bid, bid), (1, last_ask, ask)] {
                if before != after {
                    if self.pending_moves.try_reserve(1).is_err() {
                        // The move is lost: the stream owes a Break, and the
                        // moves held before it no longer have a complete order.
                        self.pending_moves.clear();
                        self.pending_break = true;
                        self.identified_services_refused = self.identified_services_refused.saturating_add(1);
                        break;
                    }
                    self.pending_moves.push_back((ms, resting_side, after));
                }
            }
        }
        self.last_best = Some((bid, ask));
        match self.quotes.back_mut() {
            Some(last) if last.0 == ms => {
                if (last.1, last.2, last.3) != (bid, ask, quantities) {
                    *last = TouchQuote(ms, bid, ask, quantities, true);
                }
            }
            _ => self.quotes.push_back(TouchQuote(ms, bid, ask, quantities, false)),
        }
        self.settle();
        self.place_moves_when_quiet();
    }

    fn observe_trade(
        &mut self, state: &State, trade: &mm_core::facts::PublicTrade, ms: Option<u64>, forgetting_rate: Option<f64>,
    ) {
        let observed = (|| -> Result<(String, (OpenTrade, f64, f64, usize))> {
            let model = state.model.as_ref().filter(|_| state.model_fault.is_none() && state.model_unavailable.is_none())
                .ok_or("no installed model")?;
            let law = &model.market;
            let lot = state.config.contract.units().lot;
            let ms = ms.filter(|ms| self.trade_ms.is_none_or(|last| *ms >= last)).ok_or("trade lacks its exchange time")?;
            let channel = law.channel_for_aggressor(trade.side)?;
            // The memory is excited by the trade's total quantity
            // (`MarketState::observe_trade`); the class is keyed separately.
            let strength = law.parameters.channels[channel].excitation_strength(trade.quantity / lot)?;
            let keyed = mm_core::joint::response::ClassKey::quantity_lots(trade, lot)?;
            let marks = &law.parameters.channels[channel].marks;
            let category = keyed.and_then(|lots| mm_core::joint::response::ClassKey::category(marks, lots));
            let total_category = mm_core::joint::response::ClassKey::category(marks, trade.quantity / lot);
            // nq above the lower bound of its category.
            let excess = match (keyed, category) {
                (Some(lots), Some(index)) => mm_core::joint::response::ClassKey::categories(marks)
                    .iter().find(|(_, category)| *category == index).map_or(0, |(lower, _)| lots - lower),
                _ => 0,
            };
            // The category index space of the channel (`ClassKey`).
            let categories = marks.bins.len() + 2;
            let tick = state.config.contract.units().tick;
            let aligned_quantities = (tick > 0 && trade.price % tick == 0)
                .then(|| (trade.quantity / lot, keyed, trade.price / tick));
            Ok((model.market_basis_sha256()?, (OpenTrade { side: usize::from(trade.side > 0), category, total_category, aligned_quantities, joint_weight: 0.0, price: trade.price, ms, receive_ns: trade.receive_ns, trade_id: trade.trade_id, trade_ids: trade.trade_ids },
                excess as f64, strength, categories)))
        })();
        let Ok((basis, (mut current, lots, strength, categories))) = observed else {
            self.interrupt(ms);
            return;
        };
        if self.market_basis_sha256.as_ref() != Some(&basis) {
            let censored_trade_ms = self.censored_trade_ms.max(self.trade_ms);
            let identified_events = std::mem::take(&mut self.identified_events);
            let (pending_break, refused, without_quote) =
                (self.pending_break, self.identified_services_refused, self.identified_without_quote);
            *self = Self {
                market_basis_sha256: Some(basis), censored_trade_ms, identified_events, pending_break,
                identified_services_refused: refused, identified_without_quote: without_quote,
                ..Self::default()
            };
            self.break_identification();
        }
        self.discount(trade.receive_ns, forgetting_rate);
        // The class law forecasts the trade's class from the state it came
        // into, then learns from it.
        if let (Some(category), Some(z)) = (current.category, self.features_before.take()) {
            self.observe_class(current.side, category, categories, &z);
            self.features_before = Some(z);
        }
        // The service quantity law counts every trade with nq at once.
        let weight = self.weight_of(current.receive_ns);
        current.joint_weight = weight;
        if let Some(class) = self.joint_sum(current) {
            class.observe_quantity(trade.quantity / state.config.contract.units().lot, weight);
            let sum = &mut class.sums;
            sum[WEIGHT] += weight;
            sum[STRENGTH] += weight * strength;
        }
        if let Some(category) = current.category {
            let sum = self.sum(current.side, category);
            sum[WEIGHT] += weight;
            sum[WEIGHT_SQUARED] += weight * weight;
            sum[STRENGTH] += weight * strength;
            sum[LOTS] += weight * lots;
        }
        self.trade_ms = Some(current.ms);
        if self.censored_trade_ms.is_none_or(|censored| current.ms > censored) {
            self.open.push_back(current);
        }
        self.settle();
    }

    /// One step of the side's conditional class law on a trade of
    /// `category` at covariates `z`, against the class weights before the
    /// trade. A law of other dimensions (a changed covariate set) starts
    /// again; a step the law refuses leaves it unchanged.
    fn observe_class(&mut self, side: usize, category: usize, categories: usize, z: &[f64]) {
        let weights: Vec<f64> = (0..categories)
            .map(|index| self.sums[side].get(index).map_or(0.0, |sum| sum[WEIGHT]))
            .collect();
        if self.class_laws[side].as_ref().is_none_or(|law| law.categories != categories || law.features != z.len()) {
            self.class_laws[side] = mm_core::joint::online::ConditionalClassLaw::new(categories, z.len()).ok();
            self.class_scores[side] = [0.0; 3];
        }
        let Some(law) = &mut self.class_laws[side] else { return };
        let mut stepped = law.clone();
        let Ok(forecast) = stepped.observe(&weights, z, category) else { return };
        *law = stepped;
        if let Some(log_probability) = forecast {
            let frequency = (weights[category] / weights.iter().sum::<f64>()).ln();
            let held = &mut self.class_scores[side];
            let next = [held[0] + 1.0, held[1] + log_probability, held[2] + frequency];
            if next.iter().all(|value| value.is_finite()) {
                *held = next;
            }
        }
    }

    /// Settle every millisecond both streams have passed as one node (final
    /// design §2, §5: a print and the BBO changes of its millisecond are one
    /// joint event; their order inside it is not assumed). The node's
    /// change is the BBO before the millisecond to the BBO after it, the
    /// same-millisecond quotes included.
    ///
    /// Aligned marks: the prints of one aggressor in one millisecond are one
    /// sweep, matched from the touch outward. Each print is one event of its
    /// channel: its price offset is from the resting best before it, which
    /// for every print after the first is its own price (the print after a
    /// level was taken is at the then best, so the best before a print is
    /// that print's price); a print followed by another moves the resting
    /// best to the next print's price and leaves the other side; the last
    /// print carries the rest of the node's change on both sides. A node
    /// with prints of both aggressors, or a print without its quantities or
    /// class, has no identifiable owner of its change and records no mark.
    fn settle(&mut self) {
        while let Some(ms) = self.open.front().map(|trade| trade.ms).filter(|ms| {
            self.quote_ms.is_some_and(|quote| quote > *ms)
                && self.trade_ms.is_some_and(|trade| trade > *ms)
        }) {
            self.guard_node_order(ms);
            self.place_moves_before(ms);
            let count = self.open.iter().take_while(|trade| trade.ms == ms).count();
            let node: Vec<OpenTrade> = self.open.drain(..count).collect();
            let before = self.quotes.iter().rev().find(|quote| quote.0 < ms).copied();
            let at = self.quotes.iter().rev().find(|quote| quote.0 <= ms).copied();
            let (Some(before), Some(at)) = (before, at) else {
                continue;
            };
            let side = node[0].side;
            let alignable = node.iter().all(|trade| trade.side == side && trade.aligned_quantities
                .is_some_and(|(_, ordinary, _)| trade.category.is_some() || ordinary.is_none()));
            if alignable {
                // Matching order: the bids from the highest (a seller, side
                // 0), the asks from the lowest (a buyer, side 1).
                let mut order: Vec<usize> = (0..node.len()).collect();
                order.sort_by_key(|&index| {
                    let price = node[index].aligned_quantities.expect("alignable").2;
                    if side == 1 { price } else { price.saturating_neg() }
                });
                let single = node.len() == 1;
                let mut resting_best = if side == 0 { before.1 } else { before.2 };
                for (position, &index) in order.iter().enumerate() {
                    let trade = node[index];
                    let (total_lots, ordinary_lots, price) = trade.aligned_quantities.expect("alignable");
                    let last = position + 1 == order.len();
                    let next_best = if last {
                        if side == 0 { at.1 } else { at.2 }
                    } else {
                        node[order[position + 1]].aligned_quantities.expect("alignable").2
                    };
                    let other_change = if last {
                        if side == 0 { at.2.checked_sub(before.2) } else { at.1.checked_sub(before.1) }
                    } else {
                        Some(0)
                    };
                    let (Some(price_offset_ticks), Some(resting_change), Some(other_change)) =
                        (price.checked_sub(resting_best), next_best.checked_sub(resting_best), other_change)
                    else {
                        break;
                    };
                    let (bid_change_ticks, ask_change_ticks) =
                        if side == 0 { (resting_change, other_change) } else { (other_change, resting_change) };
                    let weight = trade.joint_weight;
                    if let Some(class) = self.joint_sum(trade)
                        && class.sums[WEIGHT] > 0.0
                    {
                        class.observe_aligned(mm_core::joint::response::AlignedTradeMark {
                            total_lots, ordinary_lots, event_offset_ms: Some(0),
                            price_offset_ticks, bid_change_ticks, ask_change_ticks,
                            touch_quantities: if single {
                                before.3.zip(at.3).map(|(before, after)| {
                                    mm_core::joint::response::TouchQuantities { before, after }
                                })
                            } else {
                                None
                            },
                        }, weight);
                    }
                    resting_best = next_best;
                }
            }
            if let [trade] = node.as_slice() {
                self.record_identified_service(trade, before, at);
                let weight = trade.joint_weight;
                let jump = Self::mid_jump(before, at);
                if let Some(class) = self.joint_sum(*trade)
                    && class.sums[WEIGHT] > 0.0
                {
                    let sum = &mut class.sums;
                    sum[JUMP_WEIGHT] += weight;
                    sum[JUMP] += weight * jump;
                    sum[JUMP_SQUARED] += weight * jump * jump;
                    sum[TOUCHED] += weight;
                    if (at.1, at.2) != (before.1, before.2) {
                        sum[CHANGED] += weight;
                    }
                }
            }
            // One aggressor, and every trade classed: otherwise the node's
            // quote change has no identifiable owner.
            let attributable = node.iter().all(|trade| trade.side == node[0].side && trade.category.is_some());
            if !attributable {
                continue;
            }
            let jump = Self::mid_jump(before, at);
            let changed = (at.1, at.2) != (before.1, before.2);
            let shared = node.len() > 1;
            // The trade at the price nearest the touch the node met: a buyer
            // (side 1) lifts the asks from the lowest, a seller hits the
            // bids from the highest.
            let nearest = |trade: &OpenTrade| if trade.side == 1 { -trade.price } else { trade.price };
            let owner = node.iter().enumerate().fold(0, |best, (index, trade)| {
                if nearest(trade) > nearest(&node[best]) { index } else { best }
            });
            for (index, trade) in node.iter().enumerate() {
                let jump = if index == owner { jump } else { 0.0 };
                let Some(category) = trade.category else { continue };
                let weight = trade.joint_weight;
                let sum = self.sum(trade.side, category);
                // Score the forecast this J had before it enters the mean.
                let mut next = *sum;
                if sum[JUMP_WEIGHT] > 0.0 {
                    let error = jump - sum[JUMP] / sum[JUMP_WEIGHT];
                    next[SCORED] += weight;
                    next[ERROR] += weight * error;
                    next[ERROR_SQUARED] += weight * error * error;
                }
                next[JUMP_WEIGHT] += weight;
                next[JUMP_WEIGHT_SQUARED] += weight * weight;
                next[JUMP] += weight * jump;
                next[JUMP_SQUARED] += weight * jump * jump;
                next[TOUCHED] += weight;
                if changed {
                    next[CHANGED] += weight;
                }
                if shared {
                    next[SHARED] += weight;
                }
                if next.iter().all(|value| value.is_finite()) {
                    *sum = next;
                }
            }
        }
        // The trade stream is ordered in exchange time: no later trade is
        // earlier than the oldest open one, or than the last one seen.
        let needed = self.open.front().map(|trade| trade.ms).or(self.trade_ms);
        // Every node before `needed` is settled, and no later node is
        // earlier: the moves before it have their place.
        if let Some(frontier) = needed {
            self.place_moves_before(frontier);
        }
        while self.quotes.len() > 1 && needed.is_none_or(|needed| self.quotes[1].0 < needed) {
            self.quotes.pop_front();
        }
        if (!self.open.is_empty() || self.quotes.len() > 1) && memory_short() {
            // The trades already contributed to their frequencies. Drop the
            // incomplete association window without assigning it an outcome.
            self.break_identification();
            self.censored_trade_ms = self.censored_trade_ms.max(self.trade_ms);
            self.open.clear();
            let latest = self.quotes.back().copied();
            self.quotes.clear();
            self.quotes.extend(latest.filter(|quote| self.trade_ms.is_none_or(|trade| quote.0 > trade)));
        }
    }

    fn mid_jump(before: TouchQuote, at: TouchQuote) -> f64 {
        let bid = i128::from(at.1) - i128::from(before.1);
        let ask = i128::from(at.2) - i128::from(before.2);
        (bid + ask) as f64 * 0.5
    }

    fn finite(&self) -> bool {
        self.sums.iter().flatten().flatten().all(|value| value.is_finite())
            && self.open.iter().all(|trade| {
                trade.side < 2 && (0.0..=1.0).contains(&trade.joint_weight)
            })
            && self.joint_sums.iter().all(|classes| {
                classes.windows(2).all(|pair| {
                    (pair[0].total, pair[0].ordinary) < (pair[1].total, pair[1].ordinary)
                }) && classes.iter().all(|class| {
                    class.sums.iter().all(|value| value.is_finite())
                        && class.aligned_marks.windows(2).all(|pair| pair[0].0 < pair[1].0)
                        && class.aligned_marks.iter().all(|(_, weight)| weight.is_finite() && *weight >= 0.0)
                        && class.quantity_weights.windows(2).all(|pair| pair[0].0 < pair[1].0)
                        && class.quantity_weights.iter().all(|&(lots, weight)| {
                            lots > 0 && weight.is_finite() && weight >= 0.0
                        })
                        && class.unresolved_quantity_weight.is_none_or(|weight| weight.is_finite() && weight >= 0.0)
                        && (class.unresolved_quantity_weight.is_some() || class.quantity_weights.is_empty())
                })
            })
    }

    fn joint_impact(
        &self,
        side: usize,
        marks: &mm_core::joint::hawkes::MarkLaw,
    ) -> Result<Vec<mm_core::joint::response::JointQuantityImpact>> {
        use mm_core::joint::response::{ClassKey, JointQuantityImpact};
        let mut classes = Vec::new();
        for class in &self.joint_sums[side] {
            let sum = &class.sums;
            if sum[WEIGHT] == 0.0 {
                continue;
            }
            let (total_lower_lots, total_upper_lots) = ClassKey::interval(marks, class.total)
                .ok_or("joint total quantity class is outside the market basis")?;
            let (ordinary_lower_lots, ordinary_upper_lots) = match class.ordinary {
                None => (None, None),
                Some(category) => {
                    let (lower, upper) = ClassKey::interval(marks, category)
                        .ok_or("joint ordinary quantity class is outside the market basis")?;
                    let upper = match (upper, total_upper_lots) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    (Some(lower), upper)
                }
            };
            let jump_mean = |index| {
                if sum[JUMP_WEIGHT] > 0.0 { sum[index] / sum[JUMP_WEIGHT] } else { 0.0 }
            };
            // These counts are nested subsets of the same weighted trades.
            // Accumulating attributed trades later can change rounding.
            let touch_weight = sum[TOUCHED].min(sum[WEIGHT]);
            classes.push(JointQuantityImpact {
                total_lower_lots,
                total_upper_lots,
                ordinary_lower_lots,
                ordinary_upper_lots,
                weight: sum[WEIGHT],
                tilt: Vec::new(),
                excitation_strength: sum[STRENGTH] / sum[WEIGHT],
                jump_weight: touch_weight,
                jump_ticks: jump_mean(JUMP),
                jump_ticks_squared: jump_mean(JUMP_SQUARED),
                touch_weight,
                touch_changed_weight: sum[CHANGED].min(touch_weight),
                aligned_marks: class.aligned_marks.iter().copied()
                    .filter(|(_, weight)| *weight > 0.0).collect(),
                quantity_weights: class.quantity_weights.iter().copied()
                    .filter(|(_, weight)| *weight > 0.0).collect(),
                unresolved_quantity_weight: class.unresolved_quantity_weight,
            });
        }
        classes.sort_unstable_by_key(|class| (class.total_lower_lots, class.ordinary_lower_lots));
        Ok(classes)
    }

    /// The discounted marks of one aggressor side over all its classed
    /// trades and by class of `marks`; None with less than one unit of
    /// weight or of attributed weight. Every category holding weight is a
    /// class, its weight its frequency, so the classes hold exactly the sums
    /// of the side; one without an attributed mark or touch outcome keeps
    /// its frequency with no marks (`QuantityImpact::marked`), so only what
    /// reads its marks is Unknown: nothing joins a neighbouring category.
    fn impact(&self, side: usize, marks: &mm_core::joint::hawkes::MarkLaw, features: usize)
        -> Option<(mm_core::joint::response::EventImpact, Vec<mm_core::joint::response::QuantityImpact>)>
    {
        // The class law in force is the one with the larger discounted
        // forward log-likelihood (a proper score, design §12: forgetting
        // and selection by prospective error): over the same trades, both
        // forecasts start from the same class weights, so the difference is
        // what the tilt adds or loses. The conditional law keeps learning
        // and keeps being scored while the frequencies are in force, so it
        // returns once its own score is the larger again.
        let conditional = self.class_scores[side][1] >= self.class_scores[side][2];
        let sums = &self.sums[side];
        let mut total = [0.0; SUMS];
        let mut classes = Vec::new();
        for (lower_lots, index) in mm_core::joint::response::ClassKey::categories(marks) {
            let sum = sums.get(index).copied().unwrap_or([0.0; SUMS]);
            if !(sum[WEIGHT] > 0.0) {
                continue;
            }
            for (total, value) in total.iter_mut().zip(sum) {
                *total += value;
            }
            let scored = sum[SCORED];
            // θ of the class; the law's prior value 0 before it learned
            // under these covariates, and 0 while the frequencies forecast
            // better (`conditional`).
            let tilt = self.class_laws[side].as_ref()
                .filter(|law| conditional && law.features == features && index < law.categories)
                .map_or_else(|| vec![0.0; features], |law| law.tilt(index).to_vec());
            classes.push(mm_core::joint::response::QuantityImpact {
                lower_lots,
                weight: sum[WEIGHT],
                tilt,
                mean_lots: lower_lots as f64 + sum[LOTS] / sum[WEIGHT],
                excitation_strength: sum[STRENGTH] / sum[WEIGHT],
                jump_weight: sum[JUMP_WEIGHT],
                effective_jump_events: mm_core::joint::response::effective_observations(
                    sum[JUMP_WEIGHT], sum[JUMP_WEIGHT_SQUARED],
                ),
                jump_ticks: if sum[JUMP_WEIGHT] > 0.0 { sum[JUMP] / sum[JUMP_WEIGHT] } else { 0.0 },
                jump_ticks_squared: if sum[JUMP_WEIGHT] > 0.0 { sum[JUMP_SQUARED] / sum[JUMP_WEIGHT] } else { 0.0 },
                touch_weight: sum[TOUCHED],
                touch_changed_weight: sum[CHANGED],
                forecast_weight: scored,
                forecast_error_ticks: if scored > 0.0 { sum[ERROR] / scored } else { 0.0 },
                forecast_error_ticks_squared: if scored > 0.0 { sum[ERROR_SQUARED] / scored } else { 0.0 },
            });
        }
        let [class_scored, class_log, class_frequency] = self.class_scores[side];
        (total[WEIGHT] > 0.0 && total[JUMP_WEIGHT] > 0.0 && total[JUMP_WEIGHT_SQUARED] > 0.0).then(|| (
            mm_core::joint::response::EventImpact {
                weight: total[WEIGHT],
                excitation_strength: total[STRENGTH] / total[WEIGHT],
                jump_weight: total[JUMP_WEIGHT],
                effective_jump_events: mm_core::joint::response::effective_observations(
                    total[JUMP_WEIGHT], total[JUMP_WEIGHT_SQUARED],
                ),
                jump_ticks: total[JUMP] / total[JUMP_WEIGHT],
                jump_ticks_squared: total[JUMP_SQUARED] / total[JUMP_WEIGHT],
                shared_node_weight: total[SHARED],
                class_forecast_weight: class_scored,
                class_log_likelihood: if class_scored > 0.0 { class_log / class_scored } else { 0.0 },
                class_frequency_log_likelihood: if class_scored > 0.0 { class_frequency / class_scored } else { 0.0 },
            },
            classes,
        ))
    }

    /// The response inputs of `market` over `maximum_seconds`, in its
    /// channel order, or why there are none: a channel of the law that is
    /// not an aggressor channel or holds less than one unit of attributed
    /// weight, or sums of another observation basis. Nothing is filled in.
    pub(in crate::model_lifecycle) fn response(
        &self, market: &MarketLaw, basis: &str, maximum_seconds: f64,
    ) -> Result<mm_core::joint::response::PriceResponse> {
        if self.market_basis_sha256.as_deref() != Some(basis) {
            return Err("no attributed price change observed under this market observation basis".into());
        }
        let (impacts, classes) = market.parameters.channels.iter().enumerate().map(|(channel, law)| {
            let aggressor = market.aggressor_of_channel(channel)?;
            self.impact(usize::from(aggressor > 0), &law.marks, market.features.len()).ok_or_else(|| -> String {
                format!("aggressor {aggressor} trades lack positive attributed price-change evidence")
            })
        }).collect::<Result<(Vec<_>, Vec<_>)>>()?;
        let joint_classes = market.parameters.channels.iter().enumerate().map(|(channel, law)| {
            let aggressor = market.aggressor_of_channel(channel)?;
            self.joint_impact(usize::from(aggressor > 0), &law.marks)
        }).collect::<Result<Vec<_>>>()?;
        mm_core::joint::response::PriceResponse::new(
            market.parameters_sha256.clone(), impacts, classes, joint_classes, maximum_seconds,
        )
    }
}

/// Each qualified starting receipt yields a covered increment, a continuity
/// break, or an interval awaiting its successor.
#[derive(Serialize)]
struct ObservedIntervalCoverage {
    complete: u64,
    censored: u64,
    awaiting_next_update: bool,
}

#[derive(Serialize)]
pub(super) struct Status<'a> {
    through: &'a Option<CoreWatermark>,
    last_observation_sequence: Option<u64>,
    observed_updates: u64,
    baseline_updates: u64,
    covered_increments: u64,
    uncovered_updates: u64,
    coverage_breaks: u64,
    observed_seconds: f64,
    realized_ticks_squared: f64,
    training_rows: u64,
    training_coordinate_support: &'a Option<[[f64; 2]; COORDINATES]>,
    training_residual_cross: &'a [[f64; RESPONSES]; RESPONSES],
    frozen: &'a Option<FrozenMoments>,
    fitted_moments_on_observed_coordinate_box: Option<Result<FittedMomentRanges>>,
    observed_interval_coverage: ObservedIntervalCoverage,
    next_update: Option<ConditionalPrediction<'a>>,
    completed_scores: &'a ProspectiveMoments,
    completed_laws_sha256: &'a Option<String>,
    conditioning_history_sha256: &'a Option<String>,
    last_missing: &'a Option<String>,
    qualification: &'static str,
}

impl Learning {
    /// η of the published receipt pairs (`ReceiptForgetting`).
    pub(in crate::model_lifecycle) fn receipt_forgetting_per_second(&self) -> f64 {
        self.receipt_forgetting.per_second()
    }

    pub(in crate::model_lifecycle) fn receipt_pairs_at(
        &self, sequence: u64, now_ns: u64,
    ) -> Result<Vec<MarkReceiptPair>> {
        let pairs = self.receipt_pairs.iter()
            .filter(|pair| pair.sequences[1] <= sequence && pair.receive_ns[1] <= now_ns)
            .cloned().collect::<Vec<_>>();
        MarkReceiptPair::validate_history(&pairs, sequence, now_ns)?;
        Ok(pairs)
    }

    pub(in crate::model_lifecycle) fn depth_transitions_at(
        &self, sequence: u64, now_ns: u64, tick: i64,
    ) -> Result<Vec<mm_core::joint::response::DepthTransition>> {
        let rows = self.depth_transitions.iter()
            .filter(|row| row.record_sequence <= sequence && row.receive_ns[1] <= now_ns)
            .cloned()
            .map(|mut row| {
                row.same_millisecond_trades.retain(|trade|
                    trade.record_sequence <= sequence && trade.receive_ns <= now_ns);
                if row.trade_clock_through_sequence.is_some_and(|clock| clock > sequence) {
                    row.trade_clock_through_sequence = None;
                    row.trade_clock_through_ms = None;
                    row.trade_clock_through_receive_ns = None;
                    row.trade_coverage_from_ms = None;
                    row.trades_complete = false;
                }
                if row.trade_clock_through_receive_ns.is_some_and(|clock| clock > now_ns) {
                    row.trade_clock_through_sequence = None;
                    row.trade_clock_through_ms = None;
                    row.trade_clock_through_receive_ns = None;
                    row.trade_coverage_from_ms = None;
                    row.trades_complete = false;
                }
                row.same_millisecond_trades.sort_unstable_by_key(|trade|
                    (trade.record_sequence, trade.trade_id));
                row.trades_complete = row.trade_coverage_from_ms
                    .is_some_and(|from| row.exchange_transaction_ms >= from)
                    && row.trade_clock_through_ms
                        .is_some_and(|through| through > row.exchange_transaction_ms);
                row
            }).collect::<Vec<_>>();
        mm_core::joint::response::DepthTransition::validate_history(&rows, sequence, now_ns, tick)?;
        Ok(rows)
    }

    /// The Official Mark coverage of a committed valuation cut: the frozen
    /// QR law, the continuous Mark source and the cut's own Mark agree. The
    /// identity binds the evidence; no Mark variation is estimated from it
    /// (the operating risk is R_X on the BBO, final design §2).
    pub(in crate::model_lifecycle) fn coverage_at_cut(
        &self, state: &State, market: &MarketLaw, through: &mm_core::control::model::Watermark,
    ) -> Result<String> {
    let estimates = self;
    let cut = estimates.through.as_ref().ok_or("Official Mark has no committed QR evidence")?;
    let scored = mm_core::control::model::Watermark { sequence: cut.sequence, chain_sha256: cut.chain_hash.clone() };
    let law = estimates.frozen.as_ref().ok_or("Official Mark lacks a frozen QR law")?;
    let prior = estimates.previous.as_ref().ok_or("Official Mark coverage interrupted")?;
    let mark = state.official_mark.as_ref().ok_or("missing Official Mark")?;
    let cursor = state.public_sources.get(mm_core::input::PublicStream::Mark.source())
        .filter(|cursor| !cursor.identified_gap()).and_then(|cursor| cursor.last.as_ref())
        .ok_or("Official Mark source lacks continuous observations")?;
    // The installed model caches the identity of its own law.
    let basis = match state.model.as_deref() {
        Some(installed) if std::ptr::eq(market, &installed.market) => installed.market_basis_sha256()?,
        _ => market.basis_sha256()?,
    };
    // The rate uses only the frozen law and the cut's own coordinates. No
    // information after the cut enters it when the law was trained before
    // the cut. The estimates' latest Mark may postdate the cut (an earlier
    // confirmed account cut) or predate it (a checkpoint behind the cut); the
    // cut's own Mark cursor attests continuous coverage, and the same
    // receipt must agree on price.
    if law.trained_through_sequence > through.sequence
        || law.market_basis_sha256 != basis || prior.market_basis_sha256 != basis
        || (prior.receive_ns == mark.receive_ns && (prior.price_atoms != mark.price_atoms
            || prior.residual.is_some_and(|residual| mark.residual != Some(residual))))
        || cursor.sampled_receive_ns != Some(mark.receive_ns)
        || prior.connection != cursor.connection || prior.epoch != cursor.epoch
    {
        return Err("Official Mark QR source does not match the committed valuation cut".into());
    }
    let current_coordinates = coordinates_for_market(state, market, state.clock_ns, &basis)?;
    fingerprint(&("local-mark-qr-coverage-v2", scored, law, prior, through,
        &market.parameters_sha256, current_coordinates, mark))
}
}

impl Learning {
    /// Identity of the frozen conditional law, if one is frozen.
    pub(in crate::model_lifecycle) fn frozen_sha256(&self) -> Option<&str> {
        self.frozen.as_ref().map(|law| law.sha256.as_str())
    }

    pub(super) fn status(&self) -> Status<'_> {
        let next_update = self.previous.as_ref().zip(self.frozen.as_ref())
            .and_then(|(previous, law)| {
                let predicted = law.predict(&previous.coordinates)?;
                Some(ConditionalPrediction {
                    law_sha256: &law.sha256,
                    conditioned_at_sequence: previous.record_sequence,
                    conditioned_at_receive_ns: previous.receive_ns,
                    source_epoch: previous.epoch,
                    source_connection: previous.connection,
                    expected_update_seconds: predicted[0],
                    expected_change_ticks: predicted[1],
                    expected_change_ticks_squared: predicted[2],
                })
            });
        Status {
            through: &self.through, observed_updates: self.observed_updates,
            last_observation_sequence: self.last_observation_sequence,
            baseline_updates: self.baseline_updates,
            covered_increments: self.covered_increments, uncovered_updates: self.uncovered_updates,
            coverage_breaks: self.coverage_breaks, observed_seconds: self.observed_seconds,
            realized_ticks_squared: self.realized_ticks_squared, training_rows: self.moments.rows,
            training_coordinate_support: &self.coordinate_support,
            training_residual_cross: &self.moments.residual_cross,
            frozen: &self.frozen,
            fitted_moments_on_observed_coordinate_box: self.frozen.as_ref().map(FrozenMoments::fitted_ranges),
            observed_interval_coverage: ObservedIntervalCoverage {
                complete: self.covered_increments,
                censored: self.coverage_breaks,
                awaiting_next_update: self.previous.is_some(),
            },
            next_update,
            completed_scores: &self.completed_scores, last_missing: &self.last_missing,
            completed_laws_sha256: &self.completed_laws_sha256,
            conditioning_history_sha256: &self.conditioning_history_sha256,
            qualification: "Unknown: discrete conditional moment estimates require future clock/state coverage and omitted-path second moments",
        }
    }

    pub(super) fn interrupt(&mut self, sequence: u64, reason: &str) {
        if self.through.as_ref().is_some_and(|cut| sequence <= cut.sequence) {
            return;
        }
        // A break on the Official Mark clock does not break independent
        // depth or aggregate-trade receipt history.
        self.response_open.clear();
        self.response_last_ns = None;
        self.receipt_pairs.clear();
        if let Some(previous) = self.previous.take() {
            self.coverage_breaks = self.coverage_breaks.saturating_add(1);
            if let Some(frozen) = &mut self.frozen
                && previous.record_sequence >= frozen.trained_through_sequence
            {
                frozen.prospective.censored_intervals = frozen.prospective.censored_intervals.saturating_add(1);
            }
        }
        self.last_missing = Some(reason.into());
    }

    /// Each public aggressive trade of a covered batch contributes its
    /// event marks once, and each bookTicker the mid they are read on. A
    /// batch excluded from training ends the run.
    pub(super) fn observe_trades(&mut self, batch: &LearningReceipt<'_>, forgetting_rate: Option<f64>) {
        if self.through.as_ref().is_some_and(|cut| batch.record_sequence <= cut.sequence) { return }
        if batch.training_exclusion.is_some() || batch.causal_gap.is_some() {
            self.interrupt_trades_for_receipt(batch);
            return;
        }
        self.observe_joint_transition_inputs(batch);
        let ms = Self::transaction_ms(batch);
        for fact in &batch.frame.facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => {
                    self.trade_impacts.observe_trade(batch.applied_state, trade, ms, forgetting_rate);
                }
                mm_core::input::Fact::Ticker(ticker) => self.trade_impacts.observe_quote(
                    ticker, ms, batch.applied_state.config.contract.units().tick, forgetting_rate,
                ),
                _ => {}
            }
        }
        // The covariates this batch left are the state the next batch's
        // trades arrive in.
        self.trade_impacts.features_before = batch.applied_state.market.as_ref()
            .filter(|market| market.degraded.is_none() && market.features.iter().all(|value| value.is_finite()))
            .map(|market| market.features.clone());
    }

    /// The public trade run ended: the open trade's successor is unobserved.
    pub(super) fn interrupt_trades(&mut self) {
        self.trade_impacts.interrupt(None);
        for transition in &mut self.depth_transitions {
            transition.trade_coverage_from_ms = None;
            transition.trade_clock_through_ms = None;
            transition.trade_clock_through_sequence = None;
            transition.trade_clock_through_receive_ns = None;
            transition.trades_complete = false;
        }
        self.trade_marks.clear();
        self.trade_coverage_from_ms = None;
        self.trade_clock = None;
    }

    pub(super) fn interrupt_trades_for_receipt(&mut self, batch: &LearningReceipt<'_>) {
        let discarded_trade_ms = Self::transaction_ms(batch).filter(|_| batch.frame.facts.iter()
            .any(|fact| matches!(fact, mm_core::input::Fact::PublicTrade(_))));
        self.trade_impacts.interrupt(discarded_trade_ms);
        self.depth_transitions.clear();
        self.trade_marks.clear();
        self.trade_coverage_from_ms = None;
        self.trade_clock = None;
    }

    fn observe_joint_transition_inputs(&mut self, batch: &LearningReceipt<'_>) {
        use mm_core::joint::response::{DepthTransition, PublicTradeMark};

        let transaction_ms = Self::transaction_ms(batch);
        if batch.frame.facts.iter().any(|fact|
            matches!(fact, mm_core::input::Fact::BookSnapshot(_)))
        {
            self.depth_transitions.clear();
        }

        let trade_facts = batch.frame.facts.iter().filter_map(|fact| match fact {
            mm_core::input::Fact::PublicTrade(trade) => Some(trade),
            _ => None,
        }).collect::<Vec<_>>();
        if !trade_facts.is_empty() {
            let Some(ms) = transaction_ms else {
                self.interrupt_trades();
                self.depth_transitions.clear();
                return;
            };
            let mut trade_run_continues = true;
            if self.trade_clock.is_some_and(|(previous, _, _)| ms < previous) {
                self.interrupt_trades();
                trade_run_continues = false;
            }
            if trade_run_continues {
                for trade in trade_facts {
                    let observed = PublicTradeMark {
                        record_sequence: batch.record_sequence,
                        transaction_ms: ms,
                        trade_id: trade.trade_id,
                        side: trade.side,
                        price_atoms: trade.price,
                        quantity_atoms: trade.quantity,
                        normal_quantity_atoms: trade.normal_quantity,
                        receive_ns: trade.receive_ns,
                    };
                    if !observed.valid() {
                        self.interrupt_trades();
                        trade_run_continues = false;
                        break;
                    }
                    if self.trade_marks.iter().any(|known|
                        known.transaction_ms == ms && known.trade_id == observed.trade_id)
                    {
                        let from = ms.saturating_add(1);
                        self.trade_coverage_from_ms = Some(
                            self.trade_coverage_from_ms.map_or(from, |current| current.max(from)),
                        );
                        for transition in self.depth_transitions.iter_mut()
                            .filter(|transition| transition.exchange_transaction_ms == ms)
                        {
                            transition.trade_coverage_from_ms = Some(from);
                            transition.trades_complete = false;
                        }
                        continue;
                    }
                    if self.trade_coverage_from_ms.is_none() {
                        self.trade_coverage_from_ms = Some(ms.saturating_add(1));
                    }
                    if !self.trade_marks.is_empty() && memory_short() {
                        if let Some(discarded) = self.trade_marks.pop_front() {
                            self.trade_coverage_from_ms = Some(
                                self.trade_coverage_from_ms.unwrap_or(discarded.transaction_ms)
                                    .max(discarded.transaction_ms.saturating_add(1)),
                            );
                        }
                    }
                    self.trade_marks.push_back(observed.clone());
                    for transition in self.depth_transitions.iter_mut()
                        .filter(|transition| transition.exchange_transaction_ms == ms)
                    {
                        if !memory_short() {
                            transition.same_millisecond_trades.push(observed.clone());
                            transition.same_millisecond_trades.sort_unstable_by_key(|trade|
                                (trade.record_sequence, trade.trade_id));
                        } else {
                            transition.trade_coverage_from_ms =
                                Some(transition.exchange_transaction_ms.saturating_add(1));
                            transition.trades_complete = false;
                        }
                    }
                }
                if trade_run_continues {
                    self.trade_marks.make_contiguous().sort_unstable_by_key(|trade|
                        (trade.record_sequence, trade.trade_id));
                    self.trade_clock = Some((ms, batch.record_sequence, batch.frame.receive_ns));
                    for transition in self.depth_transitions.iter_mut().filter(|transition| !transition.trades_complete) {
                        let from = self.trade_coverage_from_ms.map(|from|
                            transition.trade_coverage_from_ms.map_or(from, |prior| prior.max(from)));
                        transition.trade_coverage_from_ms = from;
                        transition.trade_clock_through_ms = Some(ms);
                        transition.trade_clock_through_sequence = Some(batch.record_sequence);
                        transition.trade_clock_through_receive_ns = Some(batch.frame.receive_ns);
                        transition.trades_complete = from
                            .is_some_and(|from| transition.exchange_transaction_ms >= from)
                            && ms > transition.exchange_transaction_ms;
                    }
                }
            }
        }

        let deltas = batch.frame.facts.iter().filter_map(|fact| match fact {
            mm_core::input::Fact::BookDelta(delta) => Some(delta),
            _ => None,
        }).collect::<Vec<_>>();
        if deltas.is_empty() {
            return;
        }
        let Some(ms) = transaction_ms else {
            self.depth_transitions.clear();
            return;
        };
        let before = &batch.before_state.book;
        let after = &batch.applied_state.book;
        let continuous = deltas.first().is_some_and(|first| first.parent_sequence == before.sequence)
            && deltas.last().is_some_and(|last| last.sequence == after.sequence)
            && deltas.iter().all(|delta| delta.epoch == before.epoch && delta.epoch == after.epoch)
            && deltas.windows(2).all(|pair|
                pair[0].sequence == pair[1].parent_sequence
                    && pair[0].sequence < pair[1].sequence);
        if !continuous {
            self.depth_transitions.clear();
            return;
        }
        let mut observed_book = before.clone();
        let mut prints = self.trade_marks.iter()
            .filter(|trade| trade.transaction_ms == ms)
            .cloned().collect::<Vec<_>>();
        prints.sort_unstable_by_key(|trade| (trade.record_sequence, trade.trade_id));
        let trade_coverage_from_ms = self.trade_coverage_from_ms;
        let mut transitions = Vec::with_capacity(deltas.len());
        for delta in deltas {
            let prior = observed_book.clone();
            if observed_book.delta(delta).is_err() {
                self.depth_transitions.clear();
                return;
            }
            let Some(transition) = DepthTransition::observe(
                &prior, &observed_book, delta, batch.record_sequence, ms, prints.clone(),
                trade_coverage_from_ms, self.trade_clock,
            ) else {
                self.depth_transitions.clear();
                return;
            };
            if !transitions.is_empty() && memory_short() {
                transitions.remove(0);
            }
            transitions.push(transition);
        }
        let coverage = |book: &mm_core::facts::Book| book.coverage.as_ref()
            .map(|coverage| (coverage.bid_floor, coverage.ask_ceiling));
        if observed_book.sequence != after.sequence || observed_book.epoch != after.epoch
            || observed_book.receive_ns != after.receive_ns
            || observed_book.bids != after.bids || observed_book.asks != after.asks
            || observed_book.invalid != after.invalid || coverage(&observed_book) != coverage(after)
        {
            self.depth_transitions.clear();
            return;
        }
        for transition in transitions {
            if !self.depth_transitions.is_empty() && memory_short() {
                self.depth_transitions.pop_front();
            }
            self.depth_transitions.push_back(transition);
        }
    }

    fn transaction_ms(batch: &LearningReceipt<'_>) -> Option<u64> {
        batch.frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(observation) => Some(observation.transaction_ms),
            _ => None,
        }).flatten()
    }

    pub(in crate::model_lifecycle) fn trade_impacts(&self) -> &TradeImpacts {
        &self.trade_impacts
    }

    /// The identification stream since the previous call, in node order
    /// (`TradeImpacts::drain_identified_events`).
    pub(in crate::model_lifecycle) fn drain_identified_events(&mut self) -> Vec<IdentifiedEvent> {
        self.trade_impacts.drain_identified_events()
    }

    /// Identification events refused an allocation since the checkpoint load.
    pub(in crate::model_lifecycle) fn identified_services_refused(&self) -> u64 {
        self.trade_impacts.identified_services_refused()
    }

    /// Lone touch prints not identified for want of a quote in their millisecond.
    pub(in crate::model_lifecycle) fn identified_without_quote(&self) -> u64 {
        self.trade_impacts.identified_without_quote()
    }

    /// The prospective scores of the response under the law
    /// `market_parameters_sha256`, by interval length; empty before its
    /// first scored interval.
    pub(in crate::model_lifecycle) fn response_scores(&self, market_parameters_sha256: &str)
        -> Vec<mm_core::joint::response::ResponseScore>
    {
        if self.response_scored_sha256.as_deref() != Some(market_parameters_sha256) {
            return Vec::new();
        }
        self.response_levels.iter().enumerate().filter_map(|(level, sums)| sums.score(level)).collect()
    }

    /// A qualified Official Mark receipt, within the covered age of its
    /// predecessor on the same connection run and market law, advances the
    /// open interval of every level; a level whose interval has spanned its
    /// 2^m receipts closes it: the realized mid change is scored, once,
    /// against the response that was installed when the interval began, and
    /// the level reopens at this receipt. A receipt without memory, touch
    /// or an installed response for the installed law ends every interval.
    fn observe_response_interval(
        &mut self, batch: &LearningReceipt<'_>, current: &Observation, policy: &PublicLearning,
        forgetting_rate: Option<f64>,
    ) {
        let state = batch.applied_state;
        if let (Some(rate), Some(last)) = (forgetting_rate.filter(|rate| rate.is_finite() && *rate > 0.0), self.response_discounted_ns)
            && let Some(elapsed) = current.receive_ns.checked_sub(last).filter(|ns| *ns > 0)
        {
            let decay = (-rate * elapsed as f64 / 1e9).exp();
            for sums in &mut self.response_levels {
                for value in [&mut sums.weight, &mut sums.seconds, &mut sums.realized_squared, &mut sums.error_squared,
                    &mut sums.excess, &mut sums.excess_squared]
                {
                    *value *= decay;
                }
                sums.weight_squared *= decay * decay;
            }
        }
        self.response_discounted_ns = Some(self.response_discounted_ns.map_or(current.receive_ns, |last| last.max(current.receive_ns)));
        let anchor = (|| -> Result<ResponseAnchor> {
            let model = state.model.as_ref().ok_or("no installed model")?;
            let market = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or("market coordinates unavailable")?;
            let response = state.control.as_ref().and_then(|control| control.active_continuation().scored_price_response())
                .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
                .ok_or("no installed conditional price response")?;
            let mut memory = market.memory.clone();
            memory.advance(&model.market.parameters,
                mm_core::control::model::model_time(model.market.time_origin_ns, current.receive_ns)?)?;
            let touch = state.external_touch()?;
            Ok(ResponseAnchor {
                maximum_seconds: response.maximum_seconds,
                receive_ns: current.receive_ns, epoch: current.epoch, connection: current.connection,
                market_parameters_sha256: model.market.parameters_sha256.clone(),
                operator: response.operator(&model.market.parameters)?,
                beta: model.market.parameters.beta.clone(), memory: memory.h,
                doubled_mid_ticks: touch.bid_ticks.checked_add(touch.ask_ticks).ok_or("touch overflow")?,
            })
        })().ok();
        let Some(end) = anchor else {
            self.response_open.clear();
            self.response_last_ns = None;
            return;
        };
        let continues = self.response_last_ns.is_some_and(|last| end.receive_ns.checked_sub(last)
            .is_some_and(|ns| ns > 0 && ns <= policy.maximum_market_age_ns))
            && self.response_open.first().is_some_and(|open| open.start.epoch == end.epoch
                && open.start.connection == end.connection
                && open.start.market_parameters_sha256 == end.market_parameters_sha256);
        self.response_last_ns = Some(end.receive_ns);
        if !continues {
            self.response_open.clear();
            self.response_open.push(OpenInterval { start: end, receipts: 0 });
            return;
        }
        if self.response_scored_sha256.as_deref() != Some(end.market_parameters_sha256.as_str()) {
            self.response_scored_sha256 = Some(end.market_parameters_sha256.clone());
            self.response_levels.clear();
        }
        let mut row = vec![0.0; end.operator.dimension()];
        let mut level = 0;
        while level < self.response_open.len() {
            let open = &mut self.response_open[level];
            open.receipts += 1;
            if open.receipts < 1u64.checked_shl(level as u32).unwrap_or(u64::MAX) {
                level += 1;
                continue;
            }
            let start = std::mem::replace(open, OpenInterval { start: end.clone(), receipts: 0 }).start;
            let seconds = end.receive_ns.saturating_sub(start.receive_ns) as f64 / 1e9;
            let scored = start.operator.response_row(seconds, &mut row)
                .and_then(|()| start.operator.decayed(&row, &start.memory, &start.beta, 0.0));
            if let Ok(forecast) = scored {
                if self.response_levels.len() <= level {
                    self.response_levels.resize_with(level + 1, Default::default);
                }
                let realized = (end.doubled_mid_ticks - start.doubled_mid_ticks) as f64 / 2.0;
                let error_squared = (realized - forecast) * (realized - forecast);
                let excess = error_squared - realized * realized;
                let sums = &self.response_levels[level];
                let next = ResponseLevel {
                    weight: sums.weight + 1.0,
                    weight_squared: sums.weight_squared + 1.0,
                    seconds: sums.seconds + seconds,
                    realized_squared: sums.realized_squared + realized * realized,
                    error_squared: sums.error_squared + error_squared,
                    excess: sums.excess + excess,
                    excess_squared: sums.excess_squared + excess * excess,
                };
                if next.finite() {
                    self.response_levels[level] = next;
                }
            }
            // The next length exists once this one fits twice in L.
            if level + 1 == self.response_open.len() && 2.0 * seconds <= start.maximum_seconds {
                self.response_open.push(OpenInterval { start: end.clone(), receipts: 0 });
                break;
            }
            level += 1;
        }
    }

    pub(super) fn expire_preceding_receipt(&mut self, sequence: u64, receive_ns: u64, maximum_age_ns: u64) {
        if self.previous.as_ref().is_some_and(|previous| {
            receive_ns.checked_sub(previous.receive_ns).is_some_and(|age| age > maximum_age_ns)
        }) {
            self.interrupt(sequence, "Official-Mark successor did not arrive within the covered interval");
        }
    }

    /// The statistics as committed at a Core cut: a copy bound to that cut,
    /// validated, for a checkpoint or a solve snapshot.
    pub(in crate::model_lifecycle) fn committed_at(&self, cut: CoreWatermark) -> Result<Self> {
        let mut committed = self.clone();
        committed.through = Some(cut);
        committed.validate()?;
        committed.validate_committed_cut()?;
        Ok(committed)
    }

    /// Restored statistics must be bound to the cut they resume at.
    pub(super) fn check_restored(&self, sequence: u64) -> Result<()> {
        if self.through.as_ref().is_some_and(|cut| cut.sequence != sequence) {
            return Err("Official-Mark statistics belong to another checkpoint cut".into());
        }
        self.validate()?;
        self.validate_committed_cut()
    }

    pub(super) fn consume(&mut self, batch: &LearningReceipt<'_>,
        coordinates: Result<(String, [f64; COORDINATES])>, policy: &PublicLearning,
        forgetting_rate: Option<f64>) -> Result<()>
    {
        if self.through.as_ref().is_some_and(|cut| batch.record_sequence <= cut.sequence) { return Ok(()) }
        if !batch.frame.facts.iter().any(|fact| matches!(fact, mm_core::input::Fact::OfficialMark(_))) {
            return Ok(());
        }
        if self.last_observation_sequence.is_some_and(|sequence| batch.record_sequence <= sequence) {
            return Err("Official-Mark observation sequence did not advance".into());
        }
        // The bounded sufficient state commits as one observation. Numerical
        // failure leaves the last complete increment available for recovery.
        let mut next = self.clone();
        next.consume_increment(batch, coordinates, policy, forgetting_rate)?;
        next.last_observation_sequence = Some(batch.record_sequence);
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn consume_increment(&mut self, batch: &LearningReceipt<'_>,
        coordinates: Result<(String, [f64; COORDINATES])>, policy: &PublicLearning,
        forgetting_rate: Option<f64>) -> Result<()>
    {
        let Some(mark) = batch.frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::OfficialMark(mark) => Some(mark), _ => None,
        }) else { return Ok(()) };
        self.observed_updates = self.observed_updates.checked_add(1).ok_or("Official-Mark update count overflow")?;
        let observation = batch.frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) if value.stream == mm_core::input::PublicStream::Mark => Some(value),
            _ => None,
        });
        let qualified = (|| {
            if let Some(reason) = batch.training_exclusion.as_ref().or(batch.causal_gap.as_ref()) {
                return Err(reason.clone());
            }
            let observation = observation.ok_or("Official-Mark source clock missing")?;
            if batch.frame.facts.iter().filter(|fact| matches!(fact, mm_core::input::Fact::OfficialMark(_))).count() != 1
                || batch.frame.facts.iter().filter(|fact| matches!(fact,
                    mm_core::input::Fact::PublicObservation(value) if value.stream == mm_core::input::PublicStream::Mark)).count() != 1
                || observation.sampled_receive_ns != Some(mark.receive_ns)
                || mark.receive_ns != batch.frame.receive_ns
                || !mark.valid()
            {
                return Err("Official-Mark receipt clock unresolved".into());
            }
            let (market_basis_sha256, coordinates) = coordinates?;
            Ok(Observation { record_sequence: batch.record_sequence,
                receive_ns: mark.receive_ns, price_atoms: mark.price_atoms, residual: mark.residual,
                epoch: observation.epoch, connection: observation.connection, market_basis_sha256, coordinates })
        })();
        if let Ok(current) = &qualified {
            self.observe_response_interval(batch, current, policy, forgetting_rate);
        }
        let current = match qualified {
            Ok(current) => current,
            Err(reason) => {
                self.uncovered_updates = self.uncovered_updates.checked_add(1).ok_or("Official-Mark gap count overflow")?;
                self.interrupt(batch.record_sequence, &reason);
                return Ok(());
            }
        };
        if self.market_basis_sha256.as_ref() != Some(&current.market_basis_sha256) {
            self.interrupt(batch.record_sequence, "Official-Mark market observation basis changed");
            self.complete_score()?;
            self.moments = ConditionalMoments::default();
            self.receipt_pairs.clear();
            self.coordinate_support = None;
            self.conditioning_history_sha256 = Some(fingerprint(&(
                "official-mark-conditioning-history-v3", &self.conditioning_history_sha256,
                batch.record_sequence, &current.market_basis_sha256,
            ))?);
            self.market_basis_sha256 = Some(current.market_basis_sha256.clone());
        }
        if let Some(previous) = &self.previous {
            // WAL order distinguishes receipts with equal receive timestamps.
            let duration = current.receive_ns.checked_sub(previous.receive_ns)
                .filter(|&ns| ns <= policy.maximum_market_age_ns);
            if previous.epoch == current.epoch && previous.connection == current.connection
                && let Some(duration) = duration
            {
                let tick = batch.applied_state.config.contract.units().tick;
                let exact_atoms = [previous.exact_atoms()?, current.exact_atoms()?];
                let change = change_ticks(exact_atoms[1], exact_atoms[0], tick)?;
                let pair = MarkReceiptPair {
                    sequences: [previous.record_sequence, current.record_sequence],
                    receive_ns: [previous.receive_ns, current.receive_ns],
                    exact_atoms,
                    opening_coordinates: previous.coordinates,
                    closing_bbo_atoms: batch.applied_state.economic_bbo_at(current.receive_ns)
                        .ok().flatten().map(|ticker| [ticker.bid, ticker.ask]),
                };
                self.receipt_forgetting.observe(&pair)?;
                // Under a memory shortage the window does not grow.
                if memory_short() {
                    self.receipt_pairs.pop_front();
                }
                self.receipt_pairs.push_back(pair);
                // A pair whose weight at the published η is below the
                // rounding of the weighted sums no longer moves the law.
                let weights = MarkReceiptPair::weights(self.receipt_pairs.make_contiguous(), self.receipt_forgetting.per_second());
                let total: f64 = weights.iter().sum();
                let negligible = weights.iter().take_while(|weight| **weight <= f64::EPSILON * total).count();
                self.receipt_pairs.drain(..negligible);
                let observed = [duration as f64 / 1e9, change, change * change];
                if let Some(frozen) = &mut self.frozen {
                    if batch.record_sequence <= frozen.trained_through_sequence {
                        return Err("Official-Mark scoring precedes training cut".into());
                    }
                    let prediction = frozen.predict(&previous.coordinates);
                    frozen.prospective.observe(prediction, observed, batch.record_sequence)?;
                    if let Some(prediction) = prediction {
                        let error = std::array::from_fn(|response| observed[response] - prediction[response]);
                        frozen.departure.observe(&previous.coordinates, &frozen.identified, &error)?;
                    }
                }
                self.moments.observe(previous.coordinates, observed)?;
                let support = self.coordinate_support.get_or_insert(previous.coordinates.map(|value| [value, value]));
                for (range, value) in support.iter_mut().zip(previous.coordinates) {
                    range[0] = range[0].min(value);
                    range[1] = range[1].max(value);
                }
                self.covered_increments = self.covered_increments.checked_add(1).ok_or("Official-Mark increment count overflow")?;
                self.observed_seconds += observed[0];
                self.realized_ticks_squared += observed[2];
                if !self.observed_seconds.is_finite() || !self.realized_ticks_squared.is_finite() {
                    return Err("Official-Mark realized statistics overflow".into());
                }
                self.last_missing = None;
            } else {
                self.uncovered_updates = self.uncovered_updates.checked_add(1).ok_or("Official-Mark gap count overflow")?;
                self.interrupt(batch.record_sequence, "Official-Mark source changed or update interval is uncovered");
            }
        } else {
            self.baseline_updates = self.baseline_updates.checked_add(1)
                .ok_or("Official-Mark baseline count overflow")?;
        }
        self.previous = Some(current);
        // Validity: the law freezes as soon as the regression is identified on
        // some coordinate subspace containing the intercept. A frozen law is
        // refrozen when what followed it refutes it: more coordinates became
        // identified, it could not predict an observed increment (outside
        // its coordinate box, or no renewal moments there), or its score
        // test on the increments it predicted rejects it at
        // `statistical_confidence` (`ScoreTest`). No increment count paces it.
        let identified = self.moments.identified(self.coordinate_support.is_some_and(|support| support[2] == [0.0, 0.0]));
        let due = match (&identified, &self.frozen) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some((coordinates, _)), Some(law)) => {
                coordinates.iter().zip(&law.identified).any(|(now, before)| *now && !before)
                    || law.prospective.unsupported_predictions > 0
                    || law.departure.refutes(policy.statistical_confidence)?
            }
        };
        if due && let Some((identified, coefficients)) = identified {
            self.complete_score()?;
            let market_basis_sha256 = self.market_basis_sha256.clone().ok_or("Official-Mark conditioning identity missing")?;
            let coordinate_support = self.coordinate_support.ok_or("Official-Mark training coordinates missing")?;
            let training_information_sha256 = fingerprint(&(
                &self.moments, coordinate_support, &self.conditioning_history_sha256, batch.record_sequence,
            ))?;
            let conditioning_history_sha256 = self.conditioning_history_sha256.clone().ok_or("Official-Mark conditioning history missing")?;
            let sha256 = FrozenMoments::identity(&market_basis_sha256, &conditioning_history_sha256,
                &training_information_sha256, coordinate_support, batch.record_sequence, self.moments.rows,
                identified, coefficients)?;
            self.frozen = Some(FrozenMoments { sha256, market_basis_sha256,
                training_information_sha256, coordinate_support, conditioning_history_sha256,
                trained_through_sequence: batch.record_sequence, training_rows: self.moments.rows,
                identified, coefficients, prospective: ProspectiveMoments::default(), departure: ScoreTest::default() });
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        MarkReceiptPair::validate_history(
            &self.receipt_pairs.iter().cloned().collect::<Vec<_>>(), self.last_observation_sequence.unwrap_or(0), u64::MAX,
        )?;
        let valid_hash = |value: &str| mm_core::journal::parse_hex(value).is_some();
        if self.through.as_ref().is_some_and(|cut| !valid_hash(&cut.chain_hash))
            || self.market_basis_sha256.iter().chain(self.conditioning_history_sha256.iter())
                .chain(self.completed_laws_sha256.iter()).any(|value| !valid_hash(value))
            || self.market_basis_sha256.is_some() != self.conditioning_history_sha256.is_some()
            || (self.observed_updates == 0) != self.last_observation_sequence.is_none()
            || self.moments.rows > self.covered_increments
            || self.covered_increments.checked_add(self.uncovered_updates)
                .and_then(|count| count.checked_add(self.baseline_updates)) != Some(self.observed_updates)
            || self.coordinate_support.is_some() != (self.moments.rows > 0)
            || self.coordinate_support.is_some_and(|support| support.iter().any(|[lower, upper]|
                !lower.is_finite() || !upper.is_finite() || lower > upper))
            || !self.observed_seconds.is_finite() || self.observed_seconds < 0.0
            || !self.realized_ticks_squared.is_finite() || self.realized_ticks_squared < 0.0
            || !self.trade_impacts.finite()
            || self.trade_marks.iter().any(|trade| !trade.valid())
            || self.trade_marks.iter().collect::<Vec<_>>().windows(2).any(|pair|
                (pair[0].record_sequence, pair[0].trade_id)
                    >= (pair[1].record_sequence, pair[1].trade_id))
            || self.trade_clock.is_some_and(|(ms, sequence, _)| sequence == 0
                || self.trade_marks.iter().any(|trade|
                    trade.transaction_ms > ms || trade.record_sequence > sequence))
            || self.response_levels.iter().any(|level| !level.finite())
            || self.moments.triangular.iter().flatten()
                .chain(self.moments.transformed.iter().flatten())
                .chain(self.moments.residual_cross.iter().flatten()).any(|value| !value.is_finite())
        {
            return Err("invalid Official-Mark sufficient statistics".into());
        }
        for row in 0..COORDINATES {
            if self.moments.triangular[row][row] < 0.0
                || self.moments.triangular[row][..row].iter().any(|value| *value != 0.0)
            {
                return Err("invalid Official-Mark triangular information".into());
            }
        }
        for row in 0..RESPONSES {
            if self.moments.residual_cross[row][row] < 0.0
                || (0..RESPONSES).any(|column| self.moments.residual_cross[row][column]
                    != self.moments.residual_cross[column][row])
            {
                return Err("invalid Official-Mark residual information".into());
            }
        }
        if let Some(previous) = &self.previous {
            if previous.price_atoms <= 0 || previous.exact_atoms().is_err() || !valid_hash(&previous.market_basis_sha256)
                || self.last_observation_sequence != Some(previous.record_sequence)
                || self.market_basis_sha256.as_ref() != Some(&previous.market_basis_sha256)
                || previous.coordinates[0] != 1.0
                || previous.coordinates.iter().any(|value| !value.is_finite())
            {
                return Err("invalid Official-Mark previous receipt".into());
            }
        }
        self.completed_scores.validate()?;
        let completed_count = self.completed_scores.observations.checked_add(self.completed_scores.unsupported_predictions)
            .ok_or("Official-Mark completed score count overflow")?;
        if self.completed_scores.last_sequence.is_some_and(|sequence|
            self.last_observation_sequence.is_none_or(|last| sequence > last))
            || completed_count > self.covered_increments
            || self.completed_scores.censored_intervals > self.coverage_breaks
            || ((completed_count > 0 || self.completed_scores.censored_intervals > 0)
                && self.completed_laws_sha256.is_none())
        {
            return Err("Official-Mark completed scores exceed their observation cut".into());
        }
        if let Some(law) = &self.frozen {
            law.prospective.validate()?;
            if self.market_basis_sha256.as_ref() != Some(&law.market_basis_sha256)
                || self.conditioning_history_sha256.as_ref() != Some(&law.conditioning_history_sha256)
                || !valid_hash(&law.training_information_sha256)
                || law.coordinate_support.iter().any(|[lower, upper]|
                    !lower.is_finite() || !upper.is_finite() || lower > upper)
                || law.training_rows == 0 || law.training_rows > self.moments.rows
                || !law.identified[0]
                || law.identified.iter().zip(&law.coefficients)
                    .any(|(identified, coefficients)| !identified && coefficients.iter().any(|value| *value != 0.0))
                || self.last_observation_sequence.is_none_or(|last| law.trained_through_sequence > last)
                || law.coefficients.iter().flatten().any(|value| !value.is_finite())
                || law.prospective.last_sequence.is_some_and(|sequence| sequence <= law.trained_through_sequence)
                || law.prospective.last_sequence.is_some_and(|sequence|
                    self.last_observation_sequence.is_none_or(|last| sequence > last))
                || law.prospective.observations.checked_add(law.prospective.unsupported_predictions)
                    .is_none_or(|count| count > self.moments.rows - law.training_rows
                        || completed_count.checked_add(count).is_none_or(|total| total > self.covered_increments))
                || self.completed_scores.last_sequence.is_some_and(|sequence| sequence > law.trained_through_sequence)
                || self.completed_scores.censored_intervals.checked_add(law.prospective.censored_intervals)
                    .is_none_or(|count| count > self.coverage_breaks)
                || law.sha256 != FrozenMoments::identity(&law.market_basis_sha256, &law.conditioning_history_sha256,
                    &law.training_information_sha256, law.coordinate_support,
                    law.trained_through_sequence, law.training_rows, law.identified, law.coefficients)?
            {
                return Err("invalid Official-Mark frozen moment law".into());
            }
        }
        Ok(())
    }

    fn validate_committed_cut(&self) -> Result<()> {
        if self.last_observation_sequence.is_some_and(|sequence|
            self.through.as_ref().is_none_or(|cut| sequence > cut.sequence))
        {
            return Err("Official-Mark statistics exceed their committed WAL cut".into());
        }
        Ok(())
    }

    fn complete_score(&mut self) -> Result<()> {
        let Some(law) = self.frozen.take() else { return Ok(()) };
        self.completed_laws_sha256 = Some(fingerprint(&(
            "official-mark-completed-scores-v2", &self.completed_laws_sha256, &law,
        ))?);
        let total = &mut self.completed_scores;
        total.observations = total.observations.checked_add(law.prospective.observations).ok_or("Official-Mark total score overflow")?;
        total.unsupported_predictions = total.unsupported_predictions.checked_add(law.prospective.unsupported_predictions)
            .ok_or("Official-Mark total unsupported count overflow")?;
        total.censored_intervals = total.censored_intervals.checked_add(law.prospective.censored_intervals)
            .ok_or("Official-Mark total censored count overflow")?;
        if let Some(observed) = &law.prospective.unsupported_observed {
            total.unsupported_observed.get_or_insert_with(Default::default).merge(observed)?;
        }
        for response in 0..RESPONSES {
            total.residual_sum[response] += law.prospective.residual_sum[response];
            total.residual_square_sum[response] += law.prospective.residual_square_sum[response];
            total.observed_sum[response] += law.prospective.observed_sum[response];
            total.predicted_sum[response] += law.prospective.predicted_sum[response];
        }
        total.last_sequence = law.prospective.last_sequence.or(total.last_sequence);
        total.validate()
    }
}

pub(super) fn coordinates(state: &State, receive_ns: u64) -> Result<(String, [f64; COORDINATES])> {
    let model = state.model.as_ref().ok_or("Official Mark awaits an available installed model")?;
    let basis = model.market_basis_sha256()?;
    let coordinates = coordinates_for_market(state, &model.market, receive_ns, &basis)?;
    Ok((basis, coordinates))
}

fn coordinates_for_market(
    state: &State, law: &MarketLaw, receive_ns: u64, basis: &str,
) -> Result<[f64; COORDINATES]> {
    let installed = state.model.as_ref().filter(|model| receive_ns < model.expires_ns
        && state.model_fault.is_none() && state.model_unavailable.is_none())
        .ok_or("Official Mark awaits an available installed model")?;
    let market = state.market.as_ref().filter(|market| market.degraded.is_none())
        .ok_or("Official Mark current market coordinates unavailable")?;
    if !std::ptr::eq(law, &installed.market) && installed.market_basis_sha256()? != basis {
        return Err("Official Mark candidate does not share the installed observation basis".into());
    }
    let mut memory = market.memory.clone();
    memory.advance(&law.parameters,
        mm_core::control::model::model_time(law.time_origin_ns, receive_ns)?)?;
    let features: [f64; 3] = market.features.as_slice().try_into().map_err(|_| "Official Mark feature dimension")?;
    let rates = memory.rates(&law.parameters, &features)?;
    let channel = |kind| law.parameters.channels.iter().position(|c| c.kind == kind)
        .and_then(|i| rates.get(i)).map(|r| r.ln_1p()).ok_or("missing Official Mark rate");
    let result = [features[0], features[1], features[2], channel(EventKind::ConsumeBid)?, channel(EventKind::ConsumeAsk)?];
    if result.iter().any(|x| !x.is_finite()) { return Err("Official Mark nonfinite public coordinates".into()); }
    Ok(result)
}

#[cfg(test)]
mod identified_service_tests {
    use super::{IdentifiedEvent, IdentifiedService, OpenTrade, TouchQuote, TradeImpacts};

    fn trade(side: usize, quantities: Option<(i64, Option<i64>, i64)>) -> OpenTrade {
        OpenTrade {
            side, category: Some(0), total_category: Some(0), aligned_quantities: quantities,
            joint_weight: 1.0, price: quantities.map_or(0, |(_, _, price)| price), ms: 7, receive_ns: 9,
            trade_id: 41, trade_ids: Some((300, 302)),
        }
    }

    fn service(resting_side: usize, price_ticks: i64, ordinary_lots: i64, before: i64, after: i64) -> IdentifiedEvent {
        IdentifiedEvent::Service(IdentifiedService {
            transaction_ms: 7, receive_ns: 9, resting_side, price_ticks, ordinary_lots,
            aggregate_trade_id: 41, trade_ids: Some((300, 302)),
            touch_before_atoms: before, touch_after_atoms: after,
        })
    }

    /// A lone sell print of 3 (2 ordinary) at the bid 100, the bid still
    /// 100 in the quote of its own millisecond, touch quantities seen on
    /// both sides: identified. A print off the touch, a moved best, a
    /// missing touch quantity or an unknown ordinary quantity is not; a
    /// node whose millisecond had no quote is counted, not identified.
    #[test]
    fn only_a_lone_print_at_an_unchanged_quoted_touch_is_an_identified_service() {
        let mut impacts = TradeImpacts::default();
        let before = TouchQuote(5, 100, 102, Some([6, 4]), false);
        let at = TouchQuote(7, 100, 102, Some([3, 4]), false);
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 100))), before, at);
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 99))), before, at);
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 100))), before, TouchQuote(7, 99, 102, Some([5, 4]), false));
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 100))), TouchQuote(5, 100, 102, None, false), at);
        impacts.record_identified_service(&trade(0, Some((3, None, 100))), before, at);
        // No quote in the print's millisecond: `at` is the quote before it.
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 100))), before, before);
        impacts.record_identified_service(&trade(1, Some((1, Some(1), 102))), before, at);
        assert_eq!(impacts.drain_identified_events(), vec![service(0, 100, 2, 6, 3), service(1, 102, 1, 4, 4)]);
        assert!(impacts.drain_identified_events().is_empty());
        assert_eq!(impacts.identified_without_quote(), 1);
        assert_eq!(impacts.identified_services_refused(), 0);
    }

    /// The stream keeps exchange-time node order: a best move at ms 5 is
    /// placed before the node of ms 7, one at ms 7 after it (the quote of
    /// a millisecond reports the state after its trades); an interrupt
    /// drops the moves not yet placed and leaves a Break.
    #[test]
    fn moves_services_and_breaks_keep_node_order() {
        let mut impacts = TradeImpacts::default();
        impacts.pending_moves.extend([(5, 1, 103), (7, 0, 99), (9, 1, 104)]);
        impacts.place_moves_before(7);
        impacts.record_identified_service(&trade(0, Some((3, Some(2), 100))),
            TouchQuote(5, 100, 103, Some([6, 4]), false), TouchQuote(7, 100, 103, Some([3, 4]), false));
        impacts.place_moves_before(8);
        impacts.interrupt(None);
        assert_eq!(impacts.drain_identified_events(), vec![
            IdentifiedEvent::BestMoved { resting_side: 1, price_ticks: 103 },
            service(0, 100, 2, 6, 3),
            IdentifiedEvent::BestMoved { resting_side: 0, price_ticks: 99 },
            IdentifiedEvent::Break,
        ]);
        assert!(impacts.pending_moves.is_empty() && impacts.last_best.is_none());
    }

    /// A refused allocation owes a Break before the next admitted event.
    #[test]
    fn a_refused_event_is_followed_by_a_break() {
        let mut impacts = TradeImpacts { pending_break: true, ..TradeImpacts::default() };
        impacts.push_event(IdentifiedEvent::BestMoved { resting_side: 0, price_ticks: 100 });
        assert_eq!(impacts.drain_identified_events(), vec![
            IdentifiedEvent::Break, IdentifiedEvent::BestMoved { resting_side: 0, price_ticks: 100 },
        ]);
    }

    /// A quiet stretch places held moves at once; a trade that then forms a
    /// node at or before the last placed millisecond is preceded by a Break,
    /// so no block spans the misorder; a later node needs none.
    #[test]
    fn quiet_moves_are_placed_and_a_late_node_breaks_the_stream() {
        let mut impacts = TradeImpacts::default();
        impacts.pending_moves.extend([(5, 1, 103), (6, 0, 99)]);
        impacts.place_moves_when_quiet();
        assert!(impacts.pending_moves.is_empty());
        assert_eq!(impacts.moves_placed_through_ms, Some(6));
        impacts.guard_node_order(6);
        impacts.guard_node_order(7);
        assert_eq!(impacts.drain_identified_events(), vec![
            IdentifiedEvent::BestMoved { resting_side: 1, price_ticks: 103 },
            IdentifiedEvent::BestMoved { resting_side: 0, price_ticks: 99 },
            IdentifiedEvent::Break,
        ]);
        assert_eq!(impacts.moves_placed_through_ms, None);
    }
}
