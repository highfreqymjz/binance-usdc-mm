//! Self-financing terminal valuation of the authorized exit policy.
use super::{
    interval::Interval,
    inventory::{InventoryTerminal, SolverWork, reserve_solver_items},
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
pub struct TerminalExitRow {
    /// Inventory at the beginning of the conditional path.
    pub inventory_lots: i64,
    pub opening_mark_money_per_lot: Interval,
    pub outcomes: Vec<TerminalExitOutcome>,
}

impl TerminalExitRow {
    pub(super) fn conditional_value(
        &self, opening_mark_domain: Interval, scratch: &mut MixtureScratch,
        work: &mut dyn SolverWork,
    ) -> Result<ValueVector> {
        self.opening_mark_money_per_lot.validate()?;
        if self.opening_mark_money_per_lot.lower <= 0.0
            || self.opening_mark_money_per_lot.lower > opening_mark_domain.lower
            || self.opening_mark_money_per_lot.upper < opening_mark_domain.upper
        {
            return Err("Unknown: terminal exit row must cover the opening Official Mark domain".into());
        }
        let count = self.outcomes.len();
        let levels = usize::BITS - count.saturating_sub(1).leading_zeros();
        work.charge(count.checked_mul(16 * (levels as usize + 1)).ok_or("terminal exit work overflow")?)?;
        reserve_solver_items::<(Interval, ValueVector)>(work, count)?;
        let outcomes = self.outcomes.iter().map(|outcome| {
            let p = outcome.probability;
            if p.probability()? != p {
                return Err("invalid terminal exit probability".into());
            }
            let value = if p.upper > 0.0 {
                outcome.value(self.inventory_lots, self.opening_mark_money_per_lot)?
            } else {
                ValueVector::zero()
            };
            Ok((p, value))
        }).collect::<Result<Vec<_>>>()?;
        ValueVector::conditional_mixture_with(outcomes.iter().map(|(p, value)| (*p, value)), scratch)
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
}

impl TerminalExitScope {
    fn validate(&self) -> Result<()> {
        self.through.validate()?;
        if !is_sha256(&self.model_sha256) || !is_sha256(&self.authorization_sha256)
            || !is_sha256(&self.conditional_exit_law_sha256) || self.operating_end_ns == 0
            || self.disposal_cutoff_ns < self.operating_end_ns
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
    conditional_rows_sha256: String,
    terminal_values_sha256: String,
}

impl TerminalExitEvidence {
    /// The caller supplies qualified rows from the conditional execution law.
    /// Every positive-mass outcome must have a self-financing value or a
    /// bounded residual. Unobserved and failed outcomes retain their mass.
    pub fn evaluate(
        scope: TerminalExitScope,
        rows: &[TerminalExitRow],
        lattice: std::ops::RangeInclusive<i64>,
        opening_mark_domain: Interval,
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
            // At T the inventory reference starts without passive orders.
            // The authorized exit may leave inventory or reduce it to flat.
            let flatten = row.inventory_lots.checked_neg().ok_or("terminal inventory overflow")?;
            let reduce_only = (flatten.min(0), flatten.max(0));
            work.charge(row.outcomes.len())?;
            if row.outcomes.iter().any(|outcome| outcome.probability.upper > 0.0
                && (outcome.net_fill_lots.0 < reduce_only.0
                    || outcome.net_fill_lots.1 > reduce_only.1
                    || outcome.maker_notional != Interval::point(0.0)
                    || matches!(&outcome.remainder, TerminalRemainder::Outstanding(Some(value))
                        if value.maker_notional != Interval::point(0.0))))
            {
                return Err("Unknown: terminal exit exceeds the authorized reduce-only inventory path".into());
            }
            let disposal = row.conditional_value(opening_mark_domain, &mut scratch, work)?;
            values.push(InventoryTerminal { lots: row.inventory_lots, disposal });
        }
        let evidence = Self {
            conditional_rows_sha256: fingerprint(&(
                "terminal-exit-reduce-only-rows-v1", &scope, opening_mark_domain, rows,
            ))?,
            terminal_values_sha256: fingerprint(&("terminal-exit-reduce-only-values-v1", opening_mark_domain, &values))?,
            opening_mark_money_per_lot: opening_mark_domain,
            scope,
        };
        Ok((evidence, values))
    }

    pub(crate) fn validate(&self, values: &[InventoryTerminal], operating_end_ns: u64) -> Result<()> {
        self.scope.validate()?;
        self.opening_mark_money_per_lot.validate()?;
        if self.scope.operating_end_ns != operating_end_ns || !is_sha256(&self.conditional_rows_sha256)
            || self.opening_mark_money_per_lot.lower <= 0.0
            || self.terminal_values_sha256 != fingerprint(&(
                "terminal-exit-reduce-only-values-v1", self.opening_mark_money_per_lot, values,
            ))?
        {
            return Err("Unknown: terminal exit evidence differs from the continuation terminal values or deadline".into());
        }
        Ok(())
    }
}
