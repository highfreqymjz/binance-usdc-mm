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
/// labels — split in two only where the evidence supports it (§6.3: "share
/// η by blocks of common statistical meaning; split only on evidence").
///
/// The block keeps three candidate statistics on the same labels
/// (§6.3 allows a few candidate statistics run in parallel and switched on
/// the same samples): η shared by all members (`SHARED`), and the η of
/// each group of a split, `FAST` and `SLOW`, each learned and projected by
/// the members of its group only. Every candidate follows the rule of
/// `CandidateRate`. Each member keeps one copy of its statistics per
/// candidate, discounted at that candidate's η (`rho`), and reports the
/// forward loss of each copy on each matured label (`learn`).
///
/// Why: a member that answers rarely needs a long memory (its own
/// identifiability ceiling ln(r)/el is small, el its long gap), and its
/// projection holds a shared η there; a member that answers often and
/// whose law moves then cannot track it. One η for both is a conflict no
/// gain resolves (offline, a Bernoulli member switching between 0.1 and
/// 0.9 every 300 one-second labels and a member answering every 3000:
/// shared η, forward log loss 0.586; split, 0.392; without the rare
/// member, 0.389 — and the rare member's published copy keeps at least
/// one label's weight in every case).
///
/// The split:
/// * groups: members ordered by the memory they need, the ceiling
///   ln(r)/el of their shared copy at their last return (none yet: no
///   need, first); the `FAST` group is a prefix of that order. A member
///   may sit in a group only if that group's copy of it is identifiable
///   now (r·e^{−η el} > 1 at that group's η), or if it has nothing to
///   protect (its shared copy is not identified).
/// * boundary: among the admissible prefixes, the one with the least
///   Σ (ℓ_fast − ℓ_slow) of its members' forward losses on the labels
///   both copies scored — the same matured samples for every boundary.
/// * switch: the split publishes while the gain of its forward score over
///   the shared one, d = ℓ_shared − ℓ_group, summed over the labels scored
///   by both, exceeds its own standard deviation, estimated by batch
///   means over √n consecutive batches of about √n labels (the
///   time-correlation of forward losses is inside a batch); otherwise the
///   shared candidate publishes. Merging back is the same rule.
/// * memory of the comparison: the sums are discounted at the shared η, the
///   memory that keeps every member of the block identifiable (a group
///   without members has no η of its own); a batch below half an ulp of
///   their weight is dropped, so √n batches of the retained labels' weight
///   n are kept (n grows without bound only while the shared η is zero).
/// * size: a block splits in two at most (three candidates); a block with
///   one member has no boundary and never splits. Its callers' copies are
///   counted by their own memory admission.
///
/// The members' statistics are never recomputed as if a new η had held
/// over their history; their η-derivatives continue at the current η (the
/// standard recursive prediction-error approximation).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForgettingRate {
    candidates: [CandidateRate; CANDIDATES],
    split: std::collections::BTreeMap<u64, MemberSplit>,
    /// Closed comparison batches (Σd, labels), discounted to `batches_ns`.
    batches: Vec<(f64, f64)>,
    batches_ns: u64,
    /// The open batch, discounted to `open_ns`, and its labels.
    open: (f64, f64),
    open_labels: u64,
    #[serde(deserialize_with = "Option::deserialize")]
    open_ns: Option<u64>,
    /// Whether the split publishes, and how often that changed.
    active: bool,
    switches: u64,
}

/// The block's shared candidate and the two groups of its split.
pub const SHARED: usize = 0;
pub const FAST: usize = 1;
pub const SLOW: usize = 2;
pub const CANDIDATES: usize = 3;

/// One matured label of a member scored by its copy under one candidate:
/// the gradient g = ∂ℓ/∂η of the forward loss along that copy's parameter
/// path, its Gauss–Newton curvature, and ℓ(Δη) on the first-order path
/// (ℓ(0) is the label's forward loss under that copy). A non-finite
/// gradient moves no η; the loss is still compared.
pub struct CandidateLabel<'a> {
    pub gradient: f64,
    pub information: f64,
    pub loss: &'a dyn Fn(f64) -> f64,
}

/// A member's place in the split: the memory it needs, Σ (ℓ_fast − ℓ_slow)
/// discounted to `gap_ns`, and its group.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct MemberSplit {
    #[serde(deserialize_with = "Option::deserialize")]
    need: Option<f64>,
    gap: f64,
    gap_ns: u64,
    side: usize,
}

impl MemberSplit {
    fn new(now_ns: u64) -> Self {
        Self { need: None, gap: 0.0, gap_ns: now_ns, side: FAST }
    }
}

/// The published state of a block's forgetting.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct ForgettingStatus {
    pub per_second: [f64; CANDIDATES],
    pub split: bool,
    pub fast_members: usize,
    pub slow_members: usize,
    /// Σd of the split over the shared candidate and its batch-means
    /// standard deviation, at the last closed batch.
    pub improvement: f64,
    pub uncertainty: f64,
    pub batches: usize,
    pub switches: u64,
    pub steps: [u64; CANDIDATES],
    pub rejected: [u64; CANDIDATES],
    pub held: [u64; CANDIDATES],
    pub projected: [u64; CANDIDATES],
}

impl ForgettingRate {
    /// η of `candidate`.
    pub fn per_second(&self, candidate: usize) -> f64 {
        self.candidates[candidate].per_second
    }

    /// ρ over `seconds` at `candidate`'s η.
    pub fn rho(&self, candidate: usize, seconds: f64) -> f64 {
        self.candidates[candidate].rho(seconds)
    }

    /// The candidate whose copy member `key` publishes.
    pub fn publishing(&self, key: u64) -> usize {
        if self.active { self.side(key) } else { SHARED }
    }

    /// η of the copy member `key` publishes.
    pub fn published_per_second(&self, key: u64) -> f64 {
        self.per_second(self.publishing(key))
    }

    fn side(&self, key: u64) -> usize {
        self.split.get(&key).map_or(FAST, |member| member.side)
    }

    /// Whether `candidate` is learned and projected by member `key`.
    fn owns(&self, candidate: usize, key: u64) -> bool {
        candidate == SHARED || self.side(key) == candidate
    }

    /// Member `key`'s copy under `candidate` took an observation at
    /// `now_ns` (`CandidateRate::register`).
    pub fn register(&mut self, candidate: usize, key: u64, now_ns: u64, retained: Discounted, retained_ratio: f64) {
        self.candidates[candidate].register(key, now_ns, retained, retained_ratio);
    }

    /// Forget a member that no longer exists (an evicted cohort).
    pub fn retire(&mut self, key: u64) {
        for candidate in &mut self.candidates {
            candidate.members.remove(&key);
        }
        self.split.remove(&key);
    }

    /// The block's members, as registered by their shared copies.
    pub fn members(&self) -> &std::collections::BTreeMap<u64, BlockMember> {
        &self.candidates[SHARED].members
    }

    /// Bytes of the block's member tables per member: one registration per
    /// candidate and its place in the split, with the tree's keys and links.
    pub const MEMBER_BYTES: usize = CANDIDATES
        * (size_of::<u64>() + size_of::<BlockMember>() + 4 * size_of::<usize>())
        + size_of::<u64>() + size_of::<MemberSplit>() + 4 * size_of::<usize>();

    /// Member `key` is about to discount its copy under `candidate` to
    /// `now_ns`. Its shared copy first records the memory the member needs,
    /// ln(r)/el; a candidate the member learns is then projected onto the
    /// member's ceiling (`CandidateRate::project`).
    pub fn project(&mut self, candidate: usize, key: u64, now_ns: u64) {
        if candidate == SHARED
            && let Some(member) = self.candidates[SHARED].members.get(&key)
            && member.retained_ratio > 1.0
            && now_ns > member.at_ns
        {
            let need = member.retained_ratio.ln() / ((now_ns - member.at_ns) as f64 / 1e9);
            self.split.entry(key).or_insert_with(|| MemberSplit::new(now_ns)).need = Some(need);
        }
        if self.owns(candidate, key) {
            self.candidates[candidate].project(key, now_ns);
        }
    }

    /// One matured label of member `key` at `now_ns`, scored by each of its
    /// copies (None: that copy has no estimate). The candidates the member
    /// learns take their steps (`CandidateRate::learn`); every loss enters
    /// the comparison of the split with the shared candidate.
    pub fn learn(&mut self, key: u64, now_ns: u64, labels: [Option<CandidateLabel<'_>>; CANDIDATES]) {
        let losses = labels.each_ref().map(|label| label.as_ref().map_or(f64::NAN, |label| (label.loss)(0.0)));
        for (candidate, label) in labels.into_iter().enumerate() {
            if let Some(label) = label
                && self.owns(candidate, key)
            {
                self.candidates[candidate].learn(key, now_ns, label.gradient, label.information, label.loss);
            }
        }
        self.compare(key, now_ns, losses);
    }

    /// The comparison's discount rate: the shared η.
    fn comparison_rate(&self) -> f64 {
        self.candidates[SHARED].per_second
    }

    fn compare(&mut self, key: u64, now_ns: u64, losses: [f64; CANDIDATES]) {
        let rate = self.comparison_rate();
        let aged = |from_ns: u64| (-rate * now_ns.saturating_sub(from_ns) as f64 / 1e9).exp();
        if let Some(at) = self.open_ns {
            let rho = aged(at);
            self.open = (self.open.0 * rho, self.open.1 * rho);
        }
        self.open_ns = Some(self.open_ns.map_or(now_ns, |at| at.max(now_ns)));
        let member = self.split.entry(key).or_insert_with(|| MemberSplit::new(now_ns));
        if losses[FAST].is_finite() && losses[SLOW].is_finite() {
            member.gap = member.gap * aged(member.gap_ns) + losses[FAST] - losses[SLOW];
            member.gap_ns = member.gap_ns.max(now_ns);
        }
        let side = member.side;
        if !(losses[SHARED].is_finite() && losses[side].is_finite()) {
            return;
        }
        self.open = (self.open.0 + losses[SHARED] - losses[side], self.open.1 + 1.0);
        self.open_labels = self.open_labels.saturating_add(1);
        let held = self.batches.iter().map(|batch| batch.1).sum::<f64>() * aged(self.batches_ns) + self.open.1;
        if self.open_labels as f64 >= held.sqrt() {
            self.close(now_ns);
        }
    }

    /// Close the open batch: keep √n batches, choose the boundary, and
    /// decide which candidate publishes.
    fn close(&mut self, now_ns: u64) {
        let rho = (-self.comparison_rate() * now_ns.saturating_sub(self.batches_ns) as f64 / 1e9).exp();
        for batch in &mut self.batches {
            *batch = (batch.0 * rho, batch.1 * rho);
        }
        self.batches_ns = self.batches_ns.max(now_ns);
        self.batches.push(self.open);
        self.open = (0.0, 0.0);
        self.open_labels = 0;
        let weight = |batches: &[(f64, f64)]| batches.iter().map(|batch| batch.1).sum::<f64>();
        let floor = weight(&self.batches) * f64::EPSILON / 2.0;
        self.batches.retain(|batch| batch.1 >= floor && batch.1 > 0.0);
        while self.batches.len() >= 2 && self.batches.len() as f64 > weight(&self.batches).sqrt().max(1.0) {
            self.batches = self.batches.chunks(2)
                .map(|pair| pair.iter().fold((0.0, 0.0), |total, batch| (total.0 + batch.0, total.1 + batch.1)))
                .collect();
        }
        let boundary = self.choose_boundary(now_ns);
        let (improvement, uncertainty) = self.evidence();
        let active = boundary && self.batches.len() >= 2 && improvement > uncertainty;
        if active != self.active {
            self.active = active;
            self.switches = self.switches.saturating_add(1);
        }
    }

    /// Σd over the closed batches and its batch-means standard deviation.
    fn evidence(&self) -> (f64, f64) {
        let (sum, labels) = self.batches.iter().fold((0.0, 0.0), |total, batch| (total.0 + batch.0, total.1 + batch.1));
        if !(labels > 0.0) {
            return (0.0, f64::INFINITY);
        }
        let variance: f64 = self.batches.iter().map(|batch| (batch.0 - batch.1 * sum / labels).powi(2)).sum();
        (sum, variance.sqrt())
    }

    /// Whether member `key` may sit in `group` at `now_ns`: that group's
    /// copy of it is identifiable, or it has nothing to protect.
    fn admissible(&self, group: usize, key: u64, now_ns: u64) -> bool {
        let protected = self.candidates[SHARED].members.get(&key).is_some_and(|member| member.retained_ratio > 1.0);
        !protected || self.candidates[group].members.get(&key).is_some_and(|member| {
            let elapsed = now_ns.saturating_sub(member.at_ns) as f64 / 1e9;
            member.retained_ratio * self.candidates[group].rho(elapsed) > 1.0
        })
    }

    /// Order the members by the memory they need and put the boundary of
    /// the groups at the admissible prefix with the least Σ(ℓ_fast − ℓ_slow).
    /// False when no boundary leaves both groups non-empty and admissible.
    fn choose_boundary(&mut self, now_ns: u64) -> bool {
        let rate = self.comparison_rate();
        let mut order: Vec<(f64, u64)> = self.candidates[SHARED].members.keys()
            .map(|&key| (self.split.get(&key).and_then(|member| member.need).unwrap_or(f64::INFINITY), key))
            .collect();
        order.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        let mut slow_admissible = vec![true; order.len() + 1];
        for index in (0..order.len()).rev() {
            slow_admissible[index] = slow_admissible[index + 1] && self.admissible(SLOW, order[index].1, now_ns);
        }
        let (mut score, mut best) = (0.0, None::<(f64, usize)>);
        for boundary in 1..order.len() {
            let key = order[boundary - 1].1;
            if !self.admissible(FAST, key, now_ns) {
                break;
            }
            score += self.split.get(&key).map_or(0.0, |member| {
                member.gap * (-rate * now_ns.saturating_sub(member.gap_ns) as f64 / 1e9).exp()
            });
            if slow_admissible[boundary] && best.is_none_or(|(least, _)| score < least) {
                best = Some((score, boundary));
            }
        }
        let Some((_, boundary)) = best else { return false };
        for (index, &(_, key)) in order.iter().enumerate() {
            self.split.entry(key).or_insert_with(|| MemberSplit::new(now_ns)).side = if index < boundary { FAST } else { SLOW };
        }
        true
    }

    pub fn status(&self) -> ForgettingStatus {
        let (improvement, uncertainty) = self.evidence();
        let members = self.candidates[SHARED].members.keys();
        let fast_members = members.clone().filter(|&&key| self.side(key) == FAST).count();
        ForgettingStatus {
            per_second: self.candidates.each_ref().map(|candidate| candidate.per_second),
            split: self.active,
            fast_members,
            slow_members: members.count() - fast_members,
            improvement,
            uncertainty,
            batches: self.batches.len(),
            switches: self.switches,
            steps: self.candidates.each_ref().map(|candidate| candidate.steps),
            rejected: self.candidates.each_ref().map(|candidate| candidate.rejected),
            held: self.candidates.each_ref().map(|candidate| candidate.held),
            projected: self.candidates.each_ref().map(|candidate| candidate.projected),
        }
    }
}

/// One candidate η of a block (`ForgettingRate`), learned from the
/// frozen-forecast forward losses of the members that learn it. The public
/// blocks' own rule (`joint::online::Forgetting`) is to migrate onto this
/// rule by its owner.
///
/// Members register after each observation they take (`register`): the
/// mean age of their retained weight and their retained information over
/// what keeps them identifiable (their prior, or one label's worth). Each
/// matured label of a member, scored at the estimate formed before it,
/// supplies the gradient g = ∂ℓ/∂η of its forward loss ℓ (negative log
/// score, or half the squared economic moment error) along the member's
/// parameter path θ̂(η), its Gauss–Newton curvature J, and ℓ(Δη) on the
/// first-order path θ̂ + Δη ∂θ̂/∂η. The step (`learn`):
/// * curvature H′ = H + J, accumulated over every label of the block and
///   not discounted at η (a 1/t gain). η is the slow parameter that sets
///   the memory of the statistics; its own estimate must pool more labels
///   than the memory it controls. Discounted at η, H holds only about
///   1/(η Δt) labels — the same memory as the parameter it tunes — and the
///   gradient noise holds η at a high equilibrium (offline comparison on
///   the review's port, a Bernoulli member whose rate switches between 0.1
///   and 0.9 every 300 labels, 40 seeds: forward log loss 0.598 with H
///   discounted at η, 0.401 with H accumulated, 0.390 at the best fixed
///   η = 0.1). Tracking a changing market is carried by the trust radius
///   (one e-fold of retained weight per step, whatever H) and by the
///   identifiability projection;
/// * Δη = −g/H within the learning member's trust radius 1/a, a its mean
///   retained age aged to now: one e-fold of its retained weight per step,
///   the region of the first-order expansion its gradient came from;
/// * η rises only while the learning member, if identified (registered
///   with r > 1), keeps r·exp(−Δη a) > 1 after the step;
/// * projection on η ≥ 0, and backtracking on the label's actual loss
///   (`trust_region_step`).
///
/// Identifiability is protected where weight is lost: when a member is
/// about to discount its statistics (`project`), η is projected onto its
/// own ceiling ln(r)/el, el the time since it registered, so its retained
/// data stays above what it needs (r·e^{−η el} ≥ 1) and its own gradient can
/// move η afterwards. Beyond that edge weights underflow, the loss is flat
/// in η and no gradient could bring η back; the projection does, from the
/// elapsed time alone. A member that does not return constrains nobody:
/// it is projected for when it returns, not in its absence (a stale member
/// would otherwise drive the block to "never forget"). Members not yet
/// identified (r ≤ 1) have no data-dominated estimate to protect.
///
/// The members' statistics are never recomputed as if the new η had held
/// over their history; their η-derivatives continue at the current η (the
/// standard recursive prediction-error approximation).
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct CandidateRate {
    per_second: f64,
    /// Σ J over the block's labels (not discounted: see the type
    /// documentation).
    curvature: f64,
    /// Steps taken, and steps rejected by backtracking.
    steps: u64,
    rejected: u64,
    /// Steps held at zero by the identifiability edge.
    held: u64,
    /// Times η was projected down onto the identifiability ceiling.
    projected: u64,
    members: std::collections::BTreeMap<u64, BlockMember>,
}

impl CandidateRate {
    #[cfg(test)]
    fn per_second(&self) -> f64 {
        self.per_second
    }

    /// ρ over `seconds` at the current η.
    fn rho(&self, seconds: f64) -> f64 {
        (-self.per_second * seconds).exp()
    }

    /// Member `key` took an observation at `now_ns`: its retained weight
    /// (for the mean age) and retained information over what keeps it
    /// identifiable.
    fn register(&mut self, key: u64, now_ns: u64, retained: Discounted, retained_ratio: f64) {
        self.members.insert(key, BlockMember {
            mean_age: retained.mean_age(),
            at_ns: now_ns,
            retained_ratio: if retained_ratio.is_finite() { retained_ratio.max(0.0) } else { 0.0 },
        });
    }

    /// Member `key`'s ceiling at `now_ns`: ln(r)/el for an identified
    /// member (registered with r > 1, el > 0 since), else none.
    fn ceiling(&self, key: u64, now_ns: u64) -> f64 {
        match self.members.get(&key) {
            Some(member) if member.retained_ratio > 1.0 => {
                let elapsed = now_ns.saturating_sub(member.at_ns) as f64 / 1e9;
                if elapsed > 0.0 { member.retained_ratio.ln() / elapsed } else { f64::INFINITY }
            }
            _ => f64::INFINITY,
        }
    }

    /// Member `key` is about to discount its statistics to `now_ns`: η is
    /// projected onto its ceiling first, so they are never discounted at an
    /// η that would leave it below what it needs (see the type
    /// documentation).
    fn project(&mut self, key: u64, now_ns: u64) {
        let ceiling = self.ceiling(key, now_ns);
        if self.per_second > ceiling {
            self.per_second = ceiling.max(0.0);
            self.projected = self.projected.saturating_add(1);
        }
    }

    /// The learning member's trust radius 1/a and the largest rise its
    /// identifiability allows at `now_ns` (None: it has no time scale yet).
    fn limits(&self, key: u64, now_ns: u64) -> Option<(f64, f64)> {
        let member = self.members.get(&key)?;
        let age = member.age(now_ns);
        if !(age.is_finite() && age > 0.0) {
            return None;
        }
        let radius = 1.0 / age;
        let rise = if member.retained_ratio > 1.0 {
            let elapsed = now_ns.saturating_sub(member.at_ns) as f64 / 1e9;
            let ratio = member.retained_ratio * self.rho(elapsed);
            if ratio > 1.0 { ratio.ln() / age } else { 0.0 }
        } else {
            radius
        };
        Some((radius, rise.max(0.0)))
    }

    /// One matured label of member `key` at `now_ns` (see the type
    /// documentation).
    fn learn(&mut self, key: u64, now_ns: u64, gradient: f64, information: f64, loss: impl Fn(f64) -> f64) {
        self.project(key, now_ns);
        if !(gradient.is_finite() && information.is_finite() && information >= 0.0) {
            return;
        }
        self.curvature += information;
        let Some((radius, rise)) = self.limits(key, now_ns) else { return };
        if !(self.curvature > 0.0) {
            return;
        }
        if -gradient / self.curvature > 0.0 && rise.min(radius) <= 0.0 {
            self.held = self.held.saturating_add(1);
        }
        let upper = (self.per_second + radius.min(rise)).min(self.ceiling(key, now_ns)).max(self.per_second);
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

    /// The radius is the learning member's own 1/a.
    #[test]
    fn the_radius_is_the_learning_members() {
        let mut rate = CandidateRate::default();
        rate.register(0, 0, retained(10.0, 600.0), 10.0);
        rate.register(1, 0, retained(10.0, 1e-4), 10.0);
        rate.learn(0, 0, -1.0, 1e-30, |step| -step);
        assert!((rate.per_second() - 1.0 / 600.0).abs() < 1e-18, "{}", rate.per_second());
        let mut rate = CandidateRate::default();
        rate.register(0, 0, retained(10.0, 600.0), 10.0);
        rate.register(1, 0, retained(1e9, 4.0), 1e9);
        rate.learn(1, 0, -1.0, 1e-30, |step| -step);
        assert!((rate.per_second() - 0.25).abs() < 1e-15, "{}", rate.per_second());
    }

    /// η rises only while the learning member, if identified, keeps more
    /// than it needs after the step; one not yet identified (r ≤ 1) is
    /// held only by its radius.
    #[test]
    fn the_rise_stops_at_the_identifiability_edge() {
        let mut rate = CandidateRate::default();
        rate.register(0, 0, retained(10.0, 4.0), std::f64::consts::E.powi(2));
        rate.learn(0, 0, -1.0, 1e-30, |step| -step);
        assert!((rate.per_second() - 0.25).abs() < 1e-15, "radius 1/4 below the edge 2/4: {}", rate.per_second());
        let mut rate = CandidateRate::default();
        rate.register(0, 0, retained(10.0, 1.0), std::f64::consts::E.powf(0.5));
        rate.learn(0, 0, -1.0, 1e-30, |step| -step);
        assert!((rate.per_second() - 0.5).abs() < 1e-15, "the edge ln r/a = 0.5: {}", rate.per_second());
        let mut rate = CandidateRate::default();
        rate.register(0, 0, retained(1.0, 1.0), 1.0);
        rate.learn(0, 0, -1.0, 1e-30, |step| -step);
        assert_eq!(rate.per_second(), 1.0);
    }

    /// Before a member discounts, η is projected onto its own ceiling: a
    /// member registered with r = e² one second ago caps η at 2/s.
    #[test]
    fn eta_is_projected_onto_the_discounting_members_ceiling() {
        let mut rate = CandidateRate { per_second: 1e4, ..Default::default() };
        rate.register(0, 0, retained(10.0, 1e-5), std::f64::consts::E.powi(2));
        rate.project(0, SECOND);
        assert!((rate.per_second() - 2.0).abs() < 1e-12, "{}", rate.per_second());
        assert_eq!(rate.projected, 1);
        rate.learn(0, SECOND, -1e9, 1.0, |step| -step);
        assert!(rate.per_second() <= 2.0 + 1e-12, "{}", rate.per_second());
    }

    /// A member that does not return constrains nobody: an identified
    /// member last seen an hour ago does not pull η down when another
    /// member discounts and learns.
    #[test]
    fn a_stale_member_does_not_hold_the_block() {
        let mut rate = CandidateRate { per_second: 0.5, ..Default::default() };
        rate.register(7, 0, retained(5.0, 1.0), 5.0);
        rate.register(0, 3600 * SECOND - SECOND, retained(100.0, 2.0), 100.0);
        rate.project(0, 3600 * SECOND);
        assert_eq!(rate.per_second(), 0.5, "the stale member's ceiling ln5/3600 is not applied");
        rate.learn(0, 3600 * SECOND, -1.0, 1.0, |step| -step);
        assert!(rate.per_second() > 0.5, "{}", rate.per_second());
        // When it returns, its own ceiling applies before it discounts.
        rate.project(7, 3600 * SECOND);
        assert!(rate.per_second() <= 5.0f64.ln() / 3600.0 + 1e-15, "{}", rate.per_second());
    }

    /// A cluster of labels 10 µs apart can raise η; after a 1 s gap the
    /// member's projection before it discounts puts η onto ln(r)/1 s, so
    /// its weights survive the gap without any gradient.
    #[test]
    fn a_cluster_then_a_long_gap_does_not_absorb_eta() {
        let mut rate = CandidateRate::default();
        let mut x = Discounted::default();
        let mut at = 0;
        for _ in 0..20 {
            let seconds = 10.0 * US as f64 / 1e9;
            rate.project(0, at);
            x.discount(rate.rho(seconds), seconds);
            rate.learn(0, at, -1.0, 1e-12, |step| -step);
            x.add(1.0);
            rate.register(0, at, x, x.value);
            at += 10 * US;
        }
        let (peak, ratio) = (rate.per_second(), x.value);
        assert!(peak > 0.0 && peak.is_finite());
        at += SECOND;
        let seconds = 1.0 + 10.0 * US as f64 / 1e9;
        rate.project(0, at);
        assert!(rate.per_second() <= ratio.ln() / seconds + 1e-9, "{} {}", rate.per_second(), ratio.ln() / seconds);
        x.discount(rate.rho(seconds), seconds);
        assert!(x.value >= 1.0 - 1e-12, "{}", x.value);
    }

    /// A step whose actual forward loss rises is halved, then rejected.
    #[test]
    fn backtracking_rejects_a_step_that_does_not_improve() {
        let make = || {
            let mut rate = CandidateRate::default();
            rate.register(0, 0, retained(1e9, 1.0), 1e9);
            rate
        };
        let mut rate = make();
        rate.learn(0, 0, -1.0, 1.0, |step| step * step + if step > 0.0 { 1.0 } else { 0.0 });
        assert_eq!(rate.per_second(), 0.0);
        assert_eq!(rate.rejected, 1);
        let mut rate = make();
        rate.learn(0, 0, -1.0, 1.0, |step| if step > 0.3 { 10.0 } else { (step - 0.3).abs() });
        assert_eq!(rate.per_second(), 0.25);
    }

    /// The shared step: radius, bounds, backtracking, and its precondition.
    #[test]
    fn the_trust_region_step_honours_radius_bounds_and_loss() {
        assert_eq!(trust_region_step(0.0, -10.0, 1.0, 2.0, (0.0, 1.5), |step| -step), Step::Moved(1.5));
        assert_eq!(trust_region_step(0.0, 10.0, 1.0, 2.0, (0.0, 5.0), |step| step), Step::Kept);
        assert_eq!(trust_region_step(1.0, -1.0, 1.0, 1.0, (0.0, 5.0), |step| step.abs() + 1.0 - if step == 0.0 { 1.0 } else { 0.0 }), Step::Rejected);
        assert_eq!(trust_region_step(0.0, -1.0, 1.0, 1.0, (0.0, 5.0), |step| if step > 0.3 { 10.0 } else { (step - 0.3).abs() }), Step::Moved(0.25));
        assert_eq!(trust_region_step(10.0, -1.0, 1.0, 1.0, (0.0, 5.0), |step| -step), Step::Kept);
    }

    /// The curvature accumulates over the block's labels, not discounted
    /// at η: a label at 0 s with J = 99 and no gradient, then one 100 s
    /// later with g = −0.5, J = 1. Accumulated, H = 100 and the step is
    /// 0.5/100 = 0.005; discounted at η = 1/s, H would be 99e^{−100} + 1 and
    /// the step would reach the radius 1/100 s (η = 1.01).
    #[test]
    fn the_curvature_accumulates() {
        let mut rate = CandidateRate { per_second: 1.0, ..Default::default() };
        rate.register(0, 0, retained(1e300, 1e-9), 1e300);
        rate.learn(0, 0, 0.0, 99.0, |step| -step);
        assert_eq!((rate.per_second(), rate.curvature), (1.0, 99.0));
        rate.register(0, 100 * SECOND, retained(1e300, 100.0), 1e300);
        rate.learn(0, 100 * SECOND, -0.5, 1.0, |step| -step);
        assert!((rate.per_second() - (1.0 + 0.5 / 100.0)).abs() < 1e-15, "{}", rate.per_second());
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
