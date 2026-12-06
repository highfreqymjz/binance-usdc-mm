//! Minimal private execution calibration (final design §12, #409 M4).
//!
//! Own orders teach only what public data cannot identify: the effective
//! queue (`QueueRemovalCalibration` in the parent module), the outcome and
//! delay of commands (`CommandCalibration`) and the necessary fill-conditional
//! price residual (`PriceResidual`). Nothing here learns a trading policy,
//! reads PnL or waits for a number of own samples.
//!
//! Three pieces live here:
//! - `Information`: the information state of one calibrated scalar,
//!   I′ = I₀ + ρ(I − I₀) + J with ρ = exp(−η Δt), and the forgetting rate η
//!   estimated from that parameter's own forward error.
//! - `DecisionLabels`: what each actual decision froze (cut, chosen action,
//!   versions, endpoints, base and corrected point forecasts), the label its
//!   order and command facts mature, and the forward errors of both
//!   forecasts on the same matured samples. Only immature labels and
//!   sufficient statistics are kept; a matured label is consumed once and
//!   dropped.
//! - `CommandCalibration`: matured commands as competing risks, as
//!   sufficient statistics against the channel's observed response clock.
use super::*;
use mm_core::{
    control::{
        fill::FillMoments,
        model::{
            CalibrationInformation, CommandLawBasis, CommandLawSource, ConfirmationLatencyLaw, ConfirmationLatencyPoint,
            ShareSource,
            FillPriceResidualLaw,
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
    state.model.as_ref().map_or(state.clock_ns, |model| {
        state.clock_ns.saturating_sub(model.support.maximum_market_age_ns)
    })
}

// ---------------------------------------------------------------- information

/// The information state of one calibrated scalar θ (final design §12).
///
/// The prior (I₀, h₀ = I₀θ₀) is supplied by the caller; the fields here are
/// the data part, I − I₀ and h − h₀, so I′ = I₀ + ρ(I − I₀) + J and
/// h′ = h₀ + ρ(h − h₀) + h_obs hold with a prior that keeps its curvature
/// and its centre: without labels the estimate (h₀ + h)/(I₀ + I) returns to
/// θ₀ as the data part decays. With I₀ = 0 (no legal base law) the estimate
/// is the ratio of the discounted data and is kept while no label arrives.
///
/// η is not configured. It is the recursive prediction-error estimate on
/// the labels' own one-step-ahead likelihood: with s the score of the next
/// label at the estimate formed before it and J its Fisher information,
/// ∂θ̂/∂η follows from the same recursion (`d_information`, `d_vector`),
/// and η moves by s·∂θ̂/∂η over the accumulated Σ J (∂θ̂/∂η)². The only
/// constraint is η ≥ 0, a scalar bound whose projection is the same in every
/// metric. η starts at zero: every matured label kept, until the labels'
/// forward error says otherwise. The derivatives are propagated at the
/// current η (the standard recursive approximation), not recomputed over
/// history.
#[derive(Default, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Information {
    information: f64,
    vector: f64,
    d_information: f64,
    d_vector: f64,
    forgetting_per_second: f64,
    forgetting_information: f64,
    last_ns: Option<u64>,
    labels: u64,
}

impl Information {
    fn discount(&mut self, now_ns: u64) {
        if let Some(last) = self.last_ns
            && now_ns > last
        {
            let seconds = (now_ns - last) as f64 / 1e9;
            let rho = (-self.forgetting_per_second * seconds).exp();
            if rho.is_finite() {
                self.d_information = rho * (self.d_information - seconds * self.information);
                self.d_vector = rho * (self.d_vector - seconds * self.vector);
                self.information *= rho;
                self.vector *= rho;
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
    }

    /// θ̂ under `prior` = (I₀, h₀); None without any information.
    pub(super) fn estimate(&self, prior: (f64, f64)) -> Option<f64> {
        let information = prior.0 + self.information;
        (information > 0.0).then(|| (prior.1 + self.vector) / information).filter(|value| value.is_finite())
    }

    /// Consume one matured label at `now_ns`: its score and Fisher
    /// information at the estimate formed before it (for η), and the
    /// information and vector it adds.
    pub(super) fn consume(
        &mut self, now_ns: u64, prior: (f64, f64), score: f64, fisher: f64, information: f64, vector: f64,
    ) {
        self.discount(now_ns);
        let total = prior.0 + self.information;
        if total > 0.0 && score.is_finite() && fisher.is_finite() && fisher > 0.0 {
            let estimate = (prior.1 + self.vector) / total;
            let sensitivity = (self.d_vector - estimate * self.d_information) / total;
            if sensitivity.is_finite() {
                self.forgetting_information += fisher * sensitivity * sensitivity;
                if self.forgetting_information > 0.0 {
                    let moved = self.forgetting_per_second + score * sensitivity / self.forgetting_information;
                    if moved.is_finite() {
                        self.forgetting_per_second = moved.max(0.0);
                    }
                }
            }
        }
        if information.is_finite() && vector.is_finite() && information >= 0.0 {
            self.information += information;
            self.vector += vector;
            self.labels = self.labels.saturating_add(1);
        }
    }

    /// Take undated matured outcomes whose records were not observed one
    /// by one (the Core's retained commands, #625).
    pub(super) fn adjust(&mut self, information: f64, vector: f64) {
        if information > 0.0 && vector >= 0.0 {
            self.information += information;
            self.vector += vector;
            self.labels = self.labels.saturating_add(information as u64);
        }
    }

    pub(super) fn forgetting_per_second(&self) -> f64 {
        self.forgetting_per_second
    }

    pub(super) fn published(&self, prior: (f64, f64)) -> CalibrationInformation {
        CalibrationInformation {
            prior_information: prior.0,
            prior_vector: prior.1,
            information: self.information,
            vector: self.vector,
            forgetting_per_second: self.forgetting_per_second,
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
    answers: f64,
    /// Discounted answers of each non-applied outcome.
    outcomes: [f64; 2],
    d_answers: f64,
    d_outcomes: [f64; 2],
    forgetting_per_second: f64,
    forgetting_information: f64,
    last_ns: Option<u64>,
    labels: u64,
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
    fn discount(&mut self, now_ns: u64) {
        if let Some(last) = self.last_ns
            && now_ns > last
        {
            let seconds = (now_ns - last) as f64 / 1e9;
            let rho = (-self.forgetting_per_second * seconds).exp();
            if rho.is_finite() {
                self.d_answers = rho * (self.d_answers - seconds * self.answers);
                self.answers *= rho;
                for k in 0..2 {
                    self.d_outcomes[k] = rho * (self.d_outcomes[k] - seconds * self.outcomes[k]);
                    self.outcomes[k] *= rho;
                }
            }
        }
        self.last_ns = Some(self.last_ns.map_or(now_ns, |last| last.max(now_ns)));
    }

    /// The shares of the two non-applied outcomes; None without an answer.
    pub(super) fn shares(&self) -> Option<[f64; 2]> {
        (self.answers > 0.0).then(|| self.outcomes.map(|count| (count / self.answers).clamp(0.0, 1.0)))
            .filter(|shares| shares.iter().all(|share| share.is_finite()))
    }

    /// One answer at `now_ns`: applied (None) or outcome `Some(k)`.
    pub(super) fn consume(&mut self, now_ns: u64, outcome: Option<usize>) {
        self.discount(now_ns);
        if self.answers > 0.0 {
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
            if shares[observed] > 0.0 && fisher.is_finite() && fisher > 0.0 {
                self.forgetting_information += fisher;
                let moved = self.forgetting_per_second + sensitivity[observed] / shares[observed] / self.forgetting_information;
                if moved.is_finite() {
                    self.forgetting_per_second = moved.max(0.0);
                }
            }
        }
        self.answers += 1.0;
        if let Some(k) = outcome.filter(|k| *k < 2) {
            self.outcomes[k] += 1.0;
        }
        self.labels = self.labels.saturating_add(1);
    }

    /// Undated answers whose records were not observed one by one (the
    /// Core's retained commands, #625): `answers` of them, `outcomes` of
    /// each non-applied outcome among them.
    pub(super) fn adjust(&mut self, answers: f64, outcomes: [f64; 2]) {
        let outcomes = outcomes.map(|count| count.max(0.0));
        if answers > 0.0 && outcomes[0] + outcomes[1] <= answers {
            self.answers += answers;
            self.outcomes[0] += outcomes[0];
            self.outcomes[1] += outcomes[1];
            self.labels = self.labels.saturating_add(answers as u64);
        }
    }

    pub(super) fn status(&self) -> OutcomeSharesStatus {
        OutcomeSharesStatus {
            shares: self.shares(),
            answers: self.answers,
            outcomes: self.outcomes,
            forgetting_per_second: self.forgetting_per_second,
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

    /// Every weight times `rho` (∈ (0, 1]).
    fn discount(&mut self, rho: f64) {
        if !(rho > 0.0 && rho < 1.0) {
            return;
        }
        for atom in &mut self.atoms {
            atom.1 *= rho;
        }
        self.total *= rho;
        self.square *= rho * rho;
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
        let mut merged: Vec<(f64, f64)> = Vec::with_capacity(self.atoms.len());
        for &(value, weight) in &self.atoms {
            match merged.last_mut() {
                Some(last) if last.1 + weight <= limit => {
                    let sum = last.1 + weight;
                    last.0 = (last.0 * last.1 + value * weight) / sum;
                    last.1 = sum;
                }
                _ => merged.push((value, weight)),
            }
        }
        self.atoms = merged;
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
/// answered ones, the direct-answer times, and the weight of all matured
/// ones (an unanswered one, which the Core's construction does not produce
/// for a sent command, would leave its weight unresolved in R), each
/// discounted at the operation's answer-clock η.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OwnClock {
    resolved: ClockSketch,
    direct: ClockSketch,
    matured: f64,
    count: u64,
    timed: u64,
    latest_ns: u64,
}

impl OwnClock {
    fn insert(&mut self, at_ns: u64, forgetting_per_second: f64, resolved: Option<f64>, direct: Option<f64>) {
        let elapsed = at_ns.saturating_sub(self.latest_ns) as f64 / 1e9;
        let rho = if self.count == 0 { 1.0 } else { (-forgetting_per_second * elapsed).exp() };
        self.resolved.discount(rho);
        self.direct.discount(rho);
        self.matured = self.matured * rho + 1.0;
        self.latest_ns = self.latest_ns.max(at_ns);
        self.count = self.count.saturating_add(1);
        if let Some(seconds) = resolved {
            self.resolved.insert(seconds);
        }
        if let Some(seconds) = direct {
            self.direct.insert(seconds);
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
/// its identity (final design §11, §16.3). An abandoned observation keeps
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
    /// carried as Unknown until a query settles it (final design §11,
    /// §16.3), so the answered Posts are every sent Post and their share is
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
    hazard_forward: [HazardForward; 3],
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

fn bernoulli(share: &mut Information, now_ns: u64, outcome: bool) {
    let (score, fisher) = bernoulli_score(share.estimate((0.0, 0.0)), outcome);
    share.consume(now_ns, (0.0, 0.0), score, fisher, 1.0, f64::from(u8::from(outcome)));
}

/// The resolution clock of one operation, its direct-answer part, their
/// discretizations and the grid step they were thinned to.
struct AnswerClock {
    resolved: Vec<ConfirmationLatencyPoint>,
    /// `ConfirmationLatencyLaw::answered_tail_seconds`.
    tail_seconds: Option<f64>,
    direct: Vec<ConfirmationLatencyPoint>,
    /// (thinning, resolution) of `resolved` and of `direct`
    /// (`ConfirmationLatencyLaw`).
    discretization: [(f64, f64); 2],
    step: f64,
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

    /// The sum of two independent answer times, one of each piece: by the
    /// sum of their ends, the means and the variances added.
    fn plus(&self, other: &Self) -> Self {
        Self {
            seconds: self.seconds + other.seconds, mean: self.mean + other.mean,
            variance: self.variance + other.variance, mass: self.mass * other.mass,
        }
    }
}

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

/// The time law of a resting order leaving the book under the policy that
/// sends a Cancel and sends it again whenever the venue refuses it (final
/// design §6, the reference cycle: a refused Cancel leaves the order in the
/// book, and the policy cancels it again). Each Cancel is settled on the
/// resolution clock R (`resolved`, from its cut) and applied with share
/// `applied`, refused with `refused`; a resend's cut is the refusal. So
/// gone = Σ_k applied·refused^k·R^{*(k+1)}, unrolled while refused^(k+1) exceeds
/// one grid step `step`; each convolution is thinned on the same grid.
/// A round's pieces are the pairs of the round before's and the clock's:
/// the sum of two independent answer times, so each pair's mean and
/// variance are the sums of its two pieces' (`Atom::plus`), and every
/// thinning merges pieces by the law of total variance (`thin`). The
/// published means and variances of the resend law are therefore those of
/// the full samples' resend law within each retained point's mass, exactly,
/// whatever the thinning skipped.
/// Before each round its convolution buffer is charged to the solver's
/// memory (`resource_pressure::check_solver_memory`); a round the host
/// cannot take is not unrolled, nor one after the published error has
/// reached the whole unit. Returns the law and the two parts of
/// sup |published − gone| (`ConfirmationLatencyLaw`): the thinning, each
/// round's at its weight; and the resolution, the remainder not unrolled
/// (its whole mass). R's own two parts `error` go through the k-fold
/// convolution each into its own (a convolution of laws each within d of
/// its own is within the sum of the d, so round k carries (k + 1)·error).
/// With no Cancel applied the law is zero everywhere, exactly.
fn resend_law(
    resolved: &[ConfirmationLatencyPoint], error: (f64, f64), applied: f64, refused: f64, step: f64,
) -> (Vec<ConfirmationLatencyPoint>, (f64, f64)) {
    if !(applied > 0.0) {
        return (Vec::new(), (0.0, 0.0));
    }
    let clock = atoms_of(resolved);
    let mut current = clock.clone();
    let mut gone: Vec<Atom> = Vec::new();
    let (mut weight, mut thinned, mut unresolved, mut rounds) = (1.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    loop {
        rounds += 1.0;
        gone.extend(current.iter().map(|atom| Atom { mass: applied * weight * atom.mass, ..*atom }));
        thinned += applied * weight * rounds * error.0;
        unresolved += applied * weight * rounds * error.1;
        weight *= refused;
        // Stop once the remainder is within one grid step, or once the
        // published error is already the whole unit (further rounds cannot
        // narrow it), or once the host cannot hold the next round.
        if !(weight > step) || current.is_empty() || thinned + unresolved + weight >= 1.0 {
            break;
        }
        let atoms = current.len().saturating_mul(clock.len());
        if crate::model_lifecycle::resource_pressure::check_solver_memory(
            atoms.saturating_add(current.len()).saturating_mul(std::mem::size_of::<Atom>()),
        ).is_err() {
            break;
        }
        let mut next: Vec<Atom> = Vec::with_capacity(atoms);
        for first in &current {
            for second in &clock {
                next.push(first.plus(second));
            }
        }
        let (points, thinning) = thin(next, step);
        thinned += applied * weight * thinning;
        current = atoms_of(&points);
    }
    let (points, thinning) = thin(gone, step);
    (points, ((thinning + thinned).clamp(0.0, 1.0), (unresolved + weight).clamp(0.0, 1.0)))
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
fn thin(mut atoms: Vec<Atom>, step: f64) -> (Vec<ConfirmationLatencyPoint>, f64) {
    atoms.sort_by(|left, right| left.seconds.total_cmp(&right.seconds));
    let mut points: Vec<ConfirmationLatencyPoint> = Vec::new();
    let (mut cumulative, mut held, mut thinning) = (0.0_f64, 0.0_f64, 0.0_f64);
    // Of the pieces since the last kept point, about `origin`: their mass,
    // Σ m (c − origin) and Σ m (s² + (c − origin)²).
    let (mut origin, mut mass, mut first, mut second) = (0.0_f64, 0.0_f64, 0.0_f64, 0.0_f64);
    let mut index = 0;
    while index < atoms.len() {
        let seconds = atoms[index].seconds;
        // The law just before this time, then at it.
        let left = cumulative;
        while index < atoms.len() && atoms[index].seconds == seconds {
            let atom = &atoms[index];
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
            index += 1;
        }
        let value = cumulative.min(1.0);
        if value - held >= step || index == atoms.len() {
            thinning = thinning.max(left.min(1.0) - held);
            let (mean_seconds, variance) = if mass > 0.0 {
                let apart = first / mass;
                // Within the support [0, seconds] whatever the rounding.
                let mean = (origin + apart).clamp(0.0, seconds);
                (mean, (second / mass - apart * apart).clamp(0.0, mean * (seconds - mean)))
            } else {
                (seconds, 0.0)
            };
            points.push(ConfirmationLatencyPoint { seconds, point: value, mean_seconds, variance });
            held = value;
            (mass, first, second) = (0.0, 0.0, 0.0);
        }
    }
    (points, thinning)
}

impl CommandCalibration {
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

    fn ratio(information: &Information) -> f64 {
        information.estimate(HAZARD_PRIOR).filter(|ratio| *ratio > 0.0).unwrap_or(1.0)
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

    /// The venue answered a sent Post (accepted or rejected).
    pub(super) fn post_answered(&mut self, now_ns: u64, rejected: bool) {
        bernoulli(&mut self.post_rejection, now_ns, rejected);
        self.consumed.posts = self.consumed.posts.saturating_add(1);
        self.consumed.post_rejections = self.consumed.post_rejections.saturating_add(u64::from(rejected));
    }

    /// The venue answered a sent amendment (amended, terminated or rejected).
    pub(super) fn amend_answered(&mut self, now_ns: u64, terminated: bool, rejected: bool) {
        let outcome = if rejected { Some(1) } else if terminated { Some(0) } else { None };
        self.amend_outcomes.consume(now_ns, outcome);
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
    pub(super) fn consume(&mut self, operation: usize, record: &serde_json::Value, timing_revision: bool) {
        if timing_revision {
            return;
        }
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
            bernoulli(&mut self.cancel_rejection, at_ns, record["status"].as_str() == Some("Rejected"));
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
        let forgetting = self.hazard[operation].forgetting_per_second();
        self.own[operation].insert(
            at_ns, forgetting, answer.then_some(local_seconds + follow_up), direct.map(|delay| local_seconds + delay),
        );
        let exposure = direct.unwrap_or_else(|| timeout.map_or(follow_up, |timeout| follow_up.min(timeout)));
        if self.channel.is_empty() {
            self.hazard_forward[operation].without_base = self.hazard_forward[operation].without_base.saturating_add(1);
            return;
        }
        let answer = f64::from(u8::from(direct.is_some()));
        // One label of the ratio, scored before it is taken.
        let cumulative = -self.channel.survival(exposure).ln();
        let ratio = Self::ratio(&self.hazard[operation]);
        let forward = &mut self.hazard_forward[operation];
        forward.labels = forward.labels.saturating_add(1);
        forward.base_cumulative_hazard += cumulative;
        forward.log_likelihood_gain += answer * ratio.ln() - (ratio - 1.0) * cumulative;
        self.hazard[operation].consume(at_ns, HAZARD_PRIOR, answer / ratio - cumulative, cumulative / ratio, cumulative, answer);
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
        let known = |share: &Information| share.estimate((0.0, 0.0)).map(|value| value.clamp(0.0, 1.0));
        let (rejection, termination) = match operation {
            0 => (known(&self.post_rejection).filter(|_| self.posts_unanswered_after_attempt == 0), Some(0.0)),
            1 => (known(&self.cancel_rejection).or(self.structural_no_cancel_refusal().then_some(0.0)), Some(0.0)),
            _ => match self.amend_outcomes.shares() {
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
        self.cancel_refusals == 0 && self.cancel_rejection.estimate((0.0, 0.0)).is_none()
    }

    fn rejection_source(&self, operation: usize, rejection: Option<f64>) -> ShareSource {
        match rejection {
            None => ShareSource::Unknown,
            Some(_) if operation == 1 && self.structural_no_cancel_refusal() => ShareSource::StructuralNoCancelRefusal,
            Some(_) => ShareSource::OwnAnswers,
        }
    }

    /// The resolution clock R of `operation` from the decision cut (see the
    /// type's description) and its direct-answer part, each exactly as a
    /// step function, then thinned to the resolution of the m + n samples
    /// behind it: a point is kept once the law has risen by 1/⌈√(m + n)⌉
    /// since the last kept one, and the last step is always kept. Each
    /// discretization is sup |published − law|: the largest rise skipped
    /// between two kept points (the law is monotone, so that is its left
    /// limit at the next kept point less the held value), plus, carried by
    /// the base law's weight 1/(1 + N), the local delay sketch's gap ε_l/2
    /// and, for R, the base law's query rounds not unrolled (their mass is
    /// below one grid step). Empty without a base law. Every atom buffer
    /// (local delay × channel round trip, per pass, and the own answers) is
    /// charged to the solver's memory before it is built
    /// (`resource_pressure::check_solver_memory`): a law the host cannot
    /// hold is not formed, and the model in force stays.
    fn clock(&self, operation: usize) -> Result<AnswerClock> {
        let empty = || AnswerClock {
            resolved: Vec::new(), tail_seconds: None, direct: Vec::new(), discretization: [(0.0, 0.0); 2], step: 1.0,
        };
        let Some(timeout) = self.request_timeout_ns.map(|ns| ns as f64 / 1e9).filter(|seconds| *seconds > 0.0) else {
            return Ok(empty());
        };
        if self.channel.is_empty() {
            return Ok(empty());
        }
        let ratio = Self::ratio(&self.hazard[operation]);
        let own = &self.own[operation];
        let base_weight = 1.0 / (1.0 + own.matured);
        let levels = (self.channel.count.saturating_add(own.count) as f64).sqrt().ceil().max(1.0);
        let step = 1.0 / levels;
        let local: Vec<(f64, f64)> = if self.local.is_empty() {
            vec![(0.0, 1.0)]
        } else {
            self.local.atoms.iter().map(|atom| (atom.0, atom.1 / self.local.total)).collect()
        };
        // The channel's round trips within the timeout (a longer one would
        // have timed out) and the predictive mass left at the timeout.
        // Each (seconds, weight) atom of the channel sketch; `survival(w, r)`
        // is the predictive survival after the first atoms of weight w.
        let channel: Vec<(f64, f64)> = self.channel.atoms.iter().copied().filter(|atom| atom.0 <= timeout).collect();
        let total = channel.iter().map(|atom| atom.1).sum::<f64>() + 1.0;
        let survival = |weight: f64, ratio: f64| ((total - weight).max(1.0) / total).powf(ratio);
        // One pass of local delays × channel round trips, in `direct` and
        // `resolved` both for the first pass, in `resolved` alone after.
        let pass = local.len().saturating_mul(channel.len()).saturating_mul(std::mem::size_of::<Atom>());
        crate::model_lifecycle::resource_pressure::check_solver_memory(pass.saturating_mul(2))?;
        let mut direct: Vec<Atom> = Vec::new();
        let mut resolved: Vec<Atom> = Vec::new();
        for (delay, share) in &local {
            let mut before = 0.0;
            for (seconds, weight) in &channel {
                let mass = (survival(before, ratio) - survival(before + weight, ratio)) * base_weight * share;
                before += weight;
                direct.push(Atom::sample(delay + seconds, mass));
                resolved.push(Atom::sample(delay + seconds, mass));
            }
        }
        let within = total - 1.0;
        // Not answered by the timeout: the order is queried at the timeout
        // by its identity, the query answered on the channel clock (ratio
        // one: a read on the same client), and queried again at each
        // further timeout.
        let mut remaining = survival(within, ratio);
        let mut round = 1.0;
        while remaining * base_weight > step && channel.len() > 0 {
            crate::model_lifecycle::resource_pressure::check_solver_memory(pass)?;
            for (delay, share) in &local {
                let mut before = 0.0;
                for (seconds, weight) in &channel {
                    let mass = remaining * (survival(before, 1.0) - survival(before + weight, 1.0)) * base_weight * share;
                    before += weight;
                    resolved.push(Atom::sample(delay + round * timeout + seconds, mass));
                }
            }
            remaining *= survival(within, 1.0);
            round += 1.0;
        }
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
        crate::model_lifecycle::resource_pressure::check_solver_memory(
            (own.resolved.atoms.len() + own.direct.atoms.len()).saturating_mul(std::mem::size_of::<Atom>()),
        )?;
        direct.extend(own.direct.atoms.iter().map(|(seconds, weight)| Atom::sample(*seconds, weight * base_weight)));
        resolved.extend(own.resolved.atoms.iter().map(|(seconds, weight)| Atom::sample(*seconds, weight * base_weight)));
        // The sketches' gaps: the local delays and the channel's round trips
        // within the base law's weight, the own clocks within their own.
        let base_gap = base_weight * (self.local.gap() + self.channel.gap());
        let own_gap = |sketch: &ClockSketch| base_weight * sketch.total * sketch.gap();
        let (resolved, resolved_thinning) = thin(resolved, step);
        let (direct, direct_thinning) = thin(direct, step);
        let tail_seconds = tail_seconds.map(|tail| resolved.last().map_or(tail, |last| tail.max(last.seconds)));
        Ok(AnswerClock {
            resolved,
            tail_seconds,
            direct,
            discretization: [
                (resolved_thinning.clamp(0.0, 1.0), (base_gap + own_gap(&own.resolved) + base_weight * remaining).clamp(0.0, 1.0)),
                (direct_thinning.clamp(0.0, 1.0), (base_gap + own_gap(&own.direct)).clamp(0.0, 1.0)),
            ],
            step,
        })
    }

    /// The command law of these statistics, its buffers charged to the
    /// solver's memory as one reservation (`clock`, `resend_law`).
    pub(super) fn law(&self) -> Result<ConfirmationLatencyLaw> {
        crate::model_lifecycle::resource_pressure::with_solver_memory(|| self.law_reserved())
    }

    fn law_reserved(&self) -> Result<ConfirmationLatencyLaw> {
        let mut law = ConfirmationLatencyLaw {
            request_timeout_seconds: self.request_timeout_ns.map(|ns| ns as f64 / 1e9),
            ..ConfirmationLatencyLaw::default()
        };
        let scaled = |points: &[ConfirmationLatencyPoint], share: f64| -> Vec<ConfirmationLatencyPoint> {
            points.iter().map(|point| ConfirmationLatencyPoint { point: share * point.point, ..point.clone() }).collect()
        };
        for operation in 0..3 {
            let clock = self.clock(operation)?;
            let (rejection, termination) = self.shares(operation);
            let known = rejection.zip(termination);
            if let Some((rejection, termination)) = known {
                law.operations[operation] = scaled(&clock.resolved, (1.0 - rejection - termination).max(0.0));
                law.rejected[operation] = Some(scaled(&clock.resolved, rejection));
                if operation == 2 {
                    law.amend_terminated = Some(scaled(&clock.resolved, termination));
                    (law.thinning[3], law.resolution[3]) = clock.discretization[0];
                }
            }
            (law.thinning[operation], law.resolution[operation]) = clock.discretization[0];
            (law.direct_thinning[operation], law.direct_resolution[operation]) = clock.discretization[1];
            if operation == 1 && let Some((refused, _)) = known && !clock.resolved.is_empty() {
                let (gone, error) =
                    resend_law(&clock.resolved, clock.discretization[0], 1.0 - refused, refused, clock.step);
                law.cancel_gone = Some(gone);
                // Each part bounds both the Cancel's own law and the resend law.
                law.thinning[1] = law.thinning[1].max(error.0);
                law.resolution[1] = law.resolution[1].max(error.1);
            }
            law.basis[operation] = CommandLawBasis {
                source: self.source(operation),
                channel_samples: self.channel.count,
                own_samples: self.own_samples(operation),
                hazard_ratio: Self::ratio(&self.hazard[operation]),
                local_samples: self.local.count,
                outcome_share_known: known.is_some(),
                rejection_share: rejection,
                termination_share: if operation == 2 { termination } else { None },
                rejection_source: self.rejection_source(operation, rejection),
            };
            law.answered[operation] = clock.resolved;
            law.answered_tail_seconds[operation] = clock.tail_seconds;
            law.direct_answered[operation] = clock.direct;
        }
        law.validate()?;
        Ok(law)
    }

    pub(super) fn status(&self) -> CommandCalibrationStatus {
        CommandCalibrationStatus {
            matured: std::array::from_fn(|operation| self.own_samples(operation)),
            cancel_refusals: self.cancel_refusals,
            cancel_abandoned: self.cancel_abandoned,
            cancel_rejection_source: self.rejection_source(1, self.shares(1).0),
            cancel_structural_hypothesis: CANCEL_STRUCTURAL_HYPOTHESIS,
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
                hazard_ratio: Self::ratio(&self.hazard[operation]),
                hazard: self.hazard[operation].published(HAZARD_PRIOR),
                forward: self.hazard_forward[operation],
            }),
            post_rejection: self.post_rejection.published((0.0, 0.0)),
            posts_unanswered_after_attempt: self.posts_unanswered_after_attempt,
            cancel_rejection: self.cancel_rejection.published((0.0, 0.0)),
            amend_outcomes: self.amend_outcomes.status(),
        }
    }
}

/// Matured decision commands per Post, Cancel, Amend, those with a time of
/// their answer, and the information of the shares.
#[derive(Serialize)]
pub(super) struct CommandCalibrationStatus {
    matured: [u64; 3],
    /// Refused Cancels (the order left in the book) and abandoned ones:
    /// the first refused Cancel ends the structural hypothesis.
    cancel_refusals: u64,
    cancel_abandoned: u64,
    cancel_rejection_source: ShareSource,
    cancel_structural_hypothesis: &'static str,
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

// ---------------------------------------------------------------- price residual

#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResidualBlock {
    /// Bounds on the shared public path.
    #[serde(default)]
    from_ns: u64,
    through_ns: u64,
    lots: f64,
    residual_lots: f64,
    #[serde(default)]
    forward_lots: f64,
    #[serde(default)]
    forward_base: f64,
    #[serde(default)]
    forward_corrected: f64,
}

/// The fill-conditional price residual of own fills on one side (final
/// design §6, §12), in price ticks per filled lot.
///
/// Label of one decision whose order was filled F lots in its step: the
/// reference price (in the frozen public response coordinate) at the decision's common endpoint minus the reference at the cut,
/// minus the base forecast of that change given a filled lot
/// (the frozen E[F·ΔM]/E[F] under the public conditional response).
/// Base law: residual zero. Gaussian quasi-likelihood for its mean δ.
///
/// Labels whose windows [cut, endpoint] overlap share the same price path
/// and are not independent replications: a maximal chain of overlapping
/// labels is one block, whose lot-weighted mean residual is one
/// observation. With a common dispersion the estimate does not depend on
/// it; the prior is one block at δ = 0 (I₀ = 1, h₀ = 0, in block units),
/// so I′ = 1 + ρ(I − 1) + 1 per block.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PriceResidual {
    information: Information,
    // The old checkpoint stored only one open block.
    open: Option<ResidualBlock>,
    #[serde(default)]
    pending: VecDeque<ResidualBlock>,
    labels: u64,
    blocks: u64,
    /// Forward squared errors on paired, decision-frozen forecasts.
    squared_error_base: f64,
    squared_error_corrected: f64,
}

const RESIDUAL_PRIOR: (f64, f64) = (1.0, 0.0);

impl PriceResidual {
    fn ticks(&self) -> f64 {
        self.information.estimate(RESIDUAL_PRIOR).unwrap_or(0.0)
    }

    fn close(&mut self, block: ResidualBlock) {
        let residual = block.residual_lots / block.lots;
        let held = self.ticks();
        if block.forward_lots > 0.0 {
            self.squared_error_base += (block.forward_base / block.forward_lots).powi(2);
            self.squared_error_corrected += (block.forward_corrected / block.forward_lots).powi(2);
        }
        self.blocks = self.blocks.saturating_add(1);
        self.information.consume(block.through_ns, RESIDUAL_PRIOR, residual - held, 1.0, 1.0, residual);
    }

    fn rebind_open(&mut self) {
        if let Some(block) = self.open.take() {
            self.insert_block(block);
        }
    }

    fn insert_block(&mut self, mut block: ResidualBlock) {
        let first = self.pending.partition_point(|held| held.through_ns < block.from_ns);
        let mut end = first;
        while let Some(held) = self.pending.get(end).filter(|held| held.from_ns <= block.through_ns) {
            block.from_ns = block.from_ns.min(held.from_ns);
            block.through_ns = block.through_ns.max(held.through_ns);
            block.lots += held.lots;
            block.residual_lots += held.residual_lots;
            block.forward_lots += held.forward_lots;
            block.forward_base += held.forward_base;
            block.forward_corrected += held.forward_corrected;
            end += 1;
        }
        self.pending.drain(first..end);
        self.pending.insert(first, block);
    }

    fn label(&mut self, decided_ns: u64, endpoint_ns: u64, lots: f64,
        residual_ticks: f64, corrected_error: Option<f64>,
    ) {
        if !(lots > 0.0 && residual_ticks.is_finite()) {
            return;
        }
        let paired = corrected_error.filter(|error| error.is_finite());
        self.rebind_open();
        self.insert_block(ResidualBlock {
            from_ns: decided_ns,
            through_ns: endpoint_ns,
            lots,
            residual_lots: lots * residual_ticks,
            forward_lots: paired.map_or(0.0, |_| lots),
            forward_base: paired.map_or(0.0, |_| lots * residual_ticks),
            forward_corrected: paired.map_or(0.0, |error| lots * error),
        });
        self.labels = self.labels.saturating_add(1);
    }
}

// ---------------------------------------------------------------- decision labels

/// The point moments of one frozen fill forecast.
#[derive(Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Forecast {
    probability: f64,
    lots: f64,
    lots_squared: f64,
    /// E[Σ_k ΔM̃·1{lot k filled}], ticks × lots (`ForecastLabel`).
    lot_mark_ticks: f64,
}

impl Forecast {
    /// None when the forecast is not a point (an enclosure is a support,
    /// not a prediction to score).
    fn of(moments: &FillMoments, lot_change_ticks: f64) -> Option<Self> {
        let point = |interval: Interval| (interval.lower == interval.upper && interval.lower.is_finite()).then_some(interval.lower);
        Some(Self {
            probability: point(moments.probability)?,
            lots: point(moments.lots)?,
            lots_squared: point(moments.lots_squared)?,
            lot_mark_ticks: lot_change_ticks.is_finite().then_some(lot_change_ticks)?,
        })
    }

    /// A realizable joint law of F ∈ {0, …, Q} (final design §12):
    /// P ∈ [0, 1], P ≤ E[F] ≤ Q·P and E[F]² ≤ E[F²] ≤ Q·E[F], within
    /// binary64 rounding of the moments' scale.
    fn realizable(&self, lots: i64) -> bool {
        let q = lots as f64;
        let slack = 64.0 * f64::EPSILON * (1.0 + q * q);
        (-slack..=1.0 + slack).contains(&self.probability)
            && self.lots + slack >= self.probability
            && self.lots <= q * self.probability + slack
            && self.lots * self.lots <= self.lots_squared + slack
            && self.lots_squared <= q * self.lots + slack
    }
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
struct ExecutionClock {
    anchor_ns: i128,
    #[serde(default)]
    receive_ns: Option<u64>,
    uncertainty_ms: u64,
    valid_until_ns: u64,
}

impl ExecutionClock {
    fn at_cut(state: &State, decided_ns: u64) -> Option<Self> {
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

    fn transaction_range_ns(self, transaction_ms: u64) -> Option<[u64; 2]> {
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
    fn history_window_ms(self, start_ns: u64, end_ns: u64) -> Option<[u64; 2]> {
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
    fn contains_trade(&self, fill: UnplacedFill) -> bool {
        let Some(native_trade_id) = fill.native_trade_id else { return false };
        match self {
            Self::Print(ranges) => ranges.iter().any(|range| {
                (range.first..=range.last).contains(&native_trade_id)
                    && range.price == fill.price
                    && -i64::from(range.aggressor) == fill.side
            }),
            Self::TouchShift | Self::Horizon => false,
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
    effect_pending: bool,
    /// The local receive clock can no longer order a late command receipt.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    clock_interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    competing_commands: Option<Vec<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chosen_sent_before_end: Option<bool>,
    /// The step needs no print reconciliation, or Core has settled all
    /// orders that contributed to its fill forecast.
    fills_final: bool,
    /// A WAL gap may have hidden executions or competing command effects.
    #[serde(default)]
    needs_history: bool,
    /// Ordinary lots printed at the order's price against it in the ending
    /// frame; None when a print there carried no ordinary quantity.
    served_lots: Option<i64>,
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
    #[serde(default)]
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
    endpoint_reference_ticks: Option<f64>,
    /// An interruption before the endpoint prevents a new price observation.
    #[serde(default)]
    endpoint_interrupted: bool,
    /// Clock proof captured with the decision. Missing proof means a late
    /// non-print fill cannot be assigned by timestamp and the label is
    /// censored once complete history proves the gap.
    #[serde(default)]
    execution_clock: Option<ExecutionClock>,
    corrected: Forecast,
    base: Forecast,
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
    #[serde(default = "other_side_max_lots_default")]
    max_lots: i64,
    #[serde(deserialize_with = "Option::deserialize")]
    generation: Option<u64>,
    #[serde(deserialize_with = "Option::deserialize")]
    price_ticks: Option<i64>,
    probability: f64,
    joint_probability: f64,
    joint_lots: f64,
    #[serde(default)]
    base_lots: Option<f64>,
    #[serde(default)]
    corrected_lots: Option<f64>,
    #[serde(default)]
    lot_mark_ticks: Option<f64>,
    #[serde(default)]
    base_lot_mark_ticks: Option<f64>,
    filled_lots: i64,
    #[serde(default)]
    fills: Vec<u64>,
}

fn other_side_max_lots_default() -> i64 {
    i64::MAX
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
    #[serde(default)]
    state_sequence: u64,
    /// History returned an existing booking whose first WAL record was lost.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    recovered_booking: bool,
    order_id: u64,
    #[serde(default, deserialize_with = "Option::deserialize")]
    generation: Option<u64>,
    #[serde(default, deserialize_with = "Option::deserialize")]
    native_trade_id: Option<u64>,
    trade_id: u64,
    #[serde(default)]
    execution_ms: Option<u64>,
    #[serde(default)]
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
                closed.chosen_sent_before_end == Some(true)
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
            return if closed.end.contains_trade(fill) {
                FillTimeMatch::Inside
            } else if fill.native_trade_id.is_none() {
                FillTimeMatch::Uncertain
            } else {
                FillTimeMatch::Outside
            };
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
}

enum CompetingWrite {
    Clear,
    Pending(Vec<u64>),
    Effective,
    Unordered,
}

/// Other writes on either covered generation can end the frozen exposure.
/// Only unresolved attempts at the two adjacent cuts need to be inspected.
fn competing_write(label: &DecisionLabel, before: &State, after: &State, event: &Event, through_ns: u64) -> CompetingWrite {
    use mm_core::{engine::CommandStatus, learning::command_result_receive_ns};

    let frozen = label.closed.as_ref().and_then(|closed| closed.competing_commands.as_deref());
    if frozen.is_none() && label.closed.as_ref().is_some_and(|closed| closed.clock_interrupted) {
        return if label.closed.as_ref().is_some_and(|closed| closed.effect_pending) {
            CompetingWrite::Unordered
        } else {
            CompetingWrite::Clear
        };
    }
    let live = [Some(label.order_id), label.other.as_ref().map(|other| other.order_id)]
        .into_iter().flatten().flat_map(|id| {
            before.attempted_commands_for_order(id).chain(after.attempted_commands_for_order(id))
        });
    let mut pending = Vec::new();
    let mut unordered = false;
    for id in frozen.into_iter().flatten().copied().chain(live.filter(|_| frozen.is_none())) {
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
                        return CompetingWrite::Effective;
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
                    return CompetingWrite::Effective;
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

/// Every opened label ends in exactly one of `matured` (by class) or the
/// unscored counts; `immature` is what is still open.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LabelCounts {
    opened: u64,
    /// Decisions that chose to keep an order whose step label was still
    /// open: the same exposure, not a further independent label.
    overlapping_decisions: u64,
    /// Decisions without a label: the ranking was Unknown, the chosen
    /// action was not sent, or no point forecast was frozen.
    unknown_decisions: u64,
    unsent_decisions: u64,
    without_point_forecast: u64,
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
    trades: u64,
    lots: f64,
    /// Sum of signed deviations beyond the frozen per-execution fee interval.
    fee_error_money: f64,
    /// Fees booked after their label had matured.
    late: u64,
    /// Cumulative booked fee less the official schedule frozen at each
    /// decision, and its cumulative notional. This releases the empirical
    /// correction used by subsequent quote scores.
    #[serde(default)]
    residual_fee_money: Option<mm_core::control::interval::Interval>,
    #[serde(default)]
    residual_notional_money: Option<mm_core::control::interval::Interval>,
    #[serde(default)]
    residual_observations: u64,
    /// Schedule-specific sufficient statistics. The legacy aggregate above
    /// is retained for checkpoint compatibility and diagnostics, but is not
    /// released as a correction because its history may span schedules.
    #[serde(default)]
    schedule_scores: Vec<FeeScheduleScore>,
    /// Ledger trade id and original schedule while the commission is pending.
    awaiting: BTreeMap<u64, mm_core::control::reward::MakerFee>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeScheduleScore {
    schedule: mm_core::control::reward::MakerFeeScheduleIdentity,
    fee_money: Option<mm_core::control::interval::Interval>,
    notional_money: Option<mm_core::control::interval::Interval>,
    observations: u64,
    /// Notional-weighted fee residual rate with forgetting estimated from
    /// its own one-step-ahead errors.
    #[serde(default)]
    rate_information: Information,
    #[serde(default)]
    squared_error_base_money: f64,
    #[serde(default)]
    squared_error_corrected_money: f64,
    #[serde(default)]
    forward_observations: u64,
}

const FEE_RESIDUAL_PRIOR: (f64, f64) = (0.0, 0.0);

#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct DecisionLabels {
    /// Immature labels in decision order.
    labels: Vec<DecisionLabel>,
    /// The versions those labels were frozen under.
    versions: BTreeMap<u64, LabelVersion>,
    unplaced_fills: Vec<UnplacedFill>,
    #[serde(default, rename = "last_print_id")]
    _legacy_last_print_id: Option<u64>,
    counts: LabelCounts,
    /// Zero fill, partial fill and full fill (right-censored for service)
    /// under complete exposure to the step's end.
    classes: [ClassScores; 3],
    fees: FeeScores,
    /// Own bids, own asks.
    price: [PriceResidual; 2],
}

/// The lots of a booked trade and its exact ledger fee in money, enclosed
/// from the integer money atoms and the finer ledger residual. A rebate is
/// negative. None while the fee is not booked or its scale cannot be read.
fn booked_fee(
    contract: &mm_core::contracts::Contract,
    trade: &mm_core::ledger::Trade,
) -> Option<(f64, mm_core::control::interval::Interval)> {
    let fee = trade.fee?;
    let lot = contract.units().lot;
    let money_units = 10_i128.checked_pow(u32::from(contract.money_decimals))?;
    let residual_units = 10_i128.checked_pow(u32::from(mm_core::RESIDUAL_DECIMALS))?;
    let amount = mm_core::control::interval::Interval::from_integer(fee)
        .div_positive(mm_core::control::interval::Interval::from_integer(money_units)).ok()?
        .add(mm_core::control::interval::Interval::from_integer(trade.fee_residual)
            .div_positive(mm_core::control::interval::Interval::from_integer(residual_units)).ok()?)
        .ok()?;
    (lot > 0).then(|| (trade.quantity as f64 / lot as f64, amount))
}

impl DecisionLabels {
    fn drop_label(&mut self, index: usize) -> DecisionLabel {
        self.labels.remove(index)
    }

    fn label_has_residual_side(label: &DecisionLabel, side: usize) -> bool {
        usize::from(label.side < 0) == side || label.other.is_some() && usize::from(label.side >= 0) == side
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
        let endpoint_generation = Self::label_execution_generation(self, state)?;
        Some(generation == original
            || endpoint_generation == replacement && generation == replacement)
    }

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
    fn mature(&mut self, label: DecisionLabel) {
        let filled = label.filled_lots.min(label.lots).max(0);
        let class = if filled == 0 { 0 } else if filled < label.lots { 1 } else { 2 };
        let change = label.endpoint_reference_ticks.map(|reference| reference - label.reference_ticks);
        let lot_mark = if filled == 0 { Some(0.0) } else { change.map(|change| filled as f64 * change) };
        let scores = &mut self.classes[class];
        scores.labels = scores.labels.saturating_add(1);
        scores.priced = scores.priced.saturating_add(u64::from(lot_mark.is_some()));
        scores.base.score(&label.base, filled as f64, lot_mark);
        scores.corrected.score(&label.corrected, filled as f64, lot_mark);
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
            if other_filled > 0 {
                match (change, other.base_lots.filter(|lots| *lots > 0.0), other.base_lot_mark_ticks) {
                    (Some(change), Some(base_lots), Some(base_lot_mark_ticks)) => self.price[usize::from(label.side >= 0)].label(
                        label.decided_ns, label.endpoint_ns, other_filled as f64,
                        change - base_lot_mark_ticks / base_lots,
                        other.corrected_lots.filter(|lots| *lots > 0.0)
                            .zip(other.lot_mark_ticks).map(|(lots, moment)| change - moment / lots),
                    ),
                    _ => self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1),
                }
            }
            let joint = (filled as f64) * other_filled as f64;
            self.counts.two_sided_labels = self.counts.two_sided_labels.saturating_add(1);
            self.counts.two_sided_both_filled = self.counts.two_sided_both_filled
                .saturating_add(u64::from(filled > 0 && other_filled > 0));
            self.counts.two_sided_joint_probability += other.joint_probability;
            self.counts.two_sided_joint_lots += other.joint_lots;
            self.counts.two_sided_realized_joint_lots += joint;
        }
        if filled > 0 {
            match change.filter(|_| label.base.lots > 0.0) {
                Some(change) => self.price[usize::from(label.side < 0)].label(
                    label.decided_ns, label.endpoint_ns, filled as f64,
                    change - label.base.lot_mark_ticks / label.base.lots,
                    (label.corrected.lots > 0.0).then(|| change - label.corrected.lot_mark_ticks / label.corrected.lots),
                ),
                None => self.counts.price_unavailable = self.counts.price_unavailable.saturating_add(1),
            }
        }
    }

    fn settle_label_fees(&mut self, index: usize, state: &State) -> mm_core::Result<()> {
        let label = &self.labels[index];
        let trades = label.fills.iter().chain(label.other.iter().flat_map(|other| &other.fills))
            .map(|&id| {
                let trade = state.ledger.lookup_trade(id)?.ok_or("placed fill is missing from the ledger")?;
                Ok((id, trade))
            })
            .collect::<mm_core::Result<Vec<_>>>()?;
        for (id, trade) in trades {
            if self.fees.awaiting.contains_key(&id) {
                continue;
            }
            match trade.maker {
                Some(false) => {}
                Some(true) if trade.fee.is_some() => {
                    self.fees.book(&state.config.contract, &trade, label.maker_fee, state.clock_ns)?;
                }
                _ => {
                    self.fees.awaiting.entry(id).or_insert(label.maker_fee);
                }
            }
        }
        Ok(())
    }

    fn censor(&mut self, index: usize, state: &State) -> mm_core::Result<()> {
        self.settle_label_fees(index, state)?;
        self.drop_label(index);
        Ok(())
    }

    /// The realized prediction price at the common endpoint `at_ns`, ticks:
    /// M̃ = mid + Ψ(W; h) has W = 0 there, so it is the mid of the last
    /// committed best quote received at or before it, in the coordinate of
    /// the frozen `reference_ticks` (`InventoryReview::point_reference_ticks`).
    fn reference_at(before: &State, after: &State, at_ns: u64, tick: i64) -> Option<f64> {
        [after.last_ticker.as_ref(), before.last_ticker.as_ref()].into_iter().flatten()
            .filter(|ticker| ticker.receive_ns <= at_ns && ticker.bid > 0 && ticker.ask >= ticker.bid)
            .max_by_key(|ticker| ticker.receive_ns)
            .map(|ticker| 0.5 * (ticker.bid as f64 + ticker.ask as f64) / tick as f64)
    }

    pub(super) fn resume_after_gap(
        &mut self, state: &State, entry: &super::queue_entry::EntryFeedback,
    ) -> mm_core::Result<()> {
        self.settle_fees(state, &Event::Restart, state)?;
        self.interrupt(state, true)?;
        let mut index = 0;
        while index < self.labels.len() {
            let label = &self.labels[index];
            let closed = label.closed.as_ref().expect("interruption retains closed labels");
            let gap_can_change_label = closed.competing_commands.is_none();
            if closed.effect_pending || gap_can_change_label {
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
        self.finish_closed(state, entry)?;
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
                label.endpoint_interrupted |= label.endpoint_reference_ticks.is_none();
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
            closed.clock_interrupted && closed.chosen_sent_before_end != Some(true)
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
                CompetingWrite::Effective => Some(&mut self.counts.truncated_by_own_action),
                CompetingWrite::Unordered => Some(&mut self.counts.unordered_command_effect),
            },
        };
        if let Some(count) = unscored {
            *count = count.saturating_add(1);
            self.censor(index, after)?;
            return Ok(false);
        }
        let closed = self.labels[index].closed.as_mut().expect("closed label");
        closed.effect_pending = matches!(&competing, CompetingWrite::Pending(_));
        closed.competing_commands = Some(match competing {
            CompetingWrite::Pending(ids) => ids,
            _ => Vec::new(),
        });
        Ok(true)
    }

    fn finish_closed(
        &mut self,
        state: &State,
        entry: &super::queue_entry::EntryFeedback,
    ) -> mm_core::Result<()> {
        let mut index = 0;
        while index < self.labels.len() {
            let label = &self.labels[index];
            let Some(closed) = label.closed.as_ref().filter(|closed| {
                !closed.effect_pending && label.command_sent_by_end(state, closed.observed_ns)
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
            self.settle_label_fees(index, state)?;
            let label = self.drop_label(index);
            self.mature(label);
        }
        self.prune_pending();
        Ok(())
    }

    fn finish_blocks(&mut self, decision_floor_ns: u64) {
        for (side, residual) in self.price.iter_mut().enumerate() {
            residual.rebind_open();
            let earliest = self.labels.iter()
                .filter(|label| !label.endpoint_interrupted && Self::label_has_residual_side(label, side))
                .map(|label| label.decided_ns)
                .chain(Some(decision_floor_ns))
                .min();
            let ready = residual.pending.partition_point(|block| {
                earliest.is_none_or(|earliest| block.through_ns < earliest)
            });
            for _ in 0..ready {
                let block = residual.pending.pop_front().expect("ready residual block");
                residual.close(block);
            }
        }
    }

    fn prune_pending(&mut self) {
        let before = self.unplaced_fills.len();
        self.unplaced_fills.retain(|fill| self.labels.iter().any(|label| label.covers_order(fill.order_id)));
        self.counts.fills_outside_labels = self.counts.fills_outside_labels
            .saturating_add((before - self.unplaced_fills.len()) as u64);
        self.versions.retain(|version, _| self.labels.iter().any(|label| label.version == *version));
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

    /// Open the chosen action's label. An open exposure survives a proposal.
    fn decision(&mut self, sequence: u64, record: &mm_core::engine::DecisionRecord, decided_ns: u64, before: &State) {
        let decision = &record.decision;
        let (evaluated, action, command) = match &decision.choice {
            Choice::Unknown(_) => {
                self.counts.unknown_decisions = self.counts.unknown_decisions.saturating_add(1);
                return;
            }
            Choice::Baseline => (decision.evaluated.get(decision.baseline), LabelAction::Keep, None),
            Choice::Candidate(index) => {
                let [command] = record.plan.commands.as_slice() else {
                    self.counts.unsent_decisions = self.counts.unsent_decisions.saturating_add(1);
                    return;
                };
                if record.certificate.is_none() {
                    self.counts.unsent_decisions = self.counts.unsent_decisions.saturating_add(1);
                    return;
                }
                let action = match command.action {
                    Action::Post { .. } => LabelAction::Post,
                    Action::Cancel { .. } => LabelAction::Cancel,
                    Action::Amend { .. } => LabelAction::Amend,
                    Action::Reduce { .. } => return,
                };
                (decision.evaluated.get(*index), action, Some(command))
            }
        };
        let Some(evaluated) = evaluated else { return };
        let frozen = evaluated.forecast_label.as_ref().zip(evaluated.command_fill_forecast.as_ref())
            .and_then(|(frozen, corrected)| Some((
                frozen, Forecast::of(corrected, frozen.lot_change_ticks)?, Forecast::of(&frozen.base, frozen.base_lot_change_ticks)?,
            )));
        let Some((frozen, corrected, base)) = frozen else {
            // Keep without a resting order (Wait) forecasts nothing.
            if action != LabelAction::Keep || evaluated.command_fill_forecast.is_some() {
                self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            }
            return;
        };
        // The preceding state supplies resting generations only for its own cut.
        if record.sequence != before.sequence {
            self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            return;
        }
        let (order_id, generation, amend_generation) = match command.map(|command| &command.action) {
            Some(Action::Amend { key, new_generation, .. }) => (key.id, key.generation, Some(*new_generation)),
            Some(Action::Post { key, .. } | Action::Cancel { key }) => (key.id, key.generation, None),
            _ => {
                let Some(order_id) = frozen.order_id else { return };
                let Some(order) = before.orders.get(&order_id) else { return };
                (order_id, order.generation, None)
            }
        };
        let other_id = frozen.other_side.as_ref().map(|other| other.order_id);
        let repeats_order = |id| id == order_id || other_id == Some(id);
        if self.labels.iter().any(|label| {
            repeats_order(label.order_id) || label.other.as_ref().is_some_and(|other| repeats_order(other.order_id))
        }) {
            self.counts.overlapping_decisions = self.counts.overlapping_decisions.saturating_add(1);
            return;
        }
        let horizon_ns = decision.horizon_seconds * 1e9;
        if !(horizon_ns.is_finite() && horizon_ns >= 0.0 && frozen.lots > 0) {
            self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
            return;
        }
        if !(corrected.realizable(frozen.lots) && base.realizable(frozen.lots)) {
            self.counts.unrealizable_forecasts = self.counts.unrealizable_forecasts.saturating_add(1);
            return;
        }
        let other = frozen.other_side.as_ref().map(|other| {
            // Fréchet: max(0, P_b + P_a − 1) ≤ P(both) ≤ min(P_b, P_a), and
            // E[F_bF_a] is zero exactly when P(both) is.
            let slack = 64.0 * f64::EPSILON;
            let (own, theirs, joint) = (corrected.probability, other.probability, other.joint_probability);
            if joint < (own + theirs - 1.0).max(0.0) - slack || joint > own.min(theirs) + slack
                || (joint <= 0.0) != (other.joint_lots <= 0.0)
            {
                self.counts.two_sided_unrealizable = self.counts.two_sided_unrealizable.saturating_add(1);
            }
            OtherSide {
                order_id: other.order_id, max_lots: other.max_lots.unwrap_or_else(other_side_max_lots_default),
                generation: before.orders.get(&other.order_id).map(|order| order.generation),
                price_ticks: before.execution.orders.values()
                    .find(|order| order.order_id == other.order_id && order.resting)
                    .map(|order| order.price_ticks),
                probability: theirs, joint_probability: joint, joint_lots: other.joint_lots,
                base_lots: other.base_lots,
                corrected_lots: Some(other.lots),
                lot_mark_ticks: other.lot_change_ticks,
                base_lot_mark_ticks: other.base_lot_change_ticks,
                filled_lots: 0, fills: Vec::new(),
            }
        });
        self.counts.opened = self.counts.opened.saturating_add(1);
        let execution_through = before.model.as_ref().map_or(0, |model| model.execution.evidence.through.sequence);
        let authorization = before.control.as_ref().map(|snapshot| snapshot.authorization_sha256.as_str());
        let version = match self.versions.iter().next_back().filter(|(_, held)| {
            held.model_sha256 == decision.model_sha256 && held.basis_sha256 == decision.basis_sha256
                && held.authorization_sha256.as_deref() == authorization && held.execution_through == execution_through
        }) {
            Some((version, _)) => *version,
            None => {
                self.versions.retain(|version, _| self.labels.iter().any(|label| label.version == *version));
                self.versions.insert(sequence, LabelVersion {
                    model_sha256: decision.model_sha256.clone(),
                    basis_sha256: decision.basis_sha256.clone(),
                    authorization_sha256: authorization.map(str::to_owned),
                    execution_through,
                });
                sequence
            }
        };
        let forecast_endpoint_ns = decision.review_ns;
        let endpoint_ns = before.config.mandate.expires_ns
            .map_or(forecast_endpoint_ns, |operating_end| forecast_endpoint_ns.min(operating_end));
        self.labels.push(DecisionLabel {
            decision_sequence: sequence,
            core_cut_sequence: Some(before.sequence),
            core_cut_clock_ns: Some(before.clock_ns),
            decided_ns,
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
            endpoint_reference_ticks: None,
            endpoint_interrupted: false,
            execution_clock: ExecutionClock::at_cut(before, decided_ns),
            corrected,
            base,
            reference_ticks: frozen.reference_ticks,
            maker_fee: frozen.maker_fee,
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

    /// One committed record and the states around it, in WAL order.
    pub(super) fn observe(
        &mut self,
        sequence: u64,
        before: &State,
        event: &Event,
        after: &State,
        decision_cut: Option<&State>,
        entry: &super::queue_entry::EntryFeedback,
    ) -> mm_core::Result<()> {
        self.settle_fees(before, event, after)?;
        let units = *after.config.contract.units();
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
        let clock_interrupted = matches!(event, Event::Restart | Event::ClockDiscontinuity { .. })
            || after.clock_ns < before.clock_ns;
        if clock_interrupted || !covered(before) || !covered(after)
            || units.lot <= 0 || units.tick <= 0
        {
            self.interrupt(after, clock_interrupted)?;
            let mut index = 0;
            while index < self.labels.len() {
                let label = &self.labels[index];
                let closed = label.closed.as_ref().expect("closed label");
                if self.refresh_closed_commands(index, before, event, after, closed.observed_ns)? {
                    index += 1;
                }
            }
            self.finish_closed(after, entry)?;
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
        let mut served: Vec<(i64, i8, Option<i64>)> = Vec::new();
        for fact in frame.map_or(&[][..], |frame| &frame.facts) {
            match fact {
                Fact::PublicTrade(trade) => {
                    printed = true;
                    match trade.trade_ids {
                        Some((first, last)) if first <= last => {
                            print_ranges.push(PrintRange { first, last, price: trade.price, aggressor: trade.side });
                        }
                        _ => identified = false,
                    }
                    let lots = trade.normal_quantity.map(|quantity| quantity / units.lot);
                    match served.iter_mut().find(|entry| entry.0 == trade.price && entry.1 == trade.side) {
                        Some(entry) => entry.2 = entry.2.zip(lots).map(|(held, lots)| held + lots),
                        None => served.push((trade.price, trade.side, lots)),
                    }
                }
                _ => {}
            }
        }
        if let Event::Decision { record, .. } = event {
            let cut = decision_cut.filter(|cut| {
                covered(cut)
                    && cut.last_public_trade == before.last_public_trade
                    && cut.last_ticker.as_ref().zip(before.last_ticker.as_ref())
                        .is_some_and(|(then, now)| then.bid == now.bid && then.ask == now.ask)
            });
            if let Some(cut) = cut {
                self.decision(sequence, record, record.decision.now_ns, cut);
            } else {
                self.counts.without_point_forecast = self.counts.without_point_forecast.saturating_add(1);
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
            let label = &mut self.labels[index];
            if !label.endpoint_interrupted && before.clock_ns < label.endpoint_ns && label.endpoint_ns <= after.clock_ns {
                label.endpoint_reference_ticks = Self::reference_at(before, after, label.endpoint_ns, units.tick);
            }
            if let Some(closed) = label.closed.as_ref() {
                if self.refresh_closed_commands(index, before, event, after, closed.observed_ns)? {
                    index += 1;
                }
                continue;
            }
            if label.generation.is_none() || label.other.as_ref().is_some_and(|other| other.generation.is_none()) {
                self.counts.unidentified_generation_labels = self.counts.unidentified_generation_labels.saturating_add(1);
                self.censor(index, after)?;
                continue;
            }
            // The command's own answer.
            if let Some(intent) = label.command_id.and_then(|id| after.commands.get(&id)) {
                use mm_core::engine::CommandStatus;
                let unscored = match (intent.status, label.action) {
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
            let observed_ns = label.closed.as_ref().map_or_else(
                || public_event_ns.unwrap_or(after.clock_ns).min(label.endpoint_ns),
                |closed| closed.observed_ns,
            );
            let competing_commands = match competing_write(label, before, after, event, observed_ns) {
                CompetingWrite::Clear => Vec::new(),
                CompetingWrite::Pending(ids) => ids,
                result => {
                    let count = match result {
                        CompetingWrite::Effective => &mut self.counts.truncated_by_own_action,
                        _ => &mut self.counts.unordered_command_effect,
                    };
                    *count = count.saturating_add(1);
                    self.censor(index, after)?;
                    continue;
                }
            };
            let sent_by_end = label.command_sent_by(after, observed_ns);
            if label.closed.is_none() && label.decision_sequence < sequence {
                let end = if public_event_ns.is_some_and(|ns| ns < label.decided_ns) {
                    self.counts.unordered_public_end = self.counts.unordered_public_end.saturating_add(1);
                    self.censor(index, after)?;
                    continue;
                } else if public_event_ns.is_some_and(|ns| ns > label.endpoint_ns) {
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
                } else if after.clock_ns >= label.endpoint_ns {
                    Some(StepEnd::Horizon)
                } else {
                    None
                };
                if let Some(end) = end {
                    let price_atoms = label.price_ticks.saturating_mul(units.tick);
                    let print = matches!(&end, StepEnd::Print(_));
                    label.closed = Some(Closed {
                        end,
                        observed_ns,
                        effect_pending: !competing_commands.is_empty(),
                        clock_interrupted: false,
                        competing_commands: Some(competing_commands),
                        chosen_sent_before_end: Some(sent_by_end),
                        fills_final: false,
                        needs_history: false,
                        served_lots: served.iter().find(|entry| print && entry.0 == price_atoms && entry.1 == -label.side)
                            .map_or(Some(0), |entry| entry.2),
                        resting: resting(label),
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
        self.finish_closed(after, entry)?;
        self.finish_blocks(decision_floor_ns(after));
        Ok(())
    }

    /// A fee booked after its label matured goes to that label's trade.
    fn settle_fees(&mut self, before: &State, event: &Event, after: &State) -> mm_core::Result<()> {
        if self.fees.awaiting.is_empty() {
            return Ok(());
        }
        let mut matched = Vec::new();
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            for &id in self.fees.awaiting.keys() {
                if let Some(trade) = after.ledger.lookup_trade(id)? {
                    matched.push((id, trade.into_owned()));
                }
            }
        } else {
            mm_core::learning::for_each_committed_fill(before, event, after, |_, _, booked, _| {
                if self.fees.awaiting.contains_key(&booked.id)
                    && booked.fee.is_some() && booked.maker.is_some()
                {
                    matched.push((booked.id, booked.clone()));
                }
            })?;
        }
        for (id, trade) in matched {
            if trade.fee.is_none() || trade.maker.is_none() {
                continue;
            }
            let Some(forecast) = self.fees.awaiting.get(&id).copied() else { continue };
            if trade.maker == Some(true) {
                self.fees.book(&after.config.contract, &trade, forecast, after.clock_ns)?;
            }
            self.fees.awaiting.remove(&id);
            self.fees.late = self.fees.late.saturating_add(1);
        }
        Ok(())
    }

    /// Identity of the residual law's inputs: the matured blocks per side.
    pub(super) fn residual_inputs(&self) -> [u64; 2] {
        [self.price[0].blocks, self.price[1].blocks]
    }

    pub(super) fn fill_price_residual(&self) -> FillPriceResidualLaw {
        FillPriceResidualLaw {
            ticks: [self.price[0].ticks(), self.price[1].ticks()],
            information: [self.price[0].information.published(RESIDUAL_PRIOR), self.price[1].information.published(RESIDUAL_PRIOR)],
        }
    }

    pub(super) fn fee_residual_observations_for(
        &self,
        schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> u64 {
        schedule.and_then(|schedule| self.fees.schedule_scores.iter()
            .find(|score| score.schedule == schedule))
            .map_or(0, |score| score.observations)
    }

    pub(super) fn fill_residual_information_labels(&self) -> [u64; 2] {
        [self.price[0].information.labels, self.price[1].information.labels]
    }

    pub(super) fn fee_residual_law(
        &self,
        schedule: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> mm_core::Result<mm_core::control::model::FeeResidualLaw> {
        self.fees.residual_law(schedule)
    }

    pub(super) fn status(&self) -> DecisionLabelStatus<'_> {
        DecisionLabelStatus {
            immature: self.labels.len(),
            awaiting_step_end: self.labels.iter().filter(|label| label.closed.is_none()).count(),
            awaiting_fill_identity: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| !closed.fills_final)).count(),
            awaiting_command_effect: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| closed.effect_pending)).count(),
            awaiting_endpoint: self.labels.iter()
                .filter(|label| label.closed.as_ref().is_some_and(|closed| closed.fills_final && !closed.effect_pending)).count(),
            oldest_immature: self.labels.first().map(|label| DecisionLabelVersion {
                decision_sequence: label.decision_sequence,
                decided_ns: label.decided_ns,
                endpoint_ns: label.endpoint_ns,
                action: label.action,
                version: self.versions.get(&label.version),
            }),
            counts: &self.counts,
            zero_fill: &self.classes[0],
            partial_fill: &self.classes[1],
            full_fill_right_censored: &self.classes[2],
            fees: &self.fees,
            fees_awaiting: self.fees.awaiting.len(),
            price_residual: [0, 1].map(|side| PriceResidualStatus {
                ticks: self.price[side].ticks(),
                labels: self.price[side].labels,
                blocks: self.price[side].blocks,
                open_block: self.price[side].open.is_some() || !self.price[side].pending.is_empty(),
                squared_error_base: self.price[side].squared_error_base,
                squared_error_corrected: self.price[side].squared_error_corrected,
                information: self.price[side].information.published(RESIDUAL_PRIOR),
            }),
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
    ) -> mm_core::Result<()> {
        if trade.maker != Some(true) {
            return Ok(());
        }
        let (lots, booked) = booked_fee(contract, trade)
            .ok_or("booked Maker fee cannot be represented in the contract units")?;
        let forecast = schedule.execution(trade.price, trade.quantity)
            .ok_or("frozen Maker fee is outside its numeric domain")?;
        let official = schedule.official_execution(trade.price, trade.quantity)
            .ok_or("official Maker fee is outside its numeric domain")?;
        let deviation = booked.sub(official)?;
        let distance = |forecast: Interval| {
            if booked.lower > forecast.upper {
                booked.lower - forecast.upper
            } else if booked.upper < forecast.lower {
                booked.upper - forecast.lower
            } else {
                0.0
            }
        };
        let forecast_error = distance(forecast);
        let base_error = distance(official);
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
        let zero = Interval::point(0.0);
        let identity = schedule.schedule_identity();
        let existing = self.schedule_scores.iter().position(|score| score.schedule == identity);
        let legacy_totals = existing.and_then(|index| {
            self.schedule_scores[index].fee_money.zip(self.schedule_scores[index].notional_money)
        });
        let old_fee = existing.and_then(|index| self.schedule_scores[index].fee_money).unwrap_or(zero);
        let old_notional = existing.and_then(|index| self.schedule_scores[index].notional_money).unwrap_or(zero);
        let fee_money = old_fee.add(deviation)?;
        let notional_money = old_notional.add(notional)?;
        if notional_money.lower <= 0.0 {
            return Err("booked Maker fee has no positive notional".into());
        }
        let squared_error_base_money = existing
            .map_or(0.0, |index| self.schedule_scores[index].squared_error_base_money) + base_error.powi(2);
        let squared_error_corrected_money = existing
            .map_or(0.0, |index| self.schedule_scores[index].squared_error_corrected_money)
            + forecast_error.powi(2);
        let fee_error_money = self.fee_error_money + forecast_error;
        let total_lots = self.lots + lots;
        if !(squared_error_base_money.is_finite() && squared_error_corrected_money.is_finite()
            && fee_error_money.is_finite() && total_lots.is_finite())
        {
            return Err("Maker fee forward statistics overflow".into());
        }
        let mut rate_information = existing
            .map_or_else(Information::default, |index| self.schedule_scores[index].rate_information);
        if rate_information.labels == 0
            && let Some((legacy_fee, legacy_notional)) = legacy_totals
        {
            let legacy_weight = midpoint(legacy_notional);
            let legacy_vector = midpoint(legacy_fee);
            if !(legacy_weight.is_finite() && legacy_weight > 0.0 && legacy_vector.is_finite()) {
                return Err("legacy Maker fee residual is outside its numeric domain".into());
            }
            rate_information.consume(
                observed_ns, FEE_RESIDUAL_PRIOR, 0.0, 1.0, legacy_weight, legacy_vector,
            );
        }
        rate_information.discount(observed_ns);
        let previous_rate = rate_information.estimate(FEE_RESIDUAL_PRIOR).unwrap_or(0.0);
        let prediction_score = notional_weight * (observed_rate - previous_rate);
        let vector = notional_weight * observed_rate;
        if !(prediction_score.is_finite() && vector.is_finite()
            && (rate_information.information + notional_weight).is_finite()
            && (rate_information.vector + vector).is_finite())
        {
            return Err("Maker fee forward information overflow".into());
        }
        rate_information.consume(
            observed_ns, FEE_RESIDUAL_PRIOR, prediction_score, notional_weight,
            notional_weight, vector,
        );
        let aggregate_fee = self.residual_fee_money.unwrap_or(zero).add(deviation)?;
        let aggregate_notional = self.residual_notional_money.unwrap_or(zero).add(notional)?;
        let schedule_score = if let Some(index) = existing {
            &mut self.schedule_scores[index]
        } else {
            self.schedule_scores.push(FeeScheduleScore {
                schedule: identity,
                fee_money: None,
                notional_money: None,
                observations: 0,
                rate_information: Information::default(),
                squared_error_base_money: 0.0,
                squared_error_corrected_money: 0.0,
                forward_observations: 0,
            });
            self.schedule_scores.last_mut().ok_or("fee schedule score was not inserted")?
        };
        schedule_score.fee_money = Some(fee_money);
        schedule_score.notional_money = Some(notional_money);
        schedule_score.observations = schedule_score.observations.saturating_add(1);
        schedule_score.rate_information = rate_information;
        schedule_score.squared_error_base_money = squared_error_base_money;
        schedule_score.squared_error_corrected_money = squared_error_corrected_money;
        schedule_score.forward_observations = schedule_score.forward_observations.saturating_add(1);
        self.trades = self.trades.saturating_add(1);
        self.lots = total_lots;
        self.fee_error_money = fee_error_money;
        self.residual_fee_money = Some(aggregate_fee);
        self.residual_notional_money = Some(aggregate_notional);
        self.residual_observations = self.residual_observations.saturating_add(1);
        Ok(())
    }

    fn residual_law(
        &self,
        identity: Option<mm_core::control::reward::MakerFeeScheduleIdentity>,
    ) -> mm_core::Result<mm_core::control::model::FeeResidualLaw> {
        let Some(score) = identity.and_then(|identity| self.schedule_scores.iter().find(|score| score.schedule == identity)) else {
            return Ok(mm_core::control::model::FeeResidualLaw::ZERO);
        };
        let observed_mean_rate = if score.rate_information.labels > 0 {
            Interval::point(score.rate_information.estimate(FEE_RESIDUAL_PRIOR).unwrap_or(0.0))
        } else {
            score.fee_money
                .ok_or("fee residual observations lack booked-fee totals")?
                .div_positive(score.notional_money
                    .ok_or("fee residual observations lack notional totals")?)?
        };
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

#[derive(Serialize)]
struct PriceResidualStatus {
    ticks: f64,
    labels: u64,
    blocks: u64,
    open_block: bool,
    squared_error_base: f64,
    squared_error_corrected: f64,
    information: CalibrationInformation,
}

/// The forward comparison as published with the Learner status: the base
/// and the corrected forecast on the same matured labels by outcome class,
/// with the immature and unscored denominators.
#[derive(Serialize)]
pub(super) struct DecisionLabelStatus<'a> {
    immature: usize,
    awaiting_step_end: usize,
    awaiting_fill_identity: usize,
    awaiting_command_effect: usize,
    awaiting_endpoint: usize,
    oldest_immature: Option<DecisionLabelVersion<'a>>,
    counts: &'a LabelCounts,
    zero_fill: &'a ClassScores,
    partial_fill: &'a ClassScores,
    full_fill_right_censored: &'a ClassScores,
    fees: &'a FeeScores,
    fees_awaiting: usize,
    /// Own bids, own asks.
    price_residual: [PriceResidualStatus; 2],
}

// ---------------------------------------------------------------- revaluation

/// The latest decision that chose an action, frozen with its cut, until
/// the model in force changes (not saved: a restart takes the next one).
#[derive(Clone)]
struct FrozenWinner {
    cut: Arc<State>,
    record: Arc<mm_core::engine::DecisionRecord>,
    model_sha256: String,
    basis_sha256: String,
    market_parameters_sha256: String,
}

/// One revaluation: the frozen winner and its baseline valued again on the
/// same cut under the newly installed model and publication.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Revaluation {
    decision_sequence: u64,
    decided_ns: u64,
    /// (model, publication) before and after.
    versions: [(String, String); 2],
    /// The advantage the decision ranked by, and the same action's
    /// advantage under the new law: Q(action) − Q(baseline), money.
    advantage: f64,
    revalued_advantage: f64,
    /// Absolute values retained when reading an older persisted observation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revalued: Option<[f64; 2]>,
    compute_ms: f64,
}

/// Proof that an update reaches the next valuation and what it changes
/// there (final design §12; §17 "自身反馈", "最小私有校准", "策略与评分"):
/// whenever the installed model changes, the latest decision that chose an
/// action under the previous one is valued again on its own frozen cut
/// with the new model and publication (`State::revalue_decision`, the live
/// valuation itself): only that action and its baseline, never a history.
/// The difference of the advantages is the update's effect on the same
/// input, in money. A change of the market law changes the memory the cut
/// was valued with: such a pair is not the same input and is counted apart.
#[derive(Default, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Revaluations {
    #[serde(skip)]
    pending: Option<FrozenWinner>,
    /// The committed states no older than the model's market freshness: a
    /// decision evaluated off the event thread binds the earlier cut it
    /// was evaluated at (`State::apply_decision`), which is one of these.
    #[serde(skip)]
    recent: VecDeque<Arc<State>>,
    /// Decisions whose evaluation cut was no longer held.
    cut_not_held: u64,
    revalued: u64,
    /// Σ and Σ² of (revalued − frozen) advantage, money.
    change: f64,
    change_squared: f64,
    /// The frozen choice was no longer positive under the new law.
    reversed: u64,
    market_law_changed: u64,
    failed: u64,
    last: Option<Revaluation>,
    last_failure: Option<String>,
}

impl Revaluations {
    pub(super) fn decision_cut(&self, sequence: u64) -> Option<&State> {
        self.recent.iter().rev().find(|s| s.sequence == sequence).map(AsRef::as_ref)
    }

    /// One committed record and the states around it.
    pub(super) fn observe(&mut self, before: &Arc<State>, event: &Event, after: &Arc<State>) {
        if matches!(event, Event::Restart | Event::ClockDiscontinuity { .. }) {
            self.recent.clear();
            self.pending = None;
        }
        let age = after.model.as_ref().map_or(0, |model| model.support.maximum_market_age_ns);
        if self.recent.back().is_none_or(|last| !Arc::ptr_eq(last, before)) {
            self.recent.push_back(Arc::clone(before));
        }
        self.recent.push_back(Arc::clone(after));
        while self.recent.front().is_some_and(|state| state.clock_ns.saturating_add(age) < after.clock_ns) {
            self.recent.pop_front();
        }
        if let Event::Decision { record, .. } = event
            && let Choice::Candidate(_) = record.decision.choice
            && let Some(model) = before.model.as_ref()
        {
            let Some(cut) = self.recent.iter().rev().find(|state| state.sequence == record.sequence).cloned() else {
                self.cut_not_held = self.cut_not_held.saturating_add(1);
                return;
            };
            self.pending = Some(FrozenWinner {
                cut,
                record: Arc::clone(record),
                model_sha256: record.decision.model_sha256.clone(),
                basis_sha256: record.decision.basis_sha256.clone(),
                market_parameters_sha256: model.market.parameters_sha256.clone(),
            });
            return;
        }
        let Some(model) = after.model.as_ref() else { return };
        let Some(frozen) = self.pending.as_ref() else { return };
        let Ok(sha) = model.sha256() else { return };
        if sha == frozen.model_sha256 {
            return;
        }
        let Some(frozen) = self.pending.take() else { return };
        if model.market.parameters_sha256 != frozen.market_parameters_sha256 {
            self.market_law_changed = self.market_law_changed.saturating_add(1);
            return;
        }
        let Some(control) = after.control.as_ref() else {
            self.failed = self.failed.saturating_add(1);
            self.last_failure = Some("no publication installed with the new model".into());
            return;
        };
        let Choice::Candidate(index) = frozen.record.decision.choice else { return };
        let advantage = frozen.record.decision.evaluated.get(index).map(|chosen| chosen.score.lower);
        let started = std::time::Instant::now();
        let revalued = crate::model_lifecycle::resource_pressure::with_solver_memory(|| frozen.cut.revalue_decision(
            &frozen.record, model, control, crate::model_lifecycle::resource_pressure::check_solver_memory,
        ));
        match (revalued, advantage, control.sha256()) {
            (Ok(revalued_advantage), Some(advantage), Ok(basis)) => {
                let change = revalued_advantage - advantage;
                self.revalued = self.revalued.saturating_add(1);
                self.change += change;
                self.change_squared += change * change;
                self.reversed = self.reversed.saturating_add(u64::from(advantage > 0.0 && revalued_advantage <= 0.0));
                self.last = Some(Revaluation {
                    decision_sequence: frozen.record.sequence,
                    decided_ns: frozen.record.decision.now_ns,
                    versions: [(frozen.model_sha256, frozen.basis_sha256), (sha, basis)],
                    advantage,
                    revalued_advantage,
                    revalued: None,
                    compute_ms: started.elapsed().as_secs_f64() * 1e3,
                });
            }
            (Err(reason), _, _) | (_, _, Err(reason)) => {
                self.failed = self.failed.saturating_add(1);
                self.last_failure = Some(reason);
            }
            (Ok(_), None, Ok(_)) => {
                self.failed = self.failed.saturating_add(1);
                self.last_failure = Some("the frozen decision lacks its chosen candidate".into());
            }
        }
    }
}

#[cfg(test)]
mod moment_thinning_tests {
    use super::*;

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
        let (points, thinning) = thin(full.clone(), 1.0 / 25.0);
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

    /// The resend law convolved from the thinned clock has, round for
    /// round, the first two moments of the one convolved from the full
    /// samples: Σ_k a·r^k·R^{*(k+1)} with R of mean μ and variance σ² has
    /// mass Σ a r^k, mean Σ a r^k (k + 1) μ and second moment
    /// Σ a r^k ((k + 1) σ² + (k + 1)² μ²), whatever the thinning skipped.
    #[test]
    fn the_resend_law_keeps_the_full_laws_moments() {
        let full = samples();
        let (total, first, second) = moments(full.iter());
        let (mean, variance) = (first / total, second / total - (first / total).powi(2));
        let step = 1.0 / 25.0;
        let (clock, _) = thin(full, step);
        let (applied, refused) = (0.7, 0.3);
        let (gone, _) = crate::model_lifecycle::resource_pressure::with_solver_memory(|| {
            resend_law(&clock, (0.0, 0.0), applied, refused, step)
        });
        let published = moments(atoms_of(&gone).iter());
        // The rounds unrolled, from the published mass.
        let rounds = (1..40).find(|&rounds| {
            (published.0 - applied * (1.0 - refused.powi(rounds)) / (1.0 - refused)).abs() < 1e-12
        }).expect("the published mass is that of a whole number of rounds");
        assert!(rounds >= 2);
        let (mut first, mut second) = (0.0, 0.0);
        for round in 0..rounds {
            let (weight, sends) = (applied * refused.powi(round), f64::from(round + 1));
            first += weight * sends * mean;
            second += weight * (sends * variance + (sends * mean).powi(2));
        }
        assert!((published.1 - first).abs() < 1e-13, "{} against {first}", published.1);
        assert!((published.2 - second).abs() < 1e-14, "{} against {second}", published.2);
        // Each mass lies in [0, its point's time].
        for point in &gone {
            assert!(point.mean_seconds >= 0.0 && point.mean_seconds <= point.seconds);
            assert!(point.variance >= 0.0 && point.variance <= point.mean_seconds * (point.seconds - point.mean_seconds) + 1e-18);
        }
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
        let mut own = OwnClock::default();
        own.insert(0, 1.0, Some(0.1), Some(0.1));
        own.insert(1_000_000_000, 1.0, Some(0.2), None);
        let rho = (-1.0_f64).exp();
        assert!((own.matured - (1.0 + rho)).abs() < 1e-12);
        assert!((own.resolved.total - (1.0 + rho)).abs() < 1e-12);
        assert!((own.direct.total - rho).abs() < 1e-12);
        assert_eq!((own.count, own.timed), (2, 1));
    }
}
