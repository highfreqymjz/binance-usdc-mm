//! One observation per economic Post created inside the accounting
//! window. Amendments inherit the Post's order ID. No fee or exit
//! assumptions are used to complete censored observations.
use super::{CommandRow, Result};
use mm_core::{engine::CommandStatus, joint::control::Action};
use serde::Serialize;

#[derive(Default, Serialize)]
pub struct PostOutcomes {
    pub bid: Cohort,
    pub ask: Cohort,
    pub combined: Cohort,
    pub joint: Joint,
}

#[derive(Default, Serialize)]
pub struct Cohort {
    pub created: usize,
    pub socket_writes: usize,
    pub rejected: usize,
    pub abandoned: usize,
    pub delivery_unresolved: usize,
    pub accepted: usize,
    pub accepted_with_fill: usize,
    pub terminal_without_fill: usize,
    pub censored_without_fill: usize,
    /// Fraction of confirmed orders known to have filled by the cut,
    /// and its upper bound if every censored order eventually fills.
    pub eventual_fill_fraction_bounds: Option<[f64; 2]>,
    pub complete_filled_orders: usize,
    pub filled_orders_awaiting_cash_or_close: usize,
    pub complete_net_execution_cash_18: i128,
    pub mean_net_execution_cash_per_complete_fill_order: Option<f64>,
}

impl Cohort {
    fn observe(&mut self, row: &CommandRow, outcome: &Observation) -> Result<()> {
        self.created += 1;
        self.socket_writes += usize::from(row.sent_ns.is_some());
        match row.status {
            CommandStatus::Rejected => self.rejected += 1,
            CommandStatus::Abandoned => self.abandoned += 1,
            CommandStatus::Waiting
            | CommandStatus::Prepared
            | CommandStatus::Attempted
            | CommandStatus::TerminalUnknown | CommandStatus::Unknown => self.delivery_unresolved += 1,
            CommandStatus::Confirmed => {
                self.accepted += 1;
                if outcome.filled {
                    self.accepted_with_fill += 1;
                    if outcome.cash_complete {
                        self.complete_filled_orders += 1;
                        self.complete_net_execution_cash_18 = self
                            .complete_net_execution_cash_18
                            .checked_add(row.net_cash_18)
                            .ok_or("cohort cash overflow")?;
                    } else {
                        self.filled_orders_awaiting_cash_or_close += 1;
                    }
                } else if outcome.closed {
                    self.terminal_without_fill += 1;
                } else {
                    self.censored_without_fill += 1;
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) {
        if self.accepted > 0 {
            self.eventual_fill_fraction_bounds = Some([
                self.accepted_with_fill as f64 / self.accepted as f64,
                (self.accepted - self.terminal_without_fill) as f64 / self.accepted as f64,
            ]);
        }
        if self.complete_filled_orders > 0 {
            self.mean_net_execution_cash_per_complete_fill_order = Some(
                self.complete_net_execution_cash_18 as f64
                    / 1e18
                    / self.complete_filled_orders as f64,
            );
        }
    }
}

pub(super) fn summarize(rows: &[CommandRow]) -> Result<PostOutcomes> {
    let mut out = PostOutcomes::default();
    // Plan preparation is atomic and command IDs advance monotonically.
    // command_rows retains ID order, so no history map is necessary.
    for group in rows.chunk_by(|a, b| a.certificate.is_some() && a.certificate == b.certificate) {
        let mut bid = None;
        let mut ask = None;
        for row in group {
            if row.exit_or_protection {
                continue;
            }
            let Action::Post { side, .. } = &row.action else {
                continue;
            };
            let (cohort, leg) = match *side {
                1 => (&mut out.bid, &mut bid),
                -1 => (&mut out.ask, &mut ask),
                _ => return Err("invalid economic Post side".into()),
            };
            let observation = observed(row)?;
            cohort.observe(row, &observation)?;
            out.combined.observe(row, &observation)?;
            if leg.replace((row, observation)).is_some() {
                return Err("duplicate Post side in one decision".into());
            }
        }
        if let (Some((a, x)), Some((b, y))) = (bid, ask) {
            out.joint.observe(a, b, x, y)?;
        }
    }
    out.bid.finish();
    out.ask.finish();
    out.combined.finish();
    Ok(out)
}

struct Observation {
    closed: bool,
    filled: bool,
    quantity: i64,
    cash_complete: bool,
}

fn observed(row: &CommandRow) -> Result<Observation> {
    let quantity = row.fills.iter().try_fold(0i64, |q, f| {
        q.checked_add(f.quantity)
            .ok_or("cohort fill quantity overflow")
    })?;
    let closed = row.order_terminal == Some(true)
        && row.order_pending == Some(mm_core::orders::Pending::None)
        && row.residual_quantity == 0
        && row.order_filled == Some(quantity);
    Ok(Observation {
        closed,
        filled: quantity > 0 || row.order_filled.is_some_and(|q| q > 0),
        quantity,
        cash_complete: closed && quantity > 0 && row.fills.iter().all(|f| f.fee_18.is_some()),
    })
}

#[derive(Default, Serialize)]
pub struct Joint {
    pub prepared_pairs: usize,
    pub both_socket_writes: usize,
    pub one_socket_write: usize,
    pub neither_socket_write: usize,
    pub both_confirmed: usize,
    pub one_confirmed: usize,
    pub neither_confirmed: usize,
    pub pending_delivery_evidence: usize,
    pub closed_confirmed_pairs: usize,
    pub both_filled: usize,
    pub one_filled: usize,
    pub neither_filled: usize,
    pub matched_quantity_pairs_with_fees: usize,
    pub matched_pair_net_execution_cash_18: i128,
}

impl Joint {
    fn observe(
        &mut self,
        a: &CommandRow,
        b: &CommandRow,
        x: Observation,
        y: Observation,
    ) -> Result<()> {
        self.prepared_pairs += 1;
        match (a.sent_ns.is_some(), b.sent_ns.is_some()) {
            (true, true) => self.both_socket_writes += 1,
            (false, false) => self.neither_socket_write += 1,
            _ => self.one_socket_write += 1,
        }
        if [a, b].iter().any(|r| {
            matches!(
                r.status,
                CommandStatus::Waiting
                    | CommandStatus::Prepared
                    | CommandStatus::Attempted
                    | CommandStatus::Unknown
            )
        }) {
            self.pending_delivery_evidence += 1;
            return Ok(());
        }
        match (
            a.status == CommandStatus::Confirmed,
            b.status == CommandStatus::Confirmed,
        ) {
            (true, true) => self.both_confirmed += 1,
            (false, false) => {
                self.neither_confirmed += 1;
                return Ok(());
            }
            _ => {
                self.one_confirmed += 1;
                return Ok(());
            }
        }
        if !x.closed || !y.closed {
            return Ok(());
        }
        self.closed_confirmed_pairs += 1;
        match (x.filled, y.filled) {
            (true, true) => self.both_filled += 1,
            (false, false) => self.neither_filled += 1,
            _ => self.one_filled += 1,
        }
        if x.cash_complete && y.cash_complete && x.quantity == y.quantity {
            self.matched_quantity_pairs_with_fees += 1;
            self.matched_pair_net_execution_cash_18 = a
                .net_cash_18
                .checked_add(b.net_cash_18)
                .and_then(|cash| self.matched_pair_net_execution_cash_18.checked_add(cash))
                .ok_or("matched pair cash overflow")?;
        }
        Ok(())
    }
}
