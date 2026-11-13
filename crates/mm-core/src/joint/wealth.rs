//! One self-financing reward compiler for continuous and discrete controllers.
//! Markout is not an extra cost. Every fill/funding/cash leg is booked once on
//! its physical path; later private delivery changes information only.
use super::belief_qvi::Affine;
use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LinearWealth {
    pub tick_lot_value: f64,
    pub mark_axis: usize,
    /// Hidden inventories by discrete execution/resource mode and joint state.
    pub inventory: Vec<Vec<i64>>,
}
/// Liquidity role of a fill, which selects its rate in the contract's fee
/// schedule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Liquidity {
    Maker,
    Taker,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillLeg {
    /// Required when compiled into a program: the proportional fee rate is
    /// derived from (or checked against) the contract's fee schedule for this
    /// role.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidity: Option<Liquidity>,
    /// With a bound price axis, price_ticks is an offset from that known price.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_axis: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate: Option<f64>,
    pub side: i8,
    pub lots: i64,
    pub price_ticks: f64,
    /// Fixed money cost on top of the proportional fee; never negative (a
    /// rebate must come from the fee schedule).
    pub fee: f64,
}
impl LinearWealth {
    fn affine(&self, dimension: usize, intercept: f64, mark_coefficient: f64) -> Result<Affine> {
        if self.mark_axis >= dimension
            || !self.tick_lot_value.is_finite()
            || self.tick_lot_value <= 0.0
            || !intercept.is_finite()
            || !mark_coefficient.is_finite()
        {
            return Err("invalid linear wealth dimensions".into());
        }
        let mut coefficients = vec![0.0; dimension];
        coefficients[self.mark_axis] = mark_coefficient;
        Ok(Affine {
            intercept,
            coefficients,
            nonlinear: Vec::new(),
        })
    }
    /// ΔW = q Δm + Σσ f (m'−p) − fee + settled cash.
    pub fn transition(
        &self,
        dimension: usize,
        source: (usize, usize),
        destination: (usize, usize),
        mark_shift: f64,
        fills: &[FillLeg],
        settled_cash: f64,
    ) -> Result<Affine> {
        let mut mark_after = self.affine(dimension, mark_shift, 1.0)?;
        mark_after.nonlinear.clear();
        self.transition_affine(
            dimension,
            source,
            destination,
            &mark_after,
            fills,
            settled_cash,
        )
    }
    /// Same self-financing identity for coordinate-dependent execution prices
    /// and official mark resets. Fill quantities are exact local path integers.
    pub fn transition_affine(
        &self,
        dimension: usize,
        source: (usize, usize),
        destination: (usize, usize),
        mark_after: &Affine,
        fills: &[FillLeg],
        settled_cash: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(source.0)
            .and_then(|r| r.get(source.1))
            .ok_or("missing source inventory law")?;
        let q_next = *self
            .inventory
            .get(destination.0)
            .and_then(|r| r.get(destination.1))
            .ok_or("missing destination inventory law")?;
        if mark_after.coefficients.len() != dimension
            || !mark_after.nonlinear.is_empty()
            || !settled_cash.is_finite()
        {
            return Err("invalid affine wealth reset".into());
        }
        let mut reward = self.affine(
            dimension,
            q_next as f64 * mark_after.intercept * self.tick_lot_value + settled_cash,
            0.0,
        )?;
        for (value, after) in reward.coefficients.iter_mut().zip(&mark_after.coefficients) {
            *value = q_next as f64 * after * self.tick_lot_value;
        }
        reward.coefficients[self.mark_axis] -= q as f64 * self.tick_lot_value;
        let mut inventory = q;
        for fill in fills {
            if ![-1, 1].contains(&fill.side)
                || fill.lots <= 0
                || !fill.price_ticks.is_finite()
                || fill.price_axis.is_none() && fill.price_ticks <= 0.0
                || !fill.fee.is_finite()
                || fill.fee_rate.is_some_and(|v| !v.is_finite())
                || fill.price_axis.is_some_and(|a| a >= dimension)
            {
                return Err("invalid self-financing fill leg".into());
            }
            let signed = i64::from(fill.side)
                .checked_mul(fill.lots)
                .ok_or("inventory overflow")?;
            inventory = inventory.checked_add(signed).ok_or("inventory overflow")?;
            let price_cost = (signed as f64 + fill.fee_rate.unwrap_or(0.0) * fill.lots as f64)
                * self.tick_lot_value;
            reward.intercept -= price_cost * fill.price_ticks + fill.fee;
            if let Some(axis) = fill.price_axis {
                reward.coefficients[axis] -= price_cost;
            }
        }
        if inventory != q_next {
            return Err("wealth path and hidden inventory transition disagree".into());
        }
        if !reward.intercept.is_finite() || reward.coefficients.iter().any(|v| !v.is_finite()) {
            return Err("wealth compiler overflow".into());
        }
        Ok(reward)
    }
    pub fn funding(
        &self,
        dimension: usize,
        mode: usize,
        hidden: usize,
        settled_rate: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(mode)
            .and_then(|r| r.get(hidden))
            .ok_or("funding inventory law missing")?;
        if !settled_rate.is_finite() {
            return Err("invalid settled funding".into());
        }
        self.affine(
            dimension,
            0.0,
            -q as f64 * settled_rate * self.tick_lot_value,
        )
    }
    /// At session end W_mark has already been accumulated. Only executable
    /// liquidation relative to mark remains as the terminal continuation value.
    pub fn exit_continuation(
        &self,
        dimension: usize,
        mode: usize,
        hidden: usize,
        exit_ticks: f64,
        total_exit_cost: f64,
    ) -> Result<Affine> {
        let q = *self
            .inventory
            .get(mode)
            .and_then(|r| r.get(hidden))
            .ok_or("exit inventory law missing")?;
        if !exit_ticks.is_finite()
            || exit_ticks <= 0.0
            || !total_exit_cost.is_finite()
            || total_exit_cost < 0.0
        {
            return Err("invalid executable terminal exit".into());
        }
        self.affine(
            dimension,
            q as f64 * exit_ticks * self.tick_lot_value - total_exit_cost,
            -q as f64 * self.tick_lot_value,
        )
    }
}
