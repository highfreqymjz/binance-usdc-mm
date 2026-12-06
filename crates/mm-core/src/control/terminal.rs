//! Self-financing terminal valuation of the authorized exit policy.
use super::{
    interval::Interval,
    inventory::{InventoryTerminal, SolverWork, TerminalWealthMoments, reserve_solver_items},
    model::{Watermark, is_sha256},
    reward::{CAPITAL_SECONDS, MixtureScratch, REQUESTS, ValueVector},
};
use crate::{Result, joint::controller::fingerprint};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum TerminalRemainder {
    /// The conditional branch proves flat inventory and no execution or cash obligations.
    SettledFlat,
    /// Additional value relative to the marked cut. `None` is an unpriced obligation.
    Outstanding(Option<ValueVector>),
}

/// A jointly conditioned outcome of the actual exit policy through the evaluation cutoff.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalExitOutcome {
    pub probability: Interval,
    pub net_fill_lots: (i64, i64),
    pub closing_mark_money_per_lot: Interval,
    /// Conditional change from the opening Mark, in the same branch and units.
    pub mark_change_money_per_lot: Interval,
    pub gross_trade_cash: Interval,
    pub fees: Interval,
    pub funding: Interval,
    /// Signed non-capital trading cash, excluding fills, fees and Funding.
    pub other_trading_cash: Interval,
    pub operating_costs: Interval,
    pub maker_notional: Interval,
    pub running_risk: Interval,
    pub requests: Interval,
    pub capital_seconds: Interval,
    pub remainder: TerminalRemainder,
}

impl TerminalExitOutcome {
    fn valued_branch(&self, opening_lots: i64, opening_mark: Interval) -> Result<Option<ValueVector>> {
        let p = self.probability;
        if p.probability()? != p {
            return Err("invalid terminal exit probability".into());
        }
        if p.upper == 0.0 {
            return Ok(None);
        }
        // The terminal policy starts without passive orders and can only reduce inventory.
        let flatten = opening_lots.checked_neg().ok_or("terminal inventory overflow")?;
        if self.net_fill_lots.0 < flatten.min(0)
            || self.net_fill_lots.1 > flatten.max(0)
            || self.maker_notional != Interval::point(0.0)
            || matches!(&self.remainder, TerminalRemainder::Outstanding(Some(value))
                if value.maker_notional != Interval::point(0.0))
        {
            return Err("Unknown: terminal exit exceeds the authorized reduce-only inventory path".into());
        }
        self.value(opening_lots, opening_mark).map(Some)
    }

    fn value(&self, opening_lots: i64, opening_mark: Interval) -> Result<ValueVector> {
        self.closing_mark_money_per_lot.validate()?;
        if self.closing_mark_money_per_lot.lower <= 0.0 || self.net_fill_lots.0 > self.net_fill_lots.1 {
            return Err("Unknown: terminal exit lacks valid Mark or fill support".into());
        }
        for component in [self.maker_notional, self.running_risk, self.requests, self.capital_seconds] {
            component.validate()?;
            if component.lower < 0.0 {
                return Err("negative terminal utilization".into());
            }
        }
        self.operating_costs.validate()?;
        if self.operating_costs.lower < 0.0 {
            return Err("negative terminal operating costs".into());
        }
        let closing_lots = (
            opening_lots.checked_add(self.net_fill_lots.0).ok_or("terminal lower inventory overflow")?,
            opening_lots.checked_add(self.net_fill_lots.1).ok_or("terminal upper inventory overflow")?,
        );
        let remainder = match &self.remainder {
            TerminalRemainder::SettledFlat if closing_lots == (0, 0) => None,
            TerminalRemainder::SettledFlat => return Err("terminal outcome reports settled with remaining inventory".into()),
            TerminalRemainder::Outstanding(Some(value)) => Some(value),
            TerminalRemainder::Outstanding(None) => return Err("Unknown: terminal residual obligations lack a value enclosure".into()),
        };
        let closing_inventory = Interval::from_integer(i128::from(closing_lots.0))
            .hull(Interval::from_integer(i128::from(closing_lots.1)));
        let opening_inventory = Interval::from_integer(i128::from(opening_lots));
        let fill_inventory = Interval::from_integer(i128::from(self.net_fill_lots.0))
            .hull(Interval::from_integer(i128::from(self.net_fill_lots.1)));
        self.mark_change_money_per_lot.validate()?;
        let mark_change = self.closing_mark_money_per_lot.sub(opening_mark)?
            .clamp(self.mark_change_money_per_lot.lower, self.mark_change_money_per_lot.upper)
            .map_err(|_| "Unknown: terminal branch Mark change contradicts the opening and closing support")?;
        let absolute_marked_change = closing_inventory.mul(self.closing_mark_money_per_lot)?
            .sub(opening_inventory.mul(opening_mark)?)?;
        let marked_change_from_opening = opening_inventory.mul(mark_change)?
            .add(fill_inventory.mul(self.closing_mark_money_per_lot)?)?;
        let marked_change_from_closing = closing_inventory.mul(mark_change)?
            .add(fill_inventory.mul(opening_mark)?)?;
        let profit = absolute_marked_change.clamp(marked_change_from_opening.lower, marked_change_from_opening.upper)?
            .clamp(marked_change_from_closing.lower, marked_change_from_closing.upper)?
            .add(self.gross_trade_cash)?.sub(self.fees)?.add(self.funding)?
            .add(self.other_trading_cash)?.sub(self.operating_costs)?;
        let mut value = ValueVector::zero();
        value.profit = profit;
        value.maker_notional = self.maker_notional;
        value.running_risk = self.running_risk;
        value.resources[REQUESTS] = self.requests;
        value.resources[CAPITAL_SECONDS] = self.capital_seconds;
        match remainder {
            Some(remainder) => value.add(remainder),
            None => Ok(value),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum TerminalExitValuation {
    ConditionalBranches(Vec<TerminalExitOutcome>),
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TerminalExitRow {
    /// Inventory at the beginning of the conditional path.
    pub inventory_lots: i64,
    pub opening_mark_money_per_lot: Interval,
    /// Φ(s_T) = u·q_T·α(s_T), money: what the step rewards have credited
    /// this arriving inventory above its Official Mark value, in the
    /// prediction coordinate M̃ = M + α they are valued in (design K4;
    /// `kernel::PointPrice`: α(s_T) = mid_T − M_T + Ψ(L; h_T)).
    /// The terminal value is G(s_T) − Φ(s_T): subtracting it returns the
    /// accumulated wealth to Official Mark accounting, where every branch
    /// below is priced. Zero for a flat arrival.
    pub arriving_potential_money: Interval,
    /// Φ(s_T) computed in binary64 from the point inputs it is made of (the
    /// touch, the Official Mark at its venue precision, the response's
    /// memory term): the point the point disposal subtracts. None when an
    /// input has no point. Never taken from `arriving_potential_money`,
    /// whose outward rounding is that of its inputs' magnitude.
    pub arriving_potential_point: Option<f64>,
    pub valuation: TerminalExitValuation,
}

impl TerminalExitRow {
    fn check_opening_mark(&self, opening_mark_domain: Interval) -> Result<()> {
        opening_mark_domain.validate()?;
        self.opening_mark_money_per_lot.validate()?;
        if self.opening_mark_money_per_lot.lower <= 0.0
            || self.opening_mark_money_per_lot.lower > opening_mark_domain.lower
            || self.opening_mark_money_per_lot.upper < opening_mark_domain.upper
        {
            return Err("Unknown: terminal exit row must cover the opening Official Mark domain".into());
        }
        Ok(())
    }

    /// One branch's value less the arriving inventory's potential.
    fn transformed_branch(&self, outcome: &TerminalExitOutcome, opening_mark_domain: Interval) -> Result<Option<ValueVector>> {
        self.arriving_potential_money.validate()?;
        if self.inventory_lots == 0 && self.arriving_potential_money != Interval::point(0.0) {
            return Err("flat terminal arrival carries a potential".into());
        }
        outcome.valued_branch(self.inventory_lots, opening_mark_domain)?.map(|mut value| {
            value.profit = value.profit.sub(self.arriving_potential_money)?;
            Ok(value)
        }).transpose()
    }

    /// The disposal under the point law (#407 K6, final design §10): the
    /// probability-weighted branch values at the point opening Mark,
    /// computed in binary64 from the branches' point inputs (probability,
    /// fills, closing Mark, cash, fees, Funding, remainder), less the point
    /// arrival potential. It exists only when every positive-mass branch's
    /// inputs are points, those probabilities sum to one, and the result is
    /// finite. A branch value is a small difference of large terms (marked
    /// inventory against cash), so it is never read back from the outward
    /// rounded enclosure of `valued_branch`, whose width is that of the
    /// terms. An exit law that only bounds how the exit splits between its
    /// branches, or the price of a later disposal, has no point: the
    /// disposal is then Unknown to the reference, never the center of its
    /// enclosure.
    fn point_disposal(&self, opening_mark: Option<f64>) -> Option<ValueVector> {
        let mark = opening_mark.filter(|mark| mark.is_finite() && *mark > 0.0)?;
        let potential = self.arriving_potential_point.filter(|potential| potential.is_finite())?;
        if self.inventory_lots == 0 && potential != 0.0 {
            return None;
        }
        let TerminalExitValuation::ConditionalBranches(outcomes) = &self.valuation;
        let exact = |value: Interval| (value.lower == value.upper && value.lower.is_finite()).then_some(value.lower);
        let mut total = [0.0_f64; 3];
        let mut resources = ValueVector::zero().resources.map(|_| 0.0_f64);
        let mut mass = 0.0;
        for outcome in outcomes.iter().filter(|outcome| outcome.probability.upper > 0.0) {
            // The same reduce-only and support checks as the enclosure.
            outcome.valued_branch(self.inventory_lots, Interval::point(mark)).ok()??;
            let probability = exact(outcome.probability)?;
            let (low, high) = outcome.net_fill_lots;
            if low != high {
                return None;
            }
            let closing_lots = self.inventory_lots.checked_add(low)? as f64;
            let mut profit = closing_lots * exact(outcome.closing_mark_money_per_lot)? - self.inventory_lots as f64 * mark
                + exact(outcome.gross_trade_cash)? - exact(outcome.fees)? + exact(outcome.funding)?
                + exact(outcome.other_trading_cash)? - exact(outcome.operating_costs)? - potential;
            let mut maker_notional = exact(outcome.maker_notional)?;
            let mut running_risk = exact(outcome.running_risk)?;
            let mut used = [0.0_f64; super::reward::RESOURCE_COUNT];
            used[REQUESTS] = exact(outcome.requests)?;
            used[CAPITAL_SECONDS] = exact(outcome.capital_seconds)?;
            match &outcome.remainder {
                TerminalRemainder::SettledFlat => {}
                TerminalRemainder::Outstanding(Some(remainder)) => {
                    profit += exact(remainder.profit)?;
                    maker_notional += exact(remainder.maker_notional)?;
                    running_risk += exact(remainder.running_risk)?;
                    for (used, &component) in used.iter_mut().zip(&remainder.resources) {
                        *used += exact(component)?;
                    }
                }
                TerminalRemainder::Outstanding(None) => return None,
            }
            for (sum, component) in total.iter_mut().zip([profit, maker_notional, running_risk]) {
                *sum += probability * component;
            }
            for (sum, component) in resources.iter_mut().zip(used) {
                *sum += probability * component;
            }
            mass += probability;
        }
        // The branch probabilities are binary64 points of one law: the one
        // branch mass rule (`reward::branch_mass_tolerance`).
        ((mass - 1.0).abs() <= super::reward::branch_mass_tolerance(outcomes.len())
            && total.iter().chain(&resources).all(|sum| sum.is_finite()))
            .then_some(())?;
        let mut value = ValueVector::zero();
        value.profit = Interval::point(total[0]);
        value.maker_notional = Interval::point(total[1]);
        value.running_risk = Interval::point(total[2]);
        value.resources = resources.map(Interval::point);
        Some(value)
    }

    fn inventory_terminal(
        &self, opening_mark_domain: Interval, opening_mark_point: Option<f64>, scratch: &mut MixtureScratch,
        work: &mut dyn SolverWork,
    ) -> Result<InventoryTerminal> {
        self.check_opening_mark(opening_mark_domain)?;
        let TerminalExitValuation::ConditionalBranches(outcomes) = &self.valuation;
        let count = outcomes.len();
        let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
        work.charge(count.saturating_mul(16 * (levels as usize + 1)))?;
        reserve_solver_items::<(Interval, ValueVector)>(work, count)?;
        let settled = outcomes.iter().all(|outcome| {
            outcome.probability.upper == 0.0 || matches!(outcome.remainder, TerminalRemainder::SettledFlat)
        });
        let outcomes = outcomes.iter().map(|outcome| {
            let value = self.transformed_branch(outcome, opening_mark_domain)?
                .unwrap_or_else(ValueVector::zero);
            Ok((outcome.probability, value))
        }).collect::<Result<Vec<_>>>()?;
        let mut disposal = ValueVector::conditional_mixture_with(outcomes.iter().map(|(p, value)| (*p, value)), scratch)?;
        let wealth = if settled {
            work.charge(count.saturating_mul(4 * (levels as usize + 1)))?;
            let support = outcomes.iter().filter(|(p, _)| p.upper > 0.0)
                .map(|(_, value)| value.profit).reduce(Interval::hull)
                .ok_or("terminal wealth lacks a supported branch")?;
            reserve_solver_items::<(Interval, Interval)>(work, count)?;
            let squares = outcomes.iter().map(|(p, value)| Ok((*p, value.profit.square()?)))
                .collect::<Result<Vec<_>>>()?;
            let second = scratch.interval(squares.iter().copied())?;
            let moments = TerminalWealthMoments::from_bounds(disposal.profit, second, support)?;
            disposal.profit = moments.mean;
            Some(moments)
        } else {
            None
        };
        Ok(InventoryTerminal {
            lots: self.inventory_lots,
            disposal,
            arriving_potential_money: self.arriving_potential_money,
            point: self.point_disposal(opening_mark_point),
            wealth,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalExitScope {
    pub through: Watermark,
    pub model_sha256: String,
    pub authorization_sha256: String,
    pub conditional_exit_law_sha256: String,
    pub operating_end_ns: u64,
    pub disposal_cutoff_ns: u64,
    /// The last time a valued exit can still be running: the mandate's
    /// cutoff, or earlier when a Funding settlement the continuation does
    /// not value falls before it (the exit must be free of Funding through
    /// this end). Equal to the operating end when only an immediate exit is
    /// valued.
    pub disposal_end_ns: u64,
}

impl TerminalExitScope {
    /// The last time a valued exit can still be running.
    pub fn disposal_end_ns(&self) -> u64 {
        self.disposal_end_ns
    }

    fn validate(&self) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.model_sha256) || !is_sha256(&self.authorization_sha256)
            || !is_sha256(&self.conditional_exit_law_sha256) || self.operating_end_ns == 0
            || self.disposal_cutoff_ns < self.operating_end_ns
            || self.disposal_end_ns < self.operating_end_ns || self.disposal_end_ns > self.disposal_cutoff_ns
        {
            return Err("Unknown: terminal exit law lacks applicable model, authorization or cutoff".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalExitEvidence {
    pub scope: TerminalExitScope,
    pub opening_mark_money_per_lot: Interval,
    terminal_values_sha256: String,
}

impl TerminalExitEvidence {
    /// Value the qualified exit rows for the inventory continuation. Joint
    /// branches retain their mass and require self-financing cash and a priced
    /// residual. Forward-scored rows supply only a predictive value interval.
    pub fn evaluate(
        scope: TerminalExitScope,
        rows: &[TerminalExitRow],
        lattice: std::ops::RangeInclusive<i64>,
        opening_mark_domain: Interval,
        opening_mark_point: Option<f64>,
        work: &mut dyn SolverWork,
    ) -> Result<(Self, Vec<InventoryTerminal>)> {
        scope.validate()?;
        opening_mark_domain.validate()?;
        if opening_mark_domain.lower <= 0.0 {
            return Err("Unknown: terminal exit lacks positive opening Official Mark support".into());
        }
        work.charge(rows.len())?;
        if rows.is_empty() || !rows.iter().map(|row| row.inventory_lots).eq(lattice) {
            return Err("Unknown: terminal exit law does not cover the inventory lattice".into());
        }
        work.reserve(1 << 16)?;
        reserve_solver_items::<InventoryTerminal>(work, rows.len())?;
        let mut values = Vec::with_capacity(rows.len());
        let mut scratch = MixtureScratch::default();
        for row in rows {
            values.push(row.inventory_terminal(opening_mark_domain, opening_mark_point, &mut scratch, work)?);
        }
        // The rows are identified by `scope.conditional_exit_law_sha256`,
        // the Learner's fingerprint of every input they are built from; the
        // rows themselves are never serialized for a fingerprint.
        let evidence = Self {
            terminal_values_sha256: fingerprint(&("terminal-exit-reduce-only-values-v3", opening_mark_domain, &values))?,
            opening_mark_money_per_lot: opening_mark_domain,
            scope,
        };
        Ok((evidence, values))
    }

    pub(crate) fn validate(&self, values: &[InventoryTerminal], operating_end_ns: u64) -> Result<()> {
        self.scope.validate()?;
        self.opening_mark_money_per_lot.validate()?;
        if self.scope.operating_end_ns != operating_end_ns
            || self.opening_mark_money_per_lot.lower <= 0.0
            || self.terminal_values_sha256 != fingerprint(&(
                "terminal-exit-reduce-only-values-v3", self.opening_mark_money_per_lot, values,
            ))?
        {
            return Err("Unknown: terminal exit evidence differs from the continuation terminal values or deadline".into());
        }
        Ok(())
    }
}
