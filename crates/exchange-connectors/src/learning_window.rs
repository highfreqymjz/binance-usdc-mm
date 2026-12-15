//! The public receipt gate of the public market Learner: committed instrument
//! aggregate trades on covered, continuous receive-time runs, each with the
//! depth-imbalance covariate the queue-reactive baseline binds. Nothing here
//! names capital, a horizon or an exit: the window qualifies no action.
use crate::Result;
use mm_core::{
    control::model::{MarketSupport, model_time},
    joint::hawkes::EventKind,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

/// The observation contract of public market learning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Spec {
    /// Immutable origin of the model clock; record times are seconds after it.
    pub time_origin_ns: u64,
    pub support: MarketSupport,
}
impl Spec {
    pub(crate) fn validate(&self) -> Result<()> {
        self.support.validate()
    }
}

/// Infer the source clock grid from exact absolute receipt timestamps. This
/// observed grid is only a sampling precision estimate; it does not
/// establish the source clock precision or any statistical qualification.
pub(crate) fn timestamp_resolution_ns(times: impl Iterator<Item = u64>) -> Result<f64> {
    let divisor = times
        .reduce(|mut a, mut b| {
            while b != 0 {
                (a, b) = (b, a % b);
            }
            a
        })
        .ok_or("cannot infer timestamp resolution from an empty dataset")?;
    Ok(divisor.max(1) as f64 / 1_000_000_000.0)
}

/// One canonical aggregate trade message, in exchange lot units.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicTradeMark {
    pub native_sequence: u64,
    pub event_ms: Option<u64>,
    pub transaction_ms: Option<u64>,
    pub price_atoms: i64,
    pub side: i8,
    pub lots: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normal_quantity_atoms: Option<i64>,
}
impl PublicTradeMark {
    pub(crate) fn hawkes_kind(self) -> Result<EventKind> {
        match self.side {
            1 => Ok(EventKind::ConsumeAsk),
            -1 => Ok(EventKind::ConsumeBid),
            _ => Err("public aggregate trade has an invalid aggressor side".into()),
        }
    }
}

/// A committed public receipt with its receive clock and native trade mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicEvent {
    pub end: f64,
    pub receive_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sampled_receive_ns: Option<u64>,
    /// Core rejected continuous time at the authoritative pre-receipt cut.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub core_trade_clock_rejected: bool,
    pub trade: Option<PublicTradeMark>,
    pub covariates: [f64; mm_core::control::model::MARKET_COVARIATES],
}
impl PublicEvent {
    /// Batch-qualified trade time. Equal sampled receive times remain in the
    /// same unordered observation batch and therefore do not invalidate the
    /// prospective score.
    pub(crate) fn batch_trade_time(&self, previous: &mut Option<u64>) -> bool {
        let sampled = self.sampled_receive_ns;
        let before = *previous;
        let resolved = !self.core_trade_clock_rejected
            && sampled.is_some_and(|ns| ns == self.receive_ns && before.is_none_or(|value| ns >= value));
        *previous = match (before, sampled) {
            (Some(before), Some(ns)) => Some(before.max(ns)),
            (None, Some(ns)) => Some(ns),
            (before, None) => before,
        };
        resolved
    }

    pub(crate) fn aggressor_counts(&self) -> [u64; 2] {
        match self.trade.map(|trade| trade.side) {
            Some(1) => [1, 0],
            Some(-1) => [0, 1],
            _ => [0, 0],
        }
    }
}
/// One uninterrupted observed sequence as the public fits read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct PublicRun {
    pub start: f64,
    /// Last observed covariate at the left edge after trimming.
    #[serde(deserialize_with = "Option::deserialize")]
    pub start_covariates: Option<[f64; mm_core::control::model::MARKET_COVARIATES]>,
    /// Largest known pre-sort trade time before the retained receipts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_sampled_trade_ns: Option<u64>,
    pub events: Arc<std::collections::VecDeque<PublicEvent>>,
}
/// One accepted public receipt and the coverage run that contains it.
pub(crate) struct PublicPiece {
    pub start: f64,
    pub continues: bool,
    /// The depth imbalance at each sampled count, keyed by level count.
    pub imbalances: BTreeMap<usize, Option<f64>>,
    pub event: PublicEvent,
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

// One persistent book root. Own bounds are part of the key because
// private receipts can reclassify displayed lots without a depth event.
#[derive(Clone)]
struct DepthSample {
    book: mm_core::facts::Book,
    levels: usize,
    own: BTreeMap<(i64, i64), i128>,
    certain: BTreeMap<(i64, i64), i128>,
    values: BTreeMap<usize, Option<f64>>,
}

/// Applies the receipt gates to committed public batches and keeps the
/// coverage boundary: a batch the gates refuse ends the run.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Assembler {
    #[serde(skip)]
    depth: Option<Arc<DepthSample>>,
    #[serde(skip)]
    depth_short: bool,
    spec: Spec,
    /// Book levels per side of the depth imbalance covariate in force
    /// (the public learner's choice, `public_learner::DepthLevels`).
    levels: usize,
    last_time: Option<f64>,
    breaks: BTreeMap<String, u64>,
    records: u64,
    /// Accepted exchange-timed aggressor trades by side for window progress.
    aggressor_events: [u64; 2],
    /// Coverage origin of the open run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    public_start: Option<f64>,
    /// The ingress epoch of the newest accepted receipt of each source.
    epoch_by_source: BTreeMap<String, u64>,
}

impl Assembler {
    pub(crate) fn new(spec: Spec, levels: usize) -> Result<Self> {
        spec.validate()?;
        if levels == 0 {
            return Err("the depth imbalance needs at least one level".into());
        }
        Ok(Self {
            depth: None,
            depth_short: false,
            spec,
            levels,
            last_time: None,
            breaks: BTreeMap::new(),
            records: 0,
            aggressor_events: [0; 2],
            public_start: None,
            epoch_by_source: BTreeMap::new(),
        })
    }
    /// Only after all other gates have passed at this receipt. Never
    /// substitute a shorter observation into the incumbent feature.
    pub(crate) fn shorter_depth(&self) -> Option<&BTreeMap<usize, Option<f64>>> {
        if !self.depth_short { return None; }
        self.depth.as_deref().map(|d| &d.values)
    }

    /// A new level count for the records from now on.
    pub(crate) fn set_levels(&mut self, levels: usize) -> Result<()> {
        if levels == 0 {
            return Err("the depth imbalance needs at least one level".into());
        }
        self.levels = levels;
        Ok(())
    }
    /// The level count in force.
    pub(crate) fn levels(&self) -> usize {
        self.levels
    }
    pub(crate) fn breaks(&self) -> &BTreeMap<String, u64> {
        &self.breaks
    }
    /// Check the coverage state read from a checkpoint.
    pub(crate) fn restore_public_gate(&mut self) -> Result<()> {
        match (self.public_start, self.last_time) {
            (None, _) => Ok(()),
            (Some(start), Some(last)) if start.is_finite() && start >= 0.0 && last.is_finite() && last >= start => {
                Ok(())
            }
            _ => Err("invalid public checkpoint coverage times".into()),
        }
    }
    pub(crate) fn has_open_run(&self) -> bool {
        self.public_start.is_some()
    }
    pub(crate) fn end(&mut self, reason: &str) {
        count(&mut self.breaks, reason);
        self.public_start = None;
        self.last_time = None;
    }
    /// One committed public batch with the Core state it left.
    pub(crate) fn push_public(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        core_trade_clock_rejected: bool,
    ) -> Result<Option<PublicPiece>> {
        self.depth_short = false;
        let frame = batch.frame;
        let observation = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) => Some(value),
            _ => None,
        });
        let sample = match self.accept(state, batch) {
            Ok(sample) => sample,
            Err(reason) => {
                self.end(&reason);
                None
            }
        };
        self.epoch_by_source.insert(frame.source.clone(), frame.epoch);
        let Some((start, end, covariates, continues, imbalances)) = sample else {
            return Ok(None);
        };
        let trade = if let Some(trade) = frame.joint_aggregate_trade()? {
            let lot = state.config.contract.units().lot;
            if lot <= 0 || trade.quantity % lot != 0 {
                return Err("invalid canonical trade mark in public window".into());
            }
            let identity = observation.ok_or("accepted aggregate trade has no public source identity")?;
            Some(PublicTradeMark {
                native_sequence: trade.trade_id,
                event_ms: identity.event_ms,
                transaction_ms: identity.transaction_ms,
                price_atoms: trade.price,
                side: trade.side,
                lots: trade.quantity / lot,
                normal_quantity_atoms: trade.normal_quantity,
            })
        } else {
            None
        };
        if let Some(trade) = &trade
            && frame.exchange_time_ns.is_some()
        {
            let index = if trade.side > 0 { 0 } else { 1 };
            self.aggressor_events[index] += 1;
        }
        self.records += 1;
        Ok(Some(PublicPiece {
            start,
            continues,
            imbalances,
            event: PublicEvent {
                end,
                receive_ns: frame.receive_ns,
                sampled_receive_ns: observation.and_then(|public| public.sampled_receive_ns),
                core_trade_clock_rejected: trade.is_some() && core_trade_clock_rejected,
                trade,
                covariates,
            },
        }))
    }
    /// The gates, in order: exclusion, identified gap, source epoch, own
    /// display ambiguity, market inputs, freshness, support, causal cut,
    /// monotone clock.
    fn accept(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
    ) -> Result<Option<(f64, f64, [f64; mm_core::control::model::MARKET_COVARIATES], bool, BTreeMap<usize, Option<f64>>)>> {
        let frame = batch.frame;
        if let Some(reason) = &batch.training_exclusion {
            return Err(format!("training receipt excluded: {reason}"));
        }
        if let Some(reason) = &batch.causal_gap {
            return Err(format!("causal history gap: {reason}"));
        }
        if self
            .epoch_by_source
            .get(&frame.source)
            .is_some_and(|previous| *previous != frame.epoch)
        {
            self.end("source_epoch_changed");
        }
        // A level where an own order may or may not show (the Core's two
        // bounds differ: an order in flight, an unresolved amendment) cannot
        // tell own from external quantity: its changes are no public event
        // and its quantity is no external liquidity. Where the touch or the
        // imbalance levels read one, this observation ends.
        if own_ambiguous_within(state, self.levels)? {
            return Err(OWN_AMBIGUOUS.into());
        }
        let mark = state.current_official_mark();
        let inputs = state.reference_price.is_some()
            && mark.is_some()
            && state.current_mark_until_ns(batch.apply_ns).is_some()
            && state.current_depth_until_ns(batch.apply_ns).is_some();
        if !inputs {
            self.end("market_inputs_unavailable");
            return Ok(None);
        }
        let mark = mark.expect("checked");
        let units = state.config.contract.units();
        let own = state.own_displayed_bounds()?;
        let touch = mm_core::control::market::Touch::of_book(
            &state.book,
            own,
            mark,
            units.tick,
            units.lot,
        )?;
        let support = &self.spec.support;
        let spread = touch.spread_ticks();
        if spread <= 0
            || spread > state.config.contract.limits.quote_spread_ceiling_ticks()
            || touch.mark_floor_ticks < support.minimum_mark_ticks
            || touch.mark_floor_ticks > support.maximum_mark_ticks
        {
            return Err("market outside the window support".into());
        }
        // Validate the committed book at application time. The stochastic
        // interval follows the observed packet's receipt time. Exclude a cut
        // containing any later public input rather than backdating its values.
        if state
            .public_sources
            .values()
            .any(|cursor| cursor.last_receive_ns > frame.receive_ns)
        {
            return Err("observation cut contains a later public receipt".into());
        }
        let time = model_time(self.spec.time_origin_ns, frame.receive_ns)?;
        if self
            .last_time
            .is_some_and(|last| !last.is_finite() || time < last)
        {
            return Err("backward public observation time".into());
        }
        self.last_time = Some(time);
        let certain = state.own_displayed_certain()?;
        if !self.depth.as_ref().is_some_and(|last| last.levels == self.levels
            && last.book.epoch == state.book.epoch && last.book.shares_queue_depth(&state.book)
            && &last.own == own && &last.certain == certain) {
            self.depth = Some(Arc::new(DepthSample {
                book: state.book.clone(), levels: self.levels, own: own.clone(), certain: certain.clone(),
                values: mm_core::control::market::depth_imbalances(&state.book, own, certain, self.levels),
            }));
        }
        let imbalances = self.depth.as_ref().ok_or("depth sample unavailable")?.values.clone();
        self.depth_short = !imbalances.contains_key(&self.levels)
            && imbalances.values().any(Option::is_some);
        let imbalance = imbalances.get(&self.levels).copied().flatten()
            .ok_or("traded market depth imbalance unavailable")?;
        let continues = self.public_start.is_some();
        let start = *self.public_start.get_or_insert(time);
        if !continues {
            count(&mut self.breaks, "prior");
        }
        Ok(Some((start, time, [imbalance], continues, imbalances)))
    }
}

/// The break reason of an observation that read a level ambiguous between
/// own and external quantity.
pub(crate) const OWN_AMBIGUOUS: &str = "own display ambiguous at the touch or the imbalance levels";

/// Whether a level the window reads is ambiguous between own and external
/// quantity (`State::own_display_ambiguous`): on each side, from the best,
/// the first `levels` covered levels (the depth imbalance) and the levels
/// up to the second with external depth (the touch and the level behind
/// it, `market::Touch`).
pub(crate) fn own_ambiguous_within(state: &mm_core::engine::State, levels: usize) -> Result<bool> {
    let book = &state.book;
    let Some(coverage) = book.coverage.as_ref() else { return Ok(false) };
    let own = state.own_displayed_bounds()?;
    let lot = i128::from(state.config.contract.units().lot.max(1));
    let ambiguous = |side: i64, walked: &mut dyn Iterator<Item = (&i64, &i64)>| -> Result<bool> {
        let mut external_levels = 0;
        for (index, (&price, &quantity)) in walked.enumerate() {
            if index >= levels && external_levels >= 2 {
                break;
            }
            if state.own_display_ambiguous(side, price)? {
                return Ok(true);
            }
            let external = (i128::from(quantity) - own.get(&(side, price)).copied().unwrap_or(0)).max(0) / lot;
            if external > 0 {
                external_levels += 1;
            }
        }
        Ok(false)
    };
    Ok(ambiguous(1, &mut book.bids.iter().rev().take_while(|(p,_)| **p >= coverage.bid_floor))?
        || ambiguous(-1, &mut book.asks.iter().take_while(|(p,_)| **p <= coverage.ask_ceiling))?)
}
