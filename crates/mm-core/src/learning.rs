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

/// The forgetting rate η of one parameter block (final design §6.3): one η
/// per block of common statistical meaning (public events, service/queue,
/// commands, conditional returns), shared by every member statistic of the
/// block, chosen by the members' frozen-forecast forward losses on matured
/// labels. Public and private blocks use the same rule.
///
/// Each matured label of a member, scored at the estimate formed before it,
/// supplies the gradient g = ∂ℓ/∂η of its forward loss ℓ (negative log
/// score, or half the squared economic moment error) along the member's
/// parameter path θ̂(η), its Gauss–Newton curvature J = (∂θ̂/∂η)ᵀ I_ℓ ∂θ̂/∂η,
/// the mean age ā of the member's retained weight (`Discounted::mean_age`),
/// and ℓ(Δη) on the first-order path θ̂ + Δη ∂θ̂/∂η. The rule is a
/// low-dimensional Gauss–Newton step with an analytic gradient, a trust
/// region and backtracking:
/// * curvature H′ = ρH + J, discounted like the statistics so the step
///   size does not decay as 1/t and η can follow a changing market;
/// * Δη = −g/H, limited to |Δη| ≤ 1/ā: a change of η reweights retained
///   weight of age a by exp(−Δη a), so the limit keeps the mean reweighting
///   within a factor e, the range of the first-order expansion the step
///   came from (no unbounded step when ∂θ̂/∂η is small);
/// * projection on η ≥ 0;
/// * backtracking: Δη is halved until the label's forward loss at the step
///   is not above its loss at the current η; a step that never improves is
///   rejected and η is kept.
///
/// The members' statistics are never recomputed as if the new η had held
/// over their history; their η-derivatives continue at the current η (the
/// standard recursive prediction-error approximation).
#[derive(Debug, Default, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgettingRate {
    per_second: f64,
    curvature: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    curvature_ns: Option<u64>,
    /// Steps taken, and steps rejected by backtracking.
    steps: u64,
    rejected: u64,
}

impl ForgettingRate {
    pub fn per_second(&self) -> f64 {
        self.per_second
    }

    /// ρ over `seconds` at the current η.
    pub fn rho(&self, seconds: f64) -> f64 {
        (-self.per_second * seconds).exp()
    }

    /// One matured member label at `now_ns` (see the type documentation).
    pub fn learn(&mut self, now_ns: u64, gradient: f64, information: f64, mean_age: Option<f64>, loss: impl Fn(f64) -> f64) {
        if let Some(last) = self.curvature_ns
            && now_ns > last
        {
            let rho = self.rho((now_ns - last) as f64 / 1e9);
            if rho.is_finite() {
                self.curvature *= rho;
            }
        }
        self.curvature_ns = Some(self.curvature_ns.map_or(now_ns, |last| last.max(now_ns)));
        if !(gradient.is_finite() && information.is_finite() && information >= 0.0) {
            return;
        }
        self.curvature += information;
        let Some(age) = mean_age.filter(|age| age.is_finite() && *age > 0.0) else { return };
        if !(self.curvature > 0.0) {
            return;
        }
        let radius = 1.0 / age;
        let mut step = (-gradient / self.curvature).clamp(-radius, radius).max(-self.per_second);
        if !step.is_finite() || step == 0.0 {
            return;
        }
        let current = loss(0.0);
        if !current.is_finite() {
            return;
        }
        // Rounding of the loss itself: no step is preferred on noise.
        let rounding = 8.0 * f64::EPSILON * current.abs().max(f64::MIN_POSITIVE);
        loop {
            let trial = loss(step);
            if trial.is_finite() && trial <= current + rounding {
                let moved = self.per_second + step;
                if moved.is_finite() {
                    self.per_second = moved.max(0.0);
                    self.steps = self.steps.saturating_add(1);
                }
                return;
            }
            let half = step / 2.0;
            if half == 0.0 || half == step || (self.per_second + half) == self.per_second {
                self.rejected = self.rejected.saturating_add(1);
                return;
            }
            step = half;
        }
    }
}

#[cfg(test)]
mod forgetting_tests {
    use super::*;

    /// The review's example: a label whose forward error points at a huge
    /// η from a direction of size 1e−10 is limited by the trust radius
    /// 1/ā, not moved to ~6e9/s.
    #[test]
    fn a_tiny_direction_cannot_throw_eta_far() {
        let mut rate = ForgettingRate::default();
        // ∂φ̂/∂η = 2.67e−10, score 1.5, J·dφ² = 6.7e−20; retained age 1.5 ns.
        let direction = 2.67e-10;
        rate.learn(2, -1.5 * direction, 0.25 * direction * direction, Some(1.5e-9), |step| {
            // Loss falls along the path (quadratic model of this label).
            -1.5 * direction * step + 0.125 * direction * direction * step * step
        });
        assert!(rate.per_second() <= 1.0 / 1.5e-9 + 1.0, "{}", rate.per_second());
        // With a retained age of an hour the radius is 1/3600 per second.
        let mut slow = ForgettingRate::default();
        slow.learn(2, -1.0, 1e-30, Some(3600.0), |step| -step);
        assert!((slow.per_second() - 1.0 / 3600.0).abs() < 1e-18, "{}", slow.per_second());
    }

    /// A step whose actual forward loss rises is halved, then rejected.
    #[test]
    fn backtracking_rejects_a_step_that_does_not_improve() {
        let mut rate = ForgettingRate::default();
        rate.learn(1, -1.0, 1.0, Some(1.0), |step| step * step + if step > 0.0 { 1.0 } else { 0.0 });
        assert_eq!(rate.per_second(), 0.0);
        assert_eq!(rate.rejected, 1);
        // A loss that falls until 0.3 and rises beyond: the step 1 is
        // halved to 0.5, then to 0.25, accepted.
        let mut rate = ForgettingRate::default();
        rate.learn(1, -1.0, 1.0, Some(0.5), |step| (step - 0.3).abs());
        assert_eq!(rate.per_second(), 0.5);
        let mut rate = ForgettingRate::default();
        rate.learn(1, -1.0, 1.0, Some(1.0), |step| if step > 0.3 { 10.0 } else { (step - 0.3).abs() });
        assert_eq!(rate.per_second(), 0.25);
    }

    /// The curvature is discounted at η: after a long quiet span the next
    /// label moves η as much as the first did.
    #[test]
    fn the_curvature_is_discounted() {
        let mut rate = ForgettingRate::default();
        rate.per_second = 1.0;
        rate.curvature_ns = Some(0);
        rate.curvature = 1e6;
        rate.learn(100_000_000_000, -0.5, 1.0, Some(100.0), |step| -step);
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
