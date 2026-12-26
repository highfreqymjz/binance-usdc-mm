//! Official-Mark observations on their actual discrete update clock. The
//! conditional coordinates come from the public QR-Hawkes filter. Fitted
//! moments and their subsequent scores remain estimates until future state,
//! clock and omitted-path coverage can qualify an economic risk enclosure.
use super::*;
use mm_core::control::interval::Interval;
use mm_core::control::mark_risk::MarkReceiptPair;
use mm_core::control::model::MarketLaw;

/// The market law's features: the intercept and its covariates.
const FEATURES: usize = mm_core::control::model::MARKET_COVARIATES + 1;
/// The features and log(1 + bid/ask trade rates).
const COORDINATES: usize = mm_core::control::mark_risk::MARK_COORDINATES;
const _: () = assert!(COORDINATES == FEATURES + 2);
const RESPONSES: usize = 3;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Observation {
    record_sequence: u64,
    receive_ns: u64,
    price_atoms: i64,
    /// The Mark's venue precision below the atom (`OfficialMark::residual`);
    /// absent where the venue gave none.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    residual: Option<mm_core::facts::SubAtoms>,
    epoch: u64,
    connection: Option<u32>,
    bbo_epoch: Option<u64>,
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
    fn identified(&self) -> Option<([bool; COORDINATES], [[f64; RESPONSES]; COORDINATES])> {
        if self.rows == 0 { return None }
        let scale = self.triangular.iter().flatten().map(|x| x.abs()).fold(0.0, f64::max);
        let tolerance = scale * f64::EPSILON * COORDINATES as f64;
        let mut active: Vec<usize> = Vec::with_capacity(COORDINATES);
        for column in 0..COORDINATES {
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
    censored_intervals: u64,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    unsupported_observed: Option<UnsupportedObservedMoments>,
    residual_sum: [f64; RESPONSES],
    residual_square_sum: [f64; RESPONSES],
    observed_sum: [f64; RESPONSES],
    predicted_sum: [f64; RESPONSES],
    last_sequence: Option<u64>,
}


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

    /// Whether some response refutes the law: its squared standardized
    /// score departures exceed their number, the moment estimate of a
    /// positive between-law variance (`statistics::departure_identified`).
    /// A coordinate whose pivot is negligible next to the factor's scale is
    /// not identified by the rows and leaves the sum.
    fn refutes(&self) -> Result<bool> {
        for (triangular, transformed) in self.triangular.iter().zip(&self.transformed) {
            let scale = triangular.iter().flatten().map(|value| value.abs()).fold(0.0, f64::max);
            let tolerance = scale * f64::EPSILON * COORDINATES as f64;
            let (statistic, degrees) = (0..COORDINATES)
                .filter(|&column| triangular[column][column] > tolerance)
                .fold((0.0, 0), |(statistic, degrees), column| {
                    (statistic + transformed[column] * transformed[column], degrees + 1)
                });
            if mm_core::joint::statistics::departure_identified(statistic, degrees) {
                return Ok(true);
            }
        }
        Ok(false)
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
    covered_from: Option<u64>,
    /// The record of the latest pair taken.
    through_sequence: u64,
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
        // Keep all representable positive mass in the covered epoch.
        self.bases.retain(|(_, count)| count.value > 0.0);
    }

    /// The forward label of a pair of `duration` seconds closing at `basis`
    /// under this copy: (∂ℓ/∂η, Gauss–Newton curvature, ℓ along the
    /// first-order path in η). None before the copy holds a pair.
    fn label(&self, duration: f64, basis: i128) -> Option<(f64, f64, impl Fn(f64) -> f64 + use<>)> {
        let (n, dn, s, ds) = (self.pairs.value, self.pairs.d_value, self.seconds.value, self.seconds.d_value);
        if !(n > 0.0 && s > 0.0) {
            return None;
        }
        let rate = n / s;
        let d_rate = (dn * s - n * ds) / (s * s);
        // The basis part only where the copy gives the basis mass: a new
        // basis has no finite forward loss and moves no η.
        let share = self.bases.iter().find(|(held, _)| *held == basis)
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

    fn add(&mut self, duration: f64, basis: i128) {
        self.pairs.add(1.0);
        self.seconds.add(duration);
        match self.bases.binary_search_by_key(&basis, |(held, _)| *held) {
            Ok(index) => self.bases[index].1.add(1.0),
            Err(index) => self.bases.insert(index, (basis, mm_core::learning::Discounted { value: 1.0, d_value: 0.0 })),
        }
    }
}

impl ReceiptForgetting {
    /// Score `pair` by every copy, learn η from it, then add it.
    fn observe(&mut self, pair: &MarkReceiptPair) -> Result<()> {
        let now_ns = pair.receive_ns[1];
        self.covered_from.get_or_insert(pair.sequences[0]);
        self.through_sequence = self.through_sequence.max(pair.sequences[1]);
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

    /// The published copy's statistics (its candidate η, its weights at
    /// the latest pair); None before a pair.
    fn statistics(&self) -> Option<mm_core::control::mark_risk::MarkUpdateStatistics> {
        let candidate = self.forgetting.publishing(RECEIPT_MEMBER);
        let copy = &self.copies[candidate];
        let covered_from = self.covered_from?;
        (copy.pairs.value > 0.0 && copy.seconds.value > 0.0).then(|| mm_core::control::mark_risk::MarkUpdateStatistics {
            covered_from,
            // Form the total from the same disjoint counts used for shares.
            weight: copy.bases.iter().map(|(_, count)| count.value).sum(),
            seconds: copy.seconds.value,
            bases: copy.bases.iter().map(|(basis, count)| (*basis, count.value)).collect(),
            forgetting_per_second: self.forgetting.per_second(candidate),
            through_sequence: self.through_sequence,
        })
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct Learning {
    /// Committed cut enclosing the statistics for a solve.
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
    /// The Mark update law's discounted statistics and their η
    /// (`ReceiptForgetting`).
    receipt_forgetting: ReceiptForgetting,
    censored_bbo_pairs: u64,
    observed_updates: u64,
    baseline_updates: u64,
    covered_increments: u64,
    /// Updates that closed no covered increment, by cause.
    uncovered: UncoveredUpdates,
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

/// Why an Official Mark update closed no covered increment: each cause a
/// different fix (the input, the connection, the venue's clock).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UncoveredUpdates {
    /// The update's own conditioning was not available (its reason is
    /// `last_missing`).
    unqualified: u64,
    /// The previous update came on another connection or epoch.
    source_changed: u64,
    /// Same source, but the interval since the previous update reached the
    /// Mark continuity bound (`facts::MARK_CONTINUITY_NS`).
    interval_uncovered: u64,
}

impl UncoveredUpdates {
    fn total(&self) -> Option<u64> {
        self.unqualified.checked_add(self.source_changed)?.checked_add(self.interval_uncovered)
    }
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
///   from these frequencies.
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
    /// passed yet, and the quote stream as far as they need it: kept in memory until their nodes mature.
    open: std::collections::VecDeque<OpenTrade>,
    /// BookTicker observations back to one entry before the oldest open trade.
    quotes: std::collections::VecDeque<TouchQuote>,
    quote_ms: Option<u64>,
    // Both queue endpoints must follow the last ambiguous cut, including
    // earlier prints not yet settled when the cut was encountered.
    #[serde(deserialize_with = "Option::deserialize")]
    service_cut_ms: Option<u64>,
    trade_ms: Option<u64>,
    /// A discarded partial millisecond cannot later become a singleton.
    #[serde(deserialize_with = "Option::deserialize")]
    censored_trade_ms: Option<u64>,
    market_basis_sha256: Option<String>,
    /// [distance × 2 + aggressor direction][class category] = `Sum` entries, J
    /// and e in ticks; categories are `ClassKey`'s: nq = 0, the law's bins in
    /// order, its tail.
    sums: Vec<Vec<[f64; SUMS]>>,
    /// Sparse counts indexed by total and ordinary quantity class.
    joint_sums: Vec<Vec<JointTradeSum>>,
    /// Symmetric upper triangle of exchange-time cluster products divided
    /// by the two classes' attributed masses. Common forgetting cancels.
    /// Each key is (trade ladder row, ordinary size category).
    normalized_cluster_products: Vec<([(usize,usize);2],[f64;4])>,
    /// Receipt clock the sums were last discounted to.
    discounted_ns: Option<u64>,
    /// Last fitted rate, including an explicitly learned zero.
    forgetting_rate: Option<f64>,
    /// [distance × 2 + aggressor direction]: the conditional class law of the
    /// side's trades given the visible state
    /// (`mm_core::joint::online::ConditionalClassLaw`), over the `ClassKey`
    /// categories, and (Σw, Σw ln p, Σw ln p_frequency) of its prospective
    /// score, discounted like the sums.
    class_laws: Vec<Option<mm_core::joint::online::ConditionalClassLaw>>,
    class_scores: Vec<[f64; 3]>,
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
    /// Native millisecond groups, closed only by the trade watermark.
    #[serde(skip)]
    stamp: Stamp,
    #[serde(skip)]
    origin: Option<mm_core::control::Origin>,
    #[serde(skip)]
    pending_moves: std::collections::VecDeque<(u64, [i64;2], Option<[i64;2]>, Stamp)>,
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
    /// Where the trades of this run went on their way to an attributed price
    /// change (status only, not statistics).
    #[serde(skip)]
    attribution: AttributionCounts,
}

/// Counts of this run's path from an aggregate trade to an attributed price
/// change, per aggressor side [sell, buy]: what the price response's
/// "lack positive attributed price-change evidence" is made of. Status only.
#[derive(Debug, Default, Clone, Serialize)]
pub(in crate::model_lifecycle) struct AttributionCounts {
    /// Trades taken into an open node.
    observed: [u64; 2],
    path_only_prints: [u64; 2],
    same_ms_reprices: u64,
    unobserved_sizes: u64,
    memory_interrupts: u64,
    /// Trades refused before a node, by reason (at most `REASONS` distinct
    /// reasons; the rest under "other").
    refused: std::collections::BTreeMap<String, u64>,
    /// Open trades dropped by an interrupt before their node settled.
    discarded_open: u64,
    discarded_interrupt: u64,
    discarded_refusal: u64,
    discarded_basis: u64,
    discarded_memory: u64,
    censored_prints: u64,
    price_only_receipts: u64,
    unidentified_external_quotes: u64,
    regressed_quotes: u64,
    nodes_visible_before_print: [u64; 2],
    nodes_split_visibility: [u64; 2],
    nodes_same_ms_zero: [u64; 2],
    nodes_same_ms_move: [u64; 2],
    nodes_no_update: [u64; 2],
    nodes_without_weight: [u64; 2],
    /// Sums started again under a new market observation basis.
    basis_resets: u64,
    /// Settled nodes, by side of their first trade: without a quote before
    /// and at the node; with trades of both sides; with an unclassed trade;
    /// attributed.
    nodes_without_quote: u64,
    nodes_mixed_sides: [u64; 2],
    nodes_unclassed: [u64; 2],
    nodes_attributed: [u64; 2],
}

impl AttributionCounts {
    const REASONS: usize = 16;

    fn refuse(&mut self, reason: &str) {
        let key = if self.refused.contains_key(reason) || self.refused.len() < Self::REASONS {
            reason
        } else {
            "other"
        };
        *self.refused.entry(key.to_owned()).or_default() += 1;
    }
}

// Preserve commit order and the discount at receipt, even for delayed settlement.
#[derive(Debug,Default,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub(in crate::model_lifecycle) struct Stamp {
    pub received:u64,
    pub sequence:u64,
    pub decay_bits:u64,
}

/// One element of the ordered identification stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::model_lifecycle) enum IdentifiedEvent {
    Service(IdentifiedService),
    /// Trades were dropped or the run ended (an interrupt, a market basis
    /// change, a refused observation, an overflow, a refused allocation):
    /// no block may span it.
    Break,
    BestMoved { ms:u64, best:[i64;2], shown:Option<[i64;2]>, stamp:Stamp },
    Print { ms:u64, side:usize, price:i64, lots:i64, stamp:Stamp },
    IncompletePath,
}

/// One distinct price in a same-direction node. Before/after quantities
/// refer to the same absolute price. This is a censored net-depth proxy.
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
    pub distance_ticks: i64,
    /// Exchange transaction time, ms.
    pub transaction_ms: u64,
    /// Local receipt time of the trade, ns.
    pub receive_ns: u64,
    /// The resting side served: 0 the bids (a seller), 1 the asks (a buyer).
    pub resting_side: usize,
    /// The traded level, in price ticks.
    pub price_ticks: i64,
    /// Ordinary-order quantity of the print (`nq`) in whole contract lots
    /// (venue quantity atoms ÷ lot, the same lots the Hawkes classes use).
    pub ordinary_lots: i64,
    /// The individual trade ids the aggregate covers (aggTrade `f`, `l`),
    /// when the venue reported them.
    pub trade_ids: Option<(u64, u64)>,
    /// The covered level quantity before and at the node, in
    /// quantity atoms as the venue published them.
    pub touch_before_atoms: i64,
    pub touch_after_atoms: i64,
}

/// Quote observations start with (ms, bid, ask).
#[derive(Clone, Copy, Serialize, Deserialize)]
struct TouchQuote(u64, i64, i64, Option<[i64; 2]>, bool);

/// Entries of one category's discounted sums (`TradeImpacts::sums`). w is
/// a trade's weight: 1 at its receipt, decaying with the forgetting rate.
/// Every trade with nq is counted at its receipt (the service quantity
/// law); its marks join when its node is attributed, with the weight the
/// trade has by then, so a mark never weighs more than its trade.
const WEIGHT: usize = 0;
const STRENGTH: usize = 1;
/// Every attributed jump, including zero, owns a touch outcome.
const JUMP_WEIGHT: usize = 2;
const JUMP: usize = 3;
const JUMP_SQUARED: usize = 4;
const CHANGED: usize = 5;
/// Joint quantity classes only accumulate the six common statistics.
const JOINT_SUMS: usize = CHANGED + 1;
const JUMP_WEIGHT_SQUARED: usize = JOINT_SUMS;
const SHARED: usize = 7;
/// Ordinary classes additionally track support, lots above the lower
/// bound and the first two moments of the forward forecast error.
const WEIGHT_SQUARED: usize = 8;
const LOTS: usize = 9;
const SCORED: usize = 10;
const ERROR: usize = 11;
const ERROR_SQUARED: usize = 12;
const SUMS: usize = ERROR_SQUARED + 1;

fn record_jump(sum: &mut [f64], weight: f64, jump: f64, changed: bool) {
    sum[JUMP_WEIGHT] += weight;
    sum[JUMP] += weight * jump;
    sum[JUMP_SQUARED] += weight * jump * jump;
    if changed { sum[CHANGED] += weight; }
}

/// Whether the host's memory admission refuses growth now (the observer
/// reads a memory shortage, or no current reading): the supports below and
/// the open attribution window then do not grow, the rule the public
/// window follows. No count of entries is fixed in advance.
pub(super) fn memory_short() -> bool {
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
    sums: [f64; JOINT_SUMS],
    aligned_marks: Vec<(mm_core::joint::response::AlignedTradeMark, f64)>,
    // Unidentified, unchanged and changed disjoint residual masses.
    quantity_weights: Vec<(i64, [f64; 3])>,
    unresolved_quantity_weight: [f64; 3],
}

impl JointTradeSum {
    // Disjoint ledger. Marks retained in detail never also enter the
    // residual buckets. Eviction moves the mass and moments exactly once.
    fn fold_mark(&mut self, mark: mm_core::joint::response::AlignedTradeMark, weight: f64) {
        let changed = mark.bid_change_ticks != 0 || mark.ask_change_ticks != 0;
        self.observe_quantity(mark.total_lots, weight, 1 + usize::from(changed));
        let jump = (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64) * 0.5;
        record_jump(&mut self.sums, weight, jump,
            mark.bid_change_ticks != 0 || mark.ask_change_ticks != 0);
    }

    fn observe_quantity(&mut self, lots: i64, weight: f64, bucket: usize) {
        let unresolved = &mut self.unresolved_quantity_weight;
        match self.quantity_weights.binary_search_by_key(&lots, |entry| entry.0) {
            Ok(index) => self.quantity_weights[index].1[bucket] += weight,
            // Under a memory shortage a new quantity is not tracked: its
            // weight stays unresolved, never renormalized away.
            Err(_) if memory_short() => unresolved[bucket] += weight,
            Err(index) => {
                let mut mass = [0.;3];
                mass[bucket] = weight;
                self.quantity_weights.insert(index, (lots, mass));
            }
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
                        self.fold_mark(mark, weight);
                        return;
                    }
                    let (old, mass) = self.aligned_marks.remove(weakest);
                    self.fold_mark(old, mass);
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
    memory: Vec<Vec<f64>>,
    baseline: Vec<f64>,
    jumps: Vec<f64>,
    mid_ticks: f64,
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

fn unknown_display() -> bool { true }

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenTrade {
    // Exchange price and ordinary lots are known, but no response channel
    // exists. Keep this print on the same causal, two-watermark timeline.
    #[serde(default)]
    path_only: bool,
    #[serde(default)]
    stamp:Stamp,
    // Older checkpoints lack own-display evidence. Never treat an
    // unresolved print as externally available after restoration.
    #[serde(default = "unknown_display")]
    contaminated:bool,
    // Last already committed top in this exchange millisecond. A later
    // exchange timestamp means this entire node was already observable.
    #[serde(deserialize_with = "Option::deserialize")]
    visible: Option<[i64; 2]>,
    row: usize,
    side: usize,
    /// Class category of the ordinary quantity; None for a trade without
    /// one, which leaves its node without a mark or outcome.
    category: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    total_category: Option<usize>,
    #[serde(deserialize_with = "Option::deserialize")]
    aligned_quantities: Option<(i64, Option<i64>, i64)>,
    // A strictly earlier L2 cut, never a book observed after the print.
    #[serde(deserialize_with = "Option::deserialize")]
    prior_level_atoms: Option<i64>,
    /// Weight at the current discount clock.
    joint_weight: f64,
    total_lots: i64,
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

// The observed row is a function of trade size, its mark partition,
// mark scale and pre-trade covariates. Neither Hawkes kernel decay nor
// the mark law for a depth update enters that observation. Do not use
// this identity to reuse Hawkes memory or official-mark regression fits.
fn trade_response_basis(law: &MarketLaw) -> Result<String> {
    let rows: Vec<_> = law.parameters.channels.iter().filter_map(|c| {
        let row = c.kind.impact_index()?;
        let bins: Vec<_> = c.marks.bins.iter()
            .map(|b| (b.lower, b.upper, b.offset)).collect();
        Some((row, c.kind, c.mark_scale, bins, c.marks.tail_start, c.marks.tail_offset))
    }).collect();
    fingerprint(&("trade-response-coordinates-v2", &law.instrument, &law.features, rows))
}

impl TradeImpacts {
    /// The identification stream since the previous call, in order; the
    /// buffer is emptied.
    pub(in crate::model_lifecycle) fn drain_identified_events(&mut self) -> Vec<IdentifiedEvent> {
        std::mem::take(&mut self.identified_events)
    }

    /// Events whose record could not be allocated since warmup (each also owes a Break in the stream).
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
        if matches!(event, IdentifiedEvent::IncompletePath)
            && matches!(self.identified_events.last(), Some(IdentifiedEvent::Break | IdentifiedEvent::IncompletePath))
        { return; }
        self.identified_events.push(event);
    }

    /// Trades were dropped: the moves not yet placed belong to the broken
    /// run, and no block may span the break.
    fn break_identification(&mut self) {
        self.pending_moves.clear();
        self.last_best = None;
        self.origin = None;
        self.push_event(IdentifiedEvent::Break);
    }

    // Absence of a visible print does not certify a quiet matching engine.
    // Pending moves are bounded by the same retention/pressure check as quotes.
    fn place_moves_before(&mut self, ms: u64) {
        while let Some(&(time, best, shown, stamp)) = self.pending_moves.front() {
            if time >= ms { break; }
            self.pending_moves.pop_front();
            self.push_event(IdentifiedEvent::BestMoved { ms:time, best, shown, stamp });
        }
    }

    /// A worse closing best proves the traded level empty. A better
    /// closing best hides that level, so no observation is made there.
    fn record_identified_service(&mut self, trade: &OpenTrade, before: TouchQuote, at: TouchQuote) {
        let Some((_, Some(ordinary_lots), price)) = trade.aligned_quantities else { return };
        let side = trade.side;
        if side > 1 || ordinary_lots <= 0 { return; }
        if at.0 != trade.ms {
            self.identified_without_quote = self.identified_without_quote.saturating_add(1);
            return;
        }
        let (best, end) = if side == 0 { (before.1, at.1) } else { (before.2, at.2) };
        let distance = if side == 0 { best - price } else { price - best };
        if distance != (trade.row / 2) as i64 { return; }
        let (Some(before_qty), Some(after_qty)) = (before.3, at.3) else { return };
        let initial = if distance == 0 { Some(before_qty[side]) } else { trade.prior_level_atoms };
        let Some(initial) = initial.filter(|v| *v > 0) else { return };
        let remaining = if price == end {
            after_qty[side]
        } else if (side == 0 && price > end) || (side == 1 && price < end) {
            0
        } else { return };
        self.push_event(IdentifiedEvent::Service(IdentifiedService {
            distance_ticks: (trade.row / 2) as i64,
            transaction_ms: trade.ms, receive_ns: trade.receive_ns, resting_side: side, price_ticks: price,
            ordinary_lots, trade_ids: trade.trade_ids,
            touch_before_atoms: initial, touch_after_atoms: remaining,
        }));
    }

    fn joint_sum(&mut self, trade: OpenTrade) -> Option<&mut JointTradeSum> {
        let total = trade.total_category?;
        if trade.path_only { return None; }
        let classes = self.joint_sums.get_mut(trade.row)?;
        let key = (total, trade.category);
        let index = match classes.binary_search_by_key(&key, |class| (class.total, class.ordinary)) {
            Ok(index) => index,
            Err(index) => {
                classes.insert(index, JointTradeSum {
                    total, ordinary: trade.category, sums: [0.0; JOINT_SUMS], aligned_marks: Vec::new(),
                    quantity_weights: Vec::new(), unresolved_quantity_weight: [0.;3],
                });
                index
            }
        };
        Some(&mut classes[index])
    }

    fn settle_quantity(&mut self, trade: OpenTrade) {
        if let Some(class) = self.joint_sum(trade) {
            class.observe_quantity(trade.total_lots, trade.joint_weight, 0);
        }
    }

    fn interrupt(&mut self, discarded_trade_ms: Option<u64>) {
        self.attribution.discarded_open += self.open.len() as u64;
        self.attribution.discarded_interrupt += self.open.len() as u64;
        self.break_identification();
        self.censored_trade_ms = self.censored_trade_ms.max(self.trade_ms).max(discarded_trade_ms);
        while let Some(trade) = self.open.pop_front() { self.settle_quantity(trade); }
        self.quotes.clear();
        self.quote_ms = None;
        self.service_cut_ms = None;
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
        self.forgetting_rate = forgetting_rate.filter(|rate| rate.is_finite() && *rate >= 0.0);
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
                for mass in class.quantity_weights.iter_mut().map(|(_, m)| m)
                    .chain(std::iter::once(&mut class.unresolved_quantity_weight)) {
                    for w in mass { *w *= decay; }
                }
            }
            let mut forgotten = false;
            for sum in self.sums.iter_mut().flatten() {
                let had_jump = sum[JUMP_WEIGHT] > 0.;
                for (index, value) in sum.iter_mut().enumerate() {
                    *value *= if matches!(index, WEIGHT_SQUARED | JUMP_WEIGHT_SQUARED) { decay * decay } else { decay };
                }
                // A weight whose square has left the normal range of binary64
                // no longer has an effective count: the category's trades are
                // forgotten together rather than kept with Σw > 0, Σw² = 0.
                if (had_jump && sum[JUMP_WEIGHT] == 0.)
                    || (sum[WEIGHT] > 0.0 && sum[WEIGHT_SQUARED] < f64::MIN_POSITIVE)
                    || (sum[JUMP_WEIGHT] > 0.0 && sum[JUMP_WEIGHT_SQUARED] < f64::MIN_POSITIVE)
                {
                    *sum = [0.0; SUMS];
                    forgotten = true;
                }
            }
            if forgotten {
                let sums = &self.sums;
                self.normalized_cluster_products.retain(|(keys, _)| {
                    keys.iter().all(|&(row,c)| sums[row][c][JUMP_WEIGHT] > 0.)
                });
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

    // Keep the native price stream across ambiguous depth cuts. Never
    // splice quantities or FIFO blocks across the same boundary.
    fn suspend_service(&mut self) {
        self.break_identification();
        self.features_before = None;
        self.service_cut_ms = self.service_cut_ms.max(self.quote_ms).max(self.trade_ms);
    }

    fn external_prices(ticker: &mm_core::facts::Ticker, lot: i64,
                       own: &std::collections::BTreeMap<(i64, i64), i128>) -> bool {
        lot > 0 && [(1, ticker.bid, ticker.bid_quantity), (-1, ticker.ask, ticker.ask_quantity)]
            .into_iter().all(|(side, price, shown)| {
                let upper = own.get(&(side, price)).copied().unwrap_or(0);
                i128::from(shown) - upper >= i128::from(lot)
            })
    }

    fn queue_book(&mut self, ms:u64, bid:i64, ask:i64, quantities:Option<[i64;2]>) {
        if self.last_best.is_some() {
            // Book tickers in one exchange millisecond still have ordered
            // native updates. Keep every external price and size. Never
            // infer a fill from these moves; allocation needs a print.
            // The separate mark below continues to flag a revised bucket.
            if quantities.is_none() { self.attribution.unobserved_sizes+=1; }
            if self.pending_moves.back().is_some_and(|x|x.0==ms && x.1!=[bid,ask]) {
                self.attribution.same_ms_reprices+=1;
            }
            if self.pending_moves.try_reserve(1).is_ok() {
                self.pending_moves.push_back((ms,[bid,ask],quantities,self.stamp));
            } else {
                self.pending_moves.clear();
                self.pending_break=true;
                self.identified_services_refused=self.identified_services_refused.saturating_add(1);
            }
        }
        self.last_best = Some((bid, ask));
    }

    /// One committed bookTicker at exchange time `ms`.
    fn observe_quote(&mut self, ticker: &mm_core::facts::Ticker, ms: Option<u64>, tick: i64, forgetting_rate: Option<f64>, price_only: bool) {
        if ms.zip(self.quote_ms).is_some_and(|(now, last)| now < last) {
            self.attribution.regressed_quotes += 1;
        }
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
        let quantities = (!price_only && ticker.bid_quantity > 0 && ticker.ask_quantity > 0)
            .then_some([ticker.bid_quantity, ticker.ask_quantity]);
        self.quote_ms = Some(ms);
        let stamp=self.stamp;
        self.origin=quantities.map(|shown| {
            let best=[bid,ask];
            let age_ns=self.origin.filter(|x|x.book.best==best).map_or(0,|x|
                x.age_ns.saturating_add(stamp.received.saturating_sub(x.received)));
            mm_core::control::Origin{sequence:stamp.sequence,received:stamp.received,
                ms:ms.max(self.trade_ms.unwrap_or(ms)),age_ns,
                book:mm_core::control::model::Book{best,shown}}
        });
        self.queue_book(ms,bid,ask,quantities);
        match self.quotes.back_mut() {
            Some(last) if last.0 == ms => {
                if (last.1, last.2, last.3) != (bid, ask, quantities) {
                    *last = TouchQuote(ms, bid, ask, quantities, true);
                }
            }
            _ => self.quotes.push_back(TouchQuote(ms, bid, ask, quantities, false)),
        }
        self.settle();
    }

    fn observe_trade(
        &mut self, state: &State, trade: &mm_core::facts::PublicTrade, ms: Option<u64>, forgetting_rate: Option<f64>, price_only: bool,
    ) {
        let observed = (|| -> Result<(String, (OpenTrade, f64, f64, usize))> {
            let model = state.model.as_ref().filter(|_| state.model_fault.is_none() && state.model_unavailable.is_none())
                .ok_or("no installed model")?;
            let law = &model.market;
            let lot = state.config.contract.units().lot;
            let ms = ms.filter(|ms| self.trade_ms.is_none_or(|last| *ms >= last)).ok_or("trade lacks its exchange time")?;
            let distance = state.public_prints.trade_distance.ok_or("unobserved trade distance")?;
            let kind = mm_core::joint::hawkes::EventKind::trade(trade.side < 0, distance);
            let row = kind.impact_index().ok_or("invalid trade distance")?;
            let Some(channel) = law.parameters.channel_index(kind) else {
                // The fitted price ladder is not the limit of observable
                // execution. No interpolation of class, depth or Hawkes row.
                let tick = state.config.contract.units().tick;
                let keyed = mm_core::joint::response::ClassKey::quantity_lots(trade, lot)?;
                if price_only || tick <= 0 || trade.price <= 0 || trade.price % tick != 0
                    || keyed.is_none_or(|n| n > trade.quantity / lot)
                {
                    return Err("unidentified service outside response ladder".into());
                }
                return Ok((trade_response_basis(law)?, (OpenTrade {
                    stamp:self.stamp, contaminated: !state.own_displayed_bounds().is_ok_and(|levels|
                        !levels.contains_key(&(if trade.side<0 {1} else {-1},trade.price))),
                    path_only: true, visible: None, prior_level_atoms: None, row,
                    side: usize::from(trade.side > 0), category: None, total_category: None,
                    aligned_quantities: Some((trade.quantity / lot, keyed, trade.price / tick)),
                    joint_weight: 0., total_lots: trade.quantity / lot, price: trade.price,
                    ms, receive_ns: trade.receive_ns, trade_id: trade.trade_id, trade_ids: trade.trade_ids,
                }, 0., 0., 0)));
            };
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
                    .iter().find(|(_, category)| *category == index).map(|(lower, _)| lots - lower).ok_or("missing quantity class")?,
                _ => 0,
            };
            // The category index space of the channel (`ClassKey`).
            let categories = marks.bins.len() + 2;
            let tick = state.config.contract.units().tick;
            let aligned_quantities = (tick > 0 && trade.price % tick == 0)
                .then(|| (trade.quantity / lot, keyed, trade.price / tick));
            let prior_level_atoms = (|| {
                if price_only || distance == 0 || state.execution.depth_rebased || state.execution.depth_ms? >= ms {
                    return None;
                }
                let sign = if trade.side < 0 { 1 } else { -1 };
                let depth = mm_core::control::execution::covered_depth_lots(
                    &state.book, sign, trade.price, lot)?;
                depth.checked_mul(lot)
            })();
            Ok((trade_response_basis(law)?, (OpenTrade {path_only:false, stamp:self.stamp,
                contaminated: !state.own_displayed_bounds().is_ok_and(|levels|
                    !levels.contains_key(&(if trade.side<0 {1} else {-1},trade.price))),
                visible: None, prior_level_atoms, row, side: usize::from(trade.side > 0), category, total_category, aligned_quantities, joint_weight: 0.0, total_lots: trade.quantity / lot, price: trade.price, ms, receive_ns: trade.receive_ns, trade_id: trade.trade_id, trade_ids: trade.trade_ids },
                excess as f64, strength, categories)))
        })();
        let (basis, (mut current, lots, strength, categories)) = match observed {
            Ok(observed) => observed,
            Err(reason) => {
                self.attribution.refuse(&reason.to_string());
                // An unclassifiable print still proves the trade watermark.
                // Settle strictly older complete nodes, never its own millisecond.
                if let Some(t) = ms.filter(|t| self.trade_ms.is_none_or(|last| *t >= last)) {
                    self.trade_ms = Some(t);
                    self.discount(trade.receive_ns, forgetting_rate);
                    self.settle();
                    self.censored_trade_ms = Some(self.censored_trade_ms.map_or(t, |old| old.max(t)));
                    // A lagging ticker may still close strictly older price
                    // nodes. Only the refused millisecond is unidentifiable.
                    while self.open.back().is_some_and(|trade| trade.ms == t) {
                        if let Some(trade) = self.open.pop_back() { self.settle_quantity(trade); }
                        self.attribution.discarded_open += 1;
                        self.attribution.discarded_refusal += 1;
                    }
                    self.suspend_service();
                } else {
                    self.interrupt(ms);
                }
                return;
            }
        };
        if self.market_basis_sha256.as_ref() != Some(&basis) {
            let censored_trade_ms = self.censored_trade_ms.max(self.trade_ms);
            let mut attribution = std::mem::take(&mut self.attribution);
            attribution.basis_resets += 1;
            attribution.discarded_open += self.open.len() as u64;
            attribution.discarded_basis += self.open.len() as u64;
            // Committed native ticks do not depend on mark bins or excitation scales.
            let quotes = std::mem::take(&mut self.quotes);
            let quote_ms = self.quote_ms;
            let service_cut_ms = self.service_cut_ms;
            let identified_events = std::mem::take(&mut self.identified_events);
            let (pending_break, refused, without_quote) =
                (self.pending_break, self.identified_services_refused, self.identified_without_quote);
            *self = Self {
                market_basis_sha256: Some(basis), censored_trade_ms, identified_events, pending_break,
                quotes, quote_ms, service_cut_ms,
                identified_services_refused: refused, identified_without_quote: without_quote,
                attribution,
                ..Self::default()
            };
            self.break_identification();
        }
        if current.path_only {
            // Do not grow the fitted arrays to match the distance of a sweep.
            self.discount(trade.receive_ns, forgetting_rate);
            self.trade_ms = Some(current.ms);
            if self.censored_trade_ms.is_none_or(|cut| current.ms > cut) {
                self.attribution.path_only_prints[current.side] += 1;
                self.open.push_back(current);
            } else {
                self.attribution.censored_prints += 1;
            }
            self.settle();
            return;
        }
        let rows = self.sums.len().max(current.row + 1);
        self.sums.resize_with(rows, Vec::new);
        self.joint_sums.resize_with(rows, Vec::new);
        self.class_laws.resize_with(rows, || None);
        self.class_scores.resize(rows, [0.; 3]);
        self.attribution.observed[current.side] += 1;
        self.discount(trade.receive_ns, forgetting_rate);
        // The class law forecasts the trade's class from the state it came
        // into, then learns from it.
        if let (Some(category), Some(z)) = (current.category, self.features_before.take()) {
            self.observe_class(current.row, category, categories, &z);
            self.features_before = Some(z);
        }
        // The service quantity law counts every trade with nq at once.
        let weight = self.weight_of(current.receive_ns);
        current.joint_weight = weight;
        let weighted_strength = weight * strength;
        if let Some(class) = self.joint_sum(current) {
            class.sums[STRENGTH] += weighted_strength;
        }
        if let Some(category) = current.category {
            let sum = self.sum(current.row, category);
            sum[WEIGHT] += weight;
            sum[WEIGHT_SQUARED] += weight * weight;
            sum[STRENGTH] += weighted_strength;
            sum[LOTS] += weight * lots;
        }
        self.trade_ms = Some(current.ms);
        if self.censored_trade_ms.is_none_or(|censored| current.ms > censored) {
            current.visible = self.quotes.iter().rev().find(|q| q.0 <= current.ms)
                .filter(|q| q.0 == current.ms).map(|q| [q.1, q.2]);
            self.open.push_back(current);
        } else {
            self.settle_quantity(current);
            self.attribution.censored_prints += 1;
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
            self.place_moves_before(ms);
            let count = self.open.iter().take_while(|trade| trade.ms == ms).count();
            let node: Vec<OpenTrade> = self.open.drain(..count).collect();
            let mut quotes = self.quotes.iter().rev().copied();
            let at = quotes.find(|quote| quote.0 <= ms);
            let before = match at {
                Some(quote) if quote.0 < ms => Some(quote),
                _ => quotes.find(|quote| quote.0 < ms),
            };
            let (Some(mut before), Some(at)) = (before, at) else {
                self.push_event(IdentifiedEvent::IncompletePath);
                for trade in node { self.settle_quantity(trade); }
                self.attribution.nodes_without_quote += 1;
                continue;
            };
            if self.service_cut_ms.is_some_and(|cut| before.0 <= cut) {
                before.3 = None;
            }
            // Count ordinary volume once even when no ticker was emitted
            // for that print. Do not infer a net reduction on such a node.
            if before.3.is_none() {
                // Missing alignment cannot certify an empty price spell.
                self.push_event(IdentifiedEvent::IncompletePath);
            } else {
                for trade in &node {
                    if trade.contaminated {self.push_event(IdentifiedEvent::IncompletePath);continue;}
                    match trade.aligned_quantities {
                        Some((_,Some(lots),price)) if lots>0 =>
                            self.push_event(IdentifiedEvent::Print {ms,side:trade.side,price,lots,stamp:trade.stamp}),
                        Some((_,Some(0),_))=>{},
                        _=>self.push_event(IdentifiedEvent::IncompletePath),
                    }
                }
            }
            // The sweep is valid execution evidence, but assigning the
            // joint price move to any subset would bias the price model.
            if node.iter().any(|t| t.path_only) {
                for trade in node.into_iter().filter(|t| !t.path_only) {
                    self.settle_quantity(trade);
                }
                continue;
            }
            let side = node[0].side;
            let alignable = node.iter().all(|trade| trade.side == side && trade.aligned_quantities
                .is_some_and(|(_, ordinary, _)| trade.category.is_some() || ordinary.is_none()));
            let mut changes = vec![None; node.len()];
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
                    // Repeated prices cannot share one observed fall.
                    let unique = (position == 0 || node[order[position-1]].price != trade.price)
                        && order.get(position+1).is_none_or(|&next| node[next].price != trade.price);
                    if unique { self.record_identified_service(&trade, before, at); }
                    let (total_lots, ordinary_lots, _) = trade.aligned_quantities.expect("alignable");
                    let last = position + 1 == order.len();
                    // Partition the observed net displacement. A sweep may refill
                    // before the final ticker. Do not invent an outward jump and
                    // its reversal from print prices alone.
                    let endpoint = if side == 0 { at.1 } else { at.2 };
                    let next_best = if last {
                        endpoint
                    } else {
                        let price = node[order[position + 1]].price;
                        let ticks = node[order[position + 1]].aligned_quantities.expect("alignable").2;
                        if price == trade.price { resting_best }
                        else if side == 0 { ticks.min(resting_best).max(endpoint.min(resting_best)) }
                        else { ticks.max(resting_best).min(endpoint.max(resting_best)) }
                    };
                    let other_change = if last {
                        if side == 0 { at.2.checked_sub(before.2) } else { at.1.checked_sub(before.1) }
                    } else {
                        Some(0)
                    };
                    let (Some(price_offset_ticks), Some(resting_change), Some(other_change)) =
                        ((trade.row as i64 / 2).checked_mul(if side == 0 { -1 } else { 1 }), next_best.checked_sub(resting_best), other_change)
                    else {
                        break;
                    };
                    let (bid_change_ticks, ask_change_ticks) =
                        if side == 0 { (resting_change, other_change) } else { (other_change, resting_change) };
                    changes[index] = Some(((bid_change_ticks as f64 + ask_change_ticks as f64) * 0.5,
                        bid_change_ticks != 0 || ask_change_ticks != 0));
                    let weight = trade.joint_weight;
                    if let Some(class) = self.joint_sum(trade) {
                        class.observe_aligned(mm_core::joint::response::AlignedTradeMark {
                            total_lots, ordinary_lots,
                            price_offset_ticks, bid_change_ticks, ask_change_ticks,
                            touch_quantities: if single && at.0 == ms {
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
            for (trade, change) in node.iter().zip(&changes) {
                if change.is_none() && (alignable || node.len() != 1) { self.settle_quantity(*trade); }
            }
            let jump = Self::mid_jump(before, at);
            let changed = (at.1, at.2) != (before.1, before.2);
            if let [trade] = node.as_slice() {
                if !alignable { self.record_identified_service(trade, before, at); }
                // An alignable print was counted with its mark above.
                if !alignable
                    && let Some(class) = self.joint_sum(*trade)
                {
                    class.observe_quantity(trade.total_lots, trade.joint_weight, 1 + usize::from(changed));
                    record_jump(&mut class.sums, trade.joint_weight, jump, changed);
                }
            }
            // Mixed sides take precedence even when a category is missing.
            if node.iter().any(|trade| trade.side != side) {
                self.attribution.nodes_mixed_sides[side] += 1;
                continue;
            }
            // An unclassified print still owns its partition of a same-side sweep.
            // Skip its class only, without erasing the other observed labels.
            if node.iter().all(|trade| trade.category.is_none()) {
                self.attribution.nodes_unclassed[side] += 1;
                continue;
            }
            // Learn the mark of a future exchange event, measured from
            // its strict predecessor. The receipt order is diagnostic only.
            // Fair applies marks to future excess counts, never this node.
            if node.iter().any(|trade| trade.visible != node[0].visible) {
                self.attribution.nodes_split_visibility[side] += 1;
            }
            if node[0].visible.is_some() {
                self.attribution.nodes_visible_before_print[side] += 1;
            }
            let mut cluster=std::collections::BTreeMap::new();
            let shared = node.len() > 1;
            for (index, trade) in node.iter().enumerate() {
                let Some((jump, changed)) = changes[index] else { continue };
                let Some(category) = trade.category else { continue };
                let weight = trade.joint_weight;
                if weight <= 0. { continue; }
                let sum = self.sum(trade.row, category);
                // All prints in the same exchange node share the pre-node
                // forecast. Never score one print using a sibling's label.
                let (entry, prior) = cluster.entry((trade.row, category))
                    .or_insert(([sum[JUMP_WEIGHT], 0., 0.], sum[JUMP]));
                let mut next = *sum;
                if entry[0] > 0.0 {
                    let error = jump - *prior / entry[0];
                    next[SCORED] += weight;
                    next[ERROR] += weight * error;
                    next[ERROR_SQUARED] += weight * error * error;
                }
                record_jump(&mut next, weight, jump, changed);
                next[JUMP_WEIGHT_SQUARED] += weight * weight;
                if shared {
                    next[SHARED] += weight;
                }
                if next.iter().all(|value| value.is_finite()) {
                    *sum = next;
                    entry[1] += weight;
                    entry[2] += weight * jump;
                }
            }
            if cluster.is_empty() {
                self.attribution.nodes_without_weight[side] += 1;
                continue;
            }
            self.attribution.nodes_attributed[side] += 1;
            // Both streams have passed ms. Within a continuous price run,
            // no update means unchanged end price, not a service observation.
            if at.0 < ms {
                self.attribution.nodes_no_update[side] += 1;
            } else if jump == 0. {
                self.attribution.nodes_same_ms_zero[side] += 1;
            } else {
                self.attribution.nodes_same_ms_move[side] += 1;
            }
            // For class a, r_a = W_old / (W_old + w_node).
            // The normalized Gram update is D_r G D_r + z zᵀ, where
            // z_a = (w_node, sum(w J)_node) / (W_old + w_node).
            // No further multiplication on quiet ticks. This preserves the
            // single-node identity exactly even for very old sparse rows.
            for ([old, w, x], _) in cluster.values_mut() {
                let total = *old + *w;
                *old /= total;
                *w /= total;
                *x /= total;
            }
            self.normalized_cluster_products.retain_mut(|(keys, products)| {
                for key in keys {
                    if let Some(([ratio, _, _], _)) = cluster.get(key) {
                        for value in products.iter_mut() { *value *= *ratio; }
                    }
                }
                products[0] > 0.
            });
            for (&a, &([_, w, x], _)) in &cluster {
                for (&b, &([_, v, y], _)) in cluster.range(a..) {
                    if w*v == 0. { continue; }
                    let key=[a,b];
                    let i=match self.normalized_cluster_products.binary_search_by_key(&key, |pair|pair.0) {
                        Ok(i)=>i,
                        Err(i)=>{self.normalized_cluster_products.insert(i,(key,[0.;4]));i}
                    };
                    for (dst,val) in self.normalized_cluster_products[i].1.iter_mut().zip([w*v,x*v,w*y,x*y]) {
                        *dst+=val;
                    }
                }
            }
        }
        self.advance_watermark();
        if (!self.open.is_empty() || !self.pending_moves.is_empty() || self.quotes.len() > 1) && memory_short() {
            // The trades already contributed to their frequencies. Drop the
            // incomplete association window without assigning it an outcome.
            self.attribution.discarded_open += self.open.len() as u64;
            self.attribution.memory_interrupts+=1;
            self.attribution.discarded_memory += self.open.len() as u64;
            self.break_identification();
            self.censored_trade_ms = self.censored_trade_ms.max(self.trade_ms);
            while let Some(trade) = self.open.pop_front() { self.settle_quantity(trade); }
            let latest = self.quotes.back().copied();
            self.quotes.clear();
            self.quotes.extend(latest.filter(|quote| self.trade_ms.is_none_or(|trade| quote.0 > trade)));
        }
    }

    fn advance_watermark(&mut self) {
        // The trade stream is ordered in exchange time: no later trade is
        // earlier than the oldest open one, or than the last one seen.
        let needed = self.open.front().map(|trade| trade.ms).or(self.trade_ms);
        // Every node before `needed` is settled, and no later node is
        // earlier: the moves before it have their place.
        // Even when trades lead, a second quote can revise the current
        // millisecond. Only a strictly later quote closes that bucket.
        let closed = needed.zip(self.quote_ms).map(|(trade, quote)| trade.min(quote));
        if let Some(frontier) = closed {
            self.place_moves_before(frontier);
        }
        self.trim_quotes(closed);
    }

    fn trim_quotes(&mut self, frontier: Option<u64>) {
        // Before the first print, even a ticker older than the latest
        // can be the strict predecessor of a delayed trade. Only a trade
        // watermark proves which predecessors are obsolete.
        let Some(ms) = frontier else { return };
        while self.quotes.len() > 1 && self.quotes[1].0 < ms {
            self.quotes.pop_front();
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
                    && (!trade.path_only || (trade.total_category.is_none() && trade.category.is_none()
                        && trade.joint_weight == 0. && trade.aligned_quantities.is_some_and(|(n,k,p)|
                            n==trade.total_lots && n>0 && p>0 && k.is_some_and(|q| q>=0 && q<=n))))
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
                            lots > 0 && weight.iter().all(|w| w.is_finite() && *w >= 0.)
                        })
                        && class.unresolved_quantity_weight.iter().all(|w| w.is_finite() && *w >= 0.)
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
            // Reconstruct both marginals from the same partition. Pending
            // prints are visible to service immediately, never to price.
            let mut quantities: std::collections::BTreeMap<_,_> =
                class.quantity_weights.iter().copied().collect();
            let mut sum = class.sums;
            for &(mark, w) in &class.aligned_marks {
                let changed = mark.bid_change_ticks != 0 || mark.ask_change_ticks != 0;
                quantities.entry(mark.total_lots).or_default()[1 + usize::from(changed)] += w;
                record_jump(&mut sum, w, (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64) * 0.5,
                    mark.bid_change_ticks != 0 || mark.ask_change_ticks != 0);
            }
            for trade in self.open.iter().filter(|t| t.row == side &&
                t.total_category == Some(class.total) && t.category == class.ordinary) {
                quantities.entry(trade.total_lots).or_default()[0] += trade.joint_weight;
            }
            let mut touch_weight = 0.;
            let mut touch_changed_weight = 0.;
            let mut merge = |[unknown, same, changed]: [f64;3]| {
                touch_changed_weight += changed;
                touch_weight += same + changed;
                (same + changed) + unknown
            };
            let quantity_weights: Vec<_> = quantities.into_iter()
                .map(|(q, mass)| (q, merge(mass))).filter(|x| x.1 > 0.).collect();
            let unresolved_quantity_weight = merge(class.unresolved_quantity_weight);
            let weight = quantity_weights.iter().map(|x| x.1).sum::<f64>() + unresolved_quantity_weight;
            if weight == 0.0 {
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
                if touch_weight > 0.0 { sum[index] / touch_weight } else { 0.0 }
            };
            classes.push(JointQuantityImpact {
                total_lower_lots,
                total_upper_lots,
                ordinary_lower_lots,
                ordinary_upper_lots,
                weight,
                tilt: Vec::new(),
                excitation_strength: sum[STRENGTH] / weight,
                jump_weight: touch_weight,
                jump_ticks: jump_mean(JUMP),
                jump_ticks_squared: jump_mean(JUMP_SQUARED),
                touch_weight,
                touch_changed_weight,
                aligned_marks: class.aligned_marks.iter().copied()
                    .filter(|(_, weight)| *weight > 0.0).collect(),
                quantity_weights,
                unresolved_quantity_weight,
            });
        }
        classes.sort_unstable_by_key(|class| (class.total_lower_lots, class.ordinary_lower_lots));
        Ok(classes)
    }

    /// Estimate aligned price moments and the ordinary size law independently.
    /// No price attribution is needed to retain an observed size distribution.
    /// Without a conditional size law only the measured row risk is usable.
    fn impact(&self, side: usize, marks: &mm_core::joint::hawkes::MarkLaw, features: usize)
        -> (Option<mm_core::joint::response::EventImpact>, Vec<mm_core::joint::response::QuantityImpact>)
    {
        let sums = &self.sums[side];
        let law = self.class_laws[side].as_ref()
            .filter(|law| law.features == features && law.categories == marks.bins.len() + 2);
        let mut total = [0.0; SHARED + 1];
        let mut classes = Vec::new();
        for (lower_lots, index) in mm_core::joint::response::ClassKey::categories(marks) {
            let Some(sum) = sums.get(index).filter(|sum| sum[WEIGHT] > 0.0) else { continue };
            for field in [WEIGHT, STRENGTH, JUMP_WEIGHT, JUMP, JUMP_SQUARED, JUMP_WEIGHT_SQUARED, SHARED] {
                total[field] += sum[field];
            }
            let scored = sum[SCORED];
            let Some(law) = law else { continue };
            let tilt = law.tilt(index).to_vec();
            classes.push(mm_core::joint::response::QuantityImpact {
                category:index, lower_lots,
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
                touch_weight: sum[JUMP_WEIGHT],
                touch_changed_weight: sum[CHANGED],
                forecast_weight: scored,
                forecast_error_ticks: if scored > 0.0 { sum[ERROR] / scored } else { 0.0 },
                forecast_error_ticks_squared: if scored > 0.0 { sum[ERROR_SQUARED] / scored } else { 0.0 },
            });
        }
        let [class_scored, class_log, class_frequency] = self.class_scores[side];
        let impact = (total[JUMP_WEIGHT] > 0.0).then(||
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
            }
        );
        (impact, classes)
    }

    /// The response inputs of `market` over `maximum_seconds`, in its
    /// canonical aggressor order. Retain empty rows to preserve Hawkes coordinates.
    pub(in crate::model_lifecycle) fn response(
        &self, market: &MarketLaw, maximum_seconds: f64,
    ) -> Result<mm_core::joint::response::PriceResponse> {
        if self.market_basis_sha256.as_ref() != Some(&trade_response_basis(market)?) {
            return Err("no attributed price change observed under this market observation basis".into());
        }
        let observed = self.sums.len();
        if self.joint_sums.len() != observed || self.class_laws.len() != observed
            || self.class_scores.len() != observed {
            return Err("inconsistent trade response coordinates".into());
        }
        let mut impacts = Vec::new();
        let mut classes = Vec::new();
        let mut joint_classes = Vec::new();
        for law in &market.parameters.channels {
            let Some(row) = law.kind.impact_index() else { continue };
            if row != impacts.len() {
                return Err(format!("noncanonical price response row {row}"));
            }
            // The vectors grow through the highest observed trade row.
            // An unseen suffix has the same meaning as an empty interior row.
            if row >= observed {
                impacts.push(None);
                classes.push(Vec::new());
                joint_classes.push(Vec::new());
                continue;
            }
            let (impact, quantities) = self.impact(row, &law.marks, market.features.len());
            impacts.push(impact);
            classes.push(quantities);
            joint_classes.push(self.joint_impact(row, &law.marks)?);
        }
        mm_core::joint::response::PriceResponse::new(
            market.parameters_sha256.clone(), impacts, classes, joint_classes, self.normalized_cluster_products.clone(), maximum_seconds, self.forgetting_rate.ok_or("missing response discount fit")?,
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
    uncovered: UncoveredUpdates,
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
    /// The published Mark update statistics: their whole-atom bases
    /// (`mark_risk::quantized_basis`) and their weight W.
    mark_update_bases: usize,
    mark_update_weight: f64,
    censored_bbo_pairs: u64,
    trade_attribution: &'a AttributionCounts,
    // Discounted observations actually entering each row, as opposed
    // to the lifetime count of nodes that reached attribution.
    aligned_weight_by_row: Vec<f64>,
    aligned_jump_sum_by_row: Vec<f64>,
    aligned_class_law_by_row: Vec<bool>,
}

impl Learning {
    /// The Mark update law's statistics at the cut `sequence`, at the
    /// published η (`ReceiptForgetting::statistics`); None before the first
    /// pair. A pair after the cut would be look-ahead: refused.
    pub(in crate::model_lifecycle) fn mark_update_statistics(
        &self, state: &State, sequence: u64,
    ) -> Result<Option<mm_core::control::mark_risk::MarkUpdateStatistics>> {
        if self.covered_mark_start(state).is_none() { return Ok(None); }
        let statistics = self.receipt_forgetting.statistics();
        if let Some(statistics) = &statistics {
            statistics.validate(sequence)?;
        }
        Ok(statistics)
    }

    /// Price response and Mark receipt statistics are evaluated separately.
    /// The diagnostic QR regression may still be fitting a different basis.
    pub(in crate::model_lifecycle) fn coverage_at_cut(
        &self, state: &State, market: &MarketLaw, through: &mm_core::control::model::Watermark,
    ) -> Result<String> {
        let cut = self.through.as_ref().ok_or("Official Mark statistics lack a WAL cut")?;
        if cut.sequence != through.sequence || cut.chain_hash != through.chain_sha256 {
            return Err("Official Mark statistics belong to another WAL cut".into());
        }
        self.validate_committed_cut()?;
        let mark = state.official_mark.as_ref().filter(|m| m.valid() && m.receive_ns <= state.clock_ns)
            .ok_or("Official Mark missing or invalid at valuation")?;
        let cursor = state.public_sources.get(mm_core::input::PublicStream::Mark.source())
            .filter(|source| !source.identified_gap() && source.last_receive_ns <= state.clock_ns)
            .and_then(|source| source.last.as_ref())
            .ok_or("Official Mark source lacks continuous observations")?;
        if cursor.sampled_receive_ns != Some(mark.receive_ns) {
            return Err("Official Mark receipt differs from the committed source cursor".into());
        }
        if let Some(prior) = &self.previous
            && prior.receive_ns == mark.receive_ns
            && (prior.price_atoms != mark.price_atoms || prior.residual != mark.residual
                || prior.connection != cursor.connection || prior.epoch != cursor.epoch)
        {
            return Err("Official Mark conflicting observations at the same receipt".into());
        }
        fingerprint(&("official-mark-receipt-v3", through, cursor.connection, cursor.epoch,
            &market.parameters_sha256, mark))
    }
}

impl Learning {
    /// What the mean price jumps' effective events are made of: the
    /// attributed nodes per side and the basis restarts of the sums.
    pub(in crate::model_lifecycle) fn impact_evidence(&self) -> ([u64; 2], u64) {
        let counts = &self.trade_impacts.attribution;
        (counts.nodes_attributed, counts.basis_resets)
    }

    /// One scheduling change per lost or newly identified covered clock.
    pub(in crate::model_lifecycle) fn covered_mark_start(&self, state: &State) -> Option<u64> {
        let epoch = self.previous.as_ref()?.bbo_epoch?;
        let cursor = state.public_sources.get(mm_core::input::PublicStream::BookTicker.source())?;
        if cursor.epoch != epoch || cursor.identified_gap() { return None; }
        let law = &self.receipt_forgetting;
        let copy = &law.copies[law.forgetting.publishing(RECEIPT_MEMBER)];
        if copy.seconds.value <= 0.0 || copy.pairs.value <= 0.0 { return None; }
        law.covered_from
    }

    pub(in crate::model_lifecycle) fn receipt_sequence(&self) -> Option<u64> {
        self.last_observation_sequence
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
        let learned = self.receipt_forgetting.statistics();
        Status {
            censored_bbo_pairs: self.censored_bbo_pairs,
            mark_update_bases: learned.as_ref().map_or(0, |statistics| statistics.bases.len()),
            mark_update_weight: learned.as_ref().map_or(0.0, |statistics| statistics.weight),
            trade_attribution: &self.trade_impacts.attribution,
            aligned_weight_by_row: self.trade_impacts.sums.iter()
                .map(|row| row.iter().map(|c| c[JUMP_WEIGHT]).sum()).collect(),
            aligned_jump_sum_by_row: self.trade_impacts.sums.iter()
                .map(|row| row.iter().map(|c| c[JUMP]).sum()).collect(),
            aligned_class_law_by_row: self.trade_impacts.class_laws.iter().map(Option::is_some).collect(),
            through: &self.through, observed_updates: self.observed_updates,
            last_observation_sequence: self.last_observation_sequence,
            baseline_updates: self.baseline_updates,
            covered_increments: self.covered_increments, uncovered: self.uncovered,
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
        }
    }

    pub(super) fn interrupt(&mut self, sequence: u64, reason: &str) {
        if self.through.as_ref().is_some_and(|cut| sequence <= cut.sequence) {
            return;
        }
        self.receipt_forgetting = ReceiptForgetting::default();
        self.interrupt_regression(reason);
    }

    fn interrupt_regression(&mut self, reason: &str) {
        // A break on the Official Mark clock does not break independent
        // depth or aggregate-trade receipt history.
        self.response_open.clear();
        self.response_last_ns = None;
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
    pub(super) fn observe_trades(&mut self, batch: &LearningReceipt<'_>, forgetting_rate: Option<f64>, price_only: bool, decay:f64) {
        self.trade_impacts.stamp=Stamp {received:batch.frame.receive_ns,sequence:batch.record_sequence,decay_bits:decay.to_bits()};
        if self.through.as_ref().is_some_and(|cut| batch.record_sequence <= cut.sequence) { return }
        // Only the assembler admits receipts here. Exclusions, gaps and
        // epoch transitions already terminated the previous price stream.
        if price_only {
            self.trade_impacts.attribution.price_only_receipts += 1;
            self.trade_impacts.suspend_service();
        }
        let ms = Self::transaction_ms(batch);
        for fact in &batch.frame.facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => {
                    self.trade_impacts.observe_trade(batch.applied_state, trade, ms, forgetting_rate, price_only);
                    let x=&mut self.trade_impacts;
                    if let Some(t)=x.open.back().filter(|t|t.stamp==x.stamp && !t.contaminated
                        && t.aligned_quantities.is_some_and(|(_,n,_)|n.is_some_and(|v|v>0)))
                        && let Some(origin)=&mut x.origin {
                        origin.age_ns=origin.age_ns.saturating_add(x.stamp.received.saturating_sub(origin.received));
                        origin.received=x.stamp.received;
                        origin.sequence=x.stamp.sequence;
                        origin.ms=origin.ms.max(t.ms);
                    }
                }
                mm_core::input::Fact::Ticker(ticker) => {
                    let state = batch.applied_state;
                    let units = state.config.contract.units();
                    if !state.own_displayed_bounds().is_ok_and(|own|
                        TradeImpacts::external_prices(ticker, units.lot, own))
                    {
                        self.trade_impacts.attribution.unidentified_external_quotes += 1;
                        self.interrupt_trades_for_receipt(batch);
                        return;
                    }
                    let mut external = ticker.clone();
                    let clean = (|| {
                        let own=state.own_displayed_certain().ok()?;
                        for (side,p,n) in [(1,ticker.bid,&mut external.bid_quantity),(-1,ticker.ask,&mut external.ask_quantity)] {
                            if state.own_display_ambiguous(side,p).ok()? {return None;}
                            *n=n.checked_sub(i64::try_from(*own.get(&(side,p)).unwrap_or(&0)).ok()?)?;
                        }
                        Some(())
                    })().is_some();
                    self.trade_impacts.observe_quote(&external, ms, units.tick, forgetting_rate, price_only || !clean);
                }
                _ => {}
            }
        }
        if price_only { return; }
        // The covariates this batch left are the state the next batch's
        // trades arrive in.
        self.trade_impacts.features_before = batch.applied_state.market.as_ref()
            .filter(|market| market.degraded.is_none())
            .and_then(|_| batch.applied_state.observed_features(batch.apply_ns).ok());
    }

    /// The public trade run ended: the open trade's successor is unobserved.
    pub(super) fn interrupt_trades(&mut self) {
        self.trade_impacts.interrupt(None);
    }

    pub(super) fn interrupt_trades_for_receipt(&mut self, batch: &LearningReceipt<'_>) {
        let discarded_trade_ms = Self::transaction_ms(batch).filter(|_| batch.frame.facts.iter()
            .any(|fact| matches!(fact, mm_core::input::Fact::PublicTrade(_))));
        self.trade_impacts.interrupt(discarded_trade_ms);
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

    pub(super) fn probe_origin(&self,lot:i64)->Option<mm_core::control::Origin> {
        let mut x=self.trade_impacts.origin?;
        if lot<=0 || x.book.shown.iter().any(|v|*v<=0 || *v%lot!=0) {return None;}
        x.book.shown=x.book.shown.map(|v|v/lot);
        Some(x)
    }

    pub(super) fn service_frontier(&self) -> Option<u64> {
        let x=&self.trade_impacts;
        if x.pending_break {return None;}
        Some(x.open.front().map(|t|t.ms).or(x.trade_ms)?.min(x.quote_ms?))
    }

    /// Identification events refused an allocation since warmup.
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
        &mut self, batch: &LearningReceipt<'_>, current: &Observation, forgetting_rate: Option<f64>,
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
            let response = model.public_response.as_ref().ok()
                .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
                .ok_or("no installed conditional price response")?;
            let mut memory = market.memory.as_ref().clone();
            memory.advance(&model.market.parameters,
                mm_core::control::model::model_time(model.market.time_origin_ns, current.receive_ns)?)?;
            let touch = state.observed_touch(state.clock_ns)?;
            let features = touch.public_features();
            Ok(ResponseAnchor {
                maximum_seconds: response.maximum_seconds,
                receive_ns: current.receive_ns, epoch: current.epoch, connection: current.connection,
                market_parameters_sha256: model.market.parameters_sha256.clone(),
                operator: response.operator(&model.market.parameters)?,
                memory: memory.h,
                jumps: response.conditioned(&features)?
                    .into_iter().map(|x| x.jump_ticks).collect(),
                baseline: model.market.parameters.baseline(&features)?,
                mid_ticks: touch.bid_ticks.checked_add(touch.ask_ticks).ok_or("touch overflow")? as f64 * 0.5,
            })
        })().ok();
        let Some(end) = anchor else {
            self.response_open.clear();
            self.response_last_ns = None;
            return;
        };
        let continues = self.response_last_ns.is_some_and(|last| end.receive_ns.checked_sub(last)
            .is_some_and(|ns| ns > 0 && ns < mm_core::facts::MARK_CONTINUITY_NS))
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
            let scored = start.operator.price_change(&start.jumps, &start.memory, &start.baseline,
                end.receive_ns.saturating_sub(start.receive_ns));
            if let Ok(forecast) = scored {
                if self.response_levels.len() <= level {
                    self.response_levels.resize_with(level + 1, Default::default);
                }
                let realized = end.mid_ticks - start.mid_ticks;
                let forecast = (start.mid_ticks + forecast) - start.mid_ticks;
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
    /// validated, for a solve snapshot.
    pub(in crate::model_lifecycle) fn committed_at(&self, cut: CoreWatermark) -> Result<Self> {
        let mut committed = self.clone();
        committed.through = Some(cut);
        committed.validate()?;
        committed.validate_committed_cut()?;
        Ok(committed)
    }

    pub(super) fn consume(&mut self, batch: &LearningReceipt<'_>,
        coordinates: Result<(String, [f64; COORDINATES])>,
        forgetting_rate: Option<f64>) -> Result<()>
    {
        if self.through.as_ref().is_some_and(|cut| batch.record_sequence <= cut.sequence) { return Ok(()) }
        // Keep the first mark for the BBO cut even when duplicate evidence
        // makes the observation inadmissible for scoring.
        let (mut mark, mut observation, mut duplicate) = (None, None, false);
        for fact in &batch.frame.facts {
            match fact {
                mm_core::input::Fact::OfficialMark(value) => {
                    duplicate |= mark.is_some();
                    mark.get_or_insert(value);
                }
                mm_core::input::Fact::PublicObservation(value)
                    if value.stream == mm_core::input::PublicStream::Mark => {
                    duplicate |= observation.is_some();
                    observation.get_or_insert(value);
                }
                _ => {}
            }
        }
        let Some(mark) = mark else { return Ok(()) };
        if self.last_observation_sequence.is_some_and(|sequence| batch.record_sequence <= sequence) {
            return Err("Official-Mark observation sequence did not advance".into());
        }
        // The bounded sufficient state commits as one observation. Numerical
        // failure leaves the last complete increment available for recovery.
        let mut next = self.clone();
        next.consume_increment(batch, mark, observation, duplicate, coordinates, forgetting_rate)?;
        next.last_observation_sequence = Some(batch.record_sequence);
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn observe_receipt_pair(&mut self, current: &Observation, bbo: Option<[i64; 2]>) -> Result<()> {
        let Some(previous) = &self.previous else { return Ok(()) };
        if previous.epoch != current.epoch || previous.connection != current.connection
            || current.receive_ns.checked_sub(previous.receive_ns)
                .is_none_or(|ns| ns >= mm_core::facts::MARK_CONTINUITY_NS)
        {
            self.receipt_forgetting = ReceiptForgetting::default();
            return Ok(());
        }
        let exact_atoms = [previous.exact_atoms()?, current.exact_atoms()?];
        if let Some(closing_bbo_atoms) = bbo
            && current.bbo_epoch.is_some() && current.bbo_epoch == previous.bbo_epoch
        {
            self.receipt_forgetting.observe(&MarkReceiptPair {
                sequences: [previous.record_sequence, current.record_sequence],
                receive_ns: [previous.receive_ns, current.receive_ns],
                exact_atoms, closing_bbo_atoms,
            })?;
        } else {
            self.censored_bbo_pairs = self.censored_bbo_pairs.checked_add(1)
                .ok_or("Mark basis censor count overflow")?;
            self.receipt_forgetting = ReceiptForgetting::default();
        }
        Ok(())
    }

    fn consume_increment(&mut self, batch: &LearningReceipt<'_>,
        mark: &mm_core::facts::OfficialMark,
        observation: Option<&mm_core::input::PublicObservation>,
        duplicate: bool,
        coordinates: Result<(String, [f64; COORDINATES])>,
        forgetting_rate: Option<f64>) -> Result<()>
    {
        self.observed_updates = self.observed_updates.checked_add(1).ok_or("Official-Mark update count overflow")?;
        let bbo = batch.applied_state.economic_bbo_at(mark.receive_ns)?
            .map(|ticker| [ticker.bid, ticker.ask]);
        let bbo_epoch = bbo.and_then(|_| batch.applied_state.public_sources
            .get(mm_core::input::PublicStream::BookTicker.source()).map(|cursor| cursor.epoch));
        let qualified = (|| {
            if let Some(reason) = batch.training_exclusion.as_ref().or(batch.causal_gap.as_ref()) {
                return Err(reason.clone());
            }
            let observation = observation.ok_or("Official-Mark source clock missing")?;
            if duplicate
                || observation.sampled_receive_ns != Some(mark.receive_ns)
                || mark.receive_ns != batch.frame.receive_ns
                || !mark.valid()
            {
                return Err("Official-Mark receipt clock unresolved".into());
            }
            let (market_basis_sha256, coordinates) = coordinates?;
            Ok(Observation { record_sequence: batch.record_sequence, bbo_epoch,
                receive_ns: mark.receive_ns, price_atoms: mark.price_atoms, residual: mark.residual,
                epoch: observation.epoch, connection: observation.connection, market_basis_sha256, coordinates })
        })();
        if let Ok(current) = &qualified {
            self.observe_response_interval(batch, current, forgetting_rate);
        }
        let current = match qualified {
            Ok(current) => current,
            Err(reason) => {
                self.uncovered.unqualified = self.uncovered.unqualified.checked_add(1).ok_or("Official-Mark gap count overflow")?;
                self.interrupt(batch.record_sequence, &reason);
                return Ok(());
            }
        };
        // The interval law consumes the venue clocks and closing
        // basis only. A QR change of features, beta or quantity bins
        // cannot censor an otherwise continuous pair. Consume it once
        // before retiring the previous regression coordinates.
        self.observe_receipt_pair(&current, bbo)?;
        if self.market_basis_sha256.as_ref() != Some(&current.market_basis_sha256) {
            self.interrupt_regression("Official-Mark market observation basis changed");
            self.complete_score()?;
            self.moments = ConditionalMoments::default();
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
                .filter(|&ns| ns < mm_core::facts::MARK_CONTINUITY_NS);
            if previous.epoch == current.epoch && previous.connection == current.connection
                && let Some(duration) = duration
            {
                let tick = batch.applied_state.config.contract.units().tick;
                let exact_atoms = [previous.exact_atoms()?, current.exact_atoms()?];
                let change = change_ticks(exact_atoms[1], exact_atoms[0], tick)?;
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
            } else if previous.epoch != current.epoch || previous.connection != current.connection {
                self.uncovered.source_changed = self.uncovered.source_changed.checked_add(1).ok_or("Official-Mark gap count overflow")?;
                self.interrupt(batch.record_sequence, "Official-Mark source changed");
            } else {
                self.uncovered.interval_uncovered = self.uncovered.interval_uncovered.checked_add(1).ok_or("Official-Mark gap count overflow")?;
                self.interrupt(batch.record_sequence, "Official-Mark update interval reached the continuity bound");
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
        // departures on the increments it predicted identify a moved law
        // (`ScoreTest::refutes`). No increment count paces it.
        let identified = self.moments.identified();
        let due = match (&identified, &self.frozen) {
            (None, _) => false,
            (Some(_), None) => true,
            (Some((coordinates, _)), Some(law)) => {
                coordinates.iter().zip(&law.identified).any(|(now, before)| *now && !before)
                    || law.prospective.unsupported_predictions > 0
                    || law.departure.refutes()?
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
        let valid_hash = |value: &str| mm_core::journal::parse_hex(value).is_some();
        if self.through.as_ref().is_some_and(|cut| !valid_hash(&cut.chain_hash))
            || self.market_basis_sha256.iter().chain(self.conditioning_history_sha256.iter())
                .chain(self.completed_laws_sha256.iter()).any(|value| !valid_hash(value))
            || self.market_basis_sha256.is_some() != self.conditioning_history_sha256.is_some()
            || (self.observed_updates == 0) != self.last_observation_sequence.is_none()
            || self.moments.rows > self.covered_increments
            || self.uncovered.total().and_then(|uncovered| self.covered_increments.checked_add(uncovered))
                .and_then(|count| count.checked_add(self.baseline_updates)) != Some(self.observed_updates)
            || self.coordinate_support.is_some() != (self.moments.rows > 0)
            || self.coordinate_support.is_some_and(|support| support.iter().any(|[lower, upper]|
                !lower.is_finite() || !upper.is_finite() || lower > upper))
            || !self.observed_seconds.is_finite() || self.observed_seconds < 0.0
            || !self.realized_ticks_squared.is_finite() || self.realized_ticks_squared < 0.0
            || !self.trade_impacts.finite()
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
    let installed = state.model.as_ref().filter(|_| state.model_fault.is_none() && state.model_unavailable.is_none())
        .ok_or("Official Mark awaits an available installed model")?;
    let market = state.market.as_ref().filter(|market| market.degraded.is_none())
        .ok_or("Official Mark current market coordinates unavailable")?;
    if !std::ptr::eq(law, &installed.market) && installed.market_basis_sha256()? != basis {
        return Err("Official Mark candidate does not share the installed observation basis".into());
    }
    let mut memory = market.memory.as_ref().clone();
    memory.advance(&law.parameters,
        mm_core::control::model::model_time(law.time_origin_ns, receive_ns)?)?;
    let features = state.observed_features(state.clock_ns)?;
    let rates = memory.rates(&law.parameters, &features)?;
    let channel = |kind| law.parameters.channels.iter().position(|c| c.kind == kind)
        .and_then(|i| rates.get(i)).copied().ok_or("missing Official Mark rate");
    feature_coordinates(&features, channel(EventKind::ConsumeBid)?, channel(EventKind::ConsumeAsk)?)
}

/// The Official-Mark coordinates of the market law's `features` and the
/// bid and ask aggressor rates: the features, then ln(1 + rate) of each.
fn feature_coordinates(features: &[f64], bid_rate: f64, ask_rate: f64) -> Result<[f64; COORDINATES]> {
    if features.len() != FEATURES {
        return Err(format!("Official Mark feature dimension {} is not the market law's {FEATURES}", features.len()));
    }
    let result: [f64; COORDINATES] = std::array::from_fn(|index| match index {
        index if index < FEATURES => features[index],
        index if index == FEATURES => bid_rate.ln_1p(),
        _ => ask_rate.ln_1p(),
    });
    if result.iter().any(|x| !x.is_finite()) { return Err("Official Mark nonfinite public coordinates".into()); }
    Ok(result)
}

#[cfg(test)]
mod receipt_tests {
    use super::*;
    #[test]
    fn external_prices_require_one_residual_lot_on_each_side() {
        let ticker = mm_core::facts::Ticker {
            bid: 100, ask: 101, bid_quantity: 10, ask_quantity: 12, receive_ns: 1,
        };
        let mut upper = std::collections::BTreeMap::from([((1,100), 8), ((-1,101), 10)]);
        assert!(TradeImpacts::external_prices(&ticker, 2, &upper));
        upper.insert((1,100), 9);
        assert!(!TradeImpacts::external_prices(&ticker, 2, &upper));
        upper.insert((1,100), 0);
        upper.insert((-1,101), 12);
        assert!(!TradeImpacts::external_prices(&ticker, 2, &upper));
    }

    #[test]
    fn silent_trade_stream_does_not_settle_later_book_moves() {
        let mut x = TradeImpacts::default();
        x.quote_ms = Some(103);
        x.trade_ms = Some(99);
        x.pending_moves.extend([(100,[10,11],None,Stamp::default()),(101,[9,11],None,Stamp::default())]);
        x.advance_watermark();
        assert_eq!(x.pending_moves.len(), 2);
        x.trade_ms = Some(101);
        x.advance_watermark();
        assert_eq!(x.pending_moves.pop_front(), Some((101,[9,11],None,Stamp::default())));
        x.trade_ms = Some(105);
        x.pending_moves.push_back((103, [9, 10],None,Stamp::default()));
        x.advance_watermark();
        assert_eq!(x.pending_moves.len(), 1);
        x.quote_ms = Some(104);
        x.advance_watermark();
        assert!(x.pending_moves.is_empty());
    }

    fn pending_node() -> TradeImpacts {
        let mut x = TradeImpacts::default();
        x.sums.resize_with(2, Vec::new);
        x.joint_sums.resize_with(2, Vec::new);
        x.quotes.push_back(TouchQuote(99, 10, 11, Some([5, 5]), false));
        x.quote_ms = Some(99);
        x.trade_ms = Some(100);
        x.open.push_back(OpenTrade {path_only:false,stamp:Stamp::default(),contaminated:false,
            visible: None, row: 0, side: 0, category: Some(0), total_category: None,
            aligned_quantities: Some((1, Some(1), 10)), prior_level_atoms: None,
            joint_weight: 1., total_lots: 1, price: 10, ms: 100, receive_ns: 1, trade_id: 1, trade_ids: None,
        });
        x
    }

    #[test]
    fn ordered_price_moves_in_one_bucket_do_not_invent_a_gap_or_a_fill() {
        let mut x=TradeImpacts::default();
        for (seq,ms,bid) in [(1,99,99),(2,100,100),(3,100,101),(4,101,102)] {
            x.stamp=Stamp { sequence:seq,received:seq, ..Default::default() };
            x.quote_ms=Some(ms);
            x.queue_book(ms,bid,bid+1,Some([bid,4]));
        }
        assert_eq!(x.attribution.same_ms_reprices,1);
        x.trade_ms=Some(100);
        x.advance_watermark();
        assert!(x.drain_identified_events().is_empty());
        x.trade_ms=Some(101);
        x.advance_watermark();
        let events=x.drain_identified_events();
        assert!(matches!(events.as_slice(),[
            IdentifiedEvent::BestMoved{ms:100,best:[100,101],shown:Some([100,4]),stamp:Stamp{sequence:2,..}},
            IdentifiedEvent::BestMoved{ms:100,best:[101,102],shown:Some([101,4]),stamp:Stamp{sequence:3,..}}
        ]));
        x.advance_watermark();
        assert!(x.drain_identified_events().is_empty());
    }

    #[test]
    fn pending_print_restore_preserves_stamp_and_censors_legacy_visibility() {
        let mut t=pending_node().open[0];
        t.stamp.sequence=42;
        t.contaminated=false;
        let mut json=serde_json::to_value(t).unwrap();
        let restored:OpenTrade=serde_json::from_value(json.clone()).unwrap();
        assert!(!restored.contaminated);
        assert_eq!(restored.stamp.sequence,42);
        json.as_object_mut().unwrap().remove("contaminated");
        let legacy:OpenTrade=serde_json::from_value(json).unwrap();
        assert!(legacy.contaminated);
    }

    #[test]
    fn contaminated_off_ladder_print_breaks_the_path_instead_of_serving_it() {
        let mut x = pending_node();
        x.open[0].path_only = true;
        x.open[0].contaminated = true;
        x.open[0].total_category = None;
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        let events = x.drain_identified_events();
        assert!(matches!(events.as_slice(), [IdentifiedEvent::IncompletePath]));
        assert!(x.sums.iter().all(Vec::is_empty));
    }

    #[test]
    fn off_ladder_sweep_is_service_only_after_both_watermarks() {
        let mut x = pending_node();
        let mut far = x.open[0];
        far.path_only = true;
        far.category = None;
        far.total_category = None;
        far.row = 6;
        far.price = 7;
        far.aligned_quantities = Some((3,Some(2),7));
        // An unobserved host memory budget can discard a waiting node
        // with a Break, but must never publish its prints early.
        let mut waiting = pending_node();
        waiting.open.push_back(far);
        waiting.quote_ms = Some(101);
        waiting.settle();
        assert!(waiting.drain_identified_events().iter().all(|e| matches!(e, IdentifiedEvent::Break)));
        x.open.push_back(far);
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        let events = x.drain_identified_events();
        assert!(matches!(events.as_slice(), [
            IdentifiedEvent::Print {ms:100,side:0,price:10,lots:1,..},
            IdentifiedEvent::Print {ms:100,side:0,price:7,lots:2,..}
        ]));
        assert!(x.sums.iter().all(Vec::is_empty));
        x.settle();
        assert!(x.drain_identified_events().is_empty());
    }

    #[test]
    fn pending_quantity_moves_to_one_touch_partition_and_survives_discount() {
        let mut x = pending_node();
        let marks = mm_core::joint::hawkes::MarkLaw {
            bins: Vec::new(), tail_start: 1, tail_probability: 1., tail_offset: 0,
            fit_events: 1., quantities: std::collections::BTreeMap::from([(1, 1.)]),
        };
        x.open[0].category = Some(1);
        x.open[0].total_category = Some(1);
        let print = x.open[0];
        x.joint_sum(print).unwrap().sums[STRENGTH] = 0.5;
        let pending = x.joint_impact(0, &marks).unwrap().remove(0);
        assert_eq!((pending.weight, pending.touch_weight), (1., 0.));
        x.quotes.push_back(TouchQuote(100, 9, 11, None, false));
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        x.discount(1, Some(0.7));
        for t in 2..102 { x.discount(t * 1000000, Some(0.7)); }
        let closed = x.joint_impact(0, &marks).unwrap().remove(0);
        assert!(closed.weight > 0. && closed.weight < 1.);
        assert_eq!(closed.weight, closed.touch_weight);
        assert_eq!(closed.touch_changed_weight, closed.touch_weight);
        assert_eq!(closed.jump_ticks, -0.5);
        assert_eq!(closed.aligned_marks[0].1, closed.weight);
        x.open.push_back(print);
        x.interrupt(None);
        let interrupted = x.joint_impact(0, &marks).unwrap().remove(0);
        assert_eq!(interrupted.weight, closed.weight + 1.);
        assert_eq!(interrupted.touch_weight, closed.touch_weight);
    }

    #[test]
    fn missing_ordinary_size_does_not_discard_identified_sweep_sibling() {
        let mut x = pending_node();
        let mut second = x.open[0];
        second.trade_id = 2;
        second.price = 9;
        second.aligned_quantities = Some((1, None, 9));
        second.category = None;
        x.open.push_back(second);
        x.quotes.push_back(TouchQuote(100, 8, 11, None, false));
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        // The second half tick belongs to the unclassified print only.
        assert_eq!(x.sums[0][0][JUMP], -0.5);
        assert_eq!(x.sums[0][0][JUMP_WEIGHT], 1.);
        assert_eq!(x.attribution.nodes_attributed, [1, 0]);
    }

    #[test]
    fn sweep_only_owns_observed_displacement_and_scores_before_node() {
        for (price, end_bid) in [(8, 10), (8, 9), (10, 9)] {
            let mut x = pending_node();
            let mut next = x.open[0];
            next.price = price;
            next.aligned_quantities = Some((1, Some(1), price));
            next.trade_id = 2;
            x.open.push_back(next);
            x.quotes.push_back(TouchQuote(100, end_bid, 11, None, false));
            x.quote_ms = Some(101);
            x.trade_ms = Some(101);
            x.settle();
            let sum = x.sums[0][0];
            let displacement = (end_bid - 10) as f64 / 2.;
            assert_eq!(sum[JUMP], displacement);
            assert_eq!(sum[JUMP_SQUARED], displacement * displacement);
            assert_eq!(sum[SCORED], 0.);
        }
    }

    #[test]
    fn ticker_between_siblings_preserves_one_node_displacement() {
        let mut x = pending_node();
        let mut next = x.open[0];
        next.trade_id += 1;
        next.visible = Some([9, 11]);
        x.open.push_back(next);
        x.quotes.push_back(TouchQuote(100, 9, 11, None, false));
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        assert_eq!(x.attribution.nodes_split_visibility, [1, 0]);
        assert_eq!(x.attribution.nodes_attributed, [1, 0]);
        assert_eq!(x.sums[0][0][JUMP], -0.5);
        assert_eq!(x.sums[0][0][JUMP_WEIGHT], 2.);
    }

    #[test]
    fn exchange_mark_is_invariant_to_receipt_order() {
        for visible in [None, Some([9,11]), Some([9,10])] {
            let expected = -1.;
            let mut x = pending_node();
            x.open[0].visible = visible;
            x.quotes.push_back(TouchQuote(100, 9, 10, None, false));
            x.quote_ms = Some(101);
            x.trade_ms = Some(101);
            x.settle();
            assert_eq!(x.sums[0][0][JUMP], expected);
            assert_eq!(x.sums[0][0][JUMP_SQUARED], expected * expected);
            assert_eq!(x.attribution.nodes_same_ms_move, [1, 0]);
        }
    }

    #[test]
    fn quantity_break_does_not_erase_price_or_create_service() {
        let mut x = pending_node();
        x.suspend_service();
        x.quotes.push_back(TouchQuote(100, 9, 10, Some([5, 5]), false));
        x.quote_ms = Some(101);
        x.trade_ms = Some(101);
        x.settle();
        assert_eq!(x.sums[0][0][JUMP], -1.);
        assert_eq!(x.attribution.nodes_same_ms_move, [1, 0]);
        assert_eq!(x.drain_identified_events(), [IdentifiedEvent::Break]);
    }

    #[test]
    fn zero_update_and_missing_endpoint_are_distinct() {
        for same_ms in [true, false] {
            let mut x = pending_node();
            if same_ms { x.quotes.push_back(TouchQuote(100, 10, 11, None, false)); }
            x.quote_ms = Some(101);
            x.trade_ms = Some(101);
            x.settle();
            assert_eq!(x.attribution.nodes_no_update[0], u64::from(!same_ms));
            assert_eq!(x.attribution.nodes_same_ms_zero[0], u64::from(same_ms));
            assert_eq!(x.sums[0][0][JUMP_WEIGHT], 1.);
            assert_eq!(x.sums[0][0][JUMP], 0.);
        }
        let mut x = pending_node();
        x.interrupt(None);
        assert!(x.open.is_empty() && x.quotes.is_empty());
        assert_eq!(x.attribution.discarded_interrupt, 1);
        assert_eq!(x.attribution.nodes_attributed, [0, 0]);
    }

    #[test]
    fn ticker_leading_first_print_preserves_strict_predecessor() {
        let mut impacts = TradeImpacts::default();
        for ms in [97, 99, 100, 101] {
            impacts.quotes.push_back(TouchQuote(ms, ms as i64, ms as i64 + 1, None, false));
            impacts.trim_quotes(None);
        }
        impacts.trim_quotes(Some(100));
        assert_eq!(impacts.quotes.iter().map(|q| q.0).collect::<Vec<_>>(), [99, 100, 101]);
        assert_eq!(TradeImpacts::mid_jump(impacts.quotes[0], impacts.quotes[1]), 1.);
        impacts.trim_quotes(Some(102));
        assert_eq!(impacts.quotes.len(), 1);
        assert_eq!(impacts.quotes[0].0, 101);
        impacts.interrupt(None);
        assert!(impacts.quotes.is_empty());
    }

    #[test]
    fn changed_coordinates_preserve_only_continuous_mark_pairs() {
        let point = |n: u64| Observation {
            record_sequence: n, receive_ns: n * 100_000_000, price_atoms: 100,
            residual: None, epoch: 3, connection: Some(5), bbo_epoch: Some(2),
            market_basis_sha256: format!("{n:064x}"), coordinates: [1.; COORDINATES],
        };
        let mut learning = Learning::default();
        learning.previous = Some(point(1));
        learning.observe_receipt_pair(&point(2), Some([99,101])).unwrap();
        learning.interrupt_regression("changed coordinates");
        let law = learning.receipt_forgetting.statistics().unwrap();
        assert_eq!((law.covered_from, law.through_sequence), (1,2));
        assert_eq!(law.weight, 1.);
        learning.previous = Some(point(2));
        let mut broken = point(3);
        broken.connection = Some(6);
        learning.observe_receipt_pair(&broken, Some([99,101])).unwrap();
        assert!(learning.receipt_forgetting.statistics().is_none());
        learning.observe_receipt_pair(&point(3), Some([99,101])).unwrap();
        assert!(learning.receipt_forgetting.statistics().is_some());
        learning.previous = Some(point(3));
        let mut ticker_reset = point(4);
        ticker_reset.bbo_epoch = Some(3);
        learning.observe_receipt_pair(&ticker_reset, Some([99,101])).unwrap();
        assert!(learning.receipt_forgetting.statistics().is_none());
    }
}
