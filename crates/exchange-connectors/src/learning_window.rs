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
    let divisor = times.reduce(receipt_gcd)
        .ok_or("cannot infer timestamp resolution from an empty dataset")?;
    Ok(divisor.max(1) as f64 / 1_000_000_000.0)
}

pub(crate) fn receipt_gcd(mut a:u64,mut b:u64)->u64{
    while b!=0{(a,b)=(b,a%b);}
    a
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub normal_quantity_atoms: Option<i64>,
}
/// A committed public receipt with its receive clock and native trade mark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PublicEvent {
    pub clock_divisor:u64,
    pub end: f64,
    pub receive_ns: u64,
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub sampled_receive_ns: Option<u64>,
    /// Core rejected continuous time at the authoritative pre-receipt cut.
    pub core_trade_clock_rejected: bool,
    pub trade: Option<PublicTradeMark>,
    pub marks: Vec<(EventKind, i64)>,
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
        if !self.marks.iter().any(|(kind,_)|kind.impact_index().is_some()) {return [0,0];}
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
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    pub start_sampled_trade_ns: Option<u64>,
    // A fit holding the previous cut shares immutable
    // chunks. Appends and eviction never copy an entire run of receipts.
    pub events: imbl::Vector<Arc<PublicEvent>>,
}
/// One accepted public receipt and the coverage run that contains it.
pub(crate) struct PublicPiece {
    pub start: f64,
    pub continues: bool,
    pub event: PublicEvent,
}

fn count(map: &mut BTreeMap<String, u64>, key: &str) {
    *map.entry(key.to_owned()).or_default() += 1;
}

/// Both sides of the external best quote define the covariate.
pub(crate) const TOUCH_LEVELS: usize = 1;

/// Applies the receipt gates to committed public batches and keeps the
/// coverage boundary: a batch the gates refuse ends the run.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Assembler {
    spec: Spec,
    last_time: Option<f64>,
    breaks: BTreeMap<String, u64>,
    pub(crate) missing_inputs: BTreeMap<String, u64>,
    /// Coverage origin of the open run.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    public_start: Option<f64>,
    /// The ingress epoch of the newest accepted receipt of each source.
    epoch_by_source: BTreeMap<String, u64>,
}

impl Assembler {
    pub(crate) fn new(spec: Spec) -> Result<Self> {
        spec.validate()?;
        Ok(Self {
            spec,
            last_time: None,
            breaks: BTreeMap::new(),
            missing_inputs: BTreeMap::new(),
            public_start: None,
            epoch_by_source: BTreeMap::new(),
        })
    }
    pub(crate) fn breaks(&self) -> &BTreeMap<String, u64> {
        &self.breaks
    }
    pub(crate) fn source_changed(&self, batch: &crate::session::LearningReceipt<'_>) -> bool {
        self.epoch_by_source.get(&batch.frame.source).is_some_and(|previous| *previous != batch.frame.epoch)
    }
    pub(crate) fn has_open_run(&self) -> bool {
        self.public_start.is_some()
    }
    pub(crate) fn end(&mut self, reason: &str) {
        if self.public_start.is_some() { count(&mut self.breaks, reason); }
        self.public_start = None;
        self.last_time = None;
    }
    /// One committed public batch with the Core state it left.
    pub(crate) fn push_public(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        core_trade_clock_rejected: bool,
        last_tick: usize,
    ) -> Result<(Option<PublicPiece>, bool)> {
        let frame = batch.frame;
        let observation = frame.facts.iter().find_map(|fact| match fact {
            mm_core::input::Fact::PublicObservation(value) => Some(value),
            _ => None,
        });
        // Keep native price continuity separate from depth covariates.
        // Neither an epoch change nor a causal gap may cross this boundary.
        let mut price_only = false;
        let sample = match self.accept(state, batch, &mut price_only) {
            Ok(sample) => sample,
            Err(reason) => {
                self.end(&reason);
                None
            }
        };
        self.epoch_by_source.insert(frame.source.clone(), frame.epoch);
        let Some((start, end, covariates, continues)) = sample else {
            return Ok((None, price_only));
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
        let mut marks = Vec::new();
        if let Some(print) = trade {
            let Some(d) = state.public_prints.trade_distance else {
                self.end("unidentified_trade_distance");
                return Ok((None, price_only));
            };
            if d <= last_tick as u64 {
                marks.push((EventKind::trade(print.side < 0, d), print.lots));
            }
        }
        if let Some((_, sequence, packet)) = &state.public_prints.depth_packet
            && frame.facts.iter().any(|f| matches!(f, mm_core::input::Fact::BookDelta(d) if d.sequence == *sequence))
        {
            marks.extend(packet.iter().copied().filter(|(kind, _)| {
                matches!(kind, EventKind::NetDepth { ticks, .. } if *ticks <= last_tick as u64)
            }));
        }
        Ok((Some(PublicPiece {
            start,
            continues,
            event: PublicEvent {
                clock_divisor:frame.receive_ns,
                end,
                receive_ns: frame.receive_ns,
                sampled_receive_ns: observation.and_then(|public| public.sampled_receive_ns),
                core_trade_clock_rejected: trade.is_some() && core_trade_clock_rejected,
                trade, marks,
                covariates,
            },
        }), false))
    }
    /// The gates, in order after the caller checks the source epoch:
    /// exclusion, identified gap, own
    /// display ambiguity, market inputs, freshness, support, causal cut,
    /// monotone clock.
    fn accept(
        &mut self,
        state: &mm_core::engine::State,
        batch: &crate::session::LearningReceipt<'_>,
        price_only: &mut bool,
    ) -> Result<Option<(f64, f64, [f64; mm_core::control::model::MARKET_COVARIATES], bool)>> {
        let frame = batch.frame;
        if let Some(reason) = &batch.training_exclusion {
            return Err(format!("training receipt excluded: {reason}"));
        }
        if let Some(reason) = &batch.causal_gap {
            return Err(format!("causal history gap: {reason}"));
        }

        // A level where an own order may or may not show (the Core's two
        // bounds differ: an order in flight, an unresolved amendment) cannot
        // tell own from external quantity: its changes are no public event
        // and its quantity is no external liquidity. Where the touch or the
        // imbalance levels read one, this observation ends.
        if own_ambiguous_within(state, TOUCH_LEVELS)? {
            *price_only = state.current_depth_until_ns(batch.apply_ns).is_some()
                && !state.public_sources.values().any(|c| c.last_receive_ns > frame.receive_ns);
            return Err(OWN_AMBIGUOUS.into());
        }
        let mark = state.current_official_mark();
        let missing = if state.reference_price.is_none() { Some("reference") }
            else if mark.is_none() { Some("mark") }
            else if state.current_mark_until_ns(batch.apply_ns).is_none() { Some("mark_validity") }
            else if state.current_depth_until_ns(batch.apply_ns).is_none() { Some("depth_validity") }
            else { None };
        if let Some(reason) = missing {
            count(&mut self.missing_inputs, reason);
            self.end(reason);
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
        let imbalance = mm_core::control::market::touch_imbalance(&state.book, own, certain)
            .ok_or("external touch imbalance unavailable")?;
        let continues = self.public_start.is_some();
        let start = *self.public_start.get_or_insert(time);

        Ok(Some((start, time, [imbalance], continues)))
    }
}

/// The break reason of an observation that read a level ambiguous between
/// own and external quantity.
pub(crate) const OWN_AMBIGUOUS: &str = "own display ambiguous at the touch or the imbalance levels";

/// Reject ambiguity only inside the observed feature support.
pub(crate) fn own_ambiguous_within(state: &mm_core::engine::State, levels: usize) -> Result<bool> {
    Ok(mm_core::control::market::ambiguous_depth(
        &state.book, state.own_displayed_bounds()?, state.own_displayed_certain()?, levels,
    ))
}
