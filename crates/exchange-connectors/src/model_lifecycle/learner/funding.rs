use super::*;

/// Funding rate calibration: learns from the venue's forecast errors to
/// produce a calibrated point law for each settlement with a committed forecast.
/// Uses signed errors from matching lead bands of completed regular
/// settlements. Future targets must have a committed venue forecast.
#[derive(Default, Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
pub(super) struct FundingForecastCalibration {
    /// Private Funding updates, keyed by the exact exchange transaction time.
    /// Conflicting positions leave the label unresolved.
    positions: BTreeMap<u64, Option<i64>>,
    /// Forecasts by target settlement (ms), by lead band.
    pending: BTreeMap<u64, BTreeMap<u32, CommittedFundingForecast>>,
    pub(super) matched: u64,
    /// Targets dropped without any settlement pairing them.
    pub(super) skipped_unlabelled: u64,
    /// The most recent matched settlement, at one recorded lead band.
    pub(super) latest: Option<FundingForecastPair>,
    /// Matched pairs for each lead band, oldest first.
    scored: BTreeMap<u32, VecDeque<FundingForecastPair>>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CommittedFundingForecast {
    through: Watermark,
    forecast: mm_core::facts::FundingForecast,
    mark_price_18: Option<i128>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FundingForecastPair {
    forecast: CommittedFundingForecast,
    actual_through: Watermark,
    actual: mm_core::facts::FundingSettlementObservation,
    actual_less_forecast_rate: Interval,
    settlement_lots: Option<i64>,
}

/// The calibrated point law for one settlement, where it came from, and the
/// pairs of its lead band that also give its support.
struct FundingPoint<'a> {
    target_ms: u64,
    /// Regular settlements after the venue's next one (0: that one).
    step: u64,
    lead_band: u32,
    rate: f64,
    /// w of the shrinkage: 0 is the venue's forecast alone (the prior).
    data_weight: f64,
    samples: u64,
    within: Option<f64>,
    between: Option<f64>,
    absolute: Vec<f64>,
    /// Each matched forecast with the pair that holds the settlement
    /// `step` regular settlements after its own target.
    evidence: Vec<(&'a CommittedFundingForecast, &'a FundingForecastPair)>,
}

/// Shared regular calendar and covered settlements for one prediction step.
/// Absence of a regular window still allows the venue prior at step zero.
struct SettlementWindow<'a, 'b> {
    history: &'a mm_core::facts::FundingHistory,
    through: &'b Watermark,
    settlements: &'b BTreeMap<u64, &'a FundingForecastPair>,
    start: u64,
    offset: u64,
    cadence: u64,
}

impl FundingForecastCalibration {
    /// Signed and absolute errors (settled − forecast) of one (lead band,
    /// step) group: each forecast of the band for a regular settlement X,
    /// against the settled rate of X + step·cadence, over consecutive
    /// regular X ending at the latest settlement less step·cadence, newest
    /// first, with the forecasts and the pairs that hold the settlements.
    /// Step 0 is the forecast's own settlement.
    fn group_errors<'a>(
        pairs: &'a VecDeque<FundingForecastPair>, window: &SettlementWindow<'a, '_>, collect_support: bool,
    ) -> (Vec<f64>, Vec<f64>, Vec<(&'a CommittedFundingForecast, &'a FundingForecastPair)>) {
        let (mut signed, mut absolute, mut evidence) = (Vec::new(), Vec::new(), Vec::new());
        let SettlementWindow { history, through, settlements, start, offset, cadence } = *window;
        let mut expected = start;
        for pair in pairs.iter().rev()
            .filter(|pair| through.covers(&pair.forecast.through))
            .skip_while(move |pair| pair.forecast.forecast.next_funding_ms > start)
        {
            if pair.forecast.forecast.next_funding_ms != expected || expected < history.since_ms
                || expected > history.requested_end_ms { break; }
            let Some(actual) = expected.checked_add(offset).and_then(|ms| settlements.get(&ms).copied()) else { break };
            let Ok(error) = actual.actual.rate_interval().and_then(|rate| rate.sub(pair.forecast.forecast.rate_interval()?))
            else { break };
            // Both rates rounded to binary64, then subtracted.
            signed.push(actual.actual.rate() - pair.forecast.forecast.rate());
            if collect_support {
                absolute.push(error.lower.abs().max(error.upper.abs()));
                evidence.push((&pair.forecast, actual));
            }
            let Some(previous) = expected.checked_sub(cadence) else { break };
            expected = previous;
        }
        (signed, absolute, evidence)
    }

    /// The calibrated point law of the regular settlement `step` after the
    /// venue's next one, at the current forecast's lead band. The venue's
    /// forecast is the prior; it shrinks toward the bias of the past errors
    /// of forecasts of the same band against the settlement `step` after
    /// theirs, by the between-band to within-band variance ratio.
    fn point<'a>(&'a self, state: &'a State, through: &Watermark, step: u64, lead_band: u32,
        settlements: &BTreeMap<u64, &'a FundingForecastPair>) -> Option<FundingPoint<'a>> {
        let forecast = state.funding_forecast.as_ref()?;
        let history = state.funding_history.as_ref()?;
        let next_ms = forecast.next_funding_ms;
        let cadence = history.following_regular_settlement_ms(next_ms).map(|ms| ms - next_ms);
        let offset = if step == 0 { 0 } else { step.checked_mul(cadence?)? };
        let target_ms = next_ms.checked_add(offset)?;
        let window = cadence.and_then(|cadence| Some(SettlementWindow {
            history, through, settlements, cadence, offset,
            start: history.previous_regular_target_ms(next_ms)?.checked_sub(offset)?,
        }));
        let mean = |errors: &[f64]| errors.iter().sum::<f64>() / errors.len() as f64;
        let mut moments = Vec::new();
        let mut own = (Vec::new(), Vec::new(), Vec::new());
        let mut bias = 0.0;
        let mut within = None;
        for (&band, pairs) in &self.scored {
            let Some(window) = &window else { break };
            let errors = Self::group_errors(pairs, window, band == lead_band);
            let n = errors.0.len();
            if n >= 2 {
                let center = mean(&errors.0);
                let variance = errors.0.iter().map(|error| (error - center).powi(2)).sum::<f64>() / (n - 1) as f64;
                moments.push(center.powi(2) - variance / n as f64);
                if band == lead_band {
                    bias = center;
                    within = Some(variance);
                }
            }
            if band == lead_band {
                if n == 1 { bias = mean(&errors.0); }
                own = errors;
            }
        }
        if step != 0 && own.2.is_empty() { return None; }
        let between = (!moments.is_empty()).then(|| mean(&moments).max(0.0));
        let weight = match (within, between) {
            (Some(within), Some(between)) if between > 0.0 =>
                own.0.len() as f64 / (own.0.len() as f64 + within / between),
            _ => 0.0,
        };
        let rate = forecast.rate() + weight * bias;
        rate.is_finite().then_some(FundingPoint {
            target_ms, step, lead_band, rate, data_weight: weight, samples: own.0.len() as u64,
            within, between, absolute: own.1, evidence: own.2,
        })
    }

    /// Predictions of the venue's next settlement and of every regular one
    /// after it that the evidence supports (a lead band with samples), in
    /// order. Each settlement needs its own prediction: the list stops at
    /// the first one without, and that settlement bounds each release's
    /// internal disposal end T_g (`Engine::funding_horizon_from_facts`).
    pub(super) fn predictions<'a>(&'a self, state: &'a State, through: &'a Watermark)
        -> impl Iterator<Item = mm_core::facts::LocalFundingPrediction> + 'a
    {
        let facts = state.funding_forecast.as_ref()
            .zip(state.funding_history.as_ref().filter(|h| h.complete))
            .and_then(|(forecast, history)| Some((forecast, history, forecast.lead_ms()?.checked_ilog2()?)));
        // Step k requires a contiguous run of at least k+1 matched
        // settlements in this band. Only step zero has a venue forecast
        // of its own. Calendar regularity supplies no rate observations.
        let count = facts.and_then(|(_, _, band)| self.scored.get(&band))
            .map_or(1, |pairs| pairs.len().max(1));
        // One lookup table per immutable watermark. Preserve the first covered
        // observation in band order, newest first within each band, including
        // the original pair identity used in the evidence fingerprint.
        let mut settlements = BTreeMap::new();
        if facts.is_some() {
            for pair in self.scored.values().flat_map(|pairs| pairs.iter().rev()) {
                if through.covers(&pair.actual_through) {
                    settlements.entry(pair.forecast.forecast.next_funding_ms).or_insert(pair);
                }
            }
        }
        (0..count).map_while(move |step| {
            let (forecast, history, band) = facts?;
            let mut point = self.point(state, through, step as u64, band, &settlements)?;
            Self::prediction(state, forecast, history, through, &mut point)
        }).fuse()
    }

    /// One settlement's prediction: the point law and its support. The
    /// support is the 95% split-conformal interval of the lead band's
    /// absolute errors around the current forecast (assuming exchangeability
    /// within that band) once the
    /// group holds the samples its rank needs, otherwise the venue's rate
    /// floor and cap: the adjusted ones fundingInfo published for the
    /// symbol, or else the standard ones of the venue's rules
    /// (`facts::standard_funding_rate_bounds`), each hulled with the point.
    fn prediction(
        state: &State,
        forecast: &mm_core::facts::FundingForecast,
        history: &mm_core::facts::FundingHistory,
        through: &Watermark,
        point: &mut FundingPoint<'_>,
    ) -> Option<mm_core::facts::LocalFundingPrediction> {
        let absolute = &mut point.absolute;
        let rank = ((absolute.len() + 1) * 95).div_ceil(100);
        let support = if !absolute.is_empty() && rank <= absolute.len() {
            let radius = *absolute.select_nth_unstable_by(rank - 1, f64::total_cmp).1;
            forecast.rate_interval().ok()?.add(Interval::new(-radius, radius).ok()?).ok()?
        } else {
            history.rate_bounds(&state.config.contract)?
        };
        let rate = support.hull(Interval::point(point.rate));
        let cash = Self::settlement_cash(state, point)?;
        Some(mm_core::facts::LocalFundingPrediction {
            target_ms: point.target_ms,
            rate, point_rate: point.rate, point_data_weight: point.data_weight,
            evidence_sha256: fingerprint(&("settled-mark-rate-position-step-v2", &cash,
                through, history, forecast, point.step, point.lead_band, point.samples, point.data_weight,
                point.within, point.between, &point.evidence, rate, point.rate)).ok()?,
            cash: cash.into(),
        })
    }

    fn settlement_cash(state: &State, point: &FundingPoint<'_>) -> Option<mm_core::facts::SettlementCash> {
        let contract = &state.config.contract;
        let mark = state.official_mark.as_ref()?;
        let mark_money = mark.exact_atoms().ok()? as f64 / 1e18
            * contract.notional(1, contract.units().lot).ok()? as f64 / 10_f64.powi(i32::from(contract.money_decimals));
        // Learn the error of the forecast in cash units, preserving the same
        // settlement's price return and rate, and its reported inventory.
        let mut pooled = (0.0, 0usize);
        let mut conditional = BTreeMap::<i64, (f64, usize)>::new();
        for &(forecast, pair) in &point.evidence {
            let (Some(at), Some(from)) = (pair.actual.mark_price_18, forecast.mark_price_18) else { continue };
            if at <= 0 || from <= 0 { continue; }
            let delta = (at as f64 / from as f64) * pair.actual.rate() - forecast.forecast.rate();
            pooled.0 += delta;
            pooled.1 += 1;
            if let Some(q) = pair.settlement_lots {
                let group = conditional.entry(q).or_default();
                group.0 += delta;
                group.1 += 1;
            }
        }
        let prior = state.funding_forecast.as_ref()?.rate();
        let estimate = |(sum, n): (f64, usize)| -mark_money * (prior + sum / n as f64);
        let per_long_lot = if pooled.1 == 0 { -mark_money * point.rate } else { estimate(pooled) };
        let conditional_per_long_lot = conditional.into_iter().map(|(q, sum)| (q, estimate(sum))).collect();
        Some(mm_core::facts::SettlementCash { per_long_lot, conditional_per_long_lot })
    }

    pub(super) fn observe(&mut self, sequence: u64, hash: &[u8; 32], before: &State, after: &State, event: &Event) -> Result<()> {
        let watermark = || Watermark { sequence, chain_sha256: mm_core::journal::hex(hash) };
        if let Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) = event {
            for fact in &frame.facts {
                if let mm_core::input::Fact::FundingPosition { transaction_ms, quantity_atoms } = fact {
                    let lot = after.config.contract.units().lot;
                    let lots = (quantity_atoms % lot == 0).then(|| quantity_atoms / lot);
                    let position = self.positions.entry(*transaction_ms).or_insert(lots);
                    if *position != lots { *position = None; }
                    for pair in self.scored.values_mut().flat_map(|pairs| pairs.iter_mut().rev().take_while(|p| p.actual.settlement_ms >= *transaction_ms))
                    {
                        if pair.actual.settlement_ms == *transaction_ms && pair.settlement_lots != *position {
                            pair.settlement_lots = *position;
                            pair.actual_through = watermark();
                        }
                    }
                }
            }
        }
        if let Some(forecast) = &after.funding_forecast
            && before.funding_forecast.as_ref() != Some(forecast)
            && let Some(band) = forecast.lead_ms().filter(|lead| *lead > 0).and_then(u64::checked_ilog2)
            && after.model.is_some() && after.current_inventory_funding(after.clock_ns).is_ok()
            && after.funding_history.as_ref().and_then(|h| h.latest_regular)
                .is_none_or(|last| last.settlement_ms < forecast.next_funding_ms)
        {
            self.pending.entry(forecast.next_funding_ms).or_default()
                .insert(band, CommittedFundingForecast { through: watermark(), forecast: forecast.clone(),
                    mark_price_18: after.official_mark.as_ref().filter(|m| m.receive_ns == forecast.receive_ns)
                        .and_then(|m| m.exact_atoms().ok()?.checked_div(10_i128.pow(u32::from(after.config.contract.units().price_decimals)))) });
        }
        // A settlement pairs once, when its history and a forecast of the
        // settlement after it are both committed: the history refresh and
        // the forecast stream's advance can come in either order.
        let Some(history) = after.funding_history.as_ref().filter(|history| {
            history.complete && (before.funding_history.as_ref() != Some(*history)
                || before.funding_forecast != after.funding_forecast)
        }) else { return Ok(()) };
        self.positions.retain(|ms, _| *ms >= history.since_ms);
        // The history can arrive before nextFundingTime rolls over.
        // Do not evict a forecast on the basis of a delayed booking.
        let Some(actual) = history.latest_regular.filter(|actual| {
            self.latest.as_ref().is_none_or(|pair| pair.actual.settlement_ms < actual.settlement_ms)
        }) else { return Ok(()) };
        let Some(next_ms) = after.funding_forecast.as_ref().map(|forecast| forecast.next_funding_ms)
        else { return Ok(()) };
        let Some(cadence) = history.following_regular_settlement_ms(next_ms).map(|following| following - next_ms)
        else { return Ok(()) };
        // Pair the result only with earlier forecasts for this exact settlement.
        let actual_rate = actual.rate_interval()?;
        let mut paired = false;
        let mut groups_paired = BTreeSet::new();
        let Some(target_ms) = history.previous_regular_target_ms(next_ms) else { return Ok(()) };
        while self.pending.first_key_value().is_some_and(|(&ms, _)| ms < target_ms) {
            self.pending.pop_first();
            self.skipped_unlabelled = self.skipped_unlabelled.saturating_add(1);
        }
        if let Some(bands) = self.pending.get_mut(&target_ms) {
            for (&band, forecast) in bands {
                if forecast.through.sequence >= sequence {
                    continue;
                }
                let pair = FundingForecastPair {
                    actual_less_forecast_rate: actual_rate.sub(forecast.forecast.rate_interval()?)?,
                    forecast: forecast.clone(), actual_through: watermark(), actual,
                    settlement_lots: self.positions.get(&actual.settlement_ms).copied().flatten(),
                };
                groups_paired.insert(band);
                self.scored.entry(band).or_default().push_back(pair.clone());
                self.latest = Some(pair);
                paired = true;
            }
        }
        if !paired {
            // Nothing committed for this settlement yet: keep every group
            // as it is and try again at the next forecast or history.
            return Ok(());
        }
        self.matched = self.matched.saturating_add(1);
        self.pending.remove(&target_ms);
        // Retain only the pairs a prediction can still use (`group_errors`):
        // each group's consecutive regular settlements ending at this one,
        // inside the committed Funding history. A group without a pair at
        // this settlement can never start its run at the latest one again,
        // and a pair older than a gap in its run or than the history cannot
        // join it. The retained history is the venue history's own span.
        self.scored.retain(|band, _| groups_paired.contains(band));
        for pairs in self.scored.values_mut() {
            let mut expected = target_ms;
            let mut keep = 0;
            for pair in pairs.iter().rev() {
                if pair.forecast.forecast.next_funding_ms != expected || expected < history.since_ms { break; }
                keep += 1;
                let Some(previous) = expected.checked_sub(cadence) else { break };
                expected = previous;
            }
            let drop = pairs.len() - keep;
            pairs.drain(..drop);
        }
        Ok(())
    }
}
