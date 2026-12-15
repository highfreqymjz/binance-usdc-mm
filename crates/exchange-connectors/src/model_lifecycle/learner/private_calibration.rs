//! Minimal private execution calibration (final design §6.3).
//!
//! Own orders teach only what public data cannot identify: the effective
//! queue (`QueueRemovalCalibration` in the parent module, and the
//! conditional service, `service`), the outcome and delay of commands
//! (`CommandCalibration`) and the conditional price response of own fills
//! (the window-level tilt of the joint mark law, `price_tilt`). Nothing
//! here learns a trading policy, reads PnL or waits for a number of own
//! samples.
//!
//! Pieces here:
//! - `Forgetting`: the forgetting rate η of one parameter block, shared by
//!   the parameters of one statistical meaning and moved by their forward
//!   error.
//! - `Information`: the information state of one calibrated scalar,
//!   I′ = I₀ + ρ(I − I₀) + J with ρ = exp(−η Δt) at its block's η.
//! - `DecisionLabels`: what each actual decision froze (cut, chosen action,
//!   versions, endpoints, base and corrected forecasts with their window
//!   response, the tilt in force), the label its order and command facts
//!   mature, and the forward errors of both forecasts on the same matured
//!   samples. Only immature labels and sufficient statistics are kept; a
//!   matured label is consumed once and dropped.
//! - `CommandCalibration`: matured commands as competing risks, as
//!   sufficient statistics against the channel's observed response clock.
use super::*;
use mm_core::{
    control::{
        model::{
            CalibrationInformation, CommandLawBasis, CommandLawSource, ConfirmationLatencyLaw, ConfirmationLatencyPoint,
            ShareSource,
        },
        select::Choice,
    },
    input::Fact,
    joint::control::Action,
};

fn covered(state: &State) -> bool {
    state.book.invalid.is_none() && !state.public_sources.values().any(|source| source.identified_gap())
}

fn decision_floor_ns(state: &State) -> u64 {
    // No decision reviewed past its cut's Mark continuity bound
    // (`State::market_applicable_until_ns`) can still bind.
    state.model.as_ref().map_or(state.clock_ns, |_| state.clock_ns.saturating_sub(mm_core::facts::MARK_CONTINUITY_NS))
}

// ---------------------------------------------------------------- information

/// The forgetting rate of one parameter block: the shared primitive of
/// public and private blocks (`mm_core::learning::ForgettingRate`).
pub(super) use mm_core::learning::ForgettingRate as Forgetting;
use mm_core::learning::{CANDIDATES, CandidateLabel, SHARED};

/// The information state of one calibrated scalar θ (final design §12).
///
/// The prior (I₀, h₀ = I₀θ₀) is supplied by the caller; the fields here are
/// the data part, I − I₀ and h − h₀, so I′ = I₀ + ρ(I − I₀) + J and
/// h′ = h₀ + ρ(h − h₀) + h_obs hold with a prior that keeps its curvature
/// and its centre: without labels the estimate (h₀ + h)/(I₀ + I) returns to
/// θ₀ as the data part decays. With I₀ = 0 (no legal base law) the estimate
/// is the ratio of the discounted data and is kept while no label arrives.
/// ρ = exp(−η Δt) with η of the parameter block (`Forgetting`); ∂I/∂η and
/// ∂h/∂η follow the same recursion, ∂I′ = ρ(∂I − Δt I), so the block can
/// move η by this scalar's forward error.
///
/// One copy of the data part per candidate η of the block (shared, and each
/// group of its split), each discounted at its candidate's η and fed the
/// same labels; the block says which copy is published.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Information {
    copies: [InformationCopy; CANDIDATES],
    last_ns: Option<u64>,
    labels: u64,
    /// Σ J of the consumed labels (shared copy), undiscounted: with
    /// `labels`, the information one label carries on average.
    added: f64,
}

#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InformationCopy {
    information: f64,
    vector: f64,
    d_information: f64,
    d_vector: f64,
}

impl InformationCopy {
    fn estimate(&self, prior: (f64, f64)) -> Option<f64> {
        let information = prior.0 + self.information;
        (information > 0.0).then(|| (prior.1 + self.vector) / information).filter(|value| value.is_finite())
    }
}

/// One matured label of a calibrated scalar, formed at one copy's estimate:
/// its score and Fisher information there, the information and vector it
/// adds (its linearization at that estimate), and its forward loss as a
/// function of the parameter.
pub(super) struct ScalarLabel<L> {
    pub(super) score: f64,
    pub(super) fisher: f64,
    pub(super) information: f64,
    pub(super) vector: f64,
    pub(super) loss: L,
}

impl Information {
    /// Matured labels consumed (each once).
    pub(super) fn labels(&self) -> u64 {
        self.labels
    }

    /// Discount every copy to `now_ns` at its candidate's η, each after the
    /// block's projection for member `key`.
    pub(super) fn discount(&mut self, now_ns: u64, forgetting: &mut Forgetting, key: u64) {
        let elapsed = self.last_ns.filter(|last| now_ns > *last).map(|last| (now_ns - last) as f64 / 1e9);
        for (candidate, copy) in self.copies.iter_mut().enumerate() {
            forgetting.project(candidate, key, now_ns);
            if let Some(seconds) = elapsed {
                let rho = forgetting.rho(candidate, seconds);
                if rho.is_finite() {
                    copy.d_information = rho * (copy.d_information - seconds * copy.information);
                    copy.d_vector = rho * (copy.d_vector - seconds * copy.vector);
                    copy.information *= rho;
                    copy.vector *= rho;
                }
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
    }

    /// θ̂ of the copy member `key` publishes, under `prior` = (I₀, h₀); None
    /// without any information.
    pub(super) fn estimate(&self, prior: (f64, f64), forgetting: &Forgetting, key: u64) -> Option<f64> {
        self.copies[forgetting.publishing(key)].estimate(prior)
    }

    /// Whether every copy stays finite after adding (information, vector).
    pub(super) fn holds(&self, information: f64, vector: f64) -> bool {
        self.copies.iter().all(|copy| (copy.information + information).is_finite() && (copy.vector + vector).is_finite())
    }

    /// Consume one matured label at `now_ns`. `label` forms it at each
    /// copy's estimate (None: the label is outside that copy's domain and
    /// adds nothing to it); each copy scores it for its candidate η
    /// (gradient −s·∂θ̂/∂η, curvature J(∂θ̂/∂η)², backtracking on
    /// `loss(θ̂ + Δη ∂θ̂/∂η)`) and then takes its information and vector.
    ///
    /// The scalar is member `key` of its block: after the label each copy
    /// registers the mean age of its retained information and that
    /// information over what keeps it identifiable — its prior I₀, or one
    /// label's information when it has no prior.
    pub(super) fn consume<L: Fn(f64) -> f64>(
        &mut self, now_ns: u64, forgetting: &mut Forgetting, key: u64, prior: (f64, f64),
        label: impl Fn(Option<f64>) -> Option<ScalarLabel<L>>,
    ) {
        self.discount(now_ns, forgetting, key);
        let labels: [Option<ScalarLabel<L>>; CANDIDATES] = std::array::from_fn(|candidate| label(self.copies[candidate].estimate(prior)));
        let paths: [Option<(f64, f64, f64, f64)>; CANDIDATES] = std::array::from_fn(|candidate| {
            let (copy, label) = (&self.copies[candidate], labels[candidate].as_ref()?);
            let total = prior.0 + copy.information;
            if !(total > 0.0 && label.score.is_finite() && label.fisher.is_finite() && label.fisher > 0.0) {
                return None;
            }
            let estimate = (prior.1 + copy.vector) / total;
            let sensitivity = (copy.d_vector - estimate * copy.d_information) / total;
            sensitivity.is_finite().then_some((estimate, sensitivity, label.score, label.fisher))
        });
        let losses: [Option<_>; CANDIDATES] = std::array::from_fn(|candidate| {
            let (estimate, sensitivity, ..) = paths[candidate]?;
            let label = labels[candidate].as_ref()?;
            Some(move |step: f64| (label.loss)(estimate + step * sensitivity))
        });
        forgetting.learn(key, now_ns, std::array::from_fn(|candidate| {
            let (_, sensitivity, score, fisher) = paths[candidate]?;
            Some(CandidateLabel {
                gradient: -score * sensitivity,
                information: fisher * sensitivity * sensitivity,
                loss: losses[candidate].as_ref()?,
            })
        }));
        for (candidate, label) in labels.iter().enumerate() {
            let Some(label) = label.as_ref()
                .filter(|label| label.information.is_finite() && label.vector.is_finite() && label.information >= 0.0)
            else { continue };
            let copy = &mut self.copies[candidate];
            copy.information += label.information;
            copy.vector += label.vector;
            if candidate == SHARED {
                self.labels = self.labels.saturating_add(1);
                self.added += label.information;
            }
        }
        // Identifiable while the retained information exceeds the prior, or
        // without a prior one label's worth (its average, not this label's:
        // a large or small label must not move the edge).
        let required = if prior.0 > 0.0 {
            prior.0
        } else if self.labels > 0 {
            self.added / self.labels as f64
        } else {
            0.0
        };
        for (candidate, copy) in self.copies.iter().enumerate() {
            forgetting.register(candidate, key, now_ns,
                mm_core::learning::Discounted { value: copy.information, d_value: copy.d_information },
                if required > 0.0 { copy.information / required } else { 0.0 });
        }
    }

    /// Take undated matured outcomes whose records were not observed one
    /// by one (the Core's retained commands, #625), in every copy.
    pub(super) fn adjust(&mut self, information: f64, vector: f64) {
        if information > 0.0 && vector >= 0.0 {
            for copy in &mut self.copies {
                copy.information += information;
                copy.vector += vector;
            }
            self.labels = self.labels.saturating_add(information as u64);
        }
    }

    pub(super) fn published(&self, prior: (f64, f64), forgetting: &Forgetting, key: u64) -> CalibrationInformation {
        let copy = &self.copies[forgetting.publishing(key)];
        CalibrationInformation {
            prior_information: prior.0,
            prior_vector: prior.1,
            information: copy.information,
            vector: copy.vector,
            forgetting_per_second: forgetting.published_per_second(key),
            labels: self.labels,
        }
    }
}

// ---------------------------------------------------------------- outcome shares

/// The shares of an operation's answers among several outcomes (final
/// design §12): one categorical law, so its shares are never more than one
/// together. Every answer carries weight one into one denominator and into
/// the numerator of its outcome; all of them are discounted by one
/// ρ = exp(−η Δt), so each share is a ratio of the same discounted
/// denominator and the shares with the applied one sum to one.
///
/// η is the recursive prediction-error estimate of the categorical
/// likelihood (as `Information` does for one scalar): with p_k the shares
/// before an answer of outcome y and ∂p_k/∂η from the same recursion, η
/// moves by (∂p_y/∂η)/p_y over the accumulated Fisher information
/// Σ_k (∂p_k/∂η)²/p_k, projected on η ≥ 0. No prior: without an answer the
/// shares are Unknown.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OutcomeShares {
    /// One copy per candidate η of the block (`Information`).
    copies: [SharesCopy; CANDIDATES],
    last_ns: Option<u64>,
    labels: u64,
}

#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SharesCopy {
    answers: f64,
    /// Discounted answers of each non-applied outcome.
    outcomes: [f64; 2],
    d_answers: f64,
    d_outcomes: [f64; 2],
}

impl SharesCopy {
    fn shares(&self) -> Option<[f64; 2]> {
        (self.answers > 0.0).then(|| self.outcomes.map(|count| (count / self.answers).clamp(0.0, 1.0)))
            .filter(|shares| shares.iter().all(|share| share.is_finite()))
    }

    /// The forward score of an answer of `outcome` at these shares: the
    /// observed share, its η-slope and the Fisher information of the law in
    /// η. None where the answer has no finite information.
    fn label(&self, outcome: Option<usize>) -> Option<(f64, f64, f64)> {
        if !(self.answers > 0.0) {
            return None;
        }
        let shares = [
            1.0 - (self.outcomes[0] + self.outcomes[1]) / self.answers,
            self.outcomes[0] / self.answers,
            self.outcomes[1] / self.answers,
        ];
        let d = |count: f64, d_count: f64| (d_count - count / self.answers * self.d_answers) / self.answers;
        let (d1, d2) = (d(self.outcomes[0], self.d_outcomes[0]), d(self.outcomes[1], self.d_outcomes[1]));
        let sensitivity = [-d1 - d2, d1, d2];
        let observed = outcome.map_or(0, |k| k + 1);
        let fisher: f64 = (0..3).filter(|k| shares[*k] > 0.0).map(|k| sensitivity[k] * sensitivity[k] / shares[k]).sum();
        (shares[observed] > 0.0 && fisher.is_finite() && fisher > 0.0).then_some((shares[observed], sensitivity[observed], fisher))
    }
}

/// The published state of `OutcomeShares`.
#[derive(Serialize)]
pub(super) struct OutcomeSharesStatus {
    shares: Option<[f64; 2]>,
    answers: f64,
    outcomes: [f64; 2],
    forgetting_per_second: f64,
    labels: u64,
}

impl OutcomeShares {
    fn discount(&mut self, now_ns: u64, forgetting: &mut Forgetting, key: u64) {
        let elapsed = self.last_ns.filter(|last| now_ns > *last).map(|last| (now_ns - last) as f64 / 1e9);
        for (candidate, copy) in self.copies.iter_mut().enumerate() {
            forgetting.project(candidate, key, now_ns);
            if let Some(seconds) = elapsed {
                let rho = forgetting.rho(candidate, seconds);
                if rho.is_finite() {
                    copy.d_answers = rho * (copy.d_answers - seconds * copy.answers);
                    copy.answers *= rho;
                    for k in 0..2 {
                        copy.d_outcomes[k] = rho * (copy.d_outcomes[k] - seconds * copy.outcomes[k]);
                        copy.outcomes[k] *= rho;
                    }
                }
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
    }

    /// The shares of the two non-applied outcomes in the copy member `key`
    /// publishes; None without an answer.
    pub(super) fn shares(&self, forgetting: &Forgetting, key: u64) -> Option<[f64; 2]> {
        self.copies[forgetting.publishing(key)].shares()
    }

    /// One answer at `now_ns` of member `key` of the outcome block: applied
    /// (None) or outcome `Some(k)`, scored by each copy.
    pub(super) fn consume(&mut self, now_ns: u64, forgetting: &mut Forgetting, key: u64, outcome: Option<usize>) {
        self.discount(now_ns, forgetting, key);
        let labels: [Option<(f64, f64, f64)>; CANDIDATES] = std::array::from_fn(|candidate| self.copies[candidate].label(outcome));
        let losses: [Option<_>; CANDIDATES] = std::array::from_fn(|candidate| {
            let (share, slope, _) = labels[candidate]?;
            Some(move |step: f64| {
                let moved = share + step * slope;
                if moved > 0.0 { -moved.ln() } else { f64::INFINITY }
            })
        });
        forgetting.learn(key, now_ns, std::array::from_fn(|candidate| {
            let (share, slope, fisher) = labels[candidate]?;
            Some(CandidateLabel { gradient: -slope / share, information: fisher, loss: losses[candidate].as_ref()? })
        }));
        for (candidate, copy) in self.copies.iter_mut().enumerate() {
            copy.answers += 1.0;
            if let Some(k) = outcome.filter(|k| *k < 2) {
                copy.outcomes[k] += 1.0;
            }
            // Identifiable while more than one answer is retained.
            forgetting.register(candidate, key, now_ns,
                mm_core::learning::Discounted { value: copy.answers, d_value: copy.d_answers }, copy.answers);
        }
        self.labels = self.labels.saturating_add(1);
    }

    /// Undated answers whose records were not observed one by one (the
    /// Core's retained commands, #625): `answers` of them, `outcomes` of
    /// each non-applied outcome among them, in every copy.
    pub(super) fn adjust(&mut self, answers: f64, outcomes: [f64; 2]) {
        let outcomes = outcomes.map(|count| count.max(0.0));
        if answers > 0.0 && outcomes[0] + outcomes[1] <= answers {
            for copy in &mut self.copies {
                copy.answers += answers;
                copy.outcomes[0] += outcomes[0];
                copy.outcomes[1] += outcomes[1];
            }
            self.labels = self.labels.saturating_add(answers as u64);
        }
    }

    pub(super) fn status(&self, forgetting: &Forgetting, key: u64) -> OutcomeSharesStatus {
        let copy = &self.copies[forgetting.publishing(key)];
        OutcomeSharesStatus {
            shares: copy.shares(),
            answers: copy.answers,
            outcomes: copy.outcomes,
            forgetting_per_second: forgetting.published_per_second(key),
            labels: self.labels,
        }
    }
}

// ---------------------------------------------------------------- clocks

/// A delay law kept at the resolution its own sample can resolve, not as a
/// list: the local delays from a decision cut to durable socket Send,
/// the order-entry channel's round trips, and each operation's own settled
/// commands (#409 M4: sufficient statistics, no unbounded sample store).
///
/// With n the effective sample size (Σw)²/Σw² (n for equal weights) and
/// ε(n) = sqrt(ln(2/f64::EPSILON)/(2n)) (the uniform Dvoretzky–Kiefer–Wolfowitz
/// band whose miss probability is below binary64 precision), adjacent atoms
/// are merged while each merged atom holds at most ε(n)/2 of the weight, so
/// the CDF is within ε(n)/2 of the empirical one (a deterministic gap,
/// published in the command law's discretization, `gap`) and the store
/// holds O(√n) atoms. A forgetting rate discounts every weight by
/// ρ = exp(−η Δt) between insertions, as `Information` does (final design
/// §12): the current η on the elapsed time, not recomputed over history.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClockSketch {
    /// (seconds, weight) in increasing seconds; a merged atom sits at its
    /// weighted mean.
    atoms: Vec<(f64, f64)>,
    /// Σw and Σw² of the inserted samples, discounted.
    total: f64,
    square: f64,
    /// Samples inserted, undiscounted.
    count: u64,
}

impl ClockSketch {
    fn band(effective: f64) -> f64 {
        if !(effective >= 1.0) {
            return 1.0;
        }
        ((2.0 / f64::EPSILON).ln() / (2.0 * effective)).sqrt().min(1.0)
    }

    fn effective(&self) -> f64 {
        if self.square > 0.0 { self.total * self.total / self.square } else { 0.0 }
    }

    /// sup |CDF of the atoms − empirical CDF of the samples|, as a share of
    /// the total weight; zero when nothing was merged away.
    fn gap(&self) -> f64 {
        if self.is_empty() { 0.0 } else { Self::band(self.effective()) / 2.0 }
    }

    /// Exponential forgetting may underflow to zero across a long gap.
    fn discount(&mut self, rho: f64) {
        if !(0.0..1.0).contains(&rho) {
            return;
        }
        for atom in &mut self.atoms {
            atom.1 *= rho;
        }
        self.total *= rho;
        self.square *= rho * rho;
        self.atoms.retain(|atom| atom.1 > 0.0);
        if self.atoms.is_empty() {
            self.total = 0.0;
            self.square = 0.0;
        }
        if self.atoms.capacity() > self.atoms.len().saturating_mul(2) {
            self.atoms.shrink_to_fit();
        }
    }

    fn insert(&mut self, seconds: f64) {
        if !(seconds.is_finite() && seconds >= 0.0) {
            return;
        }
        let at = self.atoms.partition_point(|atom| atom.0 <= seconds);
        self.atoms.insert(at, (seconds, 1.0));
        self.total += 1.0;
        self.square += 1.0;
        self.count = self.count.saturating_add(1);
        let limit = Self::band(self.effective()) * self.total / 2.0;
        // One merge pass: each neighbour pair whose mass stays within the
        // resolution becomes one atom.
        self.atoms.dedup_by(|next, last| {
            let sum = last.1 + next.1;
            if sum > limit { return false; }
            last.0 = (last.0 * last.1 + next.0 * next.1) / sum;
            last.1 = sum;
            true
        });
    }

    fn is_empty(&self) -> bool {
        self.atoms.is_empty()
    }

    /// The predictive survival of the next draw, S₀(t) = (1 + #{x > t})/(m + 1):
    /// for exchangeable draws the next exceeds the j-th smallest of m with
    /// probability (m − j + 1)/(m + 1) exactly, whatever their law (the mass
    /// 1/(m + 1) beyond every sample is that rule, not a smoothing term).
    /// Read on the atoms, within `gap` of the count over the samples.
    fn survival(&self, seconds: f64) -> f64 {
        let beyond: f64 = self.atoms[self.atoms.partition_point(|atom| atom.0 <= seconds)..]
            .iter().map(|atom| atom.1).sum();
        (1.0 + beyond) / (self.total + 1.0)
    }
}

/// An operation's matured decision commands: the settlement times of the
/// answered ones, how many were answered directly, and the weight of all matured
/// ones (an unanswered one, which the Core's construction does not produce
/// for a sent command, would leave its weight unresolved in R), each
/// discounted at the operation's answer-clock η.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnClock {
    /// One copy per candidate η of the clock block (`Information`).
    resolved: [ClockSketch; CANDIDATES],
    /// Σρ over matured commands, with ∂/∂η: the clock block's member.
    matured: [mm_core::learning::Discounted; CANDIDATES],
    count: u64,
    timed: u64,
    latest_ns: u64,
}

impl OwnClock {
    fn insert(&mut self, at_ns: u64, forgetting: &mut Forgetting, key: u64, resolved: Option<f64>, direct: bool) {
        let elapsed = at_ns.saturating_sub(self.latest_ns) as f64 / 1e9;
        for candidate in 0..CANDIDATES {
            forgetting.project(candidate, key, at_ns);
            let rho = if self.count == 0 { 1.0 } else { forgetting.rho(candidate, elapsed) };
            self.resolved[candidate].discount(rho);
            if self.count > 0 {
                self.matured[candidate].discount(rho, elapsed);
            }
            self.matured[candidate].add(1.0);
            forgetting.register(candidate, key, at_ns, self.matured[candidate], self.matured[candidate].value);
            if let Some(seconds) = resolved {
                self.resolved[candidate].insert(seconds);
            }
        }
        self.latest_ns = self.latest_ns.max(at_ns);
        self.count = self.count.saturating_add(1);
        if direct {
            self.timed = self.timed.saturating_add(1);
        }
    }
}

// ---------------------------------------------------------------- commands

/// Outcome and delay of own commands (final design §6: the conditional
/// survival / competing-risk law of matured commands).
///
/// Resolution clock. R(s) is the probability that a command of the
/// operation is settled within s of its decision cut: answered by the
/// venue within the request timeout T (the actual HTTP timeout of the
/// order-entry client), or, past it, settled by a query of the order by
/// its identity (final design §3 命令, final design "Binance 连接": 已发未决命令先按
/// 身份查证). An abandoned observation keeps
/// unresolved mass in R. The unknown obligation is carried until settled.
///
/// Base law (final design §6, cold start): the observed response clock of
/// other real requests on the same order-entry channel, here the round
/// trips of the periodic server-time request the clock monitor sends
/// through the same REST client, at their measured monotonic precision
/// (`AuthorityObservation::request_started_ns`), with predictive survival
/// S₀ (`ChannelClock::survival`) on [0, T]: a round trip longer than T
/// would have timed out, and the predictive mass beyond the last sample is
/// the mass not answered by T. It is a labelled structural hypothesis: "a
/// command's answer clock, from durable socket Send, is distributed as
/// those round trips". The requests share the order requests' host name
/// and HTTP connection pool (`rest::Client::request` on the write driver's
/// client); they are public reads that count against the IP request weight
/// only and do not pass the order gateway and matching path. No request is
/// sent to obtain it; without any such round trip, or without T, the base
/// law is missing and reported so. The base law of the query branch: the
/// query is sent at T and answered on the same channel clock (a read on the
/// same client); one not answered by its own timeout is queried again. The
/// rounds are unrolled while their remaining mass, at the base law's
/// weight, exceeds one grid step; the rest is in the discretization.
///
/// Calibration of the base law: proportional hazards on the operation's
/// own matured commands, intensity R·λ₀(t) with t from Send. A command not
/// answered directly is censored at T (or where it was given up). With
/// Λ₀ = −ln S₀, an answer at t contributes ln R − RΛ₀(t) and a censored
/// one −RΛ₀(t); a Gamma prior on R is conjugate,
/// R̂ = (h₀ + answers)/(I₀ + ΣΛ₀), and under the base law Λ₀(T) has mean 1
/// whatever S₀ is, so the prior (I₀, h₀) = (1, 1) is one answer at the
/// base law. The decision-to-Send delay is measured as L and shifts the
/// resulting answer clock from the cut. Before the first measured send, the
/// base law remains at Send (CommandLawBasis.local_samples = 0).
///
/// Replacement by own commands (final design §6: calibrated and step by
/// step replaced): the operation's own matured commands give the empirical
/// clocks R̂(s) = Σ w_i 1{r_i ≤ s}/Σ w_i, r_i the seconds from the cut to the
/// command's settlement (its direct answer, or the record that settled it),
/// and the direct-answer part likewise, with weights w_i = exp(−η(t − t_i))
/// at the forgetting rate η of the operation's own clock calibration. The
/// published clock is the posterior mean of a Dirichlet process centred on
/// the base law with concentration one (the base law counts as one
/// command, the same unit-information convention as every prior here):
/// (G + N·R̂)/(1 + N), N = Σ w_i. The base law's weight falls as 1/(1 + N),
/// so the law converges to the operation's own clock.
///
/// Outcome: which outcome (applied, rejected, the order terminated by an
/// amendment) is a share among the settled commands, the same at every
/// time and on either branch (a model assumption the status states),
/// F_c = p_c·R. No public observation gives the shares a base law: before
/// an operation's first answer they are Unknown, no outcome incidence is
/// published, and only the bare clocks are, with
/// `CommandLawBasis::outcome_share_known` false (final design §6: the base
/// law gives the response clock only; the outcome keeps the support of the
/// venue's rules).
///
/// An outcome proof settles the resolution clock at receipt, even when it
/// also provides an earlier bound on effect time. Only a direct write
/// response can supply an observed order-entry round trip.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CommandCalibration {
    /// Post, Cancel, Amend: the answer clock's ratio against the base law.
    hazard: [Information; 3],
    /// Answer shares: Post rejected, Cancel rejected, and the amendments'
    /// one categorical law over amended, terminated the order (0) and
    /// rejected (1).
    post_rejection: Information,
    /// Sent Posts the Core gave up without a definitive answer. The Core
    /// gives up only commands never sent (Waiting, Prepared): a sent one is
    /// carried as Unknown until a query settles it (final design §3 命令,
    /// final design "Binance 连接"), so the answered Posts are every sent Post and their share is
    /// the share of a new Post. One such record would break that, and the
    /// rejection share is then Unknown (its outcome is not observed).
    posts_unanswered_after_attempt: u64,
    cancel_rejection: Information,
    amend_outcomes: OutcomeShares,
    /// The answered Posts and amendments the shares have consumed, each
    /// once: by its own record, or undated from the Core's retained
    /// commands (`reconcile`). The counts are saved with the shares; the
    /// statistics' `CommandOutcomes` are recounted from the Core at each
    /// formation and so cannot tell what the shares already hold.
    consumed: CommandOutcomes,
    /// The observed round trips of the order-entry channel (one per clock
    /// check), undiscounted.
    channel: ClockSketch,
    /// The request timeout of the order-entry client (the clock checks run
    /// on the same client and state it with each round trip,
    /// `AccountingTimePolicy::timeout_ms`): an answer comes within it or not
    /// at all.
    #[serde(deserialize_with = "Option::deserialize")]
    request_timeout_ns: Option<u64>,
    local: ClockSketch,
    /// Post, Cancel, Amend: the matured decision commands.
    own: [OwnClock; 3],
    /// Cancels the venue refused with the order left in the book (status
    /// Rejected), and Cancels the Core gave up (Abandoned): the evidence
    /// against `ShareSource::StructuralNoCancelRefusal`.
    cancel_refusals: u64,
    cancel_abandoned: u64,
    /// Posts the venue refused for a reason other than crossing: the
    /// evidence against `ShareSource::StructuralNoPostRefusal`.
    post_refusals: u64,
    hazard_forward: [HazardForward; 3],
    /// η of the answer clocks of the three operations (the hazard ratios
    /// and the operations' own clocks): one effect/ACK clock block.
    /// The clocks and the outcome shares are two of the four private
    /// calibrations the design lists separately (§6.3: command results;
    /// effect/ACK clocks): a time-to-answer law and a categorical outcome
    /// law with different losses (proportional-hazards log likelihood;
    /// categorical log score), so they are two blocks of statistical
    /// meaning, not one block split for convenience.
    clock_forgetting: Forgetting,
    /// η of the answer shares (Post and Cancel rejection, the amendments'
    /// outcomes): one command outcome block.
    outcome_forgetting: Forgetting,
    /// Post, Cancel, Amend: the matured commands not yet behind the
    /// installed law's formation, (command clock ns, age in s at the answer
    /// or the censoring, outcome 0 applied / 1 terminated / 2 rejected or
    /// None censored): the prospective samples of the phase selection
    /// (`select_phases`). Each formation drops those the installed law has
    /// already seen.
    prospective: [Vec<(u64, f64, Option<usize>)>; 3],
    #[serde(skip)]
    phase_prefix: Option<[usize; 3]>,
    #[serde(skip)]
    phase_budget: usize,
    phase_unscored: u64,
    /// The command clock of the latest matured command consumed.
    latest_ns: u64,
    /// Post, Cancel, Amend: the phase count in force and, per other count,
    /// its accumulated log score gain over it (`ScoreGain`), sample by
    /// sample as each formation scored the commands matured under the law
    /// then in force; cleared when the count in force changes.
    phase_gains: [(usize, BTreeMap<usize, mm_core::control::model::ScoreGain>); 3],
}

/// One answer at the base law.
const HAZARD_PRIOR: (f64, f64) = (1.0, 1.0);

const CHANNEL_HYPOTHESIS: &str = concat!(
    "a command's answer clock, from durable socket Send, is distributed as the observed round trips of the ",
    "periodic GET /fapi/v1/time on the same REST client; the outcome mass is not given by it and keeps the support ",
    "of the venue's rules",
);
const CANCEL_STRUCTURAL_HYPOTHESIS: &str = concat!(
    "before the first answered Cancel, on a healthy channel with the request admitted, the venue refuses a Cancel ",
    "with share zero: of the venue's error codes only -1003/-1015 (rate limits, excluded by the request budget's ",
    "admission) and -1021/-1102/-1111 (defects of the request) refuse with the order left in the book ",
    "(outcome::BINANCE_REQUEST_REFUSED); -2011/-2013 are terminal; every other code leaves the command unknown, ",
    "and no decision is made until a query settles it; ends with the first refused Cancel observed",
);
const POST_STRUCTURAL_HYPOTHESIS: &str = concat!(
    "before the first residual Post refusal, on a healthy channel with the request admitted, the venue refuses a ",
    "post-only Post only by crossing (-5022), and the generator resolves crossing at the order's arrival against the ",
    "economic BBO, so the residual rejection share is zero: -1003/-1015 are excluded by the request budget's admission, ",
    "-1021/-1102/-1111/-1116/-1117 are defects of the request, the price/quantity/notional filters and the price band ",
    "are checked before Send, -2018/-2019 by the funded margin lattice, -2025 by at most one own order a side; ",
    "-2010/-4400 and any other refusal end the hypothesis, as does a Post given up after Send",
);
/// Whether a rejected Post's receipt is a crossing refusal: the venue's
/// post-only rule, which the generator resolves at arrival, not a share.
pub(super) fn crossing_refusal(rule: Option<&str>) -> bool {
    rule == Some("binance:-5022")
}
/// What the window labels a step ended by an own command rest on (final
/// design §1 the learner cancel censoring).
const OWN_ACTION_CENSORING: &str = concat!(
    "a step whose exposure an own command ended before its endpoint is cut at that command's effect, not its ",
    "send (truncated_by_own_action; unordered_command_effect when the effect cannot be ordered against the step, ",
    "awaiting_command_effect while it is pending), and is not scored as a whole step. It is scored on what it showed ",
    "up to the effect (own_action_censored): a fill, F_t > 0 at the effect's upper bound; none, F_t = 0 at its lower ",
    "bound, P(F_t > 0) from the forecast's traced probability column; a fill is in the step when its transaction time ",
    "lies inside (decision, effect upper bound], and a fill that cannot be placed is not scored (unattributed). Each ",
    "score is read at the bound its outcome implies, so the scores favour the forecast by as much as the effect's ",
    "uncertainty allows (reported). The whole-step calibrations rest on the steps the policy left to their endpoint; ",
    "that is unbiased only if, given the frozen forecast state, the own cancellation is ignorable for the ",
    "potential fill. The data cannot identify this: a deterministic cancel leaves no support for the continued ",
    "exposure it ended, so the counterfactual of keeping the order is not estimated",
);
const OUTCOME_HYPOTHESIS: &str =
    "the answer's outcome (applied, rejected, terminated) has the same share at every answer time";

/// What "the same order-entry channel" rests on, and what it does not.
const CHANNEL_SHARED: &str = "host name fapi.binance.com and the HTTP connection pool of the write driver's REST client";
const CHANNEL_NOT_SHARED: &str = concat!(
    "the request is a public read: it counts against the IP request weight only (orders also against the order ",
    "count limits) and does not pass the order gateway and matching path; the hazard ratio measures that difference",
);
const CHANNEL_CLOCK: &str = concat!(
    "a round trip bounds the effect from above only: the law is the law of 'proven effective by t'; the one-way ",
    "effect time is represented separately by the venue's effective-time interval when available",
);

/// The base law against each operation's own matured commands, on the same
/// samples: Σ Λ₀(t) (its mean is 1 when the hypothesis holds) and the log
/// likelihood of the calibrated ratio held before each sample minus that of
/// the base law.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HazardForward {
    labels: u64,
    base_cumulative_hazard: f64,
    log_likelihood_gain: f64,
    /// Matured timed commands while no channel round trip was held.
    without_base: u64,
}

fn bernoulli_score(estimate: Option<f64>, outcome: bool) -> (f64, f64) {
    match estimate.filter(|share| *share > 0.0 && *share < 1.0) {
        Some(share) => {
            let variance = share * (1.0 - share);
            ((f64::from(u8::from(outcome)) - share) / variance, 1.0 / variance)
        }
        // On the boundary the share has no finite information: the label
        // still enters the share, not the forgetting rate.
        None => (0.0, 0.0),
    }
}

fn bernoulli(share: &mut Information, forgetting: &mut Forgetting, key: u64, now_ns: u64, outcome: bool) {
    share.consume(now_ns, forgetting, key, (0.0, 0.0), |estimate| {
        let (score, fisher) = bernoulli_score(estimate, outcome);
        Some(ScalarLabel { score, fisher, information: 1.0, vector: f64::from(u8::from(outcome)), loss: move |share: f64| {
            let probability = if outcome { share } else { 1.0 - share };
            if probability > 0.0 { -probability.ln() } else { f64::INFINITY }
        } })
    });
}

/// The resolution clock of one operation and its discretization.
struct AnswerClock {
    resolved: Vec<ConfirmationLatencyPoint>,
    /// `ConfirmationLatencyLaw::answered_tail_seconds`.
    tail_seconds: Option<f64>,
    /// (thinning, resolution) of `resolved` (`ConfirmationLatencyLaw`).
    discretization: (f64, f64),
}

/// A piece of an answer law's mass: `mass` of answers by `seconds`, of
/// mean time `mean` and variance `variance` (a sample is one at its own
/// time, with no variance).
#[derive(Debug, Clone, Copy)]
struct Atom {
    seconds: f64,
    mean: f64,
    variance: f64,
    mass: f64,
}

impl Atom {
    fn sample(seconds: f64, mass: f64) -> Self {
        Self { seconds, mean: seconds, variance: 0.0, mass }
    }
}

/// A step law from its pieces, thinned: a point is kept once the law has
/// risen by `step` since the last kept one, and the last step always.
/// Returns the points and the largest rise skipped between two kept points
/// (sup |published − law|, the law being monotone). Each kept point
/// carries the mean and the variance of the answer time within the mass it
/// adds, from every piece in it (all of them, the skipped ones too): the
/// mean of the pieces' means, and by the law of total variance the mean of
/// their variances plus the variance of their means, each at its mass.
/// The sums are taken about the first piece's mean, so the variance does
/// not cancel against the square of a large time.
fn thin(
    atoms: impl Iterator<Item = Atom>, step: f64, admit: fn(usize) -> Result<()>,
) -> Result<(Vec<ConfirmationLatencyPoint>, f64)> {
    let mut atoms = atoms.peekable();
    let mut points: Vec<ConfirmationLatencyPoint> = Vec::new();
    let (mut cumulative, mut held, mut thinning) = (0.0_f64, 0.0_f64, 0.0_f64);
    // Of the pieces since the last kept point, about `origin`: their mass,
    // Σ m (c − origin) and Σ m (s² + (c − origin)²).
    let (mut origin, mut mass, mut first, mut second) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    while let Some(seconds) = atoms.peek().map(|atom| atom.seconds) {
        // The law just before this time, then at it.
        let left = cumulative;
        while let Some(atom) = atoms.next_if(|atom| atom.seconds == seconds) {
            if atom.mass > 0.0 {
                if mass == 0.0 {
                    origin = atom.mean;
                }
                let apart = atom.mean - origin;
                mass += atom.mass;
                first += atom.mass * apart;
                second += atom.mass * (atom.variance + apart * apart);
            }
            cumulative += atom.mass;
        }
        let value = cumulative.min(1.0);
        if value - held >= step || atoms.peek().is_none() {
            thinning = thinning.max(left.min(1.0) - held);
            let (mean_seconds, variance) = if mass > 0.0 {
                let apart = first / mass;
                // Within the support [0, seconds] whatever the rounding.
                let mean = (origin + apart).clamp(0.0, seconds);
                (mean, (second / mass - apart * apart).clamp(0.0, mean * (seconds - mean)))
            } else {
                (seconds, 0.0)
            };
            if points.len() == points.capacity() {
                let extra = points.len().max(1);
                admit(extra.saturating_mul(std::mem::size_of::<ConfirmationLatencyPoint>()))?;
                points.try_reserve_exact(extra).map_err(|e| e.to_string())?;
            }
            points.push(ConfirmationLatencyPoint { seconds, point: value, mean_seconds, variance });
            held = value;
            (mass, first, second) = (0.0, 0.0, 0.0);
        }
    }
    Ok((points, thinning))
}

/// Only the prefix copied into this solve was examined. Later command
/// outcomes can have the same timestamp, so a time watermark is insufficient.
pub(in crate::model_lifecycle) struct PhaseProgress {
    unscored: u64,
    prefix: [usize; 3],
    remaining: [Vec<(u64, f64, Option<usize>)>; 3],
    gains: [(usize, BTreeMap<usize, mm_core::control::model::ScoreGain>); 3],
}

impl CommandCalibration {
    const SAMPLE_BYTES: usize = std::mem::size_of::<(u64, f64, Option<usize>)>();

    fn sample_capacity(&self) -> usize {
        self.prospective.iter().map(Vec::capacity).sum()
    }

    // Only the optional comparison of phase counts is interrupted. The
    // timing and outcome statistics consume every observation independently.
    fn interrupt_scoring(&mut self) {
        for samples in &mut self.prospective {
            self.phase_unscored = self.phase_unscored.saturating_add(samples.len() as u64);
            *samples = Vec::new();
        }
        self.phase_gains = Default::default();
    }

    pub(super) fn phase_budget(&mut self, bytes: usize) {
        self.phase_budget = bytes / Self::SAMPLE_BYTES;
        if self.sample_capacity() > self.phase_budget {
            for samples in &mut self.prospective { samples.shrink_to_fit(); }
            if self.sample_capacity() > self.phase_budget { self.interrupt_scoring(); }
        }
    }

    fn queue_sample(&mut self, operation: usize, sample: (u64, f64, Option<usize>)) {
        if self.phase_budget == 0 {
            self.phase_unscored = self.phase_unscored.saturating_add(1);
            return;
        }
        if self.prospective[operation].len() == self.prospective[operation].capacity() {
            if self.sample_capacity() >= self.phase_budget {
                for samples in &mut self.prospective { samples.shrink_to_fit(); }
                if self.sample_capacity() >= self.phase_budget { self.interrupt_scoring(); }
            }
            let room = self.phase_budget - self.sample_capacity();
            let samples = &mut self.prospective[operation];
            if samples.try_reserve_exact(room.min(samples.len().max(1))).is_err() {
                self.interrupt_scoring();
                self.phase_unscored = self.phase_unscored.saturating_add(1);
                return;
            }
        }
        self.prospective[operation].push(sample);
    }

    pub(super) fn take_phase_progress(&mut self) -> Option<PhaseProgress> {
        Some(PhaseProgress {
            unscored: self.phase_unscored,
            prefix: self.phase_prefix.take()?,
            remaining: std::mem::take(&mut self.prospective),
            gains: std::mem::take(&mut self.phase_gains),
        })
    }

    pub(super) fn apply_phase_progress(&mut self, progress: PhaseProgress) -> mm_core::Result<()> {
        // A budget contraction can interrupt the entire scoring cohort
        // while this solve is running. Never splice it into a newer cohort.
        if progress.unscored != self.phase_unscored { return Ok(()); }
        for i in 0..3 {
            if progress.prefix[i] > self.prospective[i].len()
                || progress.remaining[i].len() > progress.prefix[i]
            {
                return Err("command phase feedback lost its observation prefix".into());
            }
        }
        for (i, pending) in self.prospective.iter_mut().enumerate() {
            let remaining = &progress.remaining[i];
            pending[..remaining.len()].copy_from_slice(remaining);
            pending.drain(remaining.len()..progress.prefix[i]);
            if pending.capacity() > pending.len().saturating_mul(2) {
                pending.shrink_to_fit();
            }
        }
        self.phase_gains = progress.gains;
        Ok(())
    }

    /// One committed record: a real request on the order-entry channel
    /// whose producer measured when it was sent gives one round trip.
    pub(super) fn observe_channel(&mut self, event: &Event) {
        let Event::AuthorityObservation(observation) = event else { return };
        if observation.request_started_ns.is_some()
            && let Some(policy) = observation.accounting_time_policy
        {
            self.request_timeout_ns = policy.timeout_ms.checked_mul(1_000_000);
        }
        let Some(elapsed) = observation.request_started_ns.and_then(|started| observation.receive_ns.checked_sub(started))
        else { return };
        self.channel.insert(elapsed as f64 / 1e9);
    }

    /// The hazard ratio of an estimate; one (the base law) without one.
    fn ratio_of(estimate: Option<f64>) -> f64 {
        estimate.filter(|ratio| *ratio > 0.0).unwrap_or(1.0)
    }

    /// `operation`'s published hazard ratio (member `operation` of the
    /// clock block).
    fn ratio(&self, operation: usize) -> f64 {
        Self::ratio_of(self.hazard[operation].estimate(HAZARD_PRIOR, &self.clock_forgetting, operation as u64))
    }

    pub(super) fn timed(&self, operation: usize) -> u64 {
        self.own[operation].timed
    }

    fn source(&self, operation: usize) -> CommandLawSource {
        match (self.channel.is_empty() || self.request_timeout_ns.is_none(), self.own[operation].count == 0) {
            (true, _) => CommandLawSource::Missing,
            (false, true) => CommandLawSource::ChannelResponseClock,
            (false, false) => CommandLawSource::CalibratedChannelResponseClock,
        }
    }

    /// The venue answered a sent Post (accepted, or refused for a reason
    /// other than crossing: `rejected`; a crossing refusal is the applied
    /// branch meeting a moved book, which the generator resolves itself).
    pub(super) fn post_answered(&mut self, now_ns: u64, rejected: bool) {
        self.post_refusals = self.post_refusals.saturating_add(u64::from(rejected));
        bernoulli(&mut self.post_rejection, &mut self.outcome_forgetting, 0, now_ns, rejected);
        self.consumed.posts = self.consumed.posts.saturating_add(1);
        self.consumed.post_rejections = self.consumed.post_rejections.saturating_add(u64::from(rejected));
    }

    /// The venue answered a sent amendment (amended, terminated or rejected).
    pub(super) fn amend_answered(&mut self, now_ns: u64, terminated: bool, rejected: bool) {
        let outcome = if rejected { Some(1) } else if terminated { Some(0) } else { None };
        self.amend_outcomes.consume(now_ns, &mut self.outcome_forgetting, 2, outcome);
        self.consumed.amends = self.consumed.amends.saturating_add(1);
        self.consumed.amend_terminations = self.consumed.amend_terminations.saturating_add(u64::from(outcome == Some(0)));
        self.consumed.amend_rejections = self.consumed.amend_rejections.saturating_add(u64::from(outcome == Some(1)));
    }

    /// `outcomes` are the answered commands the statistics hold after a
    /// reconciliation with the Core's retained commands (#625). What they
    /// hold beyond the outcomes these shares have consumed enters undated,
    /// once: the consumed counts are saved with the shares, so a restored
    /// formation that recounts the same commands adds nothing again.
    pub(super) fn reconcile(&mut self, outcomes: &CommandOutcomes) {
        let beyond = |held: u64, consumed: &mut u64| {
            let more = held.saturating_sub(*consumed);
            *consumed = (*consumed).max(held);
            more as f64
        };
        let posts = beyond(outcomes.posts, &mut self.consumed.posts);
        let rejections = beyond(outcomes.post_rejections, &mut self.consumed.post_rejections);
        self.post_rejection.adjust(posts, rejections.min(posts));
        let amends = beyond(outcomes.amends, &mut self.consumed.amends);
        let terminations = beyond(outcomes.amend_terminations, &mut self.consumed.amend_terminations);
        let rejections = beyond(outcomes.amend_rejections, &mut self.consumed.amend_rejections);
        // One adjustment of the one categorical law: both numerators with
        // their denominator. Recounts that disagree with that (more outcomes
        // than answers beyond what was consumed) add nothing.
        self.amend_outcomes.adjust(amends, [terminations, rejections]);
    }

    /// One "command" record of a matured decision command
    /// (`mm_core::learning::execution_increments`). A later revision of the
    /// venue's effect time ("command_effect_time") is not taken: the answer
    /// already proved the effect by its own time, and a revision only moves
    /// a proof earlier after its label was consumed once.
    pub(super) fn consume(&mut self, operation: usize, record: &serde_json::Value) {
        let (Some(decided), Some(attempted)) =
            (record["certificate"]["checked_ns"].as_u64(), record["attempted_ns"].as_u64()) else { return };
        let seconds = |ns: u64| ns as f64 / 1e9;
        let at_ns = record["clock_ns"].as_u64().unwrap_or(0);
        let answer = match record["status"].as_str() {
            Some("Confirmed" | "Rejected") => true,
            Some("Abandoned") => false,
            _ => return,
        };
        if operation == 0 && !answer {
            self.posts_unanswered_after_attempt = self.posts_unanswered_after_attempt.saturating_add(1);
        }
        if operation == 1 && answer {
            bernoulli(&mut self.cancel_rejection, &mut self.outcome_forgetting, 1, at_ns, record["status"].as_str() == Some("Rejected"));
        }
        if operation == 1 {
            match record["status"].as_str() {
                Some("Rejected") => self.cancel_refusals = self.cancel_refusals.saturating_add(1),
                Some("Abandoned") => self.cancel_abandoned = self.cancel_abandoned.saturating_add(1),
                _ => {}
            }
        }
        let Some(sent) = record["sent_ns"].as_u64().filter(|&sent| decided <= attempted && attempted <= sent) else {
            return;
        };
        let follow_up_ns = record["confirmation_receive_ns"].as_u64()
            .filter(|_| answer)
            .unwrap_or(at_ns);
        let Some(follow_up) = follow_up_ns.checked_sub(sent).map(seconds) else { return };
        let local_ns = sent - decided;
        self.local.insert(seconds(local_ns));
        // A terminal private observation can stop tracking the write before
        // the HTTP result is observed. Its elapsed time censors that clock.
        let timeout = self.request_timeout_ns.map(seconds);
        let direct = record["direct_response_receive_ns"].as_u64()
            .filter(|_| answer)
            .and_then(|received| received.checked_sub(sent))
            .map(seconds)
            .filter(|delay| timeout.is_none_or(|timeout| *delay <= timeout));
        let local_seconds = seconds(local_ns);
        let outcome = match record["status"].as_str() {
            Some("Rejected") => Some(2),
            Some("Confirmed") if operation == 2 && record["receipt"]["outcome"].as_str() == Some("amend_cancelled") => Some(1),
            Some("Confirmed") => Some(0),
            _ => None,
        };
        self.queue_sample(operation, (at_ns, local_seconds + follow_up, outcome));
        self.latest_ns = self.latest_ns.max(at_ns);
        // The own clocks are members 3..6 of the clock block (the hazard
        // ratios are 0..3).
        self.own[operation].insert(
            at_ns, &mut self.clock_forgetting, 3 + operation as u64, answer.then_some(local_seconds + follow_up), direct.is_some(),
        );
        let exposure = direct.unwrap_or_else(|| timeout.map_or(follow_up, |timeout| follow_up.min(timeout)));
        if self.channel.is_empty() {
            self.hazard_forward[operation].without_base = self.hazard_forward[operation].without_base.saturating_add(1);
            return;
        }
        let answer = f64::from(u8::from(direct.is_some()));
        // One label of the ratio, scored before it is taken.
        let cumulative = -self.channel.survival(exposure).ln();
        let ratio = self.ratio(operation);
        let forward = &mut self.hazard_forward[operation];
        forward.labels = forward.labels.saturating_add(1);
        forward.base_cumulative_hazard += cumulative;
        forward.log_likelihood_gain += answer * ratio.ln() - (ratio - 1.0) * cumulative;
        self.hazard[operation].consume(at_ns, &mut self.clock_forgetting, operation as u64, HAZARD_PRIOR, |estimate| {
            let ratio = Self::ratio_of(estimate);
            Some(ScalarLabel {
                score: answer / ratio - cumulative, fisher: cumulative / ratio, information: cumulative, vector: answer,
                // The proportional-hazards log likelihood of this label: a ln R − RΛ₀.
                loss: move |rate: f64| if rate > 0.0 { rate * cumulative - answer * rate.ln() } else { f64::INFINITY },
            })
        });
    }

    /// Identity of the command law's inputs: the matured commands per
    /// operation and the clocks' sample counts. The outcome shares move
    /// with `CommandOutcomes`, which the caller holds.
    pub(super) fn inputs(&self) -> [u64; 5] {
        [
            self.own[0].count, self.own[1].count, self.own[2].count,
            self.channel.count, self.local.count,
        ]
    }

    pub(super) fn own_samples(&self, operation: usize) -> u64 {
        self.own[operation].count
    }

    /// The rejection share and, for an amendment, the termination share
    /// among the answers of `operation`: None (Unknown) before its first
    /// answer. Their sum is at most one by construction (each a share of
    /// one law); a sum above one (binary64 rounding only) is not published.
    fn shares(&self, operation: usize) -> (Option<f64>, Option<f64>) {
        let known = |share: &Information, key: u64| {
            share.estimate((0.0, 0.0), &self.outcome_forgetting, key).map(|value| value.clamp(0.0, 1.0))
        };
        let (rejection, termination) = match operation {
            0 => (known(&self.post_rejection, 0)
                .or(self.structural_no_post_refusal().then_some(0.0))
                .filter(|_| self.posts_unanswered_after_attempt == 0), Some(0.0)),
            1 => (known(&self.cancel_rejection, 1).or(self.structural_no_cancel_refusal().then_some(0.0)), Some(0.0)),
            _ => match self.amend_outcomes.shares(&self.outcome_forgetting, 2) {
                Some([termination, rejection]) => (Some(rejection), Some(termination)),
                None => (None, None),
            },
        };
        match rejection.zip(termination) {
            Some((rejection, termination)) if rejection + termination > 1.0 => (None, None),
            _ => (rejection, termination),
        }
    }

    /// Whether the Cancel's rejection share is the structural zero
    /// (`ShareSource::StructuralNoCancelRefusal`): no answered Cancel yet and
    /// no refused one ever observed.
    fn structural_no_cancel_refusal(&self) -> bool {
        self.cancel_refusals == 0 && self.cancel_rejection.estimate((0.0, 0.0), &self.outcome_forgetting, 1).is_none()
    }

    /// Whether the Post's residual rejection share is the structural zero
    /// (`ShareSource::StructuralNoPostRefusal`): no answered Post yet, none
    /// refused for a reason other than crossing, none given up after Send.
    fn structural_no_post_refusal(&self) -> bool {
        self.post_refusals == 0 && self.posts_unanswered_after_attempt == 0
            && self.post_rejection.estimate((0.0, 0.0), &self.outcome_forgetting, 0).is_none()
    }

    fn rejection_source(&self, operation: usize, rejection: Option<f64>) -> ShareSource {
        match rejection {
            None => ShareSource::Unknown,
            Some(_) if operation == 0 && self.structural_no_post_refusal() => ShareSource::StructuralNoPostRefusal,
            Some(_) if operation == 1 && self.structural_no_cancel_refusal() => ShareSource::StructuralNoCancelRefusal,
            Some(_) => ShareSource::OwnAnswers,
        }
    }

    /// The resolution clock R of `operation` from the decision cut (see the
    /// type's description) exactly as a step function, then thinned to the resolution of the m + n samples
    /// behind it: a point is kept once the law has risen by 1/⌈√(m + n)⌉
    /// since the last kept one, and the last step is always kept. Each
    /// discretization is sup |published − law|: the largest rise skipped
    /// between two kept points (the law is monotone, so that is its left
    /// limit at the next kept point less the held value), plus, carried by
    /// the base law's weight 1/(1 + N), the local delay sketch's gap ε_l/2
    /// and, for R, the base law's query rounds not unrolled (their mass is
    /// below one grid step). Empty without a base law. Merge one ordered
    /// channel stream per local delay and round with the own clock.
    fn clock(&self, operation: usize) -> Result<AnswerClock> {
        let empty = || AnswerClock {
            resolved: Vec::new(), tail_seconds: None, discretization: (0.0, 0.0),
        };
        let Some(timeout) = self.request_timeout_ns.map(|ns| ns as f64 / 1e9).filter(|seconds| *seconds > 0.0) else {
            return Ok(empty());
        };
        if self.channel.is_empty() {
            return Ok(empty());
        }
        let ratio = self.ratio(operation);
        let own = &self.own[operation];
        // The copies the clock block publishes for this operation's own
        // clock (member 3 + operation).
        let copy = self.clock_forgetting.publishing(3 + operation as u64);
        let own_resolved = &own.resolved[copy];
        let base_weight = 1.0 / (1.0 + own.matured[copy].value);
        let levels = (self.channel.count.saturating_add(own.count) as f64).sqrt().ceil().max(1.0);
        let step = 1.0 / levels;
        use crate::model_lifecycle::resource_pressure::check_solver_memory;
        use std::{cmp::Reverse, collections::BinaryHeap};
        let local = if self.local.is_empty() { &[(0.0, 1.0)][..] } else { &self.local.atoms[..] };
        let local_total = if self.local.is_empty() { 1.0 } else { self.local.total };
        let own_atoms = &own_resolved.atoms;
        for sketch in [local, &self.channel.atoms, own_atoms] {
            if sketch.iter().any(|&(time, _)| !time.is_finite() || time < 0.0)
                || sketch.windows(2).any(|pair| pair[0].0 > pair[1].0)
            {
                return Err("invalid command clock ordering".into());
            }
        }
        let channel = &self.channel.atoms[..self.channel.atoms.partition_point(|atom| atom.0 <= timeout)];
        let total = channel.iter().map(|atom| atom.1).sum::<f64>() + 1.0;
        let survival = |weight: f64, ratio: f64| ((total - weight).max(1.0) / total).powf(ratio);
        let within = total - 1.0;
        let mut remaining = survival(within, ratio);
        let query_tail = survival(within, 1.0);
        // Precompute each channel increment once. Repeated reads use
        // the channel hazard, the first request uses the own hazard.
        // Declared before the streams so their buffers drop before the
        // admission is returned, including on every early error.
        struct Scratch(u64);
        impl Scratch {
            fn reserve<T>(&mut self, n: usize) -> Result<()> {
                let bytes = n.checked_mul(std::mem::size_of::<T>()).ok_or("clock allocation overflow")?;
                check_solver_memory(bytes)?;
                self.0 += bytes as u64;
                Ok(())
            }
        }
        impl Drop for Scratch {
            fn drop(&mut self) {
                crate::model_lifecycle::resource_pressure::release_solver_scratch(self.0);
            }
        }
        let mut scratch = Scratch(0);
        scratch.reserve::<[f64; 2]>(channel.len())?;
        let mut before = 0.0;
        let increments: Vec<_> = channel.iter().map(|&(_, weight)| {
            let mass = [ratio, 1.0].map(|r| survival(before, r) - survival(before + weight, r));
            before += weight;
            mass
        }).collect();
        scratch.reserve::<f64>(1)?;
        let mut rounds = vec![1.0];
        while remaining * base_weight > step && !channel.is_empty() {
            let next = remaining * query_tail;
            if next >= remaining { return Err("Unknown: command timeout mass does not decrease".into()); }
            if rounds.len() == rounds.capacity() {
                scratch.reserve::<f64>(rounds.len())?;
                rounds.try_reserve_exact(rounds.len()).map_err(|e| e.to_string())?;
            }
            rounds.push(remaining);
            remaining = next;
        }
        let round = rounds.len() as f64;
        // Past the unrolled rounds the remainder is answered in round j ≥ K
        // with P(j = K + m) = (1 − q)·q^m, q the channel's predictive mass
        // past the timeout: E[j] = K + q/(1 − q), each within one timeout
        // of its round's start, after the largest local delay.
        let tail_seconds = (!channel.is_empty()).then(|| {
            let q = survival(within, 1.0);
            let largest_local = local.iter().map(|(delay, _)| *delay).fold(0.0, f64::max);
            largest_local + (round + q / (1.0 - q) + 1.0) * timeout
        });
        if channel.is_empty() {
            remaining = 1.0;
        }
        // Nonnegative finite seconds sort by their bits. Row order
        // reproduces the stable sort's ties (round, delay, then own).
        type Head = Reverse<(u64, usize, usize)>;
        let rows = if channel.is_empty() { 0 } else {
            rounds.len().checked_mul(local.len()).ok_or("command clock stream count overflow")?
        };
        let capacity = rows.checked_add(usize::from(!own_atoms.is_empty())).ok_or("command clock heap overflow")?;
        scratch.reserve::<Head>(capacity)?;
        let mut heap = BinaryHeap::with_capacity(capacity);
        let head = |row: usize, index: usize| -> Option<Head> {
            let seconds = if row == rows {
                own_atoms.get(index)?.0
            } else {
                let delay = local[row % local.len()].0;
                let offset = (row / local.len()) as f64 * timeout;
                delay + offset + channel.get(index)?.0
            };
            Some(Reverse((seconds.abs().to_bits(), row, index)))
        };
        for row in 0..capacity {
            if let Some(first) = head(row, 0) { heap.push(first); }
        }
        let resolved = std::iter::from_fn(|| {
            let Reverse((time, row, index)) = heap.pop()?;
            if let Some(next) = head(row, index + 1) { heap.push(next); }
            let mass = if row == rows {
                own_atoms[index].1 * base_weight
            } else {
                let pass = row / local.len();
                let share = local[row % local.len()].1 / local_total;
                rounds[pass] * increments[index][usize::from(pass != 0)] * base_weight * share
            };
            Some(Atom::sample(f64::from_bits(time), mass))
        });
        // The sketches' gaps: the local delays and the channel's round trips
        // within the base law's weight, the own clocks within their own.
        let base_gap = base_weight * (self.local.gap() + self.channel.gap());
        let own_gap = |sketch: &ClockSketch| base_weight * sketch.total * sketch.gap();
        let (resolved, resolved_thinning) = thin(resolved, step, check_solver_memory)?;
        let tail_seconds = tail_seconds.map(|tail| resolved.last().map_or(tail, |last| tail.max(last.seconds)));
        Ok(AnswerClock {
            resolved,
            tail_seconds,
            discretization: (
                resolved_thinning.clamp(0.0, 1.0),
                (base_gap + own_gap(own_resolved) + base_weight * remaining).clamp(0.0, 1.0),
            ),
        })
    }

    /// The command law of these statistics, its buffers charged to the
    /// solver's memory as one reservation (`clock`).
    pub(super) fn law(&self) -> Result<ConfirmationLatencyLaw> {
        crate::model_lifecycle::resource_pressure::with_solver_memory(|| self.law_reserved())
    }

    fn law_reserved(&self) -> Result<ConfirmationLatencyLaw> {
        let mut law = ConfirmationLatencyLaw::default();
        let scaled = |points: &[ConfirmationLatencyPoint], share: f64| -> Vec<ConfirmationLatencyPoint> {
            points.iter().map(|point| ConfirmationLatencyPoint { point: share * point.point, ..point.clone() }).collect()
        };
        for operation in 0..3 {
            let clock = self.clock(operation)?;
            let (rejection, termination) = self.shares(operation);
            let known = rejection.zip(termination);
            if let Some((rejection, termination)) = known {
                let copies = if operation == 2 { 3 } else { 2 };
                crate::model_lifecycle::resource_pressure::check_solver_memory(
                    clock.resolved.len().saturating_mul(copies * std::mem::size_of::<ConfirmationLatencyPoint>()),
                )?;
                law.operations[operation] = scaled(&clock.resolved, (1.0 - rejection - termination).max(0.0));
                law.rejected[operation] = Some(scaled(&clock.resolved, rejection));
                if operation == 2 {
                    law.amend_terminated = Some(scaled(&clock.resolved, termination));
                    (law.thinning[3], law.resolution[3]) = clock.discretization;
                }
            }
            (law.thinning[operation], law.resolution[operation]) = clock.discretization;
            law.basis[operation] = CommandLawBasis {
                source: self.source(operation),
                channel_samples: self.channel.count,
                own_samples: self.own_samples(operation),
                hazard_ratio: self.ratio(operation),
                local_samples: self.local.count,
                outcome_share_known: known.is_some(),
                rejection_share: rejection,
                termination_share: if operation == 2 { termination } else { None },
                rejection_source: self.rejection_source(operation, rejection),
            };
            law.answered[operation] = clock.resolved;
            law.answered_tail_seconds[operation] = clock.tail_seconds;
        }
        law.formed_through_ns = self.latest_ns;
        law.validate()?;
        Ok(law)
    }

    /// The phase breakpoints of `law`, a new formation, per operation
    /// (final design §2: the phase count by predictive comparison and
    /// resource). The commands matured since the last formation are scored
    /// once under the law in force (`phase_score_differences` within
    /// `work`): every count of its nested family against the count in force,
    /// sample by sample, accumulated across formations (`phase_gains`). A
    /// count whose accumulated gain is positive beyond its standard error
    /// comes in force (the largest such gain), and the accumulation starts
    /// over; otherwise the count in force stands. The count is laid on the
    /// new law's own nested breakpoints (`breakpoints_at`). Without an
    /// installed law the new law publishes every retained point. Scored
    /// samples are consumed: none is scored twice, and the buffer holds the
    /// commands since the last scoring.
    pub(super) fn select_phases(
        &mut self, law: &mut ConfirmationLatencyLaw, installed: Option<&ConfirmationLatencyLaw>,
        work: &mut dyn mm_core::control::inventory::SolverWork,
    ) -> Vec<String> {
        use mm_core::control::model::{CommandOperation, PhaseSelection};
        self.phase_prefix = Some(self.prospective.each_ref().map(Vec::len));
        let mut unscored = Vec::new();
        for (index, operation) in [CommandOperation::Post, CommandOperation::Cancel, CommandOperation::Amend].into_iter().enumerate() {
            let cut = installed.map_or(law.formed_through_ns, |installed| installed.formed_through_ns);
            self.prospective[index].retain(|sample| sample.0 > cut);
            let Some(installed) = installed else {
                law.phase_breakpoints[index] = None;
                law.phase_selection[index] = None;
                self.phase_gains[index] = (0, BTreeMap::new());
                continue;
            };
            let in_force = installed.phase_count(operation);
            if self.phase_gains[index].0 != in_force {
                self.phase_gains[index] = (in_force, BTreeMap::new());
            }
            if !self.prospective[index].is_empty() {
                let held = work.held_bytes();
                let result = (|| {
                    let bytes = self.prospective[index].len().checked_mul(std::mem::size_of::<(f64, Option<usize>)>())
                        .ok_or("command sample size overflow")?;
                    work.reserve(bytes)?;
                    let samples: Vec<_> = self.prospective[index].iter().map(|s| (s.1, s.2)).collect();
                    installed.phase_score_differences(operation, &samples, work)
                })();
                match result {
                    Ok(differences) => {
                        // Each command's difference at its own clock, at the
                        // forgetting rate its clock block has learned.
                        let rate = self.clock_forgetting.published_per_second(3 + index as u64);
                        for (phases, differences) in differences {
                            let gain = self.phase_gains[index].1.entry(phases).or_default();
                            for (sample, difference) in self.prospective[index].iter().zip(differences) {
                                gain.add(sample.0, difference, rate);
                            }
                        }
                        self.prospective[index].clear();
                    }
                    Err(reason) => unscored.push(format!("{operation:?} phase selection: {reason}")),
                }
                work.release_scratch(work.held_bytes().saturating_sub(held));
            }
            let gains = &self.phase_gains[index].1;
            let leading = gains.iter().max_by(|a, b| a.1.sum.total_cmp(&b.1.sum)).map(|(phases, gain)| (*phases, *gain));
            let selection = |phases: usize, gain: Option<mm_core::control::model::ScoreGain>| PhaseSelection {
                phases,
                samples: gain.map_or(0, |gain| gain.samples),
                gain: gain.map_or(0.0, |gain| gain.sum.max(0.0)),
                standard_error: gain.and_then(|gain| gain.standard_error()).unwrap_or(0.0),
            };
            let (phases, published) = match leading.filter(|(_, gain)| gain.established()) {
                Some((phases, gain)) => {
                    self.phase_gains[index] = (phases, BTreeMap::new());
                    (phases, selection(phases, Some(gain)))
                }
                None => (in_force, selection(in_force, leading.map(|(_, gain)| gain))),
            };
            law.phase_breakpoints[index] = match law.breakpoints_at(operation, phases, work) {
                Ok(breakpoints) => breakpoints,
                Err(reason) => {
                    unscored.push(format!("{operation:?} phase breakpoints: {reason}"));
                    None
                }
            };
            law.phase_selection[index] = Some(published);
        }
        unscored
    }

    pub(super) fn status(&self) -> CommandCalibrationStatus {
        CommandCalibrationStatus {
            phase_pending: self.prospective.each_ref().map(Vec::len),
            phase_unscored: self.phase_unscored,
            phase_capacity_bytes: self.sample_capacity() * Self::SAMPLE_BYTES,
            matured: std::array::from_fn(|operation| self.own_samples(operation)),
            cancel_refusals: self.cancel_refusals,
            cancel_abandoned: self.cancel_abandoned,
            cancel_rejection_source: self.rejection_source(1, self.shares(1).0),
            cancel_structural_hypothesis: CANCEL_STRUCTURAL_HYPOTHESIS,
            post_refusals: self.post_refusals,
            post_rejection_source: self.rejection_source(0, self.shares(0).0),
            post_structural_hypothesis: POST_STRUCTURAL_HYPOTHESIS,
            timed: std::array::from_fn(|operation| self.timed(operation)),
            delay_law: std::array::from_fn(|operation| CommandDelayLawStatus {
                source: self.source(operation),
                hypothesis: (!self.channel.is_empty()).then_some(CHANNEL_HYPOTHESIS),
                outcome_hypothesis: OUTCOME_HYPOTHESIS,
                channel_shared: CHANNEL_SHARED,
                channel_not_shared: CHANNEL_NOT_SHARED,
                effect_time: CHANNEL_CLOCK,
                clock_origin: if self.local.is_empty() {
                    "durable Send: no local delay from the cut has been measured yet"
                } else {
                    "decision cut: the base law after the measured local delays to durable Send"
                },
                local_samples: self.local.total,
                local_atoms: self.local.atoms.len(),
                channel_samples: self.channel.count,
                hazard_ratio: self.ratio(operation),
                hazard: self.hazard[operation].published(HAZARD_PRIOR, &self.clock_forgetting, operation as u64),
                forward: self.hazard_forward[operation],
            }),
            post_rejection: self.post_rejection.published((0.0, 0.0), &self.outcome_forgetting, 0),
            posts_unanswered_after_attempt: self.posts_unanswered_after_attempt,
            cancel_rejection: self.cancel_rejection.published((0.0, 0.0), &self.outcome_forgetting, 1),
            amend_outcomes: self.amend_outcomes.status(&self.outcome_forgetting, 2),
            clock_forgetting: self.clock_forgetting.status(),
            outcome_forgetting: self.outcome_forgetting.status(),
        }
    }
}

/// Matured decision commands per Post, Cancel, Amend, those with a time of
/// their answer, and the information of the shares.
#[derive(Serialize)]
pub(super) struct CommandCalibrationStatus {
    phase_pending: [usize; 3],
    phase_unscored: u64,
    phase_capacity_bytes: usize,
    matured: [u64; 3],
    /// Refused Cancels (the order left in the book) and abandoned ones:
    /// the first refused Cancel ends the structural hypothesis.
    cancel_refusals: u64,
    cancel_abandoned: u64,
    cancel_rejection_source: ShareSource,
    cancel_structural_hypothesis: &'static str,
    /// Posts refused for a reason other than crossing: the first ends the
    /// Post's structural hypothesis.
    post_refusals: u64,
    post_rejection_source: ShareSource,
    post_structural_hypothesis: &'static str,
    timed: [u64; 3],
    /// Per operation: where its delay law comes from, the structural
    /// hypotheses of its base law, and that base law's forward error on the
    /// operation's own matured commands (final design §6).
    delay_law: [CommandDelayLawStatus; 3],
    post_rejection: CalibrationInformation,
    posts_unanswered_after_attempt: u64,
    cancel_rejection: CalibrationInformation,
    /// Amended, terminated (`outcomes[0]`), rejected (`outcomes[1]`).
    amend_outcomes: OutcomeSharesStatus,
    /// The clock and outcome blocks' candidate η and split.
    clock_forgetting: mm_core::learning::ForgettingStatus,
    outcome_forgetting: mm_core::learning::ForgettingStatus,
}

#[derive(Serialize)]
struct CommandDelayLawStatus {
    source: CommandLawSource,
    hypothesis: Option<&'static str>,
    outcome_hypothesis: &'static str,
    channel_shared: &'static str,
    channel_not_shared: &'static str,
    effect_time: &'static str,
    clock_origin: &'static str,
    local_samples: f64,
    local_atoms: usize,
    channel_samples: u64,
    hazard_ratio: f64,
    hazard: CalibrationInformation,
    forward: HazardForward,
}

// ---------------------------------------------------------------- decision labels

use mm_core::control::select::FillForecastMoments as Forecast;

/// Inside the realizable domain of F ∈ {0, …, q}: P ≤ E[F] ≤ qP,
/// E[F]² ≤ E[F²] ≤ qE[F], to the forecast's rounding and the error
/// bound e its solve reports per moment (`error`): each side of an
/// inequality moves by at most e(1 + q), and E[F]² by 2qe + e², so
/// e(2 + 2q + e) covers every one.
fn realizable(moments: &Forecast, lots: i64) -> bool {
    let q = lots as f64;
    let error = moments.error.max(0.0);
    let slack = 64.0 * f64::EPSILON * (1.0 + q * q) + error * (2.0 + 2.0 * q + error);
    moments.lot_mark_ticks.is_finite()
        && moments.lot_mark_sensitivity.is_none_or(|response| response.iter().all(|value| value.is_finite()))
        && (-slack..=1.0 + slack).contains(&moments.probability)
        && moments.lots + slack >= moments.probability
        && moments.lots <= q * moments.probability + slack
        && moments.lots * moments.lots <= moments.lots_squared + slack
        && moments.lots_squared <= q * moments.lots + slack
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LabelAction {
    Keep,
    Post,
    Cancel,
    Amend,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StepEnd {
    Print(Vec<PrintRange>),
    TouchShift,
    Horizon,
}

/// A cut-local clock proof used to order delayed private executions against
/// the frozen decision and step boundary. Its uncertainty is deliberately
/// retained instead of converting exchange milliseconds to a point time.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecutionClock {
    anchor_ns: i128,
    receive_ns: Option<u64>,
    uncertainty_ms: u64,
    valid_until_ns: u64,
}

impl ExecutionClock {
    pub(super) fn at_cut(state: &State, decided_ns: u64) -> Option<Self> {
        let endpoint = "/fapi/v1/time";
        let proof = state.authority_sources.get(endpoint)?;
        if state.authority_faults.contains_key(endpoint)
            || proof.endpoint != endpoint
            || proof.receive_ns > decided_ns
            || proof.valid_until_ns.is_none_or(|until| decided_ns >= until)
        {
            return None;
        }
        let uncertainty_ms = proof.accounting_time_policy?.uncertainty_ms;
        let (lower, upper) = proof.clock_offset_ms?;
        if uncertainty_ms == 0
            || i128::from(lower) < -i128::from(uncertainty_ms)
            || i128::from(upper) > i128::from(uncertainty_ms)
            || lower > upper
        {
            return None;
        }
        Some(Self {
            anchor_ns: i128::from(proof.receive_ns) - i128::from(proof.wall_time_ns?),
            receive_ns: Some(proof.receive_ns),
            uncertainty_ms,
            valid_until_ns: proof.valid_until_ns?,
        })
    }

    pub(super) fn transaction_range_ns(self, transaction_ms: u64) -> Option<[u64; 2]> {
        const NS_PER_MS: i128 = 1_000_000;
        let stamp = i128::from(transaction_ms).checked_mul(NS_PER_MS)?;
        let lower = self.anchor_ns.checked_add(stamp)?
            .checked_sub((i128::from(self.uncertainty_ms) + 2).checked_mul(NS_PER_MS)?)?;
        let upper = self.anchor_ns.checked_add(stamp)?
            .checked_add((i128::from(self.uncertainty_ms) + 3).checked_mul(NS_PER_MS)?)?;
        // Compare the entire exchange timestamp envelope with the frozen
        // boundaries. Clipping it would turn a straddling fill into a match.
        Some([u64::try_from(lower.max(0)).ok()?, u64::try_from(upper).ok()?])
    }

    /// Exchange history interval [first_ms, end_ms) whose clock support can
    /// intersect the local exposure. Reconciliation must cover this entire
    /// conservative interval before a non-print label can mature.
    pub(super) fn history_window_ms(self, start_ns: u64, end_ns: u64) -> Option<[u64; 2]> {
        const NS_PER_MS: i128 = 1_000_000;
        if start_ns > end_ns || self.receive_ns.is_none_or(|receive| receive > start_ns)
            || end_ns >= self.valid_until_ns
        {
            return None;
        }
        let lower = i128::from(start_ns).checked_sub(self.anchor_ns)?
            .checked_sub((i128::from(self.uncertainty_ms) + 3).checked_mul(NS_PER_MS)?)?;
        let upper = i128::from(end_ns).checked_sub(self.anchor_ns)?
            .checked_add((i128::from(self.uncertainty_ms) + 2).checked_mul(NS_PER_MS)?)?;
        let first = lower.div_euclid(NS_PER_MS)
            .checked_add(i128::from(lower.rem_euclid(NS_PER_MS) != 0))?;
        let last = upper.div_euclid(NS_PER_MS);
        if last < first {
            return None;
        }
        let first = u64::try_from(first.max(0)).ok()?;
        let end = u64::try_from(last.checked_add(1)?).ok()?;
        Some([first, end])
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FillTimeMatch {
    Outside,
    Inside,
    Uncertain,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PrintRange {
    first: u64,
    last: u64,
    price: i64,
    aggressor: i8,
}

impl StepEnd {
    fn match_trade(&self, fill: UnplacedFill) -> FillTimeMatch {
        let Some(native_trade_id) = fill.native_trade_id else { return FillTimeMatch::Uncertain };
        match self {
            Self::Print(ranges) => {
                let mut interior = false;
                for range in ranges.iter().filter(|range| {
                    range.price == fill.price && -i64::from(range.aggressor) == fill.side
                }) {
                    if native_trade_id == range.first || native_trade_id == range.last {
                        return FillTimeMatch::Inside;
                    }
                    interior |= range.first < native_trade_id && native_trade_id < range.last;
                }
                if interior { FillTimeMatch::Uncertain } else { FillTimeMatch::Outside }
            }
            Self::TouchShift | Self::Horizon => FillTimeMatch::Outside,
        }
    }
}

/// How the step of a label ended and what is still to come.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Closed {
    end: StepEnd,
    /// The latest local instant included in the frozen step.
    observed_ns: u64,
    /// The local receive clock can no longer order a late command receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    clock_interrupted: bool,
    competing_commands: Vec<u64>,
    chosen_sent_before_end: bool,
    /// The step needs no print reconciliation, or Core has settled all
    /// orders that contributed to its fill forecast.
    fills_final: bool,
    /// A WAL gap may have hidden executions or competing command effects.
    needs_history: bool,
    /// Ordinary lots printed at the order's price against it in the ending
    /// frame; None when a print there carried no ordinary quantity.
    served_lots: Option<i64>,
    service_condition: Option<mm_core::control::model::ServiceCondition>,
    other_service_condition: Option<mm_core::control::model::ServiceCondition>,
    /// The Trader's belief over the external lots ahead of each order just
    /// before the ending print (lots, mass): the conditional belief the
    /// service observation is paired with, never a hidden true queue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    service_ahead: Option<mm_core::control::execution::QueueBelief>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    other_service_ahead: Option<mm_core::control::execution::QueueBelief>,
    /// The ending frame contained exactly one public print.
    single_service_print: bool,
    /// The order was confirmed resting when the step ended.
    resting: bool,
}

/// One actual decision's frozen forecast and its label (final design §12).
///
/// The forecast is of the decision's live step: from the cut to the first
/// public event (an aggregate trade or a change of the touch) or the
/// decision horizon. The label is the fill of the forecast's order in that
/// step, by identity. The closing print determines which executions belong
/// to the step regardless of private receive order after the decision.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DecisionLabel {
    /// The frozen cut and the versions in force at it (`LabelVersion`, by
    /// the decision sequence that first froze them).
    decision_sequence: u64,
    core_cut_sequence: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    core_cut_clock_ns: Option<u64>,
    decided_ns: u64,
    version: u64,
    /// The chosen action and its order.
    action: LabelAction,
    command_id: Option<u64>,
    order_id: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    generation: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    amend_generation: Option<u64>,
    side: i8,
    price_ticks: i64,
    lots: i64,
    /// The common endpoint: the cut plus the decision horizon.
    endpoint_ns: u64,
    /// The reference captured as the committed clock first reaches that
    /// endpoint, while private fills can still be awaiting attribution.
    #[serde(deserialize_with = "Option::deserialize")]
    endpoint_touch: Option<[i64;2]>,
    /// An interruption before the endpoint prevents a new price observation.
    endpoint_interrupted: bool,
    /// Clock proof captured with the decision. Missing proof means a late
    /// non-print fill cannot be assigned by timestamp and the label is
    /// censored once complete history proves the gap.
    execution_clock: Option<ExecutionClock>,
    corrected: Option<Forecast>,
    base: Option<Forecast>,
    reference_ticks: f64,
    maker_fee: mm_core::control::reward::MakerFee,
    /// The other side's order resting through the same step, when both
    /// sides rest: its frozen marginal and the frozen joint.
    other: Option<OtherSide>,
    /// Nothing external was ahead of the order at the cut.
    front: bool,
    /// The latest native trade id printed before the cut: an own fill at
    /// or before it belongs to an earlier trade.
    prints_through: Option<u64>,
    filled_lots: i64,
    /// Ledger ids of the step's fills.
    fills: Vec<u64>,
    closed: Option<Closed>,
}

/// The opposite side of a two-sided step (final design §12: the two sides'
/// fills share one probability mass).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OtherSide {
    order_id: u64,
    max_lots: i64,
    #[serde(deserialize_with = "Option::deserialize")]
    generation: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    price_ticks: Option<i64>,
    /// Whether this kept generation was known to be at the queue front at the cut.
    front: bool,
    probability: f64,
    joint_probability: f64,
    joint_lots: f64,
    base_lots: Option<f64>,
    corrected_lots: Option<f64>,
    lot_mark_ticks: Option<f64>,
    lot_mark_sensitivity: Option<[f64; 2]>,
    applied_tilt: Option<[f64; 2]>,
    base_lot_mark_ticks: Option<f64>,
    filled_lots: i64,
    fills: Vec<u64>,
}

/// The versions a decision was made under, kept once for the immature
/// labels that share them.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LabelVersion {
    model_sha256: String,
    basis_sha256: String,
    authorization_sha256: Option<String>,
    /// The Core cut the execution law in force (queue removal, command and
    /// residual laws) was formed through.
    execution_through: u64,
}

/// An own fill whose public print has not been matched to a step.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct UnplacedFill {
    sequence: u64,
    state_sequence: u64,
    /// History returned an existing booking whose first WAL record was lost.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recovered_booking: bool,
    order_id: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    generation: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    native_trade_id: Option<u64>,
    trade_id: u64,
    execution_ms: Option<u64>,
    received_ns: Option<u64>,
    price: i64,
    side: i64,
    lots: i64,
}

impl DecisionLabel {
    fn covers_order(&self, order_id: u64) -> bool {
        self.order_id == order_id || self.other.as_ref().is_some_and(|other| other.order_id == order_id)
    }

    fn covers_generation(&self, key: &mm_core::joint::control::OrderKey) -> bool {
        (self.order_id == key.id
            && (self.generation == Some(key.generation) || self.amend_generation == Some(key.generation)))
            || self.other.as_ref().is_some_and(|other| other.order_id == key.id && other.generation == Some(key.generation))
    }

    fn command_sent_by(&self, state: &State, through_ns: u64) -> bool {
        self.command_id.is_none_or(|id| {
            state.commands.get(&id).and_then(|intent| intent.sent_ns).is_some_and(|sent| sent <= through_ns)
        })
    }

    fn command_sent_by_end(&self, state: &State, through_ns: u64) -> bool {
        self.closed.as_ref().is_some_and(|closed| {
            if closed.clock_interrupted {
                closed.chosen_sent_before_end
            } else {
                self.command_sent_by(state, through_ns)
            }
        })
    }

    fn command_resolved(&self, state: &State) -> bool {
        use mm_core::engine::CommandStatus;
        self.command_id.is_none_or(|id| state.commands.get(&id).is_some_and(|intent| {
            intent.status == CommandStatus::Confirmed
                || (intent.status == CommandStatus::Rejected && self.action != LabelAction::Post)
        }))
    }

    fn attribute_fill(&mut self, fill: UnplacedFill) -> bool {
        let Some(generation) = fill.generation else { return false };
        if fill.order_id == self.order_id
            && (self.generation == Some(generation) || self.amend_generation == Some(generation))
        {
            if !self.fills.contains(&fill.trade_id) {
                self.filled_lots = self.filled_lots.saturating_add(fill.lots);
                self.fills.push(fill.trade_id);
            }
            return true;
        }
        if let Some(other) = self.other.as_mut().filter(|other| {
            other.order_id == fill.order_id && other.generation == Some(generation)
        }) {
            if !other.fills.contains(&fill.trade_id) {
                other.filled_lots = other.filled_lots.saturating_add(fill.lots);
                other.fills.push(fill.trade_id);
            }
            return true;
        }
        false
    }

    fn fill_time_match(&self, fill: UnplacedFill) -> FillTimeMatch {
        if fill.recovered_booking {
            let Some((clock, cut_ns, execution_ms)) = self.execution_clock
                .zip(self.core_cut_clock_ns).zip(fill.execution_ms)
                .map(|((clock, cut_ns), execution_ms)| (clock, cut_ns.max(self.decided_ns), execution_ms))
            else {
                return FillTimeMatch::Uncertain;
            };
            let Some([first_ns, last_ns]) = clock.transaction_range_ns(execution_ms) else {
                return FillTimeMatch::Uncertain;
            };
            if last_ns <= cut_ns {
                return FillTimeMatch::Outside;
            }
            if first_ns <= cut_ns || cut_ns >= clock.valid_until_ns {
                return FillTimeMatch::Uncertain;
            }
        }
        if let Some(closed) = self.closed.as_ref()
            && matches!(closed.end, StepEnd::Print(_))
        {
            return closed.end.match_trade(fill);
        }
        let (Some(closed), Some(clock), Some(execution_ms)) =
            (self.closed.as_ref(), self.execution_clock, fill.execution_ms)
        else {
            return FillTimeMatch::Uncertain;
        };
        if clock.history_window_ms(self.decided_ns, closed.observed_ns).is_none() {
            return FillTimeMatch::Uncertain;
        }
        let Some([first_ns, last_ns]) = clock.transaction_range_ns(execution_ms) else {
            return FillTimeMatch::Uncertain;
        };
        if last_ns <= self.decided_ns || first_ns > closed.observed_ns {
            FillTimeMatch::Outside
        } else if first_ns > self.decided_ns && last_ns <= closed.observed_ns {
            FillTimeMatch::Inside
        } else {
            FillTimeMatch::Uncertain
        }
    }

    /// Check the venue-committed generation against the frozen exposure.
    /// A replacement generation is eligible only when the accepted amend's
    /// effective interval proves it was active by the exposure end.
    fn fill_generation_match(&self, order_id: u64, generation: u64, state: &State) -> Option<bool> {
        if order_id != self.order_id {
            return Some(self.other.as_ref().is_some_and(|other| {
                other.order_id == order_id && other.generation == Some(generation)
            }));
        }
        let original = self.generation?;
        let Some(replacement) = self.amend_generation else {
            return Some(generation == original);
        };
        let endpoint_generation = DecisionLabels::label_execution_generation(self, state)?;
        Some(generation == original
            || endpoint_generation == replacement && generation == replacement)
    }
}

enum CompetingWrite {
    Clear,
    Pending(Vec<u64>),
    /// An own command took effect within the step, within the local
    /// instants given (the lower and the upper bound of its effect).
    Effective([u64; 2]),
    Unordered,
}

/// Other writes on either covered generation can end the frozen exposure.
/// Only unresolved attempts at the two adjacent cuts need to be inspected.
fn competing_write(label: &DecisionLabel, before: &State, after: &State, event: &Event, through_ns: u64) -> CompetingWrite {
    use mm_core::{engine::CommandStatus, learning::command_result_receive_ns};

    let frozen = label.closed.as_ref().map(|closed| closed.competing_commands.as_slice());
    if frozen.is_some_and(<[u64]>::is_empty) {
        return CompetingWrite::Clear;
    }
    let live = [Some(label.order_id), label.other.as_ref().map(|other| other.order_id)]
        .into_iter().flatten().flat_map(|id| {
            before.attempted_commands_for_order(id).chain(after.attempted_commands_for_order(id))
        });
    let mut pending = Vec::new();
    let mut unordered = false;
    for id in frozen.into_iter().flatten().copied().chain(frozen.is_none().then_some(live).into_iter().flatten()) {
        if label.command_id == Some(id) || pending.contains(&id) {
            continue;
        }
        let Some(intent) = after.commands.get(&id).or_else(|| before.commands.get(&id)) else {
            unordered |= frozen.is_some();
            continue;
        };
        let (Action::Cancel { key } | Action::Amend { key, .. }) = &intent.command.action else { continue };
        let Some(attempt_ns) = intent.attempted_ns.filter(|attempt| *attempt <= through_ns) else { continue };
        if !label.covers_generation(key) || intent.sent_ns.is_some_and(|sent| sent > through_ns) {
            continue;
        }
        match intent.status {
            CommandStatus::Attempted | CommandStatus::Unknown => pending.push(id),
            CommandStatus::Abandoned => unordered = true,
            CommandStatus::Confirmed => {
                let bounds = label.execution_clock.and_then(|clock| {
                    clock.history_window_ms(label.decided_ns, through_ns)?;
                    clock.transaction_range_ns(intent.receipt.as_ref()?.effective_ms?)
                });
                if let Some([lower, upper]) = bounds {
                    if upper <= through_ns {
                        return CompetingWrite::Effective([lower.max(attempt_ns), upper]);
                    }
                    if lower > through_ns {
                        continue;
                    }
                }
                // The ACK's receive ordering is usable only in the
                // original clock domain. A restart can reset that clock.
                if !label.closed.as_ref().is_some_and(|closed| closed.clock_interrupted)
                    && command_result_receive_ns(event, id).is_some_and(|received| {
                        attempt_ns <= received && received <= through_ns
                    })
                {
                    // The effect follows the attempt; the answer bounds it
                    // from above only.
                    let received = command_result_receive_ns(event, id).unwrap_or(through_ns);
                    return CompetingWrite::Effective([bounds.map_or(attempt_ns, |[lower, _]| lower.max(attempt_ns)), received]);
                }
                unordered = true;
            }
            CommandStatus::Rejected => {
                // A rejected amendment can still carry authoritative
                // terminal evidence about the old exposure.
                if intent.receipt.as_ref().is_some_and(|receipt| receipt.terminal)
                    && before.orders.get(&key.id).is_some_and(|order| !order.order.terminal)
                    && after.orders.get(&key.id).is_some_and(|order| {
                        order.order.terminal && order.order.filled < order.order.total
                    })
                {
                    unordered = true;
                }
            }
            CommandStatus::Waiting | CommandStatus::Prepared => {}
        }
    }
    if unordered {
        CompetingWrite::Unordered
    } else if !pending.is_empty() {
        CompetingWrite::Pending(pending)
    } else {
        CompetingWrite::Clear
    }
}

/// Forward errors of one forecast over matured labels (sums).
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ForecastErrors {
    /// Σ (P − 1{F > 0})².
    fill_brier: f64,
    /// Σ (E[F] − F) and Σ (E[F] − F)², lots.
    lots: f64,
    lots_squared: f64,
    /// Σ (E[F²] − F²).
    second_moment: f64,
    /// Σ (E[F·ΔM] − F·ΔM) and its square, lot ticks, over `priced` labels.
    lot_mark: f64,
    lot_mark_squared: f64,
}

impl ForecastErrors {
    fn score(&mut self, forecast: &Forecast, filled: f64, lot_mark: Option<f64>) {
        let any = f64::from(u8::from(filled > 0.0));
        self.fill_brier += (forecast.probability - any) * (forecast.probability - any);
        self.lots += forecast.lots - filled;
        self.lots_squared += (forecast.lots - filled) * (forecast.lots - filled);
        self.second_moment += forecast.lots_squared - filled * filled;
        if let Some(realized) = lot_mark {
            self.lot_mark += forecast.lot_mark_ticks - realized;
            self.lot_mark_squared += (forecast.lot_mark_ticks - realized) * (forecast.lot_mark_ticks - realized);
        }
    }
}

/// The base and the corrected forecast scored on the same matured labels
/// of one outcome class.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ClassScores {
    labels: u64,
    /// Labels whose realized F·ΔM is known (no fill, or the reference at
    /// the common endpoint was observed).
    priced: u64,
    base: ForecastErrors,
    corrected: ForecastErrors,
}

/// Fill forecasts of decision orders (#754): the orders whose corrected
/// forecast was solved, those that came out Unknown by cause
/// (`select::ForecastRefusal`: solver work or deadline, memory admission,
/// the law), and both per ⌈log₂ L⌉ of the exact leaves L =
/// Π (ahead + 1)(remaining + 1) of the counted orders' queue axes. The bins
/// are a diagnostic only: nothing decides on them. Forecasts that never
/// reached the solve (`forecast_setup_failures`) are counted apart.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ForecastCounts {
    pub(crate) orders: u64,
    pub(crate) unknown_work: u64,
    pub(crate) unknown_memory: u64,
    pub(crate) unknown_law: u64,
    /// Orders whose corrected forecast stands without its tilt response
    /// (no window response for the price tilt fit), by cause.
    pub(crate) response_unknown_work: u64,
    pub(crate) response_unknown_memory: u64,
    pub(crate) response_unknown_law: u64,
    /// ⌈log₂ L⌉ → [orders, Unknown].
    pub(crate) by_queue_states: BTreeMap<u32, [u64; 2]>,
}

impl ForecastCounts {
    fn record(&mut self, outcome: &mm_core::control::select::FillForecastOutcome) {
        use mm_core::control::select::ForecastRefusal;
        let orders = outcome.orders.len() as u64;
        if orders == 0 {
            return;
        }
        self.orders = self.orders.saturating_add(orders);
        let bin = u64::BITS - outcome.queue_states.saturating_sub(1).leading_zeros();
        let entry = self.by_queue_states.entry(bin).or_default();
        entry[0] = entry[0].saturating_add(orders);
        if let Some(refusal) = outcome.corrected_refusal {
            let count = match refusal {
                ForecastRefusal::Work => &mut self.unknown_work,
                ForecastRefusal::Memory => &mut self.unknown_memory,
                ForecastRefusal::Law => &mut self.unknown_law,
            };
            *count = count.saturating_add(orders);
            entry[1] = entry[1].saturating_add(orders);
        }
        if let Some(refusal) = outcome.response_refusal {
            let count = match refusal {
                ForecastRefusal::Work => &mut self.response_unknown_work,
                ForecastRefusal::Memory => &mut self.response_unknown_memory,
                ForecastRefusal::Law => &mut self.response_unknown_law,
            };
            *count = count.saturating_add(orders);
        }
    }
}

/// Every opened label ends in exactly one of `matured` (by class) or the
/// unscored counts; `immature` is what is still open.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LabelCounts {
    opened: u64,
    /// The decision orders whose fill forecast was solved, and the Unknown
    /// ones by cause and by size of the exact queue leaves.
    forecast: ForecastCounts,
    /// Decisions that chose to keep an order whose step label was still
    /// open: the same exposure, not a further independent label.
    overlapping_decisions: u64,
    /// Decisions without a label: the ranking was Unknown, the chosen
    /// action was not sent, or a point forecast was unavailable.
    unknown_decisions: u64,
    unsent_decisions: u64,
    without_point_forecast: u64,
    /// Most recent failures, retained independently for each background law.
    corrected_forecast_failures: u64,
    last_corrected_forecast_error: Option<String>,
    base_forecast_failures: u64,
    last_base_forecast_error: Option<String>,
    forecast_setup_failures: u64,
    last_forecast_setup_error: Option<String>,
    exposure_setup_failures: u64,
    last_exposure_setup_error: Option<String>,
    /// A frozen forecast outside the realizable domain of F.
    unrealizable_forecasts: u64,
    /// Two-sided steps: frozen joints outside the Fréchet bounds
    /// max(0, P_b + P_a − 1) ≤ P(F_b > 0, F_a > 0) ≤ min(P_b, P_a) or with
    /// E[F_bF_a] inconsistent with that mass, and matured steps where both
    /// sides were filled.
    two_sided_labels: u64,
    two_sided_unrealizable: u64,
    two_sided_both_filled: u64,
    /// Σ frozen P(both) and Σ frozen E[F_bF_a] over the matured two-sided
    /// steps, against the realized counts above and Σ F_bF_a.
    two_sided_joint_probability: f64,
    two_sided_joint_lots: f64,
    two_sided_realized_joint_lots: f64,
    /// The policy itself changed the order before its step ended: the
    /// executed outcome is real, the forecast's exposure was cut short.
    truncated_by_own_action: u64,
    unordered_command_effect: u64,
    /// Forecast traces not kept with their label under a memory shortage.
    traces_refused: u64,
    unexecuted_labels: u64,
    /// The Post was rejected; its venue answer is unknown (abandoned).
    rejected: u64,
    unanswered: u64,
    /// A restart, a clock discontinuity or a public coverage gap.
    interrupted: u64,
    /// The ending print carried no trade ids: its fills are not identifiable.
    unidentified_print: u64,
    /// Own executions were received, but no closing print identified
    /// whether they belonged to the exposure.
    unmatched_at_non_print_end: u64,
    /// A buffered public event arrived before the cut and was applied after it.
    unordered_public_end: u64,
    /// Scored Post labels whose step ended before the order was confirmed resting.
    ended_before_resting: u64,
    /// Scored labels with a fill whose endpoint reference was not observed.
    price_unavailable: u64,
    /// Own fills that predate every open label of their order, without a
    /// native trade id, or of no label's step at all.
    fills_before_cut: u64,
    fills_without_identity: u64,
    fills_without_generation: u64,
    unidentified_generation_labels: u64,
    fills_outside_labels: u64,
    /// Front-of-queue steps ended by a print of known ordinary quantity S
    /// at the order's price: under the base hypothesis F = min(Q, S).
    front_service_labels: u64,
    front_service_shortfall_lots: i64,
    front_service_excess_lots: i64,
}

/// Fees by the identity of the trade (final design §12): the fee per lot
/// the decision charged against the fee the venue booked for that trade,
/// whenever it arrives.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeScores {
    /// Schedule-specific sufficient statistics.
    schedule_scores: Vec<FeeScheduleScore>,
    /// Ledger trade id and original schedule while the commission is pending.
    awaiting: mm_core::ledger::PendingTrades<(mm_core::control::reward::MakerFee, Option<[i64;2]>)>,
    /// η of the fee residual rates of every schedule: one fee block.
    forgetting: Forgetting,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeScheduleScore {
    schedule: mm_core::control::reward::MakerFeeScheduleIdentity,
    observations: u64,
    /// Notional-weighted fee residual rate with forgetting estimated from
    /// its own one-step-ahead errors.
    rate_information: Information,
}

const FEE_RESIDUAL_PRIOR: (f64, f64) = (0.0, 0.0);

/// The steps an own command ended, scored by the base and the corrected
/// forecast on what the step showed up to the effect
/// (`DecisionLabels::resolve_truncated`): a step with a fill, F_t > 0 at the
/// effect's upper bound; one that never filled, F_t = 0 at its lower bound
/// (each a weaker event than the observation, implied by it).
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnActionCensored {
    /// Steps scored, those with a fill and those without.
    labels: u64,
    filled: u64,
    unfilled: u64,
    /// Steps with a fill whose transaction time cannot be placed inside or
    /// outside (decision, effect upper bound]: not scored.
    unattributed: u64,
    base: CensoredScores,
    corrected: CensoredScores,
    /// The effect's uncertainty τU − τL of the scored steps: the largest
    /// (ns) and their count per ⌈log₂(width ns)⌉. Each score is read at the
    /// bound its outcome implies, so the pair favours the forecast by as
    /// much as this width lets it.
    largest_effect_width_ns: u64,
    effect_width_log2: BTreeMap<u32, u64>,
}

/// Scores of P(F_t > 0) against the outcome y (1 filled, 0 not): Σ (P − y),
/// Σ (P − y)², Σ −ln P(y), and the largest error of a P read from a trace.
#[derive(Default, Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CensoredScores {
    forecasts: u64,
    error: f64,
    squared_error: f64,
    log_loss: f64,
    /// Forecasts that gave the observed outcome no mass.
    impossible: u64,
    largest_error: f64,
}

impl CensoredScores {
    fn observe(&mut self, probability: f64, filled: bool, error: f64) {
        self.forecasts = self.forecasts.saturating_add(1);
        let outcome = f64::from(u8::from(filled));
        self.error += probability - outcome;
        self.squared_error += (probability - outcome) * (probability - outcome);
        let mass = if filled { probability } else { 1.0 - probability };
        if mass > 0.0 {
            self.log_loss -= mass.ln();
        } else {
            self.impossible = self.impossible.saturating_add(1);
        }
        self.largest_error = self.largest_error.max(error);
    }
}

enum CensoredOutcome {
    Pending,
    Unattributed,
    Observed(bool),
}

/// Once another command has ended a step, only two trace reads can
/// ever be scored: no fill at the lower bound, or a fill at the upper.
/// Keep the original generation identities and clock for late executions.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CensoredStep {
    decided_ns: u64,
    effect_ns: [u64; 2],
    execution_clock: Option<ExecutionClock>,
    order_id: u64,
    generation: Option<u64>,
    amend_generation: Option<u64>,
    other: Option<(u64, Option<u64>)>,
    filled: bool,
    base: [Option<(f64, f64)>; 2],
    corrected: [Option<(f64, f64)>; 2],
}

impl CensoredStep {
    fn freeze(label: DecisionLabel, effect_ns: [u64; 2]) -> Self {
        let reads = |forecast: Option<Forecast>| {
            let trace = forecast.and_then(|f| f.trace);
            effect_ns.map(|at| trace.as_ref()?.probability_within(
                at.saturating_sub(label.decided_ns) as f64 / 1e9,
            ))
        };
        Self {
            decided_ns: label.decided_ns, effect_ns, execution_clock: label.execution_clock,
            order_id: label.order_id, generation: label.generation, amend_generation: label.amend_generation,
            other: label.other.map(|other| (other.order_id, other.generation)),
            filled: label.filled_lots > 0,
            base: reads(label.base), corrected: reads(label.corrected),
        }
    }
}

/// One bounded audit sample per side. A decision consumes a sample only
/// after its installed execution evidence includes the maturation cut.
#[derive(Clone, Serialize, Deserialize)]
struct MaturedPrice {
    decision_sequence: u64,
    order_id: u64,
    generation: Option<u64>,
    version: Option<LabelVersion>,
    /// The WAL record that made this result final. State.sequence is a
    /// different coordinate and cannot be compared to publication watermarks.
    matured_at: Watermark,
    matured_ns: u64,
    endpoint_ns: u64,
    filled_lots: u64,
    forecast_lot_ticks: f64,
    realized_lot_ticks: f64,
    fitted: mm_core::control::model::FillPriceResidualLaw,
}

#[derive(Clone, Serialize, Deserialize)]
struct Consumption {
    sample: MaturedPrice,
    decision_sequence: u64,
    epochs: mm_core::control::snapshot::EpochTrace,
    execution_through: Watermark,
    applied: mm_core::control::model::FillPriceResidualLaw,
    advantage: Interval,
    commands: Vec<CommandEvidence>,
}

#[derive(Clone, Serialize, Deserialize)]
struct CommandEvidence {
    id: u64,
    attempted_ns: Option<u64>,
    sent_ns: Option<u64>,
    status: Option<mm_core::engine::CommandStatus>,
}

#[derive(Default, Clone, Serialize, Deserialize)]
struct SideEvidence {
    scored: u64,
    sampled: u64,
    pending: Option<MaturedPrice>,
    last_consumed: Option<Consumption>,
    // Signed sums are in lot-ticks. No fill contributes to joint scores
    // but never supplies an observation of conditional price movement.
    filled_lots: u64,
    spread_lots: u64,
    spread_lot_ticks: f64,
    markout_lot_ticks: f64,
    maker_fees_money: f64,
    maker_fees_observed: u64,
    markout: MatchedMarkout,
}

/// One cohort for entry price, fee and BOTH exit marks. These are
/// fill-conditional observations, never a second reward in the model.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct MatchedMarkout {
    trades: u64,
    unavailable: u64,
    // Entry notional, signed net mark to mid, signed net mark to exit touch.
    #[serde(deserialize_with = "Option::deserialize")]
    money: Option<[Interval;3]>,
}

impl MatchedMarkout {
    fn observe(&mut self, contract: &mm_core::contracts::Contract,
        trade: &mm_core::ledger::Trade, touch: Option<[i64;2]>) {
        let sample = || -> Option<[Interval;3]> {
            let [bid,ask] = touch?;
            if trade.maker != Some(true) || trade.forced_close_reason.is_some()
                || bid <= 0 || ask < bid || trade.quantity <= 0 || !matches!(trade.side, -1 | 1)
            { return None; }
            let scale = Interval::from_integer(10_i128.checked_pow(contract.money_decimals.into())?);
            let money = |price| Interval::from_integer(contract.notional(price,trade.quantity).ok()?)
                .div_positive(scale).ok();
            let entry = money(trade.price)?;
            let fee = booked_fee(contract,trade)?;
            let exit = [money(bid)?,money(ask)?];
            let mid = exit[0].add(exit[1]).ok()?.scale(0.5).ok()?;
            let net = |x: Interval| x.sub(entry).ok()?.scale(trade.side as f64).ok()?.sub(fee).ok();
            let mut total = [entry,net(mid)?,net(exit[usize::from(trade.side < 0)])?];
            if let Some(old) = self.money {
                for (v,y) in total.iter_mut().zip(old) { *v = v.add(y).ok()?; }
            }
            Some(total)
        };
        if let Some(x) = sample() {
            self.money = Some(x);
            self.trades = self.trades.saturating_add(1);
        } else {
            self.unavailable = self.unavailable.saturating_add(1);
        }
    }

    fn bp(&self) -> Option<[Interval;2]> {
        let [entry,mid,touch] = self.money?;
        let rate = |x: Interval| x.div_positive(entry).ok()?.scale(10_000.).ok();
        Some([rate(mid)?,rate(touch)?])
    }
}

impl MaturedPrice {
    fn included_in(&self, side: usize, execution: &Watermark, value: &Watermark,
        applied: &mm_core::control::model::FillPriceResidualLaw,
    ) -> bool {
        execution.covers(&self.matured_at) && value.covers(&self.matured_at)
            && applied.labels[side] >= self.fitted.labels[side]
    }
}

impl SideEvidence {
    fn consume(&mut self, side: usize, sequence: u64, record: &mm_core::engine::DecisionRecord,
        state: &State, chosen: usize,
    ) {
        let Some(sample) = &self.pending else { return };
        let Some(model) = &state.model else { return };
        let applied = model.execution.price_residual;
        let through = &model.execution.evidence.through;
        if !sample.included_in(side, through, &record.epochs.value_through, &applied)
            || record.epochs.model_sha256 != record.decision.model_sha256
        { return; }
        self.last_consumed = Some(Consumption {
            sample: self.pending.take().expect("pending sample"),
            decision_sequence: sequence, epochs: record.epochs.clone(), execution_through: through.clone(),
            applied, advantage: record.decision.evaluated[chosen].score,
            commands: record.plan.commands.iter().map(|c| CommandEvidence {
                id: c.id, attempted_ns: None, sent_ns: None, status: None,
            }).collect(),
        });
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionLabels {
    sides: [SideEvidence; 2],
    /// Immature labels in decision order.
    labels: std::collections::VecDeque<DecisionLabel>,
    /// The versions those labels were frozen under.
    versions: BTreeMap<u64, LabelVersion>,
    unplaced_fills: Vec<UnplacedFill>,
    counts: LabelCounts,
    /// Zero fill, partial fill and full fill (right-censored for service)
    /// under complete exposure to the step's end.
    classes: [ClassScores; 3],
    /// Steps an own command ended, with the lower bound of its effect,
    /// awaiting the settlement of their generations (`truncate`).
    truncated: Vec<CensoredStep>,
    /// Those of them scored as right-censored (`OwnActionCensored`).
    own_action_censored: OwnActionCensored,
    fees: FeeScores,
    /// The conditional price response of own fills, both sides.
    price: super::price_tilt::PriceTilt,
    service: super::service::ServiceCalibration,
}

/// A booked trade's exact ledger fee in money, enclosed
/// from the integer money atoms and the finer ledger residual. A rebate is
/// negative. None while the fee is not booked or its scale cannot be read.
fn booked_fee(
    contract: &mm_core::contracts::Contract,
    trade: &mm_core::ledger::Trade,
) -> Option<Interval> {
    let fee = trade.fee?;
    let money_units = 10_i128.checked_pow(u32::from(contract.money_decimals))?;
    let residual_units = 10_i128.checked_pow(u32::from(mm_core::RESIDUAL_DECIMALS))?;
    Interval::from_integer(fee)
        .div_positive(mm_core::control::interval::Interval::from_integer(money_units)).ok()?
        .add(mm_core::control::interval::Interval::from_integer(trade.fee_residual)
            .div_positive(mm_core::control::interval::Interval::from_integer(residual_units)).ok()?)
        .ok()
}

impl DecisionLabels {
    /// The fill forecast counts by cause and leaves, for the run log.
    pub(super) fn forecast_counts(&self) -> ForecastCounts {
        self.counts.forecast.clone()
    }
    pub(super) fn service_revision(&self) -> u64 { self.service.revision }
    pub(super) fn service_observations_for(&self, condition: mm_core::control::model::ServiceCondition) -> u64 {
        self.service.observations_for(condition)
    }
    /// The service rows the queue block publishes (`queue_forgetting`).
    pub(super) fn service_law(&self, queue_forgetting: &Forgetting) -> mm_core::control::model::ConditionalServiceLaw {
        self.service.law(queue_forgetting)
    }

    fn drop_label(&mut self, index: usize) -> DecisionLabel {
        let label = self.labels.remove(index).expect("existing decision label");
        self.retire_version(label.version);
        label
    }

    fn retire_version(&mut self, version: u64) {
        // Only this version can have lost its final reader. A censored
        // step already owns the endpoint probabilities it needs.
        if !self.labels.iter().any(|held| held.version == version) {
            self.versions.remove(&version);
        }
    }

    fn fill_history_covers(
        label: &DecisionLabel,
        entry: &super::queue_entry::EntryFeedback,
        state: &State,
    ) -> bool {
        let (Some(closed), Some(clock)) = (label.closed.as_ref(), label.execution_clock) else {
            return false;
        };
        let Some([first_ms, end_ms]) = clock.history_window_ms(label.decided_ns, closed.observed_ns) else {
            return false;
        };
        end_ms > first_ms && entry.decision_fills_cover(state, first_ms, end_ms - 1)
    }

    fn settled_generation(state: &State, order_id: u64, generation: Option<u64>) -> mm_core::Result<Option<mm_core::engine::SettledNativeTerminal>> {
        let Some(generation) = generation else { return Ok(None) };
        let key = mm_core::joint::control::OrderKey { id: order_id, generation };
        state.settled_native_terminal(&key)
    }

    /// Identify the generation exposed at the label's end after the chosen
    /// amendment. Its effective time must be ordered in the frozen cut clock.
    fn label_execution_generation(label: &DecisionLabel, state: &State) -> Option<u64> {
        let Some(replacement) = label.amend_generation else {
            return label.generation;
        };
        let original = label.generation?;
        let receipt = label.command_id.and_then(|id| state.commands.get(&id))
            .and_then(|intent| intent.receipt.as_ref())?;
        use mm_core::engine::ReceiptOutcome;
        match receipt.outcome {
            ReceiptOutcome::Rejected | ReceiptOutcome::AmendCancelled => return Some(original),
            ReceiptOutcome::Accepted => {}
        }
        let effective_ms = receipt.effective_ms?;
        let closed = label.closed.as_ref()?;
        let clock = label.execution_clock?;
        clock.history_window_ms(label.decided_ns, closed.observed_ns)?;
        let [first_ns, last_ns] = clock.transaction_range_ns(effective_ms)?;
        if last_ns <= closed.observed_ns {
            Some(replacement)
        } else if first_ns > closed.observed_ns {
            Some(original)
        } else {
            None
        }
    }

    fn label_generations_settled(label: &DecisionLabel, state: &State) -> mm_core::Result<bool> {
        if Self::settled_generation(
            state, label.order_id, Self::label_execution_generation(label, state),
        )?.is_none() {
            return Ok(false);
        }
        if let Some(other) = &label.other {
            return Ok(Self::settled_generation(state, other.order_id, other.generation)?.is_some());
        }
        Ok(true)
    }

    fn generation_unfilled(state: &State, order_id: u64, generation: Option<u64>) -> mm_core::Result<bool> {
        Ok(Self::settled_generation(state, order_id, generation)?.is_some_and(|terminal| terminal.filled == 0))
    }

    fn label_generations_unfilled(label: &DecisionLabel, state: &State) -> mm_core::Result<bool> {
        if !Self::generation_unfilled(
            state, label.order_id, Self::label_execution_generation(label, state),
        )? {
            return Ok(false);
        }
        if let Some(other) = &label.other {
            return Self::generation_unfilled(state, other.order_id, other.generation);
        }
        Ok(true)
    }

    /// Check the venue-committed generation against the frozen exposure.
    /// A replacement generation is eligible only when the accepted amend's
    /// effective interval proves it was active by the exposure end.
    /// Reconstruct settled cumulative bookings when the learner missed WAL
    /// records. The latest terminal certifies the full order identity set;
    /// each execution still needs frozen-cut, endpoint and generation proof.
    fn recover_settled_fills(&mut self, index: usize, state: &State) -> mm_core::Result<bool> {
        let label = &self.labels[index];
        let lot = state.config.contract.units().lot;
        if lot <= 0 {
            return Ok(false);
        }
        let orders = [
            Some(label.order_id),
            label.other.as_ref().map(|other| other.order_id),
        ];
        let mut recovered = Vec::new();
        for order_id in orders.into_iter().flatten() {
            let Some(managed) = state.orders.get(&order_id) else {
                return Ok(false);
            };
            // The durable terminal is for the order's latest generation. A
            // label can end at an earlier generation when subsequent writes
            // arrived while its WAL segment was unavailable. Use the latest
            // terminal only to certify that Core's cumulative identity set is
            // complete, then attribute each booking below against the frozen
            // exposure generation and clock.
            let Some(terminal) = Self::settled_generation(
                state, order_id, Some(managed.generation),
            )? else {
                return Ok(false);
            };
            if !managed.order.terminal || managed.order.filled != terminal.filled {
                return Ok(false);
            }
            let mut quantity = 0_i64;
            for (id, amount) in managed.order.trades_in(0, u64::MAX) {
                let Some(trade) = state.ledger.lookup_trade(id)? else {
                    return Ok(false);
                };
                if trade.managed_order_id != Some(order_id) || trade.quantity != amount
                    || amount <= 0 || amount % lot != 0
                {
                    return Ok(false);
                }
                quantity = quantity.checked_add(amount).ok_or("recovered fill quantity overflow")?;
                if label.fills.contains(&id)
                    || label.other.as_ref().is_some_and(|other| other.fills.contains(&id))
                {
                    continue;
                }
                let fill = UnplacedFill {
                    sequence: 0,
                    state_sequence: 0,
                    recovered_booking: true,
                    order_id,
                    generation: trade.managed_order_generation,
                    native_trade_id: trade.native_trade_id,
                    trade_id: id,
                    execution_ms: trade.execution_ms,
                    received_ns: None,
                    price: trade.price,
                    side: trade.side,
                    lots: amount / lot,
                };
                let already_pending = if let Some(pending) = self.unplaced_fills
                    .iter_mut().find(|pending| pending.trade_id == id)
                {
                    if pending.order_id != order_id {
                        return Err("recovered fill identity conflicts with its pending order".into());
                    }
                    *pending = fill;
                    true
                } else {
                    false
                };
                match label.fill_time_match(fill) {
                    FillTimeMatch::Outside => continue,
                    FillTimeMatch::Uncertain => return Ok(false),
                    FillTimeMatch::Inside => {}
                }
                let Some(generation) = fill.generation else {
                    return Ok(false);
                };
                match label.fill_generation_match(order_id, generation, state) {
                    Some(false) => continue,
                    None => return Ok(false),
                    Some(true) => {}
                }
                if !already_pending {
                    recovered.push(fill);
                }
            }
            if quantity != terminal.filled {
                return Ok(false);
            }
        }
        self.unplaced_fills.extend(recovered);
        Ok(true)
    }

    /// Consume one matured label, once: its forward errors, its fees and
    /// its price residual.
    fn sample_price(&mut self, label: &DecisionLabel, state: &State, cut: (u64, [u8; 32]), side: usize,
        filled_lots: u64, forecast: f64, realized: f64,
    ) {
        let evidence = &mut self.sides[side];
        evidence.scored = evidence.scored.saturating_add(1);
        evidence.filled_lots = evidence.filled_lots.saturating_add(filled_lots);
        evidence.markout_lot_ticks += if side == 0 { realized } else { -realized };
        if evidence.pending.is_some() { return; }
        let (order_id, generation) = if side == usize::from(label.side < 0) {
            (label.order_id, label.generation)
        } else if let Some(other) = &label.other { (other.order_id, other.generation) } else { return };
        let fitted = self.price_tilt_reading().0;
        let evidence = &mut self.sides[side];
        evidence.sampled = evidence.sampled.saturating_add(1);
        evidence.pending = Some(MaturedPrice {
            decision_sequence: label.decision_sequence, order_id, generation,
            version: self.versions.get(&label.version).cloned(),
            matured_at: Watermark { sequence: cut.0, chain_sha256: mm_core::journal::hex(&cut.1) },
            matured_ns: state.clock_ns, endpoint_ns: label.endpoint_ns,
            filled_lots, forecast_lot_ticks: forecast, realized_lot_ticks: realized, fitted,
        });
    }

    fn mature(&mut self, label: DecisionLabel, state: &State, cut: (u64, [u8; 32]), queue_forgetting: &mut Forgetting) {
        if label.action == LabelAction::Keep
            && !label.endpoint_interrupted
            && let Some(closed) = &label.closed
            && !closed.clock_interrupted && !closed.needs_history && closed.single_service_print
            && closed.competing_commands.is_empty()
            && let Some(condition) = closed.service_condition
            && let Some(ahead) = closed.service_ahead.as_ref()
            && let Ok(filled) = u64::try_from(label.filled_lots)
            && let Some(control) = state.control.as_ref()
        {
            self.service.observe(condition, filled, ahead, closed.observed_ns, queue_forgetting,
                control.continuation.inventory_boundary.maximum_solver_work,
                state.calibration_index_budget_bytes() as usize);
        }
        if !label.endpoint_interrupted
            && let Some(closed) = &label.closed
            && !closed.clock_interrupted && !closed.needs_history && closed.single_service_print
            && closed.competing_commands.is_empty()
            && let Some(condition) = closed.other_service_condition
            && let Some(ahead) = closed.other_service_ahead.as_ref()
            && let Some(other) = &label.other
            && let Ok(filled) = u64::try_from(other.filled_lots)
            && let Some(control) = state.control.as_ref()
        {
            self.service.observe(condition, filled, ahead, closed.observed_ns, queue_forgetting,
                control.continuation.inventory_boundary.maximum_solver_work,
                state.calibration_index_budget_bytes() as usize);
        }
        let filled = label.filled_lots.min(label.lots).max(0);
        let class = if filled == 0 { 0 } else if filled < label.lots { 1 } else { 2 };
        let change = label.endpoint_touch.filter(|_| !label.endpoint_interrupted)
            .map(|[bid,ask]| (bid as f64 + ask as f64) * 0.5 / state.config.contract.units().tick as f64
                - label.reference_ticks);
        let lot_mark = if filled == 0 { Some(0.0) } else { change.map(|change| filled as f64 * change) };
        let scores = &mut self.classes[class];
        scores.labels = scores.labels.saturating_add(1);
        scores.priced = scores.priced.saturating_add(u64::from(lot_mark.is_some()));
        if let Some(base) = &label.base {
            scores.base.score(base, filled as f64, lot_mark);
        }
        if let Some(corrected) = &label.corrected {
            scores.corrected.score(corrected, filled as f64, lot_mark);
        }
        if let Some(closed) = &label.closed {
            self.counts.ended_before_resting = self.counts.ended_before_resting
                .saturating_add(u64::from(label.action == LabelAction::Post && !closed.resting));
            if label.front && closed.resting
                && let Some(served) = closed.served_lots.filter(|served| *served > 0)
            {
                let expected = served.min(label.lots);
                self.counts.front_service_labels = self.counts.front_service_labels.saturating_add(1);
                self.counts.front_service_shortfall_lots += (expected - filled).max(0);
                self.counts.front_service_excess_lots += (filled - expected).max(0);
            }
        }
        if let Some(other) = &label.other {
            let other_filled = other.filled_lots.min(other.max_lots).max(0);
            // The other order's window: y = F·ΔM, a real zero without a fill.
            let realized = if other_filled == 0 { Some(0.0) } else { change.map(|change| other_filled as f64 * change) };
            match (realized, other.lot_mark_ticks, other.lot_mark_sensitivity, other.applied_tilt) {
                (Some(realized), Some(corrected), Some(response), Some(applied)) => {
                    if self.price.label(usize::from(label.side >= 0), label.decided_ns, label.endpoint_ns,
                        other_filled as u64, realized, corrected, response, applied, other.base_lot_mark_ticks) {
                        self.sample_price(&label, state, cut, usize::from(label.side >= 0), other_filled as u64, corrected, realized);
                    } else { self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1); }
                }
                _ => self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1),
            }
            let joint = (filled as f64) * other_filled as f64;
            self.counts.two_sided_labels = self.counts.two_sided_labels.saturating_add(1);
            self.counts.two_sided_both_filled = self.counts.two_sided_both_filled
                .saturating_add(u64::from(filled > 0 && other_filled > 0));
            self.counts.two_sided_joint_probability += other.joint_probability;
            self.counts.two_sided_joint_lots += other.joint_lots;
            self.counts.two_sided_realized_joint_lots += joint;
        }
        // The window label of the main order against its frozen corrected
        // forecast and response; every matured label enters, zero fills
        // with y = 0, so the fit is not conditioned on the fill.
        match (lot_mark, label.corrected.as_ref(), label.corrected.as_ref().and_then(|corrected| corrected.lot_mark_sensitivity.zip(corrected.applied_tilt))) {
            (Some(realized), Some(corrected), Some((response, applied))) => {
                if self.price.label(usize::from(label.side < 0), label.decided_ns, label.endpoint_ns,
                    filled as u64, realized, corrected.lot_mark_ticks, response, applied,
                    label.base.as_ref().map(|base| base.lot_mark_ticks)) {
                    self.sample_price(&label, state, cut, usize::from(label.side < 0), filled as u64, corrected.lot_mark_ticks, realized);
                } else { self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1); }
            }
            _ => self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1),
        }
    }

    fn settle_label_fees(&mut self, index: usize, state: &State, mature: bool) -> mm_core::Result<()> {
        let label = &self.labels[index];
        let touch = label.endpoint_touch.filter(|_| mature && !label.endpoint_interrupted
            && label.closed.as_ref().is_some_and(|c| c.fills_final && !c.clock_interrupted));
        let trades = label.fills.iter().chain(label.other.iter().flat_map(|other| &other.fills))
            .map(|&id| {
                let trade = state.ledger.lookup_trade(id)?.ok_or("placed fill is missing from the ledger")?;
                Ok((id, trade))
            })
            .collect::<mm_core::Result<Vec<_>>>()?;
        let units = state.config.contract.units();
        for (id, trade) in trades {
            let side = &mut self.sides[usize::from(trade.side < 0)];
            if units.lot > 0 && units.tick > 0 {
                let lots = u64::try_from(trade.quantity / units.lot).map_err(|_| "invalid spread quantity")?;
                side.spread_lots = side.spread_lots.checked_add(lots).ok_or("spread lots overflow")?;
                side.spread_lot_ticks += trade.side as f64 * lots as f64
                    * (label.reference_ticks - trade.price as f64 / units.tick as f64);
            }
            if self.fees.awaiting.get(id)?.is_some() {
                continue;
            }
            match trade.maker {
                Some(false) => {}
                Some(true) if trade.fee.is_some() => {
                    let fee = self.fees.book(&state.config.contract, &trade, label.maker_fee, state.clock_ns)?;
                    side.markout.observe(&state.config.contract, &trade, touch);
                    side.maker_fees_money += fee;
                    side.maker_fees_observed = side.maker_fees_observed.saturating_add(1);
                }
                _ => {
                    self.fees.awaiting.insert(id, (label.maker_fee, touch), state.calibration_index_budget_bytes())?;
                }
            }
        }
        Ok(())
    }

    fn censor(&mut self, index: usize, state: &State) -> mm_core::Result<()> {
        self.settle_label_fees(index, state, false)?;
        self.drop_label(index);
        Ok(())
    }

    /// Freeze both ends of the competing write's effect interval. Settlement
    /// can still change fill attribution, but no later event needs the curve.
    fn truncate(&mut self, index: usize, effect_ns: [u64; 2], state: &State) -> mm_core::Result<()> {
        self.settle_label_fees(index, state, false)?;
        let label = self.drop_label(index);
        if label.generation.is_some() && label.other.as_ref().is_none_or(|other| other.generation.is_some()) {
            self.truncated.push(CensoredStep::freeze(label, effect_ns));
        }
        Ok(())
    }

    /// A competing write can precede the public endpoint, in which case
    /// there is no Closed record. Require a settled native order, then
    /// attribute executions by their own generation and frozen clock.
    /// Never take an absent order or incomplete trade history as zero.
    fn censored_outcome(step: &CensoredStep, state: &State) -> mm_core::Result<CensoredOutcome> {
        use CensoredOutcome::*;
        let [lower, upper] = step.effect_ns;
        if lower > upper || upper < step.decided_ns { return Ok(Unattributed); }
        let orders = std::iter::once((step.order_id, step.generation, step.amend_generation))
            .chain(step.other.map(|(id, generation)| (id, generation, None)));
        // Do not reopen archived trades for a settled leg while its peer
        // is still working. A later generation cannot certify zero fills
        // for the generation the forecast named.
        for (id, generation, amendment) in orders.clone() {
            let Some(generation) = generation else { return Ok(Unattributed) };
            let Some(order) = state.orders.get(&id) else { return Ok(Pending) };
            if !order.order.terminal { return Ok(Pending); }
            let Some(terminal) = Self::settled_generation(state, id, Some(order.generation))?
                else { return Ok(Pending) };
            if order.generation != generation && Some(order.generation) != amendment
                || terminal.filled != order.order.filled {
                return Ok(Unattributed);
            }
        }
        if step.filled { return Ok(Observed(true)); }
        let mut uncertain = false;
        for (id, generation, amendment) in orders {
            let order = &state.orders[&id].order;
            if order.filled == 0 { continue; }
            let Some(clock) = step.execution_clock.filter(|c| c.history_window_ms(step.decided_ns, upper).is_some())
                else { uncertain = true; continue };
            let mut quantity = 0i64;
            for (trade_id, lots) in order.trades_in(0, u64::MAX) {
                let Some(trade) = state.ledger.lookup_trade(trade_id)? else {
                    uncertain = true;
                    continue;
                };
                if trade.quantity != lots || trade.managed_order_id.is_some_and(|order_id| order_id != id) {
                    uncertain = true;
                    continue;
                }
                quantity = quantity.checked_add(lots).ok_or("censored trade quantity overflow")?;
                if trade.managed_order_generation.is_some_and(|g| Some(g) != generation && Some(g) != amendment) {
                    continue;
                }
                let Some([first, last]) = trade.execution_ms.and_then(|ms| clock.transaction_range_ns(ms)) else {
                    uncertain = true;
                    continue;
                };
                if last <= step.decided_ns || first > upper { continue; }
                if trade.managed_order_generation.is_some() && first > step.decided_ns && last <= upper {
                    return Ok(Observed(true));
                }
                uncertain = true;
            }
            uncertain |= quantity != order.filled;
        }
        Ok(if uncertain { Unattributed } else { Observed(false) })
    }

    /// The truncated steps whose generations have settled, scored on what
    /// they showed up to the effect (`censored_outcome`): a fill by the
    /// effect's upper bound scores F_t > 0 there; none scores F_t = 0 at its
    /// lower bound (no fill by the upper bound means none by the lower);
    /// a fill that cannot be placed is not scored (unattributed).
    fn resolve_truncated(&mut self, state: &State) -> mm_core::Result<()> {
        let mut failure = None;
        self.truncated.retain(|step| {
            if failure.is_some() { return true; }
            let [effect_from_ns, effect_to_ns] = step.effect_ns;
            match Self::censored_outcome(step, state) {
                Err(error) => {
                    failure = Some(error);
                    return true;
                }
                Ok(CensoredOutcome::Pending) => return true,
                Ok(CensoredOutcome::Observed(filled)) => {
                    let censored = &mut self.own_action_censored;
                    censored.labels = censored.labels.saturating_add(1);
                    if filled {
                        censored.filled = censored.filled.saturating_add(1);
                    } else {
                        censored.unfilled = censored.unfilled.saturating_add(1);
                    }
                    let width = effect_to_ns.saturating_sub(effect_from_ns);
                    censored.largest_effect_width_ns = censored.largest_effect_width_ns.max(width);
                    *censored.effect_width_log2.entry(u64::BITS - width.saturating_sub(1).leading_zeros()).or_default() += 1;
                    for (reads, scores) in [(&step.base, &mut censored.base), (&step.corrected, &mut censored.corrected)] {
                        if let Some((probability, error)) = reads[usize::from(filled)] {
                            scores.observe(probability, filled, error);
                        }
                    }
                }
                Ok(CensoredOutcome::Unattributed) => {
                    self.own_action_censored.unattributed = self.own_action_censored.unattributed.saturating_add(1);
                }
            }
            false
        });
        failure.map_or(Ok(()), Err)
    }

    /// The realized prediction price at the common endpoint `at_ns`, ticks:
    /// M̃ = mid + Ψ(W; h) has W = 0 there, so it is the mid of the last
    /// committed best quote received at or before it, in the coordinate of
    /// the frozen `reference_ticks` (`InventoryReview::point_reference_ticks`).
    fn touch_at(before: &State, after: &State, at_ns: u64) -> Option<[i64;2]> {
        [after.last_ticker.as_ref(), before.last_ticker.as_ref()].into_iter().flatten()
            .filter(|ticker| ticker.receive_ns <= at_ns && ticker.bid > 0 && ticker.ask >= ticker.bid)
            .max_by_key(|ticker| ticker.receive_ns)
            .map(|ticker| [ticker.bid, ticker.ask])
    }

    pub(super) fn resume_after_gap(
        &mut self, state: &State, cut: (u64, [u8; 32]), entry: &super::queue_entry::EntryFeedback, queue_forgetting: &mut Forgetting,
    ) -> mm_core::Result<()> {
        self.settle_fees(state, &Event::Restart, state)?;
        // Reconcile a restored version table once, then retire on removal.
        self.versions.retain(|version, _| self.labels.iter().any(|label| label.version == *version));
        self.interrupt(state, true)?;
        let mut index = 0;
        while index < self.labels.len() {
            let label = &self.labels[index];
            let closed = label.closed.as_ref().expect("interruption retains closed labels");
            if !closed.competing_commands.is_empty() {
                self.counts.interrupted = self.counts.interrupted.saturating_add(1);
                self.censor(index, state)?;
                continue;
            }
            let closed = self.labels[index].closed.as_mut().expect("closed label");
            closed.needs_history |= !closed.fills_final;
            index += 1;
        }
        let mut index = 0;
        while index < self.labels.len() {
            let closed = self.labels[index].closed.as_ref().expect("closed label");
            if self.refresh_closed_commands(index, state, &Event::Restart, state, closed.observed_ns)? {
                index += 1;
            }
        }
        self.finish_closed(state, cut, entry, queue_forgetting)?;
        self.finish_blocks(decision_floor_ns(state));
        Ok(())
    }

    /// Retain closed exposures with a known command ordering. The missing
    /// public suffix cannot supply an endpoint price or close an open step.
    fn interrupt(&mut self, state: &State, clock_interrupted: bool) -> mm_core::Result<()> {
        let mut index = 0;
        while index < self.labels.len() {
            let label = &mut self.labels[index];
            if let Some(closed) = label.closed.as_mut() {
                closed.clock_interrupted |= clock_interrupted;
                label.endpoint_interrupted |= label.endpoint_touch.is_none();
                index += 1;
            } else {
                self.counts.interrupted = self.counts.interrupted.saturating_add(1);
                self.censor(index, state)?;
            }
        }
        self.prune_pending();
        Ok(())
    }

    fn refresh_closed_commands(
        &mut self, index: usize, before: &State, event: &Event, after: &State, through_ns: u64,
    ) -> mm_core::Result<bool> {
        use mm_core::engine::CommandStatus;

        let label = &self.labels[index];
        if label.closed.as_ref().is_some_and(|closed| closed.fills_final) {
            return Ok(true);
        }
        let own = label.command_id.and_then(|id| after.commands.get(&id));
        if label.closed.as_ref().is_some_and(|closed| {
            closed.clock_interrupted && !closed.chosen_sent_before_end
        }) {
            self.counts.unexecuted_labels = self.counts.unexecuted_labels.saturating_add(1);
            self.censor(index, after)?;
            return Ok(false);
        }
        let competing = competing_write(label, before, after, event, through_ns);
        let unscored = match (own.map(|intent| intent.status), label.action) {
            (Some(CommandStatus::Rejected), LabelAction::Post) => Some(&mut self.counts.rejected),
            (Some(CommandStatus::Abandoned), _) => Some(&mut self.counts.unanswered),
            _ if !label.command_sent_by(after, through_ns) && !own.is_some_and(|intent| {
                intent.sent_ns.is_none()
                    && intent.attempted_ns.is_some_and(|at| at <= through_ns)
                    && matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
            }) => Some(&mut self.counts.unexecuted_labels),
            _ => match &competing {
                CompetingWrite::Clear | CompetingWrite::Pending(_) => None,
                CompetingWrite::Effective(_) => Some(&mut self.counts.truncated_by_own_action),
                CompetingWrite::Unordered => Some(&mut self.counts.unordered_command_effect),
            },
        };
        if let Some(count) = unscored {
            *count = count.saturating_add(1);
            if let CompetingWrite::Effective(effect_ns) = competing {
                self.truncate(index, effect_ns, after)?;
            } else {
                self.censor(index, after)?;
            }
            return Ok(false);
        }
        let closed = self.labels[index].closed.as_mut().expect("closed label");
        closed.competing_commands = match competing {
            CompetingWrite::Pending(ids) => ids,
            _ => Vec::new(),
        };
        Ok(true)
    }

    fn finish_closed(
        &mut self,
        state: &State,
        cut: (u64, [u8; 32]),
        entry: &super::queue_entry::EntryFeedback,
        queue_forgetting: &mut Forgetting,
    ) -> mm_core::Result<()> {
        self.resolve_truncated(state)?;
        let mut index = 0;
        while index < self.labels.len() {
            let label = &mut self.labels[index];
            if label.closed.as_ref().is_some_and(|closed| closed.competing_commands.is_empty()) {
                for forecast in [&mut label.corrected, &mut label.base].into_iter().flatten() {
                    forecast.trace = None;
                }
            }
            let Some(closed) = label.closed.as_ref().filter(|closed| {
                closed.competing_commands.is_empty() && label.command_sent_by_end(state, closed.observed_ns)
                    && label.command_resolved(state)
            }) else {
                index += 1;
                continue;
            };
            let is_print = matches!(closed.end, StepEnd::Print(_));
            let history = Self::fill_history_covers(label, entry, state);
            let no_fills = label.filled_lots == 0
                && label.other.as_ref().is_none_or(|other| other.filled_lots == 0)
                && Self::label_generations_unfilled(label, state)?;
            let terminal_settled = Self::label_generations_settled(label, state)?;
            let clock_covers_step = label.execution_clock.is_some_and(|clock| {
                clock.history_window_ms(label.decided_ns, closed.observed_ns).is_some()
            });
            // On a continuous WAL, Core terminal settlement guarantees the
            // executions were booked and seen by this learner. After a gap,
            // a complete history, cumulative zero or the recovered settled
            // order's booking identities must certify quantity.
            let terminal_complete = !closed.needs_history
                && terminal_settled && (is_print || clock_covers_step);
            let needs_history = closed.needs_history;
            let ready = closed.fills_final || no_fills || history || terminal_complete;
            let recovered = !ready && needs_history && clock_covers_step
                && self.recover_settled_fills(index, state)?;
            let uncertain_fill = self.place_pending_fills(index, state);
            if uncertain_fill {
                // Keep the label open while exact time or generation
                // attribution is unresolved. A settled quantity alone cannot
                // turn an ambiguous booking into a zero-fill label.
                self.labels[index].closed.as_mut().expect("closed label").fills_final = false;
                index += 1;
                continue;
            }
            let fills_final = ready || recovered;
            let cannot_order = !needs_history && terminal_settled && !fills_final;
            if cannot_order {
                let count = if is_print {
                    &mut self.counts.unidentified_generation_labels
                } else {
                    &mut self.counts.unmatched_at_non_print_end
                };
                *count = count.saturating_add(1);
                self.censor(index, state)?;
                continue;
            }
            let label = &self.labels[index];
            let awaiting_endpoint = (label.filled_lots > 0
                || label.other.as_ref().is_some_and(|other| other.filled_lots > 0))
                && !label.endpoint_interrupted && state.clock_ns < label.endpoint_ns;
            self.labels[index].closed.as_mut().expect("closed label").fills_final = fills_final;
            if !fills_final || awaiting_endpoint {
                index += 1;
                continue;
            }
            self.settle_label_fees(index, state, true)?;
            let label = self.labels.remove(index).expect("closed label");
            let version = label.version;
            self.mature(label, state, cut, queue_forgetting);
            self.retire_version(version);
        }
        self.prune_pending();
        Ok(())
    }

    fn finish_blocks(&mut self, decision_floor_ns: u64) {
        // A later label can join a block only through a window starting
        // before the block ends: the earliest open label or future cut.
        let earliest = self.labels.iter()
            .filter(|label| !label.endpoint_interrupted)
            .map(|label| label.decided_ns)
            .chain(Some(decision_floor_ns))
            .min()
            .unwrap_or(decision_floor_ns);
        self.price.retire_before(earliest);
    }

    fn prune_pending(&mut self) {
        let before = self.unplaced_fills.len();
        self.unplaced_fills.retain(|fill| self.labels.iter().any(|label| label.covers_order(fill.order_id)));
        self.counts.fills_outside_labels = self.counts.fills_outside_labels
            .saturating_add((before - self.unplaced_fills.len()) as u64);
    }

    /// Consume placed identities once. Keep incomplete evidence until the
    /// ledger can revise it or a complete history requires censoring.
    fn place_pending_fills(&mut self, index: usize, state: &State) -> bool {
        let label = &mut self.labels[index];
        if label.closed.as_ref().is_none_or(|closed| closed.fills_final) {
            return false;
        }
        let mut uncertain = false;
        self.unplaced_fills.retain(|fill| {
            if !label.covers_order(fill.order_id) {
                return true;
            }
            let before_cut = label.core_cut_sequence.filter(|_| fill.state_sequence != 0)
                .map_or(fill.sequence <= label.decision_sequence, |cut| fill.state_sequence <= cut);
            if (before_cut && !fill.recovered_booking) || label.prints_through.zip(fill.native_trade_id)
                .is_some_and(|(through, native)| native <= through)
            {
                self.counts.fills_before_cut = self.counts.fills_before_cut.saturating_add(1);
                return false;
            }
            match label.fill_time_match(*fill) {
                FillTimeMatch::Outside => {
                    self.counts.fills_outside_labels = self.counts.fills_outside_labels.saturating_add(1);
                    false
                }
                FillTimeMatch::Inside => {
                    if let Some(generation) = fill.generation {
                        match label.fill_generation_match(fill.order_id, generation, state) {
                            Some(false) => {
                                self.counts.fills_outside_labels =
                                    self.counts.fills_outside_labels.saturating_add(1);
                                return false;
                            }
                            None => {
                                uncertain = true;
                                return true;
                            }
                            Some(true) => {}
                        }
                    }
                    if label.attribute_fill(*fill) {
                        false
                    } else {
                        uncertain = true;
                        true
                    }
                }
                _ => {
                    uncertain = true;
                    true
                }
            }
        });
        uncertain
    }

    fn fill(&mut self, sequence: u64, state_sequence: u64, previous: Option<&mm_core::ledger::Trade>,
        trade: &mm_core::ledger::Trade, lot: i64, historical: bool, received_ns: u64,
    ) {
        let Some(order_id) = trade.managed_order_id else { return };
        let generation = trade.managed_order_generation;
        let pending = self.unplaced_fills.iter_mut().find(|held| held.trade_id == trade.id);
        if let Some(held) = pending {
            held.generation = generation;
            held.native_trade_id = trade.native_trade_id;
            held.execution_ms = trade.execution_ms;
            held.received_ns.get_or_insert(received_ns);
            return;
        }
        if previous.is_some() && !historical {
            return;
        }
        if self.labels.iter().any(|label| label.fills.contains(&trade.id)
            || label.other.as_ref().is_some_and(|other| other.fills.contains(&trade.id)))
        {
            return;
        }
        if !self.labels.iter().any(|label| label.covers_order(order_id)
            && !label.closed.as_ref().is_some_and(|closed| closed.fills_final))
        {
            if previous.is_none() {
                self.counts.fills_outside_labels = self.counts.fills_outside_labels.saturating_add(1);
            }
            return;
        }
        if previous.is_none() {
            self.counts.fills_without_generation = self.counts.fills_without_generation
                .saturating_add(u64::from(generation.is_none()));
            self.counts.fills_without_identity = self.counts.fills_without_identity
                .saturating_add(u64::from(trade.native_trade_id.is_none()));
        }
        let fill = UnplacedFill {
            sequence, state_sequence, recovered_booking: previous.is_some(),
            order_id, generation, native_trade_id: trade.native_trade_id,
            trade_id: trade.id, execution_ms: trade.execution_ms, received_ns: Some(received_ns), price: trade.price,
            side: trade.side, lots: trade.quantity / lot,
        };
        if previous.is_none() || self.labels.iter().any(|label| {
            label.covers_order(order_id)
                && label.closed.as_ref().is_some_and(|closed| closed.needs_history)
                && label.fill_time_match(fill) != FillTimeMatch::Outside
                && !label.prints_through.zip(fill.native_trade_id).is_some_and(|(through, native)| native <= through)
        }) {
            self.unplaced_fills.push(fill);
        }
    }

    /// Open a label for every order the chosen action leaves working, with
    /// its fill forecast formed here from the cut the decision read
    /// (`State::decision_fill_forecasts`: the joint law with and without
    /// the private calibration), off the Trader's decision path. A forecast
    /// that cannot be formed records the label as missing. An order whose
    /// label is still open is the same exposure, not a new label.
    fn decision(&mut self, sequence: u64, record: &mm_core::engine::DecisionRecord, before: &State) {
        let decision = &record.decision;
        let chosen = match &decision.choice {
            Choice::Unknown(_) => {
                self.counts.unknown_decisions = self.counts.unknown_decisions.saturating_add(1);
                return;
            }
            Choice::Baseline => decision.baseline,
            Choice::Candidate(index) => {
                if record.certificate.is_none() {
                    self.counts.unsent_decisions = self.counts.unsent_decisions.saturating_add(1);
                    return;
                }
                *index
            }
        };
        if decision.evaluated.get(chosen).is_none() {
            return;
        }
        // The preceding state supplies resting generations only for its own cut.
        if record.sequence != before.sequence {
            self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            return;
        }
        for (side, evidence) in self.sides.iter_mut().enumerate() {
            evidence.consume(side, sequence, record, before, chosen);
        }
        let Ok(maker_fee) = mm_core::control::reward::MakerFee::new(&before.config.contract, decision.now_ns) else {
            self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            return;
        };
        let (mut forecasts, mut joint_fill_forecast) = match crate::model_lifecycle::resource_pressure::with_solver_memory(|| {
            before.decision_fill_forecasts(
                decision, crate::model_lifecycle::resource_pressure::check_solver_memory,
                crate::model_lifecycle::resource_pressure::release_solver_scratch,
            )
        }) {
            Ok(formed) => {
                self.counts.forecast.record(&formed);
                if let Some(error) = formed.corrected_error {
                    self.counts.corrected_forecast_failures = self.counts.corrected_forecast_failures.saturating_add(1);
                    self.counts.last_corrected_forecast_error = Some(error);
                }
                if let Some(error) = formed.base_error {
                    self.counts.base_forecast_failures = self.counts.base_forecast_failures.saturating_add(1);
                    self.counts.last_base_forecast_error = Some(error);
                }
                (formed.orders, formed.joint)
            }
            Err(error) => {
                self.counts.forecast_setup_failures = self.counts.forecast_setup_failures.saturating_add(1);
                self.counts.last_forecast_setup_error = Some(error);
                match before.decision_fill_exposures(decision) {
                    Ok(exposures) => (exposures, None),
                    Err(error) => {
                        self.counts.exposure_setup_failures = self.counts.exposure_setup_failures.saturating_add(1);
                        self.counts.last_exposure_setup_error = Some(error);
                        self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
                        return;
                    }
                }
            }
        };
        if forecasts.is_empty() {
            if !record.plan.commands.is_empty() || before.orders.values().any(|managed| !managed.order.terminal && managed.order.total > managed.order.filled) {
                self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            }
            return;
        }
        for forecast in &mut forecasts {
            for prediction in [&mut forecast.base, &mut forecast.corrected] {
                if prediction.as_ref().is_some_and(|moments| !realizable(moments, forecast.lots)) {
                    *prediction = None;
                    self.counts.unrealizable_forecasts = self.counts.unrealizable_forecasts.saturating_add(1);
                }
            }
        }
        if let Some(joint) = joint_fill_forecast {
            let valid = if forecasts.len() == 2 {
                forecasts[0].corrected.as_ref().zip(forecasts[1].corrected.as_ref()).is_some_and(|(first, second)| {
                    // Rounding, and the error bounds the solves report: of
                    // the joint moments and of each side's probability.
                    let rounding = 64.0 * f64::EPSILON;
                    let (joint_error, sides_error) = (joint.error.max(0.0), first.error.max(0.0) + second.error.max(0.0));
                    let maximum_lots = forecasts[0].lots as f64 * forecasts[1].lots as f64;
                    joint.probability.is_finite() && joint.lots.is_finite()
                        && joint.probability >= (first.probability + second.probability - 1.0).max(0.0) - rounding - joint_error - sides_error
                        && joint.probability <= first.probability.min(second.probability) + rounding + joint_error + sides_error
                        && joint.lots + rounding * (1.0 + maximum_lots) + 2.0 * joint_error >= joint.probability
                        && joint.lots <= maximum_lots * joint.probability + (rounding + joint_error) * (1.0 + maximum_lots)
                })
            } else {
                false
            };
            if !valid {
                self.counts.two_sided_unrealizable = self.counts.two_sided_unrealizable.saturating_add(1);
                joint_fill_forecast = None;
            }
        }
        if forecasts.iter().any(|forecast| forecast.base.is_none() || forecast.corrected.is_none()) {
            self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
        }
        let execution_through = before.model.as_ref().map_or(0, |model| model.execution.evidence.through.sequence);
        let authorization = before.control.as_ref().map(|snapshot| snapshot.authorization_sha256.as_str());
        let command_of = |order_id: u64| record.plan.commands.iter().find(|command| match &command.action {
            Action::Post { key, .. } | Action::Cancel { key } | Action::Amend { key, .. } => key.id == order_id,
            Action::Reduce { .. } => false,
        });
        // Two orders share one step: one two-sided label when the jointly
        // frozen forecast exists and the other order is kept (a label
        // follows only its main order's command), the commanded order main.
        let groups: Vec<(usize, Option<usize>)> = match (forecasts.len(), joint_fill_forecast) {
            (2, Some(_)) if command_of(forecasts[0].order_id).is_none() => vec![(1, Some(0))],
            (2, Some(_)) if command_of(forecasts[1].order_id).is_none() => vec![(0, Some(1))],
            _ => (0..forecasts.len()).map(|index| (index, None)).collect(),
        };
        for (main, other_index) in groups {
            let frozen = &forecasts[main];
            let order_id = frozen.order_id;
            let ids = [Some(order_id), other_index.map(|index| forecasts[index].order_id)];
            if self.labels.iter().any(|label| ids.contains(&Some(label.order_id))
                || label.other.as_ref().is_some_and(|other| ids.contains(&Some(other.order_id))))
            {
                self.counts.overlapping_decisions = self.counts.overlapping_decisions.saturating_add(1);
                continue;
            }
            let other = other_index.zip(joint_fill_forecast).and_then(|(index, joint)| {
                let theirs = &forecasts[index];
                let their_probability = theirs.corrected.as_ref()?.probability;
                Some(OtherSide {
                    order_id: theirs.order_id, max_lots: theirs.lots,
                    generation: Some(theirs.generation), price_ticks: Some(theirs.price_ticks),
                    front: before.execution.orders.values().any(|order| order.order_id == theirs.order_id
                        && order.generation == theirs.generation && order.resting
                        && order.queue_track.as_ref().is_some_and(|queue| queue.reached)),
                    probability: their_probability, joint_probability: joint.probability, joint_lots: joint.lots,
                    base_lots: theirs.base.as_ref().map(|forecast| forecast.lots), corrected_lots: theirs.corrected.as_ref().map(|forecast| forecast.lots),
                    lot_mark_ticks: theirs.corrected.as_ref().map(|forecast| forecast.lot_mark_ticks),
                    lot_mark_sensitivity: theirs.corrected.as_ref().and_then(|forecast| forecast.lot_mark_sensitivity),
                    applied_tilt: theirs.corrected.as_ref().and_then(|forecast| forecast.applied_tilt),
                    base_lot_mark_ticks: theirs.base.as_ref().map(|forecast| forecast.lot_mark_ticks),
                    filled_lots: 0, fills: Vec::new(),
                })
            });
            let command = command_of(order_id);
            let (action, generation, amend_generation) = match command.map(|command| &command.action) {
                Some(Action::Post { .. }) => (LabelAction::Post, frozen.generation, None),
                Some(Action::Cancel { key }) => (LabelAction::Cancel, key.generation, None),
                Some(Action::Amend { key, new_generation, .. }) => (LabelAction::Amend, key.generation, Some(*new_generation)),
                Some(Action::Reduce { .. }) => continue,
                None => (LabelAction::Keep, frozen.generation, None),
            };
            // Each main order occurs once. Move its survival traces only
            // after overlap, action and joint-side checks have succeeded.
            let frozen = &mut forecasts[main];
            let (mut corrected, mut base) = (frozen.corrected.take(), frozen.base.take());
            // Only a competing write can consume the survival curves.
            if matches!(
                crate::model_lifecycle::resource_pressure::host_shortage(),
                Some(crate::model_lifecycle::background::Shortage::Memory | crate::model_lifecycle::background::Shortage::Unobserved)
            ) {
                for forecast in [&mut corrected, &mut base].into_iter().flatten() {
                    if forecast.trace.take().is_some() {
                        self.counts.traces_refused = self.counts.traces_refused.saturating_add(1);
                    }
                }
            }
            self.counts.opened = self.counts.opened.saturating_add(1);
            let version = match self.versions.iter().next_back().filter(|(_, held)| {
                held.model_sha256 == decision.model_sha256 && held.basis_sha256 == decision.basis_sha256
                    && held.authorization_sha256.as_deref() == authorization && held.execution_through == execution_through
            }) {
                Some((version, _)) => *version,
                None => {
                    self.versions.insert(sequence, LabelVersion {
                        model_sha256: decision.model_sha256.clone(),
                        basis_sha256: decision.basis_sha256.clone(),
                        authorization_sha256: authorization.map(str::to_owned),
                        execution_through,
                    });
                    sequence
                }
            };
            // The Core froze the decision review endpoint with the forecast.
            let endpoint_ns = frozen.endpoint_ns;
            self.labels.push_back(DecisionLabel {
                decision_sequence: sequence,
                core_cut_sequence: Some(before.sequence),
                core_cut_clock_ns: Some(before.clock_ns),
                decided_ns: decision.now_ns,
                version,
                action,
                command_id: command.map(|command| command.id),
                order_id,
                generation: Some(generation),
                amend_generation,
                side: frozen.side,
                price_ticks: frozen.price_ticks,
                lots: frozen.lots,
                endpoint_ns,
                endpoint_touch: None,
                endpoint_interrupted: false,
                execution_clock: ExecutionClock::at_cut(before, decision.now_ns),
                corrected,
                base,
                reference_ticks: frozen.reference_ticks,
                maker_fee,
                other,
                front: before.execution.orders.values().any(|order| order.order_id == order_id
                    && order.generation == generation && order.resting
                    && order.queue_track.as_ref().is_some_and(|queue| queue.reached)),
                prints_through: before.last_public_trade.as_ref()
                    .and_then(|trade| trade.trade_ids.map(|(_, last)| last)),
                filled_lots: 0,
                fills: Vec::new(),
                closed: None,
            });
        }
    }

    /// One committed record and the states around it, in WAL order.
    pub(super) fn observe(
        &mut self,
        cut: (u64, [u8; 32]),
        before: &State,
        event: &Event,
        after: &State,
        decision_cut: Option<&State>,
        entry: &super::queue_entry::EntryFeedback,
        queue_forgetting: &mut Forgetting,
    ) -> mm_core::Result<()> {
        let sequence = cut.0;
        self.settle_fees(before, event, after)?;
        for side in &mut self.sides {
            if let Some(link) = &mut side.last_consumed {
                for cmd in &mut link.commands {
                    if let Some(intent) = after.commands.get(&cmd.id) {
                        cmd.attempted_ns = intent.attempted_ns;
                        cmd.sent_ns = intent.sent_ns;
                        cmd.status = Some(intent.status);
                    }
                }
            }
        }
        let units = *after.config.contract.units();
        let clock_interrupted = matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns;
        let covered_interval = !clock_interrupted && covered(before) && covered(after)
            && units.lot > 0 && units.tick > 0;
        if covered_interval && let Event::Decision { record, .. } = event {
            let cut = decision_cut.filter(|cut| {
                covered(cut)
                    && cut.last_public_trade == before.last_public_trade
                    && cut.last_ticker.as_ref().zip(before.last_ticker.as_ref())
                        .is_some_and(|(then, now)| then.bid == now.bid && then.ask == now.ask)
            });
            if let Some(cut) = cut {
                self.decision(sequence, record, cut);
            } else {
                self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            }
        }
        if self.labels.is_empty() {
            // A competing command can consume the final full label before
            // its native settlement arrives. No new decision is required.
            self.resolve_truncated(after)?;
            self.prune_pending();
            self.finish_blocks(decision_floor_ns(after));
            return Ok(());
        }
        let fill_received_ns = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => frame.receive_ns,
            _ => after.clock_ns,
        };
        if units.lot > 0 {
            mm_core::learning::for_each_committed_fill(before, event, after, |_, previous, booked, historical| {
                if historical || previous != Some(booked) {
                    self.fill(sequence, after.sequence, previous, booked, units.lot, historical, fill_received_ns);
                }
            })?;
        }
        if !covered_interval {
            self.interrupt(after, clock_interrupted)?;
            let mut index = 0;
            while index < self.labels.len() {
                let label = &self.labels[index];
                let closed = label.closed.as_ref().expect("closed label");
                if self.refresh_closed_commands(index, before, event, after, closed.observed_ns)? {
                    index += 1;
                }
            }
            self.finish_closed(after, cut, entry, queue_forgetting)?;
            self.finish_blocks(decision_floor_ns(after));
            return Ok(());
        }
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
            _ => None,
        };
        // The prints of this frame: the ids they cover and ordinary lots
        // by price and aggressor.
        let mut print_ranges = Vec::new();
        let (mut printed, mut identified) = (false, true);
        let mut print_count = 0usize;
        let mut served: Vec<(i64, i8, Option<i64>)> = Vec::new();
        for fact in frame.map_or(&[][..], |frame| &frame.facts) {
            match fact {
                Fact::PublicTrade(trade) => {
                    printed = true;
                    print_count = print_count.saturating_add(1);
                    match trade.trade_ids {
                        Some((first, last)) if first <= last => {
                            print_ranges.push(PrintRange { first, last, price: trade.price, aggressor: trade.side });
                        }
                        _ => identified = false,
                    }
                    // A partial lot or an overflowing aggregate is not an
                    // exact observation of ordinary service. Retain the
                    // unknown quantity instead of rounding it into a sample.
                    let lots = trade.normal_quantity.and_then(|quantity| {
                        (quantity >= 0 && quantity % units.lot == 0).then_some(quantity / units.lot)
                    });
                    match served.iter_mut().find(|entry| entry.0 == trade.price && entry.1 == trade.side) {
                        Some(entry) => entry.2 = entry.2.zip(lots).and_then(|(held, lots)| held.checked_add(lots)),
                        None => served.push((trade.price, trade.side, lots)),
                    }
                }
                _ => {}
            }
        }
        let public = frame.is_some_and(|frame| !frame.source.starts_with("private/") && !frame.source.ends_with("/transport"));
        let touch_shift = public && before.last_ticker.as_ref().zip(after.last_ticker.as_ref())
            .is_some_and(|(previous, current)| previous.bid != current.bid || previous.ask != current.ask);
        let resting = |label: &DecisionLabel| after.execution.orders.values()
            .any(|order| order.order_id == label.order_id && order.resting && order.remaining_lots > 0
                && (label.generation == Some(order.generation) || label.amend_generation == Some(order.generation)));
        // Core reconciles the cumulative terminal quantity against its
        // booked trades. An absent order or abandoned command cannot prove
        // the fill history complete.
        let print_end = (printed && identified).then_some(StepEnd::Print(print_ranges));
        let mut index = 0;
        while index < self.labels.len() {
            if !self.labels[index].endpoint_interrupted && before.clock_ns < self.labels[index].endpoint_ns && self.labels[index].endpoint_ns <= after.clock_ns {
                let endpoint_touch = Self::touch_at(before, after, self.labels[index].endpoint_ns);
                self.labels[index].endpoint_touch = endpoint_touch;
            }
            if let Some(observed_ns) = self.labels[index].closed.as_ref().map(|closed| closed.observed_ns) {
                if self.refresh_closed_commands(index, before, event, after, observed_ns)? {
                    index += 1;
                }
                continue;
            }
            if self.labels[index].generation.is_none() || self.labels[index].other.as_ref().is_some_and(|other| other.generation.is_none()) {
                self.counts.unidentified_generation_labels = self.counts.unidentified_generation_labels.saturating_add(1);
                self.censor(index, after)?;
                continue;
            }
            // The command's own answer.
            if let Some(intent) = self.labels[index].command_id.and_then(|id| after.commands.get(&id)) {
                use mm_core::engine::CommandStatus;
                let unscored = match (intent.status, self.labels[index].action) {
                    (CommandStatus::Rejected, LabelAction::Post) => Some(&mut self.counts.rejected),
                    (CommandStatus::Abandoned, _) => Some(&mut self.counts.unanswered),
                    _ => None,
                };
                if let Some(count) = unscored {
                    *count = count.saturating_add(1);
                    self.censor(index, after)?;
                    continue;
                }
            }
            let public_event_ns = frame.filter(|_| printed || touch_shift).map(|frame| frame.receive_ns);
            let observed_ns = public_event_ns.unwrap_or(after.clock_ns).min(self.labels[index].endpoint_ns);
            let competing_commands = match competing_write(&self.labels[index], before, after, event, observed_ns) {
                CompetingWrite::Clear => Vec::new(),
                CompetingWrite::Pending(ids) => ids,
                CompetingWrite::Effective(effect_ns) => {
                    self.counts.truncated_by_own_action = self.counts.truncated_by_own_action.saturating_add(1);
                    self.truncate(index, effect_ns, after)?;
                    continue;
                }
                CompetingWrite::Unordered => {
                    self.counts.unordered_command_effect = self.counts.unordered_command_effect.saturating_add(1);
                    self.censor(index, after)?;
                    continue;
                }
            };
            let sent_by_end = self.labels[index].command_sent_by(after, observed_ns);
            if self.labels[index].decision_sequence < sequence {
                let end = if public_event_ns.is_some_and(|ns| ns < self.labels[index].decided_ns) {
                    self.counts.unordered_public_end = self.counts.unordered_public_end.saturating_add(1);
                    self.censor(index, after)?;
                    continue;
                } else if public_event_ns.is_some_and(|ns| ns > self.labels[index].endpoint_ns) {
                    Some(StepEnd::Horizon)
                } else if printed {
                    match &print_end {
                        Some(end) => Some(end.clone()),
                        None => {
                            self.counts.unidentified_print = self.counts.unidentified_print.saturating_add(1);
                            self.censor(index, after)?;
                            continue;
                        }
                    }
                } else if touch_shift {
                    Some(StepEnd::TouchShift)
                } else if after.clock_ns >= self.labels[index].endpoint_ns {
                    Some(StepEnd::Horizon)
                } else {
                    None
                };
                if let Some(end) = end {
                    let price_atoms = self.labels[index].price_ticks.saturating_mul(units.tick);
                    let print = matches!(&end, StepEnd::Print(_));
                    let side = self.labels[index].side;
                    let service_condition = |side: i8, price_ticks: i64, lots: i64, kept: bool| {
                        // The production service condition belongs to one
                        // public print, not to a sum of prints in a frame.
                        if !print || print_count != 1 || served.len() != 1 || !kept { return None; }
                        let previous = before.last_ticker.as_ref()?;
                        let [bid, ask] = [previous.bid, previous.ask];
                        if bid <= 0 || ask <= bid || [bid, ask].iter().any(|price| price % units.tick != 0) {
                            return None;
                        }
                        let price_atoms = price_ticks.checked_mul(units.tick)?;
                        let ordinary = served.iter().find(|entry| entry.0 == price_atoms && entry.1 == -side)?.2?;
                        let side = usize::from(side < 0);
                        Some(mm_core::control::model::ServiceCondition {
                            side,
                            distance_ticks: if side == 0 { bid / units.tick - price_ticks } else { price_ticks - ask / units.tick },
                            order_lots: u64::try_from(lots).ok()?,
                            ordinary_lots: u64::try_from(ordinary).ok()?,
                        })
                    };
                    let label = &self.labels[index];
                    // The Trader's queue belief of the resting generation
                    // just before the print (`before` is the state the
                    // print is applied to).
                    let belief = |order_id: u64, generation: Option<u64>| -> Option<mm_core::control::execution::QueueBelief> {
                        let key = mm_core::joint::control::OrderKey { id: order_id, generation: generation? };
                        let order = before.execution.orders.get(&key).filter(|order| order.resting)?;
                        order.queue_ahead.clone()
                    };
                    let main_ahead = (label.action == LabelAction::Keep)
                        .then(|| belief(label.order_id, label.generation)).flatten();
                    let other_ahead = label.other.as_ref().and_then(|other| belief(other.order_id, other.generation));
                    let main_condition = service_condition(side, label.price_ticks, label.lots, main_ahead.is_some());
                    let other_condition = label.other.as_ref().and_then(|other| {
                        service_condition(-side, other.price_ticks?, other.max_lots, other_ahead.is_some())
                    });
                    self.labels[index].closed = Some(Closed {
                        end,
                        observed_ns,
                        clock_interrupted: false,
                        competing_commands,
                        chosen_sent_before_end: sent_by_end,
                        fills_final: false,
                        needs_history: false,
                        served_lots: served.iter().find(|entry| print && entry.0 == price_atoms && entry.1 == -side)
                            .map_or(Some(0), |entry| entry.2),
                        service_ahead: main_condition.and(main_ahead),
                        other_service_ahead: other_condition.and(other_ahead),
                        service_condition: main_condition,
                        other_service_condition: other_condition,
                        single_service_print: print && print_count == 1,
                        resting: resting(&self.labels[index]),
                    });
                }
            }
            let label = &self.labels[index];
            let Some(_) = label.closed.as_ref() else {
                index += 1;
                continue;
            };
            if !sent_by_end {
                use mm_core::engine::CommandStatus;
                let awaiting_send_evidence = label.command_id.and_then(|id| after.commands.get(&id)).is_some_and(|intent| {
                    intent.sent_ns.is_none()
                        && intent.attempted_ns.is_some_and(|attempt| attempt <= observed_ns)
                        && matches!(intent.status, CommandStatus::Attempted | CommandStatus::Unknown)
                });
                if awaiting_send_evidence {
                    index += 1;
                    continue;
                }
                self.counts.unexecuted_labels = self.counts.unexecuted_labels.saturating_add(1);
                self.censor(index, after)?;
                continue;
            }
            index += 1;
        }
        self.finish_closed(after, cut, entry, queue_forgetting)?;
        self.finish_blocks(decision_floor_ns(after));
        Ok(())
    }

    /// A fee booked after its label matured goes to that label's trade.
    fn settle_fees(&mut self, before: &State, event: &Event, after: &State) -> mm_core::Result<()> {
        if self.fees.awaiting.is_empty() {
            return Ok(());
        }
        // A restart may settle the entire backlog. Walk an immutable
        // root instead of collecting all restored trades in a second Vec.
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            let pending = self.fees.awaiting.clone();
            return pending.visit(|id, _| {
                if let Some(trade) = after.ledger.lookup_trade(id)? {
                    self.settle_fee(after, &trade)?;
                }
                Ok(())
            });
        }
        let mut result = Ok(());
        mm_core::learning::for_each_committed_fill(before, event, after, |_, _, booked, _| {
            if result.is_ok() { result = self.settle_fee(after, booked); }
        })?;
        result
    }

    fn settle_fee(&mut self, after: &State, trade: &mm_core::ledger::Trade) -> mm_core::Result<()> {
        // A confirmed taker never contributes to the Maker calibration,
        // even when its commission is still absent from the ledger.
        if trade.maker.is_none() || (trade.maker == Some(true) && trade.fee.is_none()) { return Ok(()); }
        let Some((forecast, touch)) = self.fees.awaiting.get(trade.id)? else { return Ok(()) };
        if trade.maker == Some(true) {
            let fee = self.fees.book(&after.config.contract, trade, forecast, after.clock_ns)?;
            let side = &mut self.sides[usize::from(trade.side < 0)];
            side.markout.observe(&after.config.contract, trade, touch);
            side.maker_fees_money += fee;
            side.maker_fees_observed = side.maker_fees_observed.saturating_add(1);
        }
        self.fees.awaiting.remove(trade.id)?;
        Ok(())
    }

    pub(super) fn fee_residual_observations_for(
        &self,
        schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> u64 {
        schedule.and_then(|schedule| self.fees.schedule_scores.iter()
            .find(|score| score.schedule == schedule))
            .map_or(0, |score| score.observations)
    }

    pub(super) fn fee_residual_law(
        &self,
        schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> mm_core::Result<mm_core::control::model::FeeResidualLaw> {
        self.fees.residual_law(schedule)
    }

    /// The fill price tilt θ the event law applies (`tilt_fill_marks`):
    /// zero, the public law, until the window fit is identified.
    pub(super) fn price_residual_law(&self) -> mm_core::control::model::FillPriceResidualLaw {
        self.price_tilt_reading().0
    }

    /// The fill price tilt the next publication carries, with the fit's θ̂
    /// before shrinkage (the operator's reading of its size).
    pub(super) fn price_tilt_reading(&self) -> (mm_core::control::model::FillPriceResidualLaw, Option<[f64; 2]>) {
        let fit = self.price.fit();
        (
            mm_core::control::model::FillPriceResidualLaw {
                tilt: fit.tilt,
                labels: self.price.labels_per_side(),
                identified: fit.identified,
            },
            fit.raw,
        )
    }

    pub(super) fn status(&self, queue_forgetting: &Forgetting) -> DecisionLabelStatus<'_> {
        DecisionLabelStatus {
            bid_ask: &self.sides,
            realized_spread_ticks: self.sides.each_ref().map(|side| (side.spread_lots > 0)
                .then(|| side.spread_lot_ticks / side.spread_lots as f64)),
            maker_mid_exit_touch_bp: self.sides.each_ref().map(|s| s.markout.bp()),
            conditional_signed_ticks: self.sides.each_ref().map(|side| (side.filled_lots > 0)
                .then(|| side.markout_lot_ticks / side.filled_lots as f64)),
            immature: self.labels.len(),
            awaiting_step_end: self.labels.iter().filter(|label| label.closed.is_none()).count(),
            awaiting_fill_identity: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| !closed.fills_final)).count(),
            awaiting_command_effect: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| !closed.competing_commands.is_empty())).count(),
            awaiting_endpoint: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| closed.fills_final && closed.competing_commands.is_empty())).count(),
            oldest_immature: self.labels.front().map(|label| DecisionLabelVersion {
                decision_sequence: label.decision_sequence,
                decided_ns: label.decided_ns,
                endpoint_ns: label.endpoint_ns,
                action: label.action,
                version: self.versions.get(&label.version),
            }),
            counts: &self.counts,
            zero_fill: &self.classes[0],
            own_action_censored: &self.own_action_censored,
            truncated_awaiting_settlement: self.truncated.len(),
            trace_entries: {
                let forecasts = self.labels.iter()
                    .flat_map(|label| [label.base.as_ref(), label.corrected.as_ref()]).flatten();
                forecasts.filter_map(|forecast| forecast.trace.as_ref()).map(|trace| trace.levels.len()).sum()
            },
            trace_entry_bytes: std::mem::size_of::<(u32, f64)>(),
            partial_fill: &self.classes[1],
            full_fill_right_censored: &self.classes[2],
            fees: &self.fees,
            fees_awaiting: self.fees.awaiting.len(),
            price_tilt: self.price.status(),
            service: self.service.status(queue_forgetting),
            queue_forgetting: queue_forgetting.status(),
            own_action_censoring: OWN_ACTION_CENSORING,
        }
    }
}

impl FeeScores {
    fn book(
        &mut self,
        contract: &mm_core::contracts::Contract,
        trade: &mm_core::ledger::Trade,
        schedule: mm_core::control::reward::MakerFee,
        observed_ns: u64,
    ) -> mm_core::Result<f64> {
        if trade.maker != Some(true) {
            return Err("non-maker fee in maker calibration".into());
        }
        let booked = booked_fee(contract, trade)
            .ok_or("booked Maker fee cannot be represented in the contract units")?;
        let official = schedule.official_execution(trade.price, trade.quantity)
            .ok_or("official Maker fee is outside its numeric domain")?;
        let deviation = booked.sub(official)?;
        let notional_atoms = contract.notional(trade.price, trade.quantity)?;
        let money_units = 10_i128.checked_pow(u32::from(contract.money_decimals))
            .ok_or("fee money scale overflow")?;
        let notional = Interval::from_integer(notional_atoms)
            .div_positive(Interval::from_integer(money_units))?;
        let midpoint = |value: Interval| value.lower * 0.5 + value.upper * 0.5;
        let notional_weight = midpoint(notional);
        let observed_rate = midpoint(deviation.div_positive(notional)?);
        if !(notional_weight.is_finite() && notional_weight > 0.0 && observed_rate.is_finite()) {
            return Err("booked Maker fee residual is outside its numeric domain".into());
        }
        let identity = schedule.schedule_identity();
        let existing = self.schedule_scores.iter().position(|score| score.schedule == identity);
        let mut rate_information = existing
            .map_or_else(Information::default, |index| self.schedule_scores[index].rate_information);
        let member = existing.unwrap_or(self.schedule_scores.len()) as u64;
        let vector = notional_weight * observed_rate;
        if !(vector.is_finite() && rate_information.holds(notional_weight, vector)) {
            return Err("Maker fee forward information overflow".into());
        }
        // Notional-weighted squared error: the quasi-likelihood of a fee
        // rate of unit dispersion per unit notional, scored at each copy's
        // rate.
        rate_information.consume(observed_ns, &mut self.forgetting, member, FEE_RESIDUAL_PRIOR, |estimate| {
            let previous_rate = estimate.unwrap_or(0.0);
            Some(ScalarLabel {
                score: notional_weight * (observed_rate - previous_rate), fisher: notional_weight,
                information: notional_weight, vector,
                loss: move |rate: f64| 0.5 * notional_weight * (observed_rate - rate) * (observed_rate - rate),
            })
        });
        let schedule_score = if let Some(index) = existing {
            &mut self.schedule_scores[index]
        } else {
            self.schedule_scores.push(FeeScheduleScore {
                schedule: identity,
                observations: 0,
                rate_information: Information::default(),
            });
            self.schedule_scores.last_mut().ok_or("fee schedule score was not inserted")?
        };
        schedule_score.observations = schedule_score.observations.saturating_add(1);
        schedule_score.rate_information = rate_information;
        Ok(midpoint(booked))
    }

    fn residual_law(
        &self,
        identity: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> mm_core::Result<mm_core::control::model::FeeResidualLaw> {
        // A schedule's member key in the fee block is its index.
        let Some((member, score)) = identity.and_then(|identity| {
            self.schedule_scores.iter().enumerate().find(|(_, score)| score.schedule == identity)
        }) else {
            return Ok(mm_core::control::model::FeeResidualLaw::ZERO);
        };
        let observed_mean_rate = Interval::point(
            score.rate_information.estimate(FEE_RESIDUAL_PRIOR, &self.forgetting, member as u64).unwrap_or(0.0),
        );
        Ok(mm_core::control::model::FeeResidualLaw {
            observed_mean_rate,
            observations: score.observations,
            schedule: Some(score.schedule),
        })
    }
}

#[derive(Serialize)]
struct DecisionLabelVersion<'a> {
    decision_sequence: u64,
    decided_ns: u64,
    endpoint_ns: u64,
    action: LabelAction,
    version: Option<&'a LabelVersion>,
}

/// The forward comparison as published with the Learner status: the base
/// and the corrected forecast on the same matured labels by outcome class,
/// with the immature and unscored denominators.
#[derive(Serialize)]
pub(super) struct DecisionLabelStatus<'a> {
    bid_ask: &'a [SideEvidence; 2],
    realized_spread_ticks: [Option<f64>; 2],
    maker_mid_exit_touch_bp: [Option<[Interval;2]>;2],
    conditional_signed_ticks: [Option<f64>; 2],
    immature: usize,
    awaiting_step_end: usize,
    awaiting_fill_identity: usize,
    awaiting_command_effect: usize,
    awaiting_endpoint: usize,
    oldest_immature: Option<DecisionLabelVersion<'a>>,
    counts: &'a LabelCounts,
    zero_fill: &'a ClassScores,
    /// Steps own commands ended, scored as right-censored, and those still
    /// awaiting their generations' settlement.
    own_action_censored: &'a OwnActionCensored,
    truncated_awaiting_settlement: usize,
    /// The forecast traces the open labels hold: their entries, and the
    /// bytes of one (their memory is the product).
    trace_entries: usize,
    trace_entry_bytes: usize,
    partial_fill: &'a ClassScores,
    full_fill_right_censored: &'a ClassScores,
    fees: &'a FeeScores,
    fees_awaiting: usize,
    price_tilt: super::price_tilt::PriceTiltStatus,
    service: super::service::ServiceStatus,
    /// The queue block's candidate η and split (removal odds and service).
    queue_forgetting: mm_core::learning::ForgettingStatus,
    /// What the steps ended by own commands rest on (`OWN_ACTION_CENSORING`).
    own_action_censoring: &'static str,
}

#[cfg(test)]
mod moment_thinning_tests {
    use super::*;

    /// The pieces of a published step law: each retained point's added mass
    /// with its published mean and variance.
    fn atoms_of(points: &[ConfirmationLatencyPoint]) -> Vec<Atom> {
        let mut held = 0.0;
        points.iter().map(|point| {
            let mass = (point.point - held).max(0.0);
            held = point.point;
            Atom { seconds: point.seconds, mean: point.mean_seconds, variance: point.variance, mass }
        }).collect()
    }

    /// 600 samples of equal weight at scattered times between 3 ms and
    /// about 90 ms.
    fn samples() -> Vec<Atom> {
        (0..600_u64).map(|index| {
            let u = (index.wrapping_mul(2_654_435_761) % 1_000_003) as f64 / 1_000_003.0;
            Atom::sample(0.003 - 0.012 * (1.0 - 0.999 * u).ln(), 1.0 / 600.0)
        }).collect()
    }

    /// (mass, mean, second moment about zero) of a law from its pieces.
    fn moments<'a>(atoms: impl Iterator<Item = &'a Atom>) -> (f64, f64, f64) {
        let (mut mass, mut first, mut second) = (0.0, 0.0, 0.0);
        for atom in atoms {
            mass += atom.mass;
            first += atom.mass * atom.mean;
            second += atom.mass * (atom.variance + atom.mean * atom.mean);
        }
        (mass, first, second)
    }

    /// Every retained point carries the mean and the variance of the
    /// samples between it and the point before it, all of them.
    #[test]
    fn a_thinned_law_keeps_each_mass_mean_and_variance() {
        let full = samples();
        let mut ordered = full.clone();
        ordered.sort_by(|left, right| left.seconds.total_cmp(&right.seconds));
        let (points, thinning) = thin(ordered.into_iter(), 1.0 / 25.0);
        assert!(points.len() > 10 && points.len() < 40 && thinning > 0.0);
        let mut from = f64::NEG_INFINITY;
        for (point, piece) in points.iter().zip(atoms_of(&points)) {
            let (mass, first, second) = moments(full.iter().filter(|atom| atom.seconds > from && atom.seconds <= point.seconds));
            assert!((piece.mass - mass).abs() < 1e-12);
            assert!((point.mean_seconds - first / mass).abs() < 1e-13, "mean at {}", point.seconds);
            assert!((point.variance - (second / mass - (first / mass).powi(2))).abs() < 1e-13, "variance at {}", point.seconds);
            assert!(point.mean_seconds <= point.seconds && point.variance >= 0.0);
            from = point.seconds;
        }
        // So the law's own first two moments are the full samples'.
        let (published, full) = (moments(atoms_of(&points).iter()), moments(full.iter()));
        assert!((published.1 - full.1).abs() < 1e-13 && (published.2 - full.2).abs() < 1e-14);
    }
}

#[cfg(test)]
mod clock_sketch_tests {
    use super::*;

    /// Adjacent atoms are merged while their sum stays within ε(n)/2 of the
    /// weight, so any two neighbours hold more than that: at most
    /// 2·total/limit + 1 = 4/ε(n) + 1 atoms, whatever the number of samples.
    #[test]
    fn the_store_stays_within_its_resolution() {
        let mut sketch = ClockSketch::default();
        for index in 0..200_000_u64 {
            sketch.insert((index.wrapping_mul(2_654_435_761) % 1_000_003) as f64 * 1e-6);
        }
        assert_eq!(sketch.count, 200_000);
        let bound = 4.0 / ClockSketch::band(sketch.effective()) + 1.0;
        assert!((sketch.atoms.len() as f64) <= bound, "{} atoms, bound {bound}", sketch.atoms.len());
        assert!((sketch.atoms.iter().map(|atom| atom.1).sum::<f64>() - sketch.total).abs() < 1e-6);
    }

    #[test]
    fn own_clock_discounts_by_the_elapsed_time() {
        // η = 1/s: one step of a member aged 1 s with ample retained data.
        let mut forgetting = Forgetting::default();
        forgetting.register(SHARED, 9, 0, mm_core::learning::Discounted { value: 1e9, d_value: -1e9 }, 1e9);
        forgetting.learn(9, 0, [Some(CandidateLabel { gradient: -1.0, information: 1e-30, loss: &|step| -step }), None, None]);
        assert_eq!(forgetting.per_second(SHARED), 1.0);
        let mut own = OwnClock::default();
        own.insert(0, &mut forgetting, 3, Some(0.1), true);
        own.insert(1_000_000_000, &mut forgetting, 3, Some(0.2), false);
        let rho = (-1.0_f64).exp();
        assert!((own.matured[SHARED].value - (1.0 + rho)).abs() < 1e-12);
        assert!((own.resolved[SHARED].total - (1.0 + rho)).abs() < 1e-12);
        assert_eq!((own.count, own.timed), (2, 1));
    }
}

#[cfg(test)]
mod price_label_tests {
    use super::*;

    fn forecast(lot_mark_ticks: f64, response: Option<[f64; 2]>) -> Forecast {
        Forecast { probability: 0.5, lots: 0.5, lots_squared: 0.5, lot_mark_ticks, lot_mark_sensitivity: response,
            applied_tilt: response.map(|_| [0.1, -0.1]), error: 0.0, trace: None }
    }

    fn label(state: &State, decided_ns: u64, filled_lots: i64, change: f64, corrected: Forecast) -> DecisionLabel {
        DecisionLabel {
            decision_sequence: 1, core_cut_sequence: Some(0), core_cut_clock_ns: Some(decided_ns),
            decided_ns, version: 1, action: LabelAction::Keep, command_id: None, order_id: 7,
            generation: Some(1), amend_generation: None, side: 1, price_ticks: 100, lots: 2,
            endpoint_ns: decided_ns + 10, endpoint_touch: Some([100 + change as i64, 101 + change as i64]),
            endpoint_interrupted: false, execution_clock: None,
            corrected: Some(corrected), base: Some(forecast(0.0, None)),
            reference_ticks: 100.5,
            maker_fee: mm_core::control::reward::MakerFee::new(&state.config.contract, decided_ns).unwrap(),
            other: None, front: false, prints_through: None, filled_lots, fills: Vec::new(), closed: None,
        }
    }

    #[test]
    fn same_fill_price_endpoint_and_fee_define_the_conditional_markout() {
        let cfg = crate::engine_rig::config_with(crate::engine_rig::mandate()).unwrap();
        let mut trade = mm_core::ledger::Trade {
            symbol: "TESTUSDC".into(), id: 7, native_trade_id: None, managed_order_id: Some(1),
            managed_order_generation: Some(2), forced_close_reason: None, side: 1, quantity: 2,
            price: 100, maker: Some(true), execution_ms: Some(1000), fee: None, fee_residual: 0,
        };
        let mut x = MatchedMarkout::default();
        let touch = Some([100,102]);
        x.observe(&cfg.contract,&trade,touch);
        assert!(x.bp().is_none());
        trade.fee = Some(1);
        x.observe(&cfg.contract,&trade,None);
        assert!(x.bp().is_none());
        x.observe(&cfg.contract,&trade,touch);
        let [mid,exit] = x.bp().unwrap();
        assert!(mid.contains(50.) && exit.contains(-50.));
        trade.side = -1;
        trade.fee = Some(-1);
        x.observe(&cfg.contract,&trade,Some([98,100]));
        let [mid,exit] = x.bp().unwrap();
        assert_eq!((x.trades,x.unavailable),(2,2));
        assert!(mid.contains(100.) && exit.contains(0.));
    }

    fn tilt_labels(labels: &DecisionLabels) -> u64 {
        serde_json::to_value(labels.price.status()).unwrap()["labels"].as_u64().unwrap()
    }

    #[test]
    fn restored_sample_waits_for_both_wal_watermarks_and_fitted_labels() {
        let state = State::new(crate::engine_rig::config_with(crate::engine_rig::mandate()).unwrap()).unwrap();
        let start = state.config.contract.fee_schedule.as_ref().unwrap().effective_ms * 1_000_000;
        let mut labels = DecisionLabels::default();
        let cut = (state.sequence + 7, [12; 32]);
        labels.mature(label(&state, start, 0, -1.0, forecast(-0.2, Some([0.5, 0.0]))),
            &state, cut, &mut Forgetting::default());
        let saved = serde_json::to_vec(&labels).unwrap();
        let restored: DecisionLabels = serde_json::from_slice(&saved).unwrap();
        let sample = restored.sides[0].pending.as_ref().unwrap();
        let mark = |sequence, byte| Watermark { sequence, chain_sha256: mm_core::journal::hex(&[byte; 32]) };
        let at = mark(cut.0, 12);
        assert_eq!(sample.matured_at, at);
        for stale in [mark(cut.0 - 1, 11), mark(cut.0, 13)] {
            assert!(!sample.included_in(0, &stale, &at, &sample.fitted));
            assert!(!sample.included_in(0, &at, &stale, &sample.fitted));
        }
        let mut missing = sample.fitted;
        missing.labels[0] -= 1;
        assert!(!sample.included_in(0, &at, &at, &missing));
        assert!(sample.included_in(0, &at, &mark(cut.0 + 1, 14), &sample.fitted));
        assert_eq!(tilt_labels(&restored), 1);
    }

    /// Matured zero-fill and filled labels both enter the window fit (a
    /// zero fill is a real y = 0, not a missing label), and a label whose
    /// frozen forecast carries no window response enters none.
    #[test]
    fn zero_and_filled_labels_mature_into_the_tilt_fit() {
        let state = State::new(crate::engine_rig::config_with(crate::engine_rig::mandate()).unwrap()).unwrap();
        // Decisions while the official fee schedule is in force (a label
        // carries the Maker fee law of its decision instant).
        let fees = state.config.contract.fee_schedule.as_ref().expect("the rig contract has a fee schedule");
        let start = fees.effective_ms * 1_000_000;
        let mut labels = DecisionLabels::default();
        labels.mature(label(&state, start, 0, -1.0, forecast(-0.2, Some([0.5, 0.0]))), &state, (7, [7; 32]), &mut Forgetting::default());
        assert_eq!(tilt_labels(&labels), 1);
        labels.mature(label(&state, start + 100, 2, -1.0, forecast(-0.2, Some([0.5, 0.0]))), &state, (8, [8; 32]), &mut Forgetting::default());
        assert_eq!(tilt_labels(&labels), 2);
        labels.mature(label(&state, start + 200, 1, 1.0, forecast(0.1, None)), &state, (9, [9; 32]), &mut Forgetting::default());
        assert_eq!(tilt_labels(&labels), 2);
        assert_eq!(labels.counts.price_unavailable, 1);
        // Both labels are one side's: the fit stays the public law.
        labels.finish_blocks(u64::MAX);
        let status = serde_json::to_value(labels.price.status()).unwrap();
        // The bid (side +1) is side index 0 (`usize::from(side < 0)`).
        assert_eq!(status["labels_per_side"][0].as_u64(), Some(2));
        assert_eq!(status["labels_per_side"][1].as_u64(), Some(0));
        assert_eq!(status["retained_windows"].as_u64(), Some(0));
        assert_eq!(status["fit"]["identified"].as_bool(), Some(false));
    }
}

#[cfg(test)]
mod forgetting_member_tests {
    use super::*;

    const US: u64 = 1_000;
    const SECOND: u64 = 1_000_000_000;

    /// A real Bernoulli member (a command rejection share through
    /// `bernoulli`, its own score and sensitivity): 20 answers 10 µs apart,
    /// then answers 1 s apart. Whatever the cluster did to η, the first
    /// answer after the gap projects it onto ln(r)/1 s, so the retained
    /// answers never underflow and η is finite and small for the rest.
    #[test]
    fn a_cluster_of_real_answers_then_gaps_does_not_absorb_eta() {
        let outcomes = [true, false, false, true, false, false, false, true, false, false];
        let mut share = Information::default();
        let mut forgetting = Forgetting::default();
        let mut at = 0;
        let mut peak = 0.0_f64;
        for k in 0..20 {
            bernoulli(&mut share, &mut forgetting, 0, at, outcomes[k % outcomes.len()]);
            peak = peak.max(forgetting.per_second(SHARED));
            at += 10 * US;
        }
        assert!(peak.is_finite());
        for k in 0..200 {
            at += SECOND;
            bernoulli(&mut share, &mut forgetting, 0, at, outcomes[k % outcomes.len()]);
            // Retained information never exceeds the answers taken.
            let ceiling = ((21 + k) as f64).ln();
            assert!(forgetting.per_second(SHARED) <= ceiling + 1e-9, "{} after {k}", forgetting.per_second(SHARED));
            // The answers retained across the gap: at least one answer's
            // worth (the edge), plus this one.
            let retained = share.copies[SHARED].information;
            assert!(retained >= 2.0 - 1e-9, "{retained} after {k}");
        }
    }

    /// The review's service example: a cohort with labels F = 1, 2, 3 at
    /// 0, 1 and 2 ns (V = 4), then one 1 ms later. The cluster may raise η,
    /// but the next label's registration caps it at ln(r)/1 ms with r the
    /// cohort's retained weight (at most 3), and the cohort keeps its data.
    #[test]
    fn a_nanosecond_cohort_then_a_millisecond_gap_keeps_its_data() {
        let condition = mm_core::control::model::ServiceCondition { side: 0, distance_ticks: 0, order_lots: 10, ordinary_lots: 4 };
        let mut service = super::super::service::ServiceCalibration::default();
        let mut forgetting = Forgetting::default();
        for (at, filled) in [(0, 1), (1, 2), (2, 3)] {
            service.observe(condition, filled, &mm_core::control::execution::QueueBelief::point(0), at, &mut forgetting, usize::MAX, usize::MAX);
        }
        assert!(forgetting.per_second(SHARED).is_finite());
        service.observe(condition, 1, &mm_core::control::execution::QueueBelief::point(0), 2 + 1_000_000, &mut forgetting, usize::MAX, usize::MAX);
        assert!(forgetting.per_second(SHARED) <= 3.0_f64.ln() / 1e-3 + 1e-6, "{}", forgetting.per_second(SHARED));
        // The three cluster labels kept at least one observation's weight
        // across the gap, plus the new one.
        let retained = service.retained_weight(condition, SHARED);
        assert!(retained >= 2.0 - 1e-9, "{retained}");
    }

    /// A member that stops answering has no effect on the block: share B
    /// answers 5 times and never again; share A answers once a second while
    /// its rejection rate switches between 0.1 and 0.9 every 300 answers.
    /// The shared η along A's answers is the same, bit for bit, whether B
    /// stays registered or is retired after its last answer: B's ceiling
    /// applies only when B itself discounts, so A tracks its switches alone.
    #[test]
    fn a_member_that_stops_answering_does_not_hold_the_block() {
        let trace = |retire_b: bool| -> Vec<u64> {
            let mut a = Information::default();
            let mut b = Information::default();
            let mut forgetting = Forgetting::default();
            let mut at = 0;
            for k in 0..5 {
                bernoulli(&mut b, &mut forgetting, 1, at, k % 2 == 0);
                at += SECOND;
            }
            if retire_b {
                forgetting.retire(1);
            }
            let mut out = Vec::new();
            for k in 0..1200u64 {
                let high = (k / 300) % 2 == 1;
                // Rate 0.1 or 0.9 as a fixed pattern of ten.
                let outcome = if high { k % 10 != 0 } else { k % 10 == 0 };
                bernoulli(&mut a, &mut forgetting, 0, at, outcome);
                out.push(forgetting.per_second(SHARED).to_bits());
                at += SECOND;
            }
            out
        };
        let (registered, retired) = (trace(false), trace(true));
        assert_eq!(registered, retired);
        assert!(registered.iter().any(|&bits| f64::from_bits(bits) > 0.0), "A's switches move η");
    }

    /// Without evidence the block does not split, nor switch back and
    /// forth: share B answers five times at the start and never again, A as
    /// below. The groups' copies of A agree with the shared one, the
    /// same-sample gain is never positive, and the shared candidate
    /// publishes throughout (offline on this sequence: no switch).
    #[test]
    fn a_block_without_evidence_does_not_switch() {
        let mut a = Information::default();
        let mut b = Information::default();
        let mut forgetting = Forgetting::default();
        let mut at = 0;
        for k in 0..5 {
            bernoulli(&mut b, &mut forgetting, 1, at, k % 2 == 0);
            at += SECOND;
        }
        for k in 0..20_000u64 {
            let high = (k / 300) % 2 == 1;
            bernoulli(&mut a, &mut forgetting, 0, at, if high { k % 10 != 0 } else { k % 10 == 0 });
            at += SECOND;
        }
        let status = forgetting.status();
        assert_eq!((status.switches, status.split), (0, false), "{status:?}");
    }

    /// splitmix64: a fixed pseudo-random sequence, the same as the offline
    /// check's (`eta-gain/split_seeded.py`).
    struct SplitMix(u64);

    impl SplitMix {
        fn uniform(&mut self) -> f64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((z ^ (z >> 31)) >> 11) as f64 * (-53f64).exp2()
        }
    }

    /// No switching back and forth on pseudo-random answers either: B
    /// answers five times at the start, A's rate switches between 0.1 and
    /// 0.9 every 300 answers, outcomes drawn by seeds 0..20. Offline the
    /// split's publication changed at most three times in any of them
    /// (none in 18 of the 20); a shared η compared at the shared η's memory
    /// changed it up to 1019 times on such sequences.
    #[test]
    fn seeded_sequences_do_not_switch_back_and_forth() {
        for seed in 0..20u64 {
            let mut draw = SplitMix(seed);
            let mut a = Information::default();
            let mut b = Information::default();
            let mut forgetting = Forgetting::default();
            let mut at = 0;
            for _ in 0..5 {
                bernoulli(&mut b, &mut forgetting, 1, at, draw.uniform() < 0.5);
                at += SECOND;
            }
            for k in 0..20_000u64 {
                let rate = if (k / 300) % 2 == 0 { 0.1 } else { 0.9 };
                bernoulli(&mut a, &mut forgetting, 0, at, draw.uniform() < rate);
                at += SECOND;
            }
            let switches = forgetting.status().switches;
            assert!(switches <= 3, "seed {seed}: {switches} switches");
        }
    }

    /// The block splits on evidence (§6.3): share A answers once a second
    /// while its rejection rate switches between 0.1 and 0.9 every 300
    /// answers; share B answers once every 3000 of A's. B's identifiability
    /// projects the shared η down to about ln(r)/3000 s, where A cannot
    /// track its switches (offline: forward log loss 0.599 against 0.418
    /// without B). With the split, A's group learns its own η and A's
    /// published forecast scores as it does without B (offline 0.420),
    /// while B's published copy keeps at least one answer's weight after
    /// every discount.
    #[test]
    fn a_rare_member_splits_the_block_and_both_keep_their_memory() {
        let run = |with_b: bool| {
            let mut a = Information::default();
            let mut b = Information::default();
            let mut forgetting = Forgetting::default();
            let mut at = 0;
            if with_b {
                for k in 0..5 {
                    bernoulli(&mut b, &mut forgetting, 1, at, k % 2 == 0);
                    at += SECOND;
                }
            }
            let (mut published, mut shared, mut b_least, mut split) = (0.0, 0.0, f64::INFINITY, 0u64);
            let loss = |estimate: Option<f64>, outcome: bool| match estimate.filter(|p| *p > 0.0 && *p < 1.0) {
                Some(p) => -(if outcome { p } else { 1.0 - p }).ln(),
                None => f64::INFINITY,
            };
            for k in 0..20_000u64 {
                let high = (k / 300) % 2 == 1;
                let outcome = if high { k % 10 != 0 } else { k % 10 == 0 };
                if k >= 300 {
                    published += loss(a.estimate((0.0, 0.0), &forgetting, 0), outcome);
                    shared += loss(a.copies[SHARED].estimate((0.0, 0.0)), outcome);
                }
                bernoulli(&mut a, &mut forgetting, 0, at, outcome);
                split += u64::from(forgetting.status().split);
                at += SECOND;
                if with_b && k % 3000 == 2999 {
                    bernoulli(&mut b, &mut forgetting, 1, at, (k / 3000) % 2 == 0);
                    // B's published copy after its discount, before this answer.
                    b_least = b_least.min(b.copies[forgetting.publishing(1)].information - 1.0);
                }
            }
            (published / 19_700.0, shared / 19_700.0, forgetting, a, at, b_least, split as f64 / 20_000.0)
        };
        let (alone, alone_shared, alone_forgetting, ..) = run(false);
        let alone_status = alone_forgetting.status();
        assert!(!alone_status.split, "one member has no boundary");
        assert_eq!(alone, alone_shared);
        let (published, shared, mut forgetting, mut a, mut at, b_least, split) = run(true);
        let status = forgetting.status();
        // Offline on this sequence: the split published for 83% of A's labels.
        assert!(split > 0.75, "{split} {status:?}");
        assert_eq!((status.fast_members, status.slow_members), (1, 1));
        assert!(status.per_second[mm_core::learning::FAST] > status.per_second[SHARED]);
        // A's published loss is near its loss without B, far from the shared one.
        assert!(published - alone < shared - published, "{published} {alone} {shared}");
        assert!(b_least >= 1.0 - 1e-9, "{b_least}");
        // B leaves: no boundary is left, and at the next closed batch the
        // block publishes its shared candidate again.
        forgetting.retire(1);
        for k in 0..3_000u64 {
            bernoulli(&mut a, &mut forgetting, 0, at, k % 10 == 0);
            at += SECOND;
        }
        assert!(!forgetting.status().split);
        assert_eq!(forgetting.publishing(0), SHARED);
    }
}

#[cfg(test)]
mod forecast_count_tests {
    use super::*;
    use mm_core::control::select::{FillForecastOutcome, ForecastRefusal, OrderFillForecast};

    fn outcome(orders: usize, leaves: u64, refusal: Option<ForecastRefusal>) -> FillForecastOutcome {
        let order = OrderFillForecast {
            side: 1, order_id: 1, generation: 1, price_ticks: 100, lots: 1, reference_ticks: 100.5,
            endpoint_ns: 10, corrected: None, base: None,
        };
        FillForecastOutcome {
            orders: vec![order; orders], joint: None, corrected_error: refusal.map(|_| "Unknown".to_string()),
            base_error: None, corrected_refusal: refusal, base_refusal: None, response_refusal: None, queue_states: leaves,
        }
    }

    /// Orders are counted per solve, Unknown ones by cause, both per
    /// ⌈log₂ L⌉; a solve without orders counts nothing.
    #[test]
    fn forecasts_are_counted_by_cause_and_leaves() {
        let mut counts = ForecastCounts::default();
        counts.record(&outcome(2, 1, None));
        counts.record(&outcome(1, 4, Some(ForecastRefusal::Memory)));
        counts.record(&outcome(2, 5, Some(ForecastRefusal::Work)));
        counts.record(&outcome(1, 3, Some(ForecastRefusal::Law)));
        counts.record(&outcome(0, 9, Some(ForecastRefusal::Law)));
        assert_eq!(counts.orders, 6);
        assert_eq!((counts.unknown_work, counts.unknown_memory, counts.unknown_law), (2, 1, 1));
        assert_eq!(counts.by_queue_states, BTreeMap::from([(0, [2, 0]), (2, [2, 2]), (3, [2, 2])]));
    }
}
