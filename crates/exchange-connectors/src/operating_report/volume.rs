//! Offline, execution-time view of the account ledger. No trading permissions
//! or expected rebates are derived from the owner's volume objective.
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const DAY: u64 = 86_400_000_000_000;
const WINDOW: u64 = 30 * DAY;
const TARGET_USD: f64 = mm_core::operating_ledger::VOLUME_TARGET_USD as f64; // Owner mandate, HFT_VOLUME §1.
const BILLION: f64 = 1_000_000_000.;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fx {
    from_ns: u64,
    until_ns: u64,
    usd_nanos_per_unit: i128,
    source: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Group {
    eligible_maker_usd: f64,
    venue_maker_usd: f64,
}

/// Optional original statement values. They never change the Core ledger.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    trade_id: u64,
    native_trade_id: Option<u64>,
    source: String,
    quote_qty: Option<String>,
    commission: Option<String>,
    commission_asset: Option<String>,
}

#[derive(Serialize)]
struct ReceiptCheck {
    trade_id: u64,
    quote_minus_booked_18: Option<i128>,
    commission_minus_booked_18: Option<i128>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Evidence {
    closing_chain_sha256: String,
    account: String,
    instrument: String,
    currency: String,
    source: String,
    as_of_ns: u64,
    history_from_ns: Option<u64>,
    target_ns: Option<u64>,
    remaining_effective_seconds: Option<f64>,
    fx: Vec<Fx>,
    official_30d_usd: Option<f64>,
    solusdc_market_30d_usd: Option<f64>,
    week_start_ns: u64,
    all: Option<Group>,
    excluding_btc_eth: Option<Group>,
    application_ns: Option<u64>,
    approval_ns: Option<u64>,
    grace_start_ns: Option<u64>,
    grace_end_ns: Option<u64>,
    fee_effective_ns: Option<u64>,
    fee_generation: Option<String>,
    first_receipt: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    receipts: Vec<Receipt>,
}

#[derive(Serialize, Default)]
struct Bucket {
    fills: u64,
    raw_atoms: i128,
    maker_atoms: i128,
    taker_atoms: i128,
    unknown_atoms: i128,
    forced_close_atoms: i128,
    missing_fee_fills: u64,
    fees_18: i128,
    maker_fees_18: i128,
    taker_fees_18: i128,
    unknown_role_fees_18: i128,
    unconverted_atoms: i128,
    // Sum before division so partial fills incur no intermediate rounding.
    converted_atom_usd_nanos: i128,
}

fn add(value: &mut i128, delta: i128) -> Result<()> {
    *value = value.checked_add(delta).ok_or("volume total overflow")?;
    Ok(())
}

impl Bucket {
    fn record(
        &mut self,
        t: &mm_core::ledger::Trade,
        amount: i128,
        rate: Option<i128>,
        fee_scale: i128,
    ) -> Result<()> {
        self.fills += 1;
        add(&mut self.raw_atoms, amount)?;
        add(
            match t.maker {
                Some(true) => &mut self.maker_atoms,
                Some(false) => &mut self.taker_atoms,
                None => &mut self.unknown_atoms,
            },
            amount,
        )?;
        if t.forced_close_reason.is_some() {
            add(&mut self.forced_close_atoms, amount)?;
        }
        if let Some(fee) = t.fee {
            let exact = fee
                .checked_mul(fee_scale)
                .and_then(|x| x.checked_add(t.fee_residual))
                .ok_or("volume fee overflow")?;
            add(&mut self.fees_18, exact)?;
            add(
                match t.maker {
                    Some(true) => &mut self.maker_fees_18,
                    Some(false) => &mut self.taker_fees_18,
                    None => &mut self.unknown_role_fees_18,
                },
                exact,
            )?;
        } else {
            self.missing_fee_fills += 1;
        }
        match rate {
            Some(r) => add(
                &mut self.converted_atom_usd_nanos,
                amount.checked_mul(r).ok_or("FX overflow")?,
            ),
            None => add(&mut self.unconverted_atoms, amount),
        }
    }
}

#[derive(Serialize)]
pub struct Volume {
    identity: mm_core::joint::controller::Identity,
    money_decimals: u8,
    rolling_before_fee_effect: Option<Bucket>,
    rolling_from_fee_effect: Option<Bucket>,
    closing_fee_schedule: Option<mm_core::contracts::FeeSchedule>,
    as_of_ns: u64,
    week_start_ns: u64,
    rolling_start_ns: u64,
    target_ns: u64,
    target_usd: f64,
    history_complete: bool,
    missing_evidence: Vec<&'static str>,
    receipt_checks: Vec<ReceiptCheck>,
    maximum_gap_on_known_usd: Option<f64>,
    undated: Bucket,
    at_or_after_cut: Bucket,
    by_utc_day: BTreeMap<u64, Bucket>,
    by_utc_month: BTreeMap<i64, Bucket>,
    weekly: Bucket,
    rolling: Bucket,
    rolling_out_by_target: Bucket,
    retained_at_target: Bucket,
    known_converted_usd: f64,
    application_estimate_usd: Option<f64>,
    official_minus_estimate_usd: Option<f64>,
    gap_usd: Option<f64>,
    /// Local execution estimate only, independent of venue approval.
    target_window_complete: bool,
    target_status: &'static str,
    required_usd_per_calendar_second: Option<f64>,
    required_usd_per_effective_second: Option<f64>,
    necessary_solusdc_participation: Option<f64>,
    weekly_share_all: Option<f64>,
    weekly_share_excluding_btc_eth: Option<f64>,
    volume_progress: Option<mm_core::operating_ledger::VolumeProgress>,
    evidence: Option<Evidence>,
}

fn conversion(fx: &[Fx], ns: u64) -> Option<(usize, i128)> {
    let index = fx.partition_point(|r| r.until_ns <= ns);
    let r = fx.get(index)?;
    (r.from_ns <= ns).then_some((index, r.usd_nanos_per_unit))
}

impl Volume {
    pub(super) fn fx_index(&self, execution_ms: Option<u64>) -> Option<usize> {
        let ns = execution_ms.filter(|ms| *ms != 0)?.checked_mul(1_000_000)?;
        if ns >= self.as_of_ns {
            return None;
        }
        Some(conversion(&self.evidence.as_ref()?.fx, ns)?.0)
    }
}

// Gregorian civil month YYYYMM from Unix days, using March-based 400-year eras.
fn month(day: u64) -> i64 {
    let z = day as i64 + 719468;
    let era = z / 146097;
    let d = z % 146097;
    let y = (d - d / 1460 + d / 36524 - d / 146096) / 365;
    let m = (5 * (d - (365 * y + y / 4 - y / 100)) + 2) / 153;
    let (year, month) = if m < 10 { (y, m + 3) } else { (y + 1, m - 9) };
    (era * 400 + year) * 100 + month
}

fn share(group: Option<&Group>) -> Result<Option<f64>> {
    let Some(g) = group else { return Ok(None) };
    if !(g.venue_maker_usd > 0. && (0. ..=g.venue_maker_usd).contains(&g.eligible_maker_usd)) {
        return Err("invalid weekly Maker evidence".into());
    }
    Ok(Some(g.eligible_maker_usd / g.venue_maker_usd))
}

pub(super) fn build(
    state: &mm_core::engine::State,
    open: u64,
    end: u64,
    chain: &str,
    raw: Option<&[u8]>,
) -> Result<Volume> {
    let evidence: Option<Evidence> = raw
        .map(serde_json::from_slice)
        .transpose()
        .map_err(|e| e.to_string())?;
    let ev = evidence.as_ref();
    let contract = &state.config.contract;
    let id = &contract.identity;
    let day = end / DAY;
    let week = day.saturating_sub((day + 3) % 7) * DAY;
    let start = end.saturating_sub(WINDOW);
    let target = match ev.and_then(|e| e.target_ns) {
        Some(at) => at,
        None => open.checked_add(WINDOW).ok_or("volume checkpoint overflow")?,
    };
    let retain = target.saturating_sub(WINDOW);
    let remaining = target.saturating_sub(end).min(WINDOW) as f64 / BILLION;
    if let Some(e) = ev {
        if e.account != id.account
            || e.instrument != id.instrument
            || e.currency != id.settlement_currency
            || e.closing_chain_sha256 != chain
            || e.as_of_ns != end
            || e.week_start_ns != week
            || e.source.trim().is_empty()
            || e.history_from_ns.is_some_and(|t| t > end)
            || e.target_ns.is_some_and(|t| t < open)
            || e.remaining_effective_seconds
                .is_some_and(|s| !(0. ..=remaining).contains(&s))
            || e.official_30d_usd.is_some_and(|x| x < 0.)
            || e.solusdc_market_30d_usd
                .is_some_and(|x| x <= 0. || id.instrument != "SOLUSDC")
            || e.fx.iter().any(|r| {
                r.from_ns >= r.until_ns || r.usd_nanos_per_unit <= 0 || r.source.trim().is_empty()
            })
            || e.fx.windows(2).any(|p| p[0].until_ns > p[1].from_ns)
            || e.grace_start_ns
                .zip(e.grace_end_ns)
                .is_some_and(|(a, b)| a >= b)
        {
            return Err("volume evidence scope, time, units or boundaries invalid".into());
        }
    }
    let fx = ev.map_or(&[][..], |e| e.fx.as_slice());
    let scale = 10_i128
        .checked_pow(contract.money_decimals.into())
        .ok_or("volume scale overflow")?;
    let fee_scale = 10_i128.pow(mm_core::RESIDUAL_DECIMALS.into()) / scale;
    let mut receipt_checks = Vec::new();
    let mut rolling_dispute = false;
    let mut retained_dispute = false;
    let mut ids = std::collections::BTreeSet::new();
    for receipt in ev.into_iter().flat_map(|e| &e.receipts) {
        if !ids.insert(receipt.trade_id)
            || receipt.source.trim().is_empty()
            || receipt.commission.is_some() != receipt.commission_asset.is_some()
            || receipt
                .commission_asset
                .as_ref()
                .is_some_and(|s| s.trim().is_empty())
        {
            return Err("duplicate or incomplete execution receipt".into());
        }
        let trade = state
            .ledger
            .lookup_trade(receipt.trade_id)?
            .ok_or("receipt outside ledger")?;
        if receipt.native_trade_id.is_some() && trade.native_trade_id != receipt.native_trade_id {
            return Err("receipt native trade identity mismatch".into());
        }
        let exact = |raw: &str| -> Result<i128> {
            let (atoms, residual) = mm_core::rounded_atoms(raw, contract.money_decimals)?;
            atoms
                .checked_mul(fee_scale)
                .and_then(|x| x.checked_add(residual))
                .ok_or_else(|| "receipt precision overflow".into())
        };
        let quote_minus_booked_18 = receipt
            .quote_qty
            .as_deref()
            .map(|raw| -> Result<i128> {
                let quoted = exact(raw)?;
                if quoted < 0 {
                    return Err("negative execution quote quantity".into());
                }
                let amount = contract.notional(trade.price, trade.quantity)?;
                amount
                    .checked_mul(fee_scale)
                    .and_then(|v| quoted.checked_sub(v))
                    .ok_or_else(|| "receipt notional overflow".into())
            })
            .transpose()?;
        let commission = receipt.commission.as_deref().map(exact).transpose()?;
        let commission_minus_booked_18 = match (commission, trade.fee) {
            (Some(received), Some(fee))
                if receipt.commission_asset.as_ref() == Some(&id.settlement_currency) =>
            {
                Some(
                    fee.checked_mul(fee_scale)
                        .and_then(|v| v.checked_add(trade.fee_residual))
                        .and_then(|v| received.checked_sub(v))
                        .ok_or("receipt fee overflow")?,
                )
            }
            _ => None,
        };
        if quote_minus_booked_18.is_some_and(|delta| delta != 0)
            && let Some(ns) = trade.execution_ms.and_then(|ms| ms.checked_mul(1_000_000))
        {
            rolling_dispute |= (start..end).contains(&ns);
            retained_dispute |= (retain..end.min(target)).contains(&ns);
        }
        receipt_checks.push(ReceiptCheck {
            trade_id: receipt.trade_id,
            quote_minus_booked_18,
            commission_minus_booked_18,
        });
    }
    drop(ids);
    let (mut rolling, mut weekly, mut retained, mut outgoing) = (
        Bucket::default(),
        Bucket::default(),
        Bucket::default(),
        Bucket::default(),
    );
    let (mut undated, mut later) = (Bucket::default(), Bucket::default());
    let mut fee_split = ev
        .and_then(|e| e.fee_effective_ns)
        .map(|ns| (ns, Bucket::default(), Bucket::default()));
    let mut days = BTreeMap::<u64, Bucket>::new();
    let mut months = BTreeMap::<i64, Bucket>::new();
    state.ledger.visit_executions(|trade| {
        if trade.symbol != id.instrument {
            return Err("execution outside report instrument".into());
        }
        let amount = contract.notional(trade.price, trade.quantity)?;
        let Some(ns) = trade
            .execution_ms
            .filter(|ms| *ms != 0)
            .and_then(|ms| ms.checked_mul(1_000_000))
        else {
            return undated.record(trade, amount, None, fee_scale);
        };
        if ns >= end {
            return later.record(trade, amount, None, fee_scale);
        }
        let rate = conversion(fx, ns).map(|(_, rate)| rate);
        let record = |b: &mut Bucket| b.record(trade, amount, rate, fee_scale);
        record(days.entry(ns / DAY * DAY).or_default())?;
        record(months.entry(month(ns / DAY)).or_default())?;
        if ns >= week {
            record(&mut weekly)?;
        }
        if ns >= start {
            record(&mut rolling)?;
            if let Some((boundary, before, after)) = &mut fee_split {
                record(if ns < *boundary { before } else { after })?;
            }
            if ns < retain {
                record(&mut outgoing)?;
            }
        }
        if ns >= retain && ns < target {
            record(&mut retained)?;
        }
        Ok(())
    })?;
    let dollars = |b: &Bucket| b.converted_atom_usd_nanos as f64 / scale as f64 / BILLION;
    let complete = ev
        .and_then(|e| e.history_from_ns)
        .is_some_and(|t| t <= start)
        && undated.fills == 0
        && end >= WINDOW;
    let known = dollars(&rolling);
    let estimate = (complete && !rolling_dispute && rolling.unconverted_atoms == 0).then_some(known);
    let target_units = mm_core::operating_ledger::VOLUME_TARGET_USD
        .checked_mul(scale)
        .and_then(|v| v.checked_mul(1_000_000_000))
        .ok_or("volume target overflow")?;
    let mut missing_evidence = Vec::new();
    if !complete {
        missing_evidence.push("incomplete_30d_history");
    }
    if undated.fills != 0 {
        missing_evidence.push("missing_execution_time");
    }
    if rolling.unconverted_atoms > 0 {
        missing_evidence.push("missing_execution_fx");
    }
    if rolling.unknown_atoms > 0 {
        missing_evidence.push("unknown_liquidity_role");
    }
    if rolling.missing_fee_fills > 0 {
        missing_evidence.push("missing_booked_fee");
    }
    if ev.and_then(|e| e.official_30d_usd).is_none() {
        missing_evidence.push("missing_official_volume");
    }
    if ev.and_then(|e| e.all.as_ref()).is_none() {
        missing_evidence.push("missing_weekly_all");
    }
    if ev.and_then(|e| e.excluding_btc_eth.as_ref()).is_none() {
        missing_evidence.push("missing_weekly_excluding_btc_eth");
    }
    let disputed = receipt_checks
        .iter()
        .any(|r| r.quote_minus_booked_18.is_some_and(|delta| delta != 0));
    if disputed {
        missing_evidence.push("quote_quantity_discrepancy");
    }
    if receipt_checks
        .iter()
        .any(|r| r.commission_minus_booked_18.is_some_and(|delta| delta != 0))
    {
        missing_evidence.push("commission_discrepancy");
    }
    if ev.into_iter().flat_map(|e| &e.receipts).any(|r| {
        r.commission_asset
            .as_ref()
            .is_some_and(|asset| asset != &id.settlement_currency)
    }) {
        missing_evidence.push("commission_in_other_asset");
    }
    // Retained trades are already limited to [target - WINDOW, min(end,
    // target)). A late report must not silently drop a missed checkpoint
    // or use today's shorter history to certify yesterday's window.
    // A future checkpoint can have a shorter history requirement than
    // today's rolling estimate. Only its retained executions contribute.
    let target_window_complete = target >= WINDOW && undated.fills == 0
        && ev.and_then(|e| e.history_from_ns).is_some_and(|from| from <= retain);
    if !target_window_complete {
        missing_evidence.push("incomplete_target_history");
    }
    if retained.unconverted_atoms != 0 {
        missing_evidence.push("missing_target_fx");
    }
    let maximum_gap_on_known_usd = (!retained_dispute).then(|| {
        (target_units - retained.converted_atom_usd_nanos).max(0) as f64 / scale as f64 / BILLION
    });
    let gap = maximum_gap_on_known_usd.filter(|_| target_window_complete && retained.unconverted_atoms == 0);
    let target_status = match gap {
        None => "unknown",
        Some(0.) => "covered",
        Some(_) if target <= end => "missed",
        Some(_) if ev.and_then(|e| e.remaining_effective_seconds) == Some(0.) => "no_effective_time",
        Some(_) => "open",
    };
    let required = |seconds: f64| {
        let gap = gap?;
        if gap == 0. {
            Some(0.)
        } else if seconds > 0. {
            Some(gap / seconds).filter(|v| v.is_finite())
        } else {
            None
        }
    };
    let volume_progress = fx
        .iter()
        .find(|r| r.from_ns <= end && end < r.until_ns)
        .filter(|_| {
            // Scheduling still needs full rolling evidence. A known
            // checkpoint gap alone cannot authorize volume priority.
            complete
                && ev.and_then(|e| e.remaining_effective_seconds) != Some(0.)
                && state.ledger.position == 0
                && gap.is_some_and(|g| g > 0.)
                && later.fills == 0
                && retained.unconverted_atoms == 0
                && end < target
                && target - end <= WINDOW
        })
        .and_then(|r| {
            Some(mm_core::operating_ledger::VolumeProgress {
                venue: id.venue.clone(),
                account: id.account.clone(),
                instrument: id.instrument.clone(),
                currency: id.settlement_currency.clone(),
                closing_chain_sha256: chain.to_owned(),
                as_of_ns: end,
                target_ns: target,
                fx_until_ns: r.until_ns,
                usd_nanos_per_unit: r.usd_nanos_per_unit,
                gross_execution_atoms: state.ledger.gross_execution_atoms()?,
                retained_atom_usd_nanos: retained.converted_atom_usd_nanos,
                money_decimals: contract.money_decimals,
            })
        });
    let (rolling_before_fee_effect, rolling_from_fee_effect) =
        fee_split.map(|(_, before, after)| (before, after)).unzip();
    Ok(Volume {
        identity: id.clone(),
        money_decimals: contract.money_decimals,
        rolling_before_fee_effect,
        rolling_from_fee_effect,
        closing_fee_schedule: contract.fee_schedule.clone(),
        volume_progress,
        as_of_ns: end,
        week_start_ns: week,
        rolling_start_ns: start,
        target_ns: target,
        target_usd: TARGET_USD,
        history_complete: complete,
        missing_evidence,
        receipt_checks,
        maximum_gap_on_known_usd,
        undated,
        at_or_after_cut: later,
        by_utc_day: days,
        by_utc_month: months,
        weekly,
        rolling,
        rolling_out_by_target: outgoing,
        retained_at_target: retained,
        known_converted_usd: known,
        application_estimate_usd: estimate,
        official_minus_estimate_usd: ev
            .and_then(|e| e.official_30d_usd)
            .zip(estimate)
            .map(|(a, b)| a - b),
        gap_usd: gap,
        target_window_complete,
        target_status,
        required_usd_per_calendar_second: required(remaining),
        required_usd_per_effective_second: ev
            .and_then(|e| e.remaining_effective_seconds)
            .and_then(required),
        necessary_solusdc_participation: ev
            .and_then(|e| e.solusdc_market_30d_usd)
            .map(|v| TARGET_USD / v).filter(|ratio| ratio.is_finite()),
        weekly_share_all: share(ev.and_then(|e| e.all.as_ref()))?,
        weekly_share_excluding_btc_eth: share(ev.and_then(|e| e.excluding_btc_eth.as_ref()))?,
        evidence,
    })
}
