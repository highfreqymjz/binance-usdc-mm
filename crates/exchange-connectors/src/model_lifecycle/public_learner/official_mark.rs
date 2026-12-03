//! Official-Mark observations on their actual discrete update clock. The
//! conditional coordinates come from the public QR-Hawkes filter. Fitted
//! moments and their subsequent scores remain estimates until future state,
//! clock and omitted-path coverage can qualify an economic risk enclosure.
use super::*;
use mm_core::control::interval::Interval;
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
    /// absent in checkpoints written before it was kept.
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
    /// Coordinates the law conditions on. Earlier releases froze only laws
    /// identified on every coordinate, which is the default.
    #[serde(default = "every_coordinate", skip_serializing_if = "is_every_coordinate")]
    identified: [bool; COORDINATES],
    coefficients: [[f64; RESPONSES]; COORDINATES],
    prospective: ProspectiveMoments,
    /// The coordinate-free renewal estimate ΣdM²/Σdt over the covered
    /// increments through the freeze cut. It applies where the current
    /// coordinates leave the fitted support, so the affine law would
    /// extrapolate. Like the conditional law it is an estimate, not a bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    renewal_rate: Option<f64>,
}

fn every_coordinate() -> [bool; COORDINATES] { [true; COORDINATES] }

fn is_every_coordinate(identified: &[bool; COORDINATES]) -> bool { identified.iter().all(|value| *value) }

impl FrozenMoments {
    /// Identity of a frozen law. A law on every coordinate keeps the identity
    /// earlier releases gave it.
    fn identity(
        market_basis_sha256: &str, conditioning_history_sha256: &str, training_information_sha256: &str,
        coordinate_support: [[f64; 2]; COORDINATES], trained_through_sequence: u64, training_rows: u64,
        identified: [bool; COORDINATES], coefficients: [[f64; RESPONSES]; COORDINATES],
    ) -> Result<String> {
        if is_every_coordinate(&identified) {
            fingerprint(&("official-mark-discrete-conditional-moments-v3",
                market_basis_sha256, &Some(conditioning_history_sha256), training_information_sha256,
                coordinate_support, trained_through_sequence, training_rows, coefficients))
        } else {
            fingerprint(&("official-mark-discrete-conditional-moments-v4",
                market_basis_sha256, &Some(conditioning_history_sha256), training_information_sha256,
                coordinate_support, trained_through_sequence, training_rows, identified, coefficients))
        }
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
    observed_updates: u64,
    baseline_updates: u64,
    covered_increments: u64,
    uncovered_updates: u64,
    coverage_breaks: u64,
    observed_seconds: f64,
    realized_ticks_squared: f64,
    /// Conditional event marks of the public aggressive trades (#407 K1).
    trade_impacts: TradeImpacts,
    /// The last qualified Official Mark receipt as the start of a response
    /// interval. Transient: a restart opens a new interval.
    #[serde(skip)]
    response_anchor: Option<ResponseAnchor>,
    /// Prospective score of the memory response under the market law
    /// `response_scored_sha256`: (n, Σ e, Σ e², Σ y²) over the completed
    /// intervals, e = realized mid change y − cᵀΦ(v)h of the response
    /// installed when the interval began. Restarts with the market law.
    response_scored_sha256: Option<String>,
    response_score: [f64; 4],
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
/// It is formed once the quote stream has passed T_n, so a quote that
/// reaches us before or after the trades is attributed the same way.
/// - Price mark: the node's mid change is attributed once, to its last
///   trade; its other trades carry zero (a structural assumption: the
///   quotes do not order the trades of a node). The J of a run sum to the
///   mid changes at trade milliseconds, each counted once.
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
/// node is the receipt of its trade. Its quote change, received on another
/// connection, is placed at that same receipt time: the declared
/// approximation. It is measured, not assumed small: for every attributed
/// node whose quote changed, the receipt time of the quote that set the
/// change less the receipt time of the node's last trade (seconds, signed)
/// is kept per aggressor, and published with the response
/// (`EventImpact::quote_offset_*`). Its mean and root mean square are the
/// displacement the model makes in time; compared with the row times of
/// the review they bound the timing error of the mark.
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
/// quantity law, unselected. The marks and the touch outcome are kept by
/// the same class, so the published law is the joint one of the service
/// quantity, the price and memory marks and the touch transition. A trade
/// without nq, or with a quantity outside every category, has no class.
///
/// Prospective error. Before a J joins its category's sums it is compared
/// with the category's mean so far (the forecast the law would have made of
/// it): (m, Σ e, Σ e²) of e = J − mean are kept beside the sums. The first J
/// of a category has no forecast and is not scored.
///
/// A trade whose successor is not observed on the same run (a coverage
/// break, a model change) has no J and contributes nothing. The sums restart
/// when the market observation basis (channels, mark scales, decays) changes.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::model_lifecycle) struct TradeImpacts {
    /// The trades of the run whose millisecond the quote stream has not
    /// passed yet, and the quote stream as far as they need it. Transient: a
    /// restart starts a new covered run.
    #[serde(skip)]
    open: std::collections::VecDeque<OpenTrade>,
    /// (exchange ms, bid, ask, receipt ns) of the bookTicker at each
    /// millisecond it changed in, back to one entry before the oldest open
    /// trade.
    #[serde(skip)]
    quotes: std::collections::VecDeque<(u64, i64, i64, u64)>,
    #[serde(skip)]
    quote_ms: Option<u64>,
    #[serde(skip)]
    trade_ms: Option<u64>,
    market_basis_sha256: Option<String>,
    /// [aggressor sell, aggressor buy][class category] = (n, Σ g, Σ nq lots,
    /// n_J, Σ J, Σ J², m, Σ e, Σ e², n_touch, n_changed, n_shared), J and e in
    /// ticks; categories are `ClassKey`'s: nq = 0, the law's bins in order,
    /// its tail.
    sums: [Vec<[f64; 12]>; 2],
    /// [aggressor sell, aggressor buy] = (n, Σ d, Σ d², max |d|) of the
    /// receipt offset d (seconds) of the quote change of an attributed node
    /// from its last trade.
    quote_offsets: [[f64; 4]; 2],
}

/// The start of one covered interval between two consecutive Official Mark
/// receipts, for the prospective score of the memory response
/// (`ResponseScore`): the Hawkes memory and the external touch mid at the
/// receipt, and the operator of the response installed in Core at that
/// receipt, which makes the forecast of the interval. Transient.
#[derive(Clone)]
struct ResponseAnchor {
    receive_ns: u64,
    epoch: u64,
    connection: Option<u32>,
    market_parameters_sha256: String,
    operator: std::sync::Arc<mm_core::joint::response::ResponseOperator>,
    beta: Vec<f64>,
    memory: Vec<Vec<f64>>,
    doubled_mid_ticks: i64,
}

#[derive(Clone, Copy)]
struct OpenTrade {
    side: usize,
    /// Class category of the ordinary quantity; None for a trade without
    /// one, which leaves its node without a mark or outcome.
    category: Option<usize>,
    /// Exchange transaction time of the trade, ms.
    ms: u64,
    /// Local receipt time of the trade, ns.
    receive_ns: u64,
}

impl TradeImpacts {
    fn interrupt(&mut self) {
        self.open.clear();
        self.quotes.clear();
        self.quote_ms = None;
        self.trade_ms = None;
    }

    fn sum(&mut self, side: usize, category: usize) -> &mut [f64; 12] {
        let sums = &mut self.sums[side];
        if sums.len() <= category {
            sums.resize(category + 1, [0.0; 12]);
        }
        &mut sums[category]
    }

    /// One committed bookTicker at exchange time `ms`.
    fn observe_quote(&mut self, ticker: &mm_core::facts::Ticker, ms: Option<u64>, tick: i64) {
        let Some(ms) = ms.filter(|ms| tick > 0 && self.quote_ms.is_none_or(|last| *ms >= last)) else {
            self.interrupt();
            return;
        };
        let (bid, ask) = (ticker.bid / tick, ticker.ask / tick);
        self.quote_ms = Some(ms);
        match self.quotes.back_mut() {
            Some(last) if last.0 == ms => {
                if (last.1, last.2) != (bid, ask) {
                    *last = (ms, bid, ask, ticker.receive_ns);
                }
            }
            Some(last) if (last.1, last.2) == (bid, ask) => {}
            _ => self.quotes.push_back((ms, bid, ask, ticker.receive_ns)),
        }
        self.settle();
    }

    fn observe_trade(&mut self, state: &State, trade: &mm_core::facts::PublicTrade, ms: Option<u64>) {
        let observed = (|| -> Result<(String, (OpenTrade, f64, f64))> {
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
            let category = keyed.and_then(|lots| mm_core::joint::response::ClassKey::category(
                &law.parameters.channels[channel].marks, lots,
            ));
            Ok((model.market_basis_sha256()?, (OpenTrade { side: usize::from(trade.side > 0), category, ms, receive_ns: trade.receive_ns },
                keyed.unwrap_or(0) as f64, strength)))
        })();
        let Ok((basis, (current, lots, strength))) = observed else {
            self.interrupt();
            return;
        };
        if self.market_basis_sha256.as_ref() != Some(&basis) {
            *self = Self { market_basis_sha256: Some(basis), ..Self::default() };
        }
        // The service quantity law counts every trade with nq at once.
        if let Some(category) = current.category {
            let sum = self.sum(current.side, category);
            sum[0] += 1.0;
            sum[1] += strength;
            sum[2] += lots;
        }
        self.trade_ms = Some(current.ms);
        self.open.push_back(current);
        self.settle();
    }

    /// Attribute each node the quote stream has passed, and drop the quotes
    /// no later node can need.
    fn settle(&mut self) {
        while let Some(ms) = self.open.front().map(|trade| trade.ms).filter(|ms| self.quote_ms.is_some_and(|quote| quote > *ms)) {
            let count = self.open.iter().take_while(|trade| trade.ms == ms).count();
            let node: Vec<OpenTrade> = self.open.drain(..count).collect();
            let before = self.quotes.iter().rev().find(|quote| quote.0 < ms).copied();
            let at = self.quotes.iter().rev().find(|quote| quote.0 <= ms).copied();
            // One aggressor, and every trade classed: otherwise the node's
            // quote change has no identifiable owner.
            let attributable = node.iter().all(|trade| trade.side == node[0].side && trade.category.is_some());
            let (Some(before), Some(at), true) = (before, at, attributable) else { continue };
            let jump = ((at.1 + at.2) - (before.1 + before.2)) as f64 / 2.0;
            let changed = (at.1, at.2) != (before.1, before.2);
            let shared = node.len() > 1;
            if changed && let Some(last) = node.last() {
                let offset = (at.3 as f64 - last.receive_ns as f64) / 1e9;
                let held = &mut self.quote_offsets[last.side];
                *held = [held[0] + 1.0, held[1] + offset, held[2] + offset * offset, held[3].max(offset.abs())];
            }
            for (index, trade) in node.iter().enumerate() {
                let jump = if index + 1 == node.len() { jump } else { 0.0 };
                let Some(category) = trade.category else { continue };
                let sum = self.sum(trade.side, category);
                // Score the forecast this J had before it enters the mean.
                let scored = if sum[3] >= 1.0 {
                    let error = jump - sum[4] / sum[3];
                    [sum[6] + 1.0, sum[7] + error, sum[8] + error * error]
                } else {
                    [sum[6], sum[7], sum[8]]
                };
                let next = [sum[0], sum[1], sum[2], sum[3] + 1.0, sum[4] + jump, sum[5] + jump * jump,
                    scored[0], scored[1], scored[2], sum[9] + 1.0, sum[10] + f64::from(u8::from(changed)),
                    sum[11] + f64::from(u8::from(shared))];
                if next.iter().all(|value| value.is_finite()) {
                    *sum = next;
                }
            }
        }
        // The trade stream is ordered in exchange time: no later trade is
        // earlier than the oldest open one, or than the last one seen.
        let needed = self.open.front().map(|trade| trade.ms).or(self.trade_ms);
        while self.quotes.len() > 1 && needed.is_none_or(|needed| self.quotes[1].0 < needed) {
            self.quotes.pop_front();
        }
    }

    fn finite(&self) -> bool {
        self.sums.iter().flatten().flatten().all(|value| value.is_finite())
    }

    /// The marks of one aggressor side over all its classed trades and by
    /// class of `marks`; None without a trade. A category without trades is
    /// no class; a class without an attributed mark or touch outcome makes
    /// the whole side Unknown: nothing joins a neighbouring category.
    fn impact(&self, side: usize, marks: &mm_core::joint::hawkes::MarkLaw)
        -> Option<(mm_core::joint::response::EventImpact, Vec<mm_core::joint::response::QuantityImpact>)>
    {
        let sums = &self.sums[side];
        let mut total = [0.0; 12];
        let mut classes = Vec::new();
        for (lower_lots, index) in mm_core::joint::response::ClassKey::categories(marks) {
            let sum = sums.get(index).copied().unwrap_or([0.0; 12]);
            if sum[0] < 1.0 {
                continue;
            }
            if sum[3] < 1.0 || sum[9] < 1.0 {
                return None;
            }
            for (total, value) in total.iter_mut().zip(sum) {
                *total += value;
            }
            let [n, strength, lots, jumps, jump, squared, scored, error, error_squared, touched, changed, _] = sum;
            classes.push(mm_core::joint::response::QuantityImpact {
                lower_lots, events: n as u64, mean_lots: lots / n, excitation_strength: strength / n,
                jump_events: jumps as u64, jump_ticks: jump / jumps, jump_ticks_squared: squared / jumps,
                touch_events: touched as u64, touch_changed_events: changed as u64,
                forecast_events: scored as u64,
                forecast_error_ticks: if scored > 0.0 { error / scored } else { 0.0 },
                forecast_error_ticks_squared: if scored > 0.0 { error_squared / scored } else { 0.0 },
            });
        }
        let [n, strength, _, jumps, jump, squared, .., shared] = total;
        let [offsets, offset, offset_squared, offset_max] = self.quote_offsets[side];
        (n >= 1.0 && jumps >= 1.0).then(|| (
            mm_core::joint::response::EventImpact {
                events: n as u64,
                excitation_strength: strength / n,
                jump_events: jumps as u64,
                jump_ticks: jump / jumps,
                jump_ticks_squared: squared / jumps,
                shared_node_events: shared as u64,
                quote_offset_events: offsets as u64,
                quote_offset_seconds: if offsets > 0.0 { offset / offsets } else { 0.0 },
                quote_offset_seconds_squared: if offsets > 0.0 { offset_squared / offsets } else { 0.0 },
                quote_offset_max_seconds: offset_max,
            },
            classes,
        ))
    }

    /// The response inputs of `market` over `maximum_seconds`, in its
    /// channel order. None (unavailable) while a channel of the law is not
    /// an aggressor channel with at least one attributed change, or the
    /// sums belong to another observation basis: nothing is filled in.
    pub(in crate::model_lifecycle) fn response(
        &self, market: &MarketLaw, basis: &str, maximum_seconds: f64,
    ) -> Option<mm_core::joint::response::PriceResponse> {
        if self.market_basis_sha256.as_deref() != Some(basis) {
            return None;
        }
        let (impacts, classes) = market.parameters.channels.iter().enumerate().map(|(channel, law)| {
            let aggressor = market.aggressor_of_channel(channel).ok()?;
            self.impact(usize::from(aggressor > 0), &law.marks)
        }).collect::<Option<(Vec<_>, Vec<_>)>>()?;
        mm_core::joint::response::PriceResponse::new(market.parameters_sha256.clone(), impacts, classes, maximum_seconds).ok()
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
    future_uncovered_mass: Interval,
    mark_variance_ticks2_per_second: Option<Interval>,
    qualification: &'static str,
}

impl Learning {
    /// Local renewal-reward estimate at a committed discrete receipt cut.
    pub(in crate::model_lifecycle) fn local_rate(
        &self, state: &State, market: &MarketLaw, through: &mm_core::control::model::Watermark,
    ) -> Result<(Interval, String)> {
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
    // The prospective residuals remain in the fitted law and public status.
    // A residual band for single receipts cannot bound a stopped review.
    // Outside the fitted support the affine law would extrapolate; the
    // coordinate-free renewal estimate of the same training data applies.
    let rate = match law.predict(&current_coordinates) {
        Some(prediction) => Interval::point(prediction[2]).div_positive(Interval::point(prediction[0]))?,
        // A law frozen before the rate was stored uses the covered
        // increments these estimates hold at the cut.
        None => Interval::point(law.renewal_rate
            .or_else(|| (estimates.observed_seconds > 0.0)
                .then(|| estimates.realized_ticks_squared / estimates.observed_seconds))
            .filter(|rate| rate.is_finite() && *rate >= 0.0)
            .ok_or("Official Mark coordinates outside fitted domain")?),
    };
    Ok((rate, fingerprint(&("local-mark-qr-renewal-v1", scored, law, prior, through,
        &market.parameters_sha256, current_coordinates, mark, rate))?))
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
            future_uncovered_mass: Interval::new(0.0, 1.0).expect("probability interval"),
            mark_variance_ticks2_per_second: None,
            qualification: "Unknown: discrete conditional moment estimates require future clock/state coverage and omitted-path second moments",
        }
    }

    pub(super) fn interrupt(&mut self, sequence: u64, reason: &str) {
        if self.through.as_ref().is_some_and(|cut| sequence <= cut.sequence) {
            return;
        }
        self.response_anchor = None;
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
    /// event marks once, and each bookTicker the mid they are read on. A batch excluded from training ends the run.
    pub(super) fn observe_trades(&mut self, batch: &LearningReceipt<'_>) {
        if self.through.as_ref().is_some_and(|cut| batch.record_sequence <= cut.sequence) { return }
        if batch.training_exclusion.is_some() || batch.causal_gap.is_some() {
            self.trade_impacts.interrupt();
            return;
        }
        let ms = batch.frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(observation) => Some(observation.transaction_ms),
            _ => None,
        }).flatten();
        for fact in &batch.frame.facts {
            match fact {
                mm_core::input::Fact::PublicTrade(trade) => self.trade_impacts.observe_trade(batch.applied_state, trade, ms),
                mm_core::input::Fact::Ticker(ticker) => self.trade_impacts.observe_quote(
                    ticker, ms, batch.applied_state.config.contract.units().tick,
                ),
                _ => {}
            }
        }
    }

    /// The public trade run ended: the open trade's successor is unobserved.
    pub(super) fn interrupt_trades(&mut self) {
        self.trade_impacts.interrupt();
    }

    pub(in crate::model_lifecycle) fn trade_impacts(&self) -> &TradeImpacts {
        &self.trade_impacts
    }

    /// The prospective score of the memory response under the law
    /// `market_parameters_sha256`; None before its first scored interval.
    pub(in crate::model_lifecycle) fn response_score(&self, market_parameters_sha256: &str)
        -> Option<mm_core::joint::response::ResponseScore>
    {
        let [n, error, squared, realized] = self.response_score;
        (self.response_scored_sha256.as_deref() == Some(market_parameters_sha256) && n >= 1.0).then(|| {
            mm_core::joint::response::ResponseScore {
                intervals: n as u64, error_ticks: error / n, error_ticks_squared: squared / n,
                realized_ticks_squared: realized / n,
            }
        })
    }

    /// A qualified Official Mark receipt closes the response interval its
    /// predecessor opened (same connection run and market law, within the
    /// covered age): the realized mid change is scored against the forecast
    /// of the response that was installed when the interval began, once. It
    /// then opens the next interval with the response installed now. A
    /// receipt without memory, touch or an installed response for the
    /// installed law opens none.
    fn observe_response_interval(&mut self, batch: &LearningReceipt<'_>, current: &Observation, policy: &PublicLearning) {
        let state = batch.applied_state;
        let anchor = (|| -> Result<ResponseAnchor> {
            let model = state.model.as_ref().ok_or("no installed model")?;
            let market = state.market.as_ref().filter(|market| market.degraded.is_none())
                .ok_or("market coordinates unavailable")?;
            let response = state.control.as_ref().and_then(|control| control.active_continuation().price_response())
                .filter(|response| response.market_parameters_sha256 == model.market.parameters_sha256)
                .ok_or("no installed conditional price response")?;
            let mut memory = market.memory.clone();
            memory.advance(&model.market.parameters,
                mm_core::control::model::model_time(model.market.time_origin_ns, current.receive_ns)?)?;
            let touch = state.external_touch()?;
            Ok(ResponseAnchor {
                receive_ns: current.receive_ns, epoch: current.epoch, connection: current.connection,
                market_parameters_sha256: model.market.parameters_sha256.clone(),
                operator: response.operator(&model.market.parameters)?,
                beta: model.market.parameters.beta.clone(), memory: memory.h,
                doubled_mid_ticks: touch.bid_ticks.checked_add(touch.ask_ticks).ok_or("touch overflow")?,
            })
        })().ok();
        if let (Some(start), Some(end)) = (&self.response_anchor, &anchor)
            && start.epoch == end.epoch && start.connection == end.connection
            && start.market_parameters_sha256 == end.market_parameters_sha256
            && let Some(duration) = end.receive_ns.checked_sub(start.receive_ns)
                .filter(|&ns| ns > 0 && ns <= policy.maximum_market_age_ns)
        {
            let mut row = vec![0.0; start.operator.dimension()];
            let forecast = start.operator.response_row(duration as f64 / 1e9, &mut row)
                .and_then(|()| start.operator.decayed(&row, &start.memory, &start.beta, 0.0));
            if let Ok(forecast) = forecast {
                if self.response_scored_sha256.as_deref() != Some(start.market_parameters_sha256.as_str()) {
                    self.response_scored_sha256 = Some(start.market_parameters_sha256.clone());
                    self.response_score = [0.0; 4];
                }
                let realized = (end.doubled_mid_ticks - start.doubled_mid_ticks) as f64 / 2.0;
                let error = realized - forecast;
                let [n, sum, squared, scale] = self.response_score;
                let next = [n + 1.0, sum + error, squared + error * error, scale + realized * realized];
                if next.iter().all(|value| value.is_finite()) {
                    self.response_score = next;
                }
            }
        }
        self.response_anchor = anchor;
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
        coordinates: Result<(String, [f64; COORDINATES])>, policy: &PublicLearning) -> Result<()>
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
        next.consume_increment(batch, coordinates, policy)?;
        next.last_observation_sequence = Some(batch.record_sequence);
        next.validate()?;
        *self = next;
        Ok(())
    }

    fn consume_increment(&mut self, batch: &LearningReceipt<'_>,
        coordinates: Result<(String, [f64; COORDINATES])>, policy: &PublicLearning) -> Result<()>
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
            self.observe_response_interval(batch, current, policy);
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
                let change = change_ticks(current.exact_atoms()?, previous.exact_atoms()?, tick)?;
                let observed = [duration as f64 / 1e9, change, change * change];
                if let Some(frozen) = &mut self.frozen {
                    if batch.record_sequence <= frozen.trained_through_sequence {
                        return Err("Official-Mark scoring precedes training cut".into());
                    }
                    let prediction = frozen.predict(&previous.coordinates);
                    frozen.prospective.observe(prediction, observed, batch.record_sequence)?;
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
        // some coordinate subspace containing the intercept. Cadence, a
        // resource bound only: a frozen law is refrozen once the completed
        // increments since it reach its own training rows (each refreeze at
        // least doubles the data, so the law's sampling error shrinks by at
        // least √2), at most `minimum_records` of them, or at once when more
        // coordinates become identified.
        let identified = self.moments.identified(self.coordinate_support.is_some_and(|support| support[2] == [0.0, 0.0]));
        let due = identified.as_ref().is_some_and(|(coordinates, _)| self.frozen.as_ref().is_none_or(|law| {
            let completed = law.prospective.observations.saturating_add(law.prospective.unsupported_predictions);
            completed >= law.training_rows.min(policy.minimum_records)
                || coordinates.iter().zip(&law.identified).any(|(now, before)| *now && !before)
        }));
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
                identified, coefficients, prospective: ProspectiveMoments::default(),
                renewal_rate: (self.observed_seconds > 0.0)
                    .then(|| self.realized_ticks_squared / self.observed_seconds)
                    .filter(|rate| rate.is_finite() && *rate >= 0.0) });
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
            || self.covered_increments.checked_add(self.uncovered_updates)
                .and_then(|count| count.checked_add(self.baseline_updates)) != Some(self.observed_updates)
            || self.coordinate_support.is_some() != (self.moments.rows > 0)
            || self.coordinate_support.is_some_and(|support| support.iter().any(|[lower, upper]|
                !lower.is_finite() || !upper.is_finite() || lower > upper))
            || !self.observed_seconds.is_finite() || self.observed_seconds < 0.0
            || !self.realized_ticks_squared.is_finite() || self.realized_ticks_squared < 0.0
            || !self.trade_impacts.finite()
            || self.response_score.iter().any(|value| !value.is_finite())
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
