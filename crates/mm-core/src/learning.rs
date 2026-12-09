//! Own command, order and fill increments derived from committed Core events.
use crate::{
    engine::{Event, State},
    input::Fact,
    ledger::Trade,
    Result,
};
use imbl::ordmap::DiffItem;
use serde_json::{Value, json};

/// Emit the increments consumed by the control Learner at this Core cut.
pub fn execution_increments(before: &State, event: &Event, after: &State) -> Result<Vec<Value>> {
    let mut out = Vec::new();
    let seq = after.sequence;
    let clock = after.clock_ns;
    for_each_committed_fill(before, event, after, |reported, previous, booked, _| {
        if previous == Some(booked) {
            return;
        }
        let order_id = booked.managed_order_id;
        out.push(json!({
            "kind": if previous.is_none() { "fill" } else { "fill_revision" },
            "seq": seq,
            "clock_ns": clock,
            "trade_id": reported.id,
            "native_trade_id": booked.native_trade_id,
            "order_id": order_id,
            "generation": booked.managed_order_generation,
            "execution_ms": booked.execution_ms,
            "quantity": booked.quantity,
            "price": booked.price,
            "maker": booked.maker,
            "fee": booked.fee,
            "fee_residual": booked.fee_residual,
            "reduce_only": order_id.and_then(|id| after.orders.get(&id).or_else(|| before.orders.get(&id)))
                .map(|order| order.reduce_only),
        }));
    })?;
    // Keep receipt-time revisions separate from command lifecycle transitions.
    for change in before.commands.diff(&after.commands) {
        let (id, intent, command, receipt_revision) = match change {
            DiffItem::Add(id, intent) => (id, intent, Some(&intent.command), false),
            DiffItem::Update { old: (_, old), new: (id, intent) }
                if old.status != intent.status
                    || (old.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_none()
                        && intent.receipt.as_ref().and_then(|receipt| receipt.effective_ms).is_some()) => {
                    (id, intent, None, old.status == intent.status)
                }
            _ => continue,
        };
        let confirmation_receive_ns = command_result_receive_ns(event, *id);
        let direct_response_receive_ns = match event {
            Event::ReceiptObserved { receipt, receive_ns } if receipt.command_id == *id => Some(*receive_ns),
            _ => None,
        };
        let effect_delay_ns = intent.receipt.as_ref()
            .filter(|receipt| receipt.outcome.confirms_command())
            .zip(intent.attempted_ns.zip(confirmation_receive_ns))
            .and_then(|(receipt, (attempt, receive))| {
                command_effect_delay_ns(after, receipt, attempt, receive)
            });
        out.push(json!({
            "kind": if receipt_revision { "command_effect_time" } else { "command" },
            "seq": seq,
            "clock_ns": clock,
            "command_id": id,
            "status": intent.status,
            "command": command,
            "resolved_command": matches!(
                intent.status,
                crate::engine::CommandStatus::Confirmed
                    | crate::engine::CommandStatus::Rejected
                    | crate::engine::CommandStatus::Abandoned
            ).then_some(&intent.command),
            "receipt": intent.receipt,
            "certificate": intent.decision_certificate,
            "attempted_ns": intent.attempted_ns,
            "sent_ns": intent.sent_ns,
            "confirmation_receive_ns": confirmation_receive_ns,
            "direct_response_receive_ns": direct_response_receive_ns,
            "effect_delay_ns": effect_delay_ns,
        }));
    }
    // Order records track changes to the order itself. A change confined to
    // managed metadata does not produce a lifecycle record.
    for change in before.orders.diff(&after.orders) {
        let (id, order) = match change {
            DiffItem::Add(id, order) => (id, order),
            DiffItem::Update { old: (_, old), new: (id, order) }
                if old.order != order.order || old.generation != order.generation => (id, order),
            _ => continue,
        };
        out.push(json!({
            "kind": "order",
            "seq": seq,
            "clock_ns": clock,
            "order_id": id,
            "reduce_only": order.reduce_only,
            "total": order.order.total,
            "filled": order.order.filled,
            "terminal": order.order.terminal,
        }));
    }
    Ok(out)
}

/// The receive clock of a result matched to this command in the event.
pub fn command_result_receive_ns(event: &Event, id: u64) -> Option<u64> {
    match event {
        Event::ReceiptObserved { receipt, receive_ns } if receipt.command_id == id => Some(*receive_ns),
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if frame.source == "private/ORDER_TRADE_UPDATE"
                && frame.facts.iter().any(|fact| {
                    matches!(fact, Fact::Receipt(receipt) if receipt.command_id == id)
                        || matches!(fact, Fact::OrderTerminal { receipt: Some(receipt), .. }
                            if receipt.command_id == id)
                }) => Some(frame.receive_ns),
        _ => None,
    }
}

/// Exchange-proven effect time, relative to the durable command attempt.
pub fn command_effect_delay_ns(
    state: &State,
    receipt: &crate::engine::Receipt,
    attempt_ns: u64,
    receive_ns: u64,
) -> Option<[u64; 2]> {
    const ENDPOINT: &str = "/fapi/v1/time";
    if state.authority_faults.contains_key(ENDPOINT) {
        return None;
    }
    let (lower, upper) = state.authority_sources.get(ENDPOINT)?
        .exchange_transaction_time_range(receipt.effective_ms?, receive_ns)?;
    Some([lower.saturating_sub(attempt_ns), upper.checked_sub(attempt_ns)?])
}

/// Compare the ledger entries of fills in the committed event, including
/// entries in the cold index. A repeated history report can still carry
/// evidence for a censored label, so the caller receives its raw report too.
pub fn for_each_committed_fill(
    before: &State,
    event: &Event,
    after: &State,
    mut visit: impl FnMut(&Trade, Option<&Trade>, &Trade, bool),
) -> Result<()> {
    let mut observe = |order_id, reported: &Trade, historical| -> Result<()> {
        let Some(booked) = after.ledger.lookup_trade(reported.id)? else {
            return Err("committed fill has no ledger booking".into());
        };
        if booked.managed_order_id == Some(order_id) {
            let prior = before.ledger.lookup_trade(reported.id)?;
            visit(reported, prior.as_deref(), &booked, historical);
        }
        Ok(())
    };
    match event {
        Event::Fill { order_id, trade, .. } => observe(*order_id, trade, false)?,
        Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame)
            if before.source_sequences.get(&frame.source) != after.source_sequences.get(&frame.source) =>
        {
            let historical = frame.source == "private/history";
            let mut seen = std::collections::BTreeSet::new();
            for fact in &frame.facts {
                if let Fact::Fill { order_id, trade, .. } = fact
                    && seen.insert(trade.id)
                {
                    observe(*order_id, trade, historical)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// One discounted sufficient statistic X of a parameter block and ∂X/∂η
/// (final design §6.3): between observations X′ = ρX, ∂X′ = ρ(∂X − Δt X)
/// with ρ = exp(−η Δt), then X′ += x (a new observation does not depend on
/// η). Counts N, base exposures B, information matrices and score vectors
/// of every block use it entry by entry.
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Discounted {
    pub value: f64,
    pub d_value: f64,
}

impl Discounted {
    pub fn discount(&mut self, rho: f64, seconds: f64) {
        self.d_value = rho * (self.d_value - seconds * self.value);
        self.value *= rho;
    }

    pub fn add(&mut self, observation: f64) {
        self.value += observation;
    }

    /// The mean age of the retained weight, −(∂X/∂η)/X seconds: for
    /// X = Σ ρ_i x_i with ρ_i = exp(−η a_i), −∂X/∂η = Σ a_i ρ_i x_i. None
    /// without retained weight.
    pub fn mean_age(&self) -> Option<f64> {
        let age = -self.d_value / self.value;
        (self.value > 0.0 && age.is_finite() && age > 0.0).then_some(age)
    }
}

/// One member statistic of a block, as last registered: the mean age of
/// its retained weight (None when nothing is retained, e.g. the weights
/// underflowed), when it was registered, and its retained information over
/// what it needs to stay identifiable (its prior, or one label).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockMember {
    #[serde(deserialize_with = "Option::deserialize")]
    pub mean_age: Option<f64>,
    pub at_ns: u64,
    pub retained_ratio: f64,
}

impl BlockMember {
    /// The member's age at `now_ns`: every retained weight ages by the
    /// elapsed time, so its weighted mean does too. Without retained weight
    /// the age of its last observation, so the block never loses the
    /// member's time scale.
    fn age(&self, now_ns: u64) -> f64 {
        self.mean_age.unwrap_or(0.0) + now_ns.saturating_sub(self.at_ns) as f64 / 1e9
    }
}

/// The forgetting rate η of one parameter block (final design §6.3): one η
/// per block of common statistical meaning (service/queue, commands,
/// conditional returns, fees), shared by every member statistic of the
/// block, chosen by the members' frozen-forecast forward losses on matured
/// labels. The rule is that of the public Hawkes block
/// (`joint::online::Forgetting`): its migration onto this type is the
/// owners' follow-up.
///
/// Members register after each observation they take (`register`): the
/// mean age of their retained weight and their retained information over
/// what keeps them identifiable. Each matured label of a member, scored at
/// the estimate formed before it, supplies the gradient g = ∂ℓ/∂η of its
/// forward loss ℓ (negative log score, or half the squared economic moment
/// error) along the member's parameter path θ̂(η), its Gauss–Newton
/// curvature J = (∂θ̂/∂η)ᵀ I_ℓ ∂θ̂/∂η, and ℓ(Δη) on the first-order path
/// θ̂ + Δη ∂θ̂/∂η. The step:
/// * curvature H′ = ρH + J, discounted like the statistics, so the step
///   size does not decay as 1/t and η can follow a changing market;
/// * Δη = −g/H within the trust radius 1/τ, τ the largest mean retained
///   age among all members of the block (registered ones included, aged
///   to now): one e-fold of the oldest retained weight per step, the
///   region where the propagated sensitivities hold for every member that
///   shares η;
/// * η rises only while every identified member (registered with r_m > 1)
///   keeps more than it needs after the step: with r_m its retained ratio
///   aged to now and a_m its age, r_m·exp(−Δη a_m) > 1, i.e.
///   Δη < ln(r_m)/a_m. Members not yet identified (one observation) take
///   no part;
/// * the same edge is a constraint at every registration and every label:
///   η ≤ min_m ln(r_m)/el_m over the identified members, el_m the time since
///   member m registered (`ceiling`), and η above it is projected onto it.
///   Beyond the edge a member's weights underflow, its forward loss is flat
///   in η and its gradient is zero, so only the projection can bring η
///   back; it does so from the elapsed time alone;
/// * projection on η ≥ 0;
/// * backtracking: Δη is halved until the label's forward loss at the step
///   is not above its loss at the current η; a step that never improves is
///   rejected and η is kept.
///
/// A member whose weights underflowed keeps its time scale through the age
/// of its last observation, so the radius stays finite and η can fall again
/// once members retain data. The members' statistics are never recomputed
/// as if the new η had held over their history; their η-derivatives
/// continue at the current η (the standard recursive prediction-error
/// approximation).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgettingRate {
    per_second: f64,
    curvature: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curvature_ns: Option<u64>,
    /// Steps taken, and steps rejected by backtracking.
    steps: u64,
    rejected: u64,
    /// Steps held at zero by the identifiability edge.
    held: u64,
    /// Times η was projected down onto the identifiability ceiling.
    projected: u64,
    members: std::collections::BTreeMap<u64, BlockMember>,
}

impl ForgettingRate {
    pub fn per_second(&self) -> f64 {
        self.per_second
    }

    /// ρ over `seconds` at the current η.
    pub fn rho(&self, seconds: f64) -> f64 {
        (-self.per_second * seconds).exp()
    }

    /// Member `key` took an observation at `now_ns`: its retained weight
    /// (for the mean age) and retained information over what keeps it
    /// identifiable.
    pub fn register(&mut self, key: u64, now_ns: u64, retained: Discounted, retained_ratio: f64) {
        // The member's previous registration ages to now first: if η would
        // leave it (or another identified member) without its data, η is
        // projected back before the new state replaces it.
        self.project(now_ns);
        self.members.insert(key, BlockMember {
            mean_age: retained.mean_age(),
            at_ns: now_ns,
            retained_ratio: if retained_ratio.is_finite() { retained_ratio.max(0.0) } else { 0.0 },
        });
    }

    /// Forget a member that no longer exists (a pruned cohort).
    pub fn retire(&mut self, key: u64) {
        self.members.remove(&key);
    }

    pub fn members(&self) -> &std::collections::BTreeMap<u64, BlockMember> {
        &self.members
    }

    /// The identifiability ceiling at `now_ns`: every identified member
    /// (registered with r_m > 1) keeps r_m·exp(−η el_m) > 1 over the time
    /// el_m since its registration, i.e. η ≤ min_m ln(r_m)/el_m. Members not
    /// yet identified (a single observation, r ≤ 1) have no data-dominated
    /// estimate to protect and take no part.
    fn ceiling(&self, now_ns: u64) -> f64 {
        self.members.values().filter(|member| member.retained_ratio > 1.0).fold(f64::INFINITY, |ceiling, member| {
            let elapsed = now_ns.saturating_sub(member.at_ns) as f64 / 1e9;
            if elapsed > 0.0 { ceiling.min(member.retained_ratio.ln() / elapsed) } else { ceiling }
        })
    }

    /// The edge as a constraint, not only a limit on rises: η above the
    /// ceiling is projected onto it whatever the gradient. Beyond the edge
    /// a member's weights underflow, its sensitivity is zero and no
    /// gradient could bring η back; the projection does, from the elapsed
    /// time alone.
    /// Members call it before discounting their statistics to `now_ns`, so
    /// no statistic is ever discounted at an η beyond the edge.
    pub fn project(&mut self, now_ns: u64) {
        let ceiling = self.ceiling(now_ns);
        if self.per_second > ceiling {
            self.per_second = ceiling.max(0.0);
            self.projected = self.projected.saturating_add(1);
        }
    }

    /// The trust radius 1/τ and the largest rise the identifiability edge
    /// allows at `now_ns` (None: no member retains any time scale yet).
    /// τ is the oldest age among members that still retain weight; a member
    /// whose weight underflowed is reweighted by nothing and sets τ only
    /// when no member retains any.
    fn limits(&self, now_ns: u64) -> Option<(f64, f64)> {
        let mut oldest = 0.0_f64;
        let mut fallback = 0.0_f64;
        let mut rise = f64::INFINITY;
        for member in self.members.values() {
            let age = member.age(now_ns);
            if !(age.is_finite() && age > 0.0) {
                continue;
            }
            let elapsed = now_ns.saturating_sub(member.at_ns) as f64 / 1e9;
            let ratio = member.retained_ratio * self.rho(elapsed);
            if member.mean_age.is_some() && ratio > 0.0 {
                oldest = oldest.max(age);
            } else {
                fallback = fallback.max(age);
            }
            if member.retained_ratio > 1.0 {
                rise = rise.min(if ratio > 1.0 { ratio.ln() / age } else { 0.0 });
            }
        }
        let oldest = if oldest > 0.0 { oldest } else { fallback };
        (oldest > 0.0).then(|| (1.0 / oldest, rise.max(0.0)))
    }

    /// One matured member label at `now_ns` (see the type documentation).
    pub fn learn(&mut self, now_ns: u64, gradient: f64, information: f64, loss: impl Fn(f64) -> f64) {
        if let Some(last) = self.curvature_ns
            && now_ns > last
        {
            let rho = self.rho((now_ns - last) as f64 / 1e9);
            if rho.is_finite() {
                self.curvature *= rho;
            }
        }
        self.curvature_ns = Some(self.curvature_ns.map_or(now_ns, |last| last.max(now_ns)));
        self.project(now_ns);
        if !(gradient.is_finite() && information.is_finite() && information >= 0.0) {
            return;
        }
        self.curvature += information;
        let Some((radius, rise)) = self.limits(now_ns) else { return };
        if !(self.curvature > 0.0) {
            return;
        }
        if -gradient / self.curvature > 0.0 && rise.min(radius) <= 0.0 {
            self.held = self.held.saturating_add(1);
        }
        let upper = (self.per_second + radius.min(rise)).min(self.ceiling(now_ns)).max(self.per_second);
        match trust_region_step(self.per_second, gradient, self.curvature, radius, (0.0, upper), loss) {
            Step::Moved(value) => {
                self.per_second = value;
                self.steps = self.steps.saturating_add(1);
            }
            Step::Rejected => self.rejected = self.rejected.saturating_add(1),
            Step::Kept => {}
        }
    }
}

/// The outcome of `trust_region_step`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Step {
    /// The accepted new value.
    Moved(f64),
    /// Every trial raised the loss: the value is kept.
    Rejected,
    /// No step to try (zero or non-finite proposal, or a bound at the
    /// current value).
    Kept,
}

/// One low-dimensional Gauss–Newton step with an analytic gradient, a trust
/// region and backtracking (final design §6.3), shared by every one-
/// dimensional hyper-parameter fitted on frozen-forecast forward losses
/// (block forgetting rates, prior strengths):
/// * proposal Δ = −g/H on the curvature H > 0;
/// * |Δ| ≤ `radius`, the region where the caller's first-order path holds;
/// * the new value inside `bounds` (lower, upper);
/// * backtracking: Δ is halved until `loss(Δ)` is not above `loss(0)`
///   (to the loss's own rounding); a step that never improves is rejected.
///
/// `loss(Δ)` is the caller's forward loss at the value `current + Δ` on its
/// first-order path. Precondition: `current` lies in `bounds` (the caller
/// projects first); otherwise the bound would act as a jump beyond the
/// radius, so nothing is tried.
pub fn trust_region_step(
    current: f64, gradient: f64, curvature: f64, radius: f64, (lower, upper): (f64, f64), loss: impl Fn(f64) -> f64,
) -> Step {
    if !(gradient.is_finite() && curvature.is_finite() && curvature > 0.0 && radius >= 0.0 && current.is_finite())
        || !(lower <= current && current <= upper)
    {
        return Step::Kept;
    }
    let mut step = (-gradient / curvature).clamp(-radius, radius);
    step = (current + step).clamp(lower, upper.max(lower)) - current;
    if !step.is_finite() || step == 0.0 {
        return Step::Kept;
    }
    let start = loss(0.0);
    if !start.is_finite() {
        return Step::Kept;
    }
    // Rounding of the loss itself: no step is preferred on noise.
    let rounding = 8.0 * f64::EPSILON * start.abs().max(f64::MIN_POSITIVE);
    loop {
        let trial = loss(step);
        if trial.is_finite() && trial <= start + rounding {
            let moved = current + step;
            return if moved.is_finite() { Step::Moved(moved.clamp(lower, upper.max(lower))) } else { Step::Kept };
        }
        let half = step / 2.0;
        if half == 0.0 || half == step || (current + half) == current {
            return Step::Rejected;
        }
        step = half;
    }
}

#[cfg(test)]
mod forgetting_tests {
    use super::*;

    const US: u64 = 1_000;
    const SECOND: u64 = 1_000_000_000;

    fn retained(value: f64, age: f64) -> Discounted {
        Discounted { value, d_value: -age * value }
    }

    /// The radius is the reciprocal of the oldest member's age, not of the
    /// member that learns: a fast member cannot throw η past what a slow
    /// member of the same block tolerates.
    #[test]
    fn the_radius_is_set_by_the_oldest_member() {
        let mut rate = ForgettingRate::default();
        rate.register(0, 0, retained(10.0, 1e-4), 10.0);
        rate.register(1, 0, retained(10.0, 600.0), 10.0);
        rate.learn(0, -1.0, 1e-30, |step| -step);
        assert!(rate.per_second() <= 1.0 / 600.0 + 1e-18, "{}", rate.per_second());
        assert!(rate.per_second() > 0.0);
    }

    /// η rises only while every identified member keeps more than it
    /// needs after the step; a member not yet identified (one observation,
    /// r ≤ 1) does not hold the block at zero.
    #[test]
    fn the_rise_stops_at_the_identifiability_edge() {
        let mut rate = ForgettingRate::default();
        rate.register(0, 0, retained(10.0, 1.0), 10.0);
        rate.register(1, 0, retained(1.0, 1.0), 1.0);
        rate.learn(0, -1.0, 1e-30, |step| -step);
        assert_eq!(rate.per_second(), 1.0, "radius 1/1, the single-observation member takes no part");
        let mut rate = ForgettingRate::default();
        rate.register(0, 0, retained(10.0, 4.0), std::f64::consts::E.powi(2));
        rate.learn(0, -1.0, 1e-30, |step| -step);
        assert!((rate.per_second() - 0.25).abs() < 1e-15, "{}", rate.per_second());
    }

    /// The edge is a projection at every registration: an identified
    /// member registered with r = e² one second ago caps η at 2/s, so an η
    /// above it comes back without any gradient.
    #[test]
    fn eta_is_projected_onto_the_identifiability_ceiling() {
        let mut rate = ForgettingRate { per_second: 1e4, ..Default::default() };
        rate.register(0, 0, retained(10.0, 1e-5), std::f64::consts::E.powi(2));
        rate.register(1, SECOND, retained(1.0, 0.0), 1.0);
        assert!((rate.per_second() - 2.0).abs() < 1e-12, "{}", rate.per_second());
        assert_eq!(rate.projected, 1);
        // The step's upper bound is the ceiling too.
        rate.learn(SECOND, -1e9, 1.0, |step| -step);
        assert!(rate.per_second() <= 2.0 + 1e-12, "{}", rate.per_second());
    }

    /// A cluster of labels 10 µs apart can raise η; after a 1 s gap the
    /// member's next registration projects η onto ln(r)/1 s at once, before
    /// any weight underflows: no absorbing state, and no gradient needed.
    #[test]
    fn a_cluster_then_a_long_gap_does_not_absorb_eta() {
        let mut rate = ForgettingRate::default();
        let mut x = Discounted::default();
        let mut at = 0;
        // A cluster whose forward errors favor forgetting.
        for _ in 0..20 {
            let seconds = 10.0 * US as f64 / 1e9;
            x.discount(rate.rho(seconds), seconds);
            rate.learn(at, -1.0, 1e-12, |step| -step);
            x.add(1.0);
            rate.register(0, at, x, x.value);
            at += 10 * US;
        }
        let (peak, ratio) = (rate.per_second(), x.value);
        assert!(peak > 0.0 && peak.is_finite());
        at += SECOND;
        let seconds = 1.0 + 10.0 * US as f64 / 1e9;
        rate.register(0, at, x, x.value);
        assert!(rate.per_second() <= ratio.ln() / seconds + 1e-9, "{} {}", rate.per_second(), ratio.ln() / seconds);
        // The weights survive the gap at the projected η.
        x.discount(rate.rho(seconds), seconds);
        assert!(x.value > 0.0);
    }

    /// A step whose actual forward loss rises is halved, then rejected.
    #[test]
    fn backtracking_rejects_a_step_that_does_not_improve() {
        let make = || {
            let mut rate = ForgettingRate::default();
            rate.register(0, 0, retained(1e9, 1.0), 1e9);
            rate
        };
        let mut rate = make();
        rate.learn(0, -1.0, 1.0, |step| step * step + if step > 0.0 { 1.0 } else { 0.0 });
        assert_eq!(rate.per_second(), 0.0);
        assert_eq!(rate.rejected, 1);
        let mut rate = make();
        rate.learn(0, -1.0, 1.0, |step| if step > 0.3 { 10.0 } else { (step - 0.3).abs() });
        assert_eq!(rate.per_second(), 0.25);
    }

    /// The shared step: radius, bounds, backtracking, and a value left
    /// untouched when nothing improves.
    #[test]
    fn the_trust_region_step_honours_radius_bounds_and_loss() {
        // Proposal 10, radius 2, upper bound 1.5 from 0.
        assert_eq!(trust_region_step(0.0, -10.0, 1.0, 2.0, (0.0, 1.5), |step| -step), Step::Moved(1.5));
        // A lower bound at the current value stops a fall.
        assert_eq!(trust_region_step(0.0, 10.0, 1.0, 2.0, (0.0, 5.0), |step| step), Step::Kept);
        // The loss rises everywhere: rejected.
        assert_eq!(trust_region_step(1.0, -1.0, 1.0, 1.0, (0.0, 5.0), |step| step.abs() + 1.0 - if step == 0.0 { 1.0 } else { 0.0 }), Step::Rejected);
        // A loss minimised at 0.3: 1 → 0.5 → 0.25 accepted.
        assert_eq!(trust_region_step(0.0, -1.0, 1.0, 1.0, (0.0, 5.0), |step| if step > 0.3 { 10.0 } else { (step - 0.3).abs() }), Step::Moved(0.25));
    }

    /// The curvature is discounted at η: after a long quiet span the next
    /// label moves η as much as the first did.
    #[test]
    fn the_curvature_is_discounted() {
        let mut rate = ForgettingRate { per_second: 1.0, curvature: 1e6, curvature_ns: Some(0), ..Default::default() };
        rate.register(0, 100 * SECOND, retained(1e9, 100.0), 1e9);
        rate.learn(100 * SECOND, -0.5, 1.0, |step| -step);
        assert!(rate.per_second() > 1.0 + 1e-3, "{}", rate.per_second());
    }

    #[test]
    fn discounted_statistics_carry_their_eta_derivative() {
        let mut x = Discounted::default();
        x.add(1.0);
        x.discount((-0.5f64 * 2.0).exp(), 2.0);
        x.add(1.0);
        // X(η) = e^{−2η} + 1 at η = 0.5: ∂X/∂η = −2e^{−1}.
        assert!((x.value - ((-1.0f64).exp() + 1.0)).abs() < 1e-15);
        assert!((x.d_value + 2.0 * (-1.0f64).exp()).abs() < 1e-15);
        assert!((x.mean_age().unwrap() - 2.0 * (-1.0f64).exp() / x.value).abs() < 1e-15);
    }
}
