use super::interval::Interval;
use super::select::{CandidateAudit, EconomicVerdict, ScanEvidence};
use super::inventory::SolverWork;
use super::select::{Candidate, CandidateKind, ControlInputs, JointLeg};
use crate::Result;
use crate::joint::control::{Action, Command, OrderKey, Plan};
/// One valued plan.
#[derive(Clone, Debug)]
pub(crate) struct Valued {
    pub candidate: Candidate,
    /// Rounding of the paired utility sum. Plans are ranked by economic gain.
    pub score: Interval,
}
/// What became of one side's passive prices in the enumeration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct SideCoverage {
    /// Passive prices with a law in the legal domain.
    pub prices: u32,
    /// Prices with no legal size (venue minimum, mandate capacity or
    /// inventory room).
    pub no_legal_quantity: u32,
    /// Prices with at least one fully valued proposal.
    pub valued: u32,
    /// Prices with no supported size proposal.
    pub uncovered: u32,
}

/// Coverage of the direct enumeration (§6.1 "evaluated/eligible/uncovered
/// counts"). Plan counts saturate at u64::MAX.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Coverage {
    pub candidates: Vec<[i64; 5]>,
    pub candidate_values_pico: Vec<Option<[i64; 2]>>,
    pub winner: Option<CandidateAudit>,
    pub positive_audits: Vec<CandidateAudit>,
    pub opening_nonpositive: Vec<CandidateAudit>,
    pub reference_lots: i64,
    pub matched_rows: usize,
    pub pair_nonpositive_leg: u64,
    pub pair_positive_mixed: u64,
    pub pair_crossed: u64,
    pub terminal_unavailable: u64,
    pub score_unavailable: u64,
    pub legal_refused: u64,
    pub first_refusal: [Option<String>; 3],
    pub positive_gain: u64,
    pub no_service: u64,
    pub mandate_refused: u64,
    pub unsafe_pair: u64,
    pub nonpositive_gain: u64,
    pub numerical_gain: u64,
    // Signed utility differences in trillionths, never used for selection.
    pub best_rejected_pico: Option<i64>,
    pub rejected_index: Option<usize>,
    pub rejected_opening_nano: Option<[i64; 4]>,
    /// Plans of the covered legal domain: Keep, one-sided, non-crossing pairs.
    pub plans: u64,
    /// Plans the enumeration reached (valued or omitted with a reason).
    pub visited: u64,
    pub valued: u64,
    /// Two-sided plans of the domain, and of them valued.
    pub pairs: u64,
    pub pairs_valued: u64,
    /// Plans the quote gate, request quota, mandate or reachable lattice
    /// refused; of them, those the request windows refused at the cut.
    pub refused: u64,
    pub quota_refused: u64,
    /// Bid (0) and ask (1), as every side index of the decision.
    pub sides: [SideCoverage; 2],
}
#[derive(Clone, Debug, Default)]
pub(crate) struct Selection {
    /// Best priced intention, never a certificate or transport instruction.
    pub economic: Option<Candidate>,
    /// The baseline first.
    pub valued: Vec<Valued>,
    pub omitted: Vec<(Candidate, String)>,
    /// Index of the first certified positive plan, or None to keep the baseline.
    pub choice: Option<usize>,
    pub diagnostics: Option<super::select::QuoteDiagnostics>,
    /// The resource that ended the enumeration before every plan was
    /// visited: previously valued plans retain their economic scores.
    pub stopped_positive: bool,
    pub coverage: Coverage,
    /// Aggregates over every plan valued or omitted, retained or not
    /// (a streaming selection keeps only the baseline and the current
    /// best in `valued` and the first omission of each kind in `omitted`).
    pub valued_count: usize,
    pub omitted_count: usize,
    /// Floating-point accumulation leaves the sign unresolved, and per side
    /// such a plan posting on it (ask, bid in reporting order).
    pub numerical_unresolved: bool,
    pub numerical_unresolved_posts: [bool; 2],
    pub model_unidentified: bool,
}
// One immutable decision. Only request costs commute, never the two
// physical sends or their order-dependent execution and capital checks.
fn quota_admits(
    cut: &ControlInputs<'_>, plan: &Plan, cache: &mut [[Option<bool>; 4]; 3],
) -> Result<bool> {
    use super::model::CommandOperation;
    let operation = |command: &Command| CommandOperation::from_action(&command.action);
    let commands = plan.commands.as_slice();
    let Some(first) = commands.first().and_then(operation) else { return Ok(false) };
    let (first, second) = match commands {
        [_] => (first, None),
        [_, other] => {
            let Some(next) = operation(other) else { return Ok(false) };
            (first.min(next), Some(first.max(next)))
        }
        _ => return Ok(false),
    };
    // Column zero represents a single command.
    let slot = &mut cache[first.index()][second.map_or(0, |op| 1 + op.index())];
    if let Some(allowed) = *slot { return Ok(allowed); }
    let allowed = cut.admits_commands(first, second)?;
    *slot = Some(allowed);
    Ok(allowed)
}

pub(crate) const POSITIVE_END: &str = "Anytime: positive utility, global ranking incomplete";
/// Use the same outward endpoints for scheduling, selection and the WAL.
fn arithmetic_bounds(score: &Score) -> Result<Interval> {
    let interval = score.arithmetic.ok_or("Unknown: missing paired utility")?;
    interval.validate()?;
    if !score.gain.is_finite() || score.gain < interval.lower || score.gain > interval.upper {
        return Err("Unknown: inconsistent utility accumulation".into());
    }
    Ok(interval)
}

use super::{
    model::Model,
    select::{
        ForecastChange, FillForecastMoments, FillForecastOutcome, JointFillForecast,
    },
    surface::{Action as Move, BookCut, Economics, GRID, KeepValue, Leg, Query, Score, Surface},
};
fn median_answer(points: &[super::model::ConfirmationLatencyPoint]) -> Option<f64> {
    // R is an absolute cumulative incidence. Unresolved tail mass is
    // not evidence of an earlier answer. The publisher keeps this knot.
    let i = points.partition_point(|p| p.point < 0.5);
    let p = points.get(i)?;
    ((0.5..=1.).contains(&p.point) && p.seconds.is_finite() && p.seconds > 0.)
        .then_some(p.seconds)
}

#[cfg(test)]
#[test]
fn truncated_answer_mass_does_not_move_the_median() {
    let point = super::model::ConfirmationLatencyPoint::at;
    let law = [point(0.001, 0.2), point(0.002, 0.4), point(0.004, 0.5), point(0.008, 0.7)];
    assert_eq!(median_answer(&law[..2]), None);
    assert_eq!(median_answer(&law), Some(0.004));
}

impl Model {
    /// Publication, path formation and scoring must agree on clock support.
    pub fn command_clocks_ns(&self) -> [Option<u64>; 3] {
        let law = self.execution.confirmation_latency.as_ref();
        std::array::from_fn(|i| {
            let seconds = median_answer(&law?.answered[i])?;
            ((seconds * 1e9).ceil() as u64).checked_next_power_of_two()
        })
    }
}

#[test]
fn disjoint_paths_match_only_the_forecast_clocks() {
    let [lag, h, release] = [1 << 21, 1 << 29, 1 << 32];
    let mut surface = Surface::default();
    let mut b = BookCut { at: 1, price: [99, 101], depth: [2, 2], ..BookCut::default() };
    for n in 1..=2 {
        surface.observe(b.clone(), Some((h, lag, release)), Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += h;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        b.at += release;
        surface.observe(b.clone(), None, Vec::new(), &crate::control::surface::fixture_law(), |_, _| Some(2));
        let q = surface.window_at(b.clone(), h, lag, release, &mut [0;5], Surface::coordinates(&b), None, None, &mut usize::MAX.clone()).unwrap();
        assert_eq!(q.paths(), n);
        b.at += 1; // distinct next book update
    }
    let x = Surface::coordinates(&b);
    let mut excluded = [0; 5];
    let query = surface.window_at(b.clone(), h, lag, release, &mut excluded, x, None, None, &mut usize::MAX.clone()).unwrap();
    assert_eq!(query.paths(), 2);
    let request = [lag,h,release/2];
    assert_eq!(surface.supported_clocks(&b,request,request,|_,_| true).first().copied(),Some([lag,h,release]));
    assert_eq!(surface.supported_clocks(&b,request,request,|_,_| false).first().copied(),None);
    assert_eq!(surface.supported_clocks(&b,[lag*2,h,release],request,|_,_| true).first().copied(),None);
    assert!(surface.window_at(b, h, lag, release / 2, &mut excluded, x, None, None, &mut usize::MAX.clone()).is_err());
    assert_eq!(excluded[1], 2);
}

// Execution authorization and forecast exposure have different clocks.
// The quote certificate, activation and writes remain inside the current
// proof. The predicted terminal book is never a permission to send then.
fn validate_clocks(now: u64, lag: u64, h: u64, release: u64, proof: u64,
    settlement: u64) -> Result<()> {
    let arrival = now.checked_add(lag).ok_or("Unknown: placement clock overflow")?;
    let end = now.checked_add(h).and_then(|t| t.checked_add(release))
        .ok_or("Unknown: execution horizon overflows clock")?;
    if end >= settlement {
        return Err("Unknown: execution crosses funding settlement".into());
    }
    if arrival >= proof {
        return Err("Unknown: placement exceeds exchange clock proof".into());
    }
    Ok(())
}

#[test]
fn proof_covers_placement_and_calendar_covers_full_path() {
    let check = |proof, settlement| validate_clocks(100, 2, 8, 16, proof, settlement);
    assert!(check(103, 125).is_ok());
    assert!(check(102, 125).is_err());
    assert!(check(103, 124).is_err());
    assert!(validate_clocks(u64::MAX - 10, 2, 8, 16, u64::MAX, u64::MAX).is_err());
}

/// QR law coordinates shared by frozen samples and current decisions.
/// Positive signs denote buys consuming the ask. The packet multiplicity
/// is common to both directions and cancels in the directional pressure ratios.
type OriginClocks = ((u64,u64,u64), Option<[u64;3]>);
fn minimum_touch(b: &BookCut, contract: &crate::contracts::Contract) -> [Option<i64>;2] {
    b.price.map(|p| p.checked_mul(contract.units().tick)
        .and_then(|price| contract.minimum_post_lots(price).ok()))
}

// Horizon proposal only. Rank uncertainty is integrated again at valuation.
fn service_demand<'a>(orders: impl Iterator<Item=&'a super::execution::OrderBelief>,
    b: &BookCut) -> [Option<(i64, i64)>; 2] {
    let mut working = [None; 2];
    for o in orders.filter(|o| !o.reduce_only && o.remaining_lots > 0) {
        let s = usize::from(o.side < 0);
        let rank = o.queue_ahead_lots.map(|v| v.upper.ceil() as i64)
            .or(o.same_level_ahead_lots).unwrap_or(b.depth[s]).max(0);
        let better = b.levels[s].iter().filter(|&&(px, _)| {
            if s == 0 { px > o.price_ticks } else { px < o.price_ticks }
        }).fold(0i64, |n, &(_, qty)| n.saturating_add(qty));
        working[s] = Some((rank.saturating_add(better), o.remaining_lots));
    }
    working
}

#[allow(clippy::too_many_arguments)]
fn condition_cut(
    b: &mut BookCut, m: &Model, memory: &[Vec<f64>], features: &[f64],
    clocks: [Option<u64>; 3], mut opening: Option<&mut super::select::OpeningEvidence>,
    decision: Option<(&Surface, &ControlInputs<'_>, Option<std::time::Instant>, &mut dyn SolverWork)>,
    minimum: [Option<i64>;2], inventory: i64, working: [Option<(i64,i64)>;2],
) -> Result<(OriginClocks, Option<(Query, [usize;5])>, [[f64;2];3])> {
    let mut selected = None;
    let law = &m.market;
    let params = &law.parameters;
    let (base, rates) = super::condition::intensities(law, memory, features)?;
    let buy = law.channel_for_aggressor(1)?;
    let sell = law.channel_for_aggressor(-1)?;
    let total = rates[buy] + rates[sell];
    let moments = super::condition::moments(law)?;
    let lag = clocks[0].ok_or("Unknown: no passive placement clock")?;
    let ([mut horizon_ns, mut release], mut counts) =
        super::condition::packet_windows(params, memory, &base, total, lag, moments)?;
    let packet = [lag,horizon_ns,release];
    let queue = super::condition::queue_label(packet,b.depth,b.price[1]-b.price[0],
        [sell,buy],counts,moments,minimum,inventory,working);
    if decision.is_none() {
        b.bind_structure([sell, buy].map(|i| counts[1][i] * moments.lots[i]), inventory);
    }
    if let Some(o) = opening.as_deref_mut() {
        o.packet_ns = Some(packet);
        o.queue_ns = queue;
    }
    let [_, imbalance] = features else { return Err("Unknown: QR depth coordinate".into()) };
    // Use only complete observed intervals with exact event boundaries.
    // No fills, returns or candidate scores enter this choice. Identical
    // selection for valuation and forward forecasts, before scoring Keep.
    if let Some((surface,c,deadline,work)) = decision {
      // Every admissible window is at least as long as the packet.
      // Reject an expired calendar before touching the historical timeline.
      let valid = |h,r| validate_clocks(c.now_ns,lag,h,r,c.funding_review_limit_ns,
          c.earliest_funding_ns);
      valid(packet[1],packet[2])?;
      if !surface.bound_to(law) {
          return Err("Unknown: valuation law differs from projected market".into());
      }
      if !surface.has_origins() { return Err("Unknown: path sample immature".into()); }
      // Classify the stored origins once. Every clock candidate below
      // shares this cut's touch, spread and working prices.
      let census = surface.census(b,lag);
      let domain = if c.reductions.is_empty() {
          census.supported_clocks(packet,queue.unwrap_or(packet),|h,r| valid(h,r).is_ok())
      } else {
          // Protective reduction exposure has only the packet clock.
          vec![packet]
      };
      if domain.is_empty() && surface.len() == 0 { return Err("Unknown: path sample immature".into()); }
      let mut missing = None;
      for [_,h,r] in domain {
        if deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Err("Unknown: conditional execution deadline".into());
        }
        let next = if [lag,h,r] == packet { counts } else {
            let Ok(flow) = crate::joint::response::conditional_marks(params,memory,&base,
                [lag,h,r],moments.packet,moments.strength) else { continue };
            flow
        };
        if !next[2].iter().all(|&v| v >= moments.packet) { continue; }
        let Ok(qr) = super::condition::coordinates(next,lag,h,moments,[buy,sell],*imbalance)
            else { continue };
        let mut probe = b.clone();
        probe.bind_structure([sell,buy].map(|i| next[1][i]*moments.lots[i]),inventory);
        probe.qr = qr;
        probe.cancel = clocks[1].filter(|&t| t < h);
        probe.amend = clocks[2].filter(|&t| t < h);
        let x = Surface::coordinates(&probe);
        let mut excluded = [0;5];
        match census.window(probe,h,r,&mut excluded,x,deadline,work) {
          Err(reason @ ("Unknown: historical work budget" | "Unknown: conditional execution deadline" | "Unknown: conditional service reconstruction")) =>
              return Err(reason.into()),
          Err(reason) => { missing.get_or_insert(reason); continue; }
          Ok(q) => {
            // Label service reads the stored labels only, not the clock
            // that was selected: count it once, for the window that is used.
            if let Some(output) = opening.as_deref_mut() { census.observe_labels(output); }
            b.structure = q.b.structure;
            b.qr = qr;
            selected = Some((q, excluded));
            horizon_ns = h;
            release = r;
            counts = next;
            break;
          }
        }
      }
      if selected.is_none() {
          return Err(missing.unwrap_or_else(|| census.unsupported_reason()).into());
      }
    }
    if let Some(o) = opening {
        o.flow_microlots = [counts[1],counts[2]].map(|flow| [sell,buy].map(|i| {
            let value = (flow[i] * moments.lots[i] * 1e6).round();
            (value.is_finite() && value >= 0. && value < i64::MAX as f64).then_some(value as i64)
        }));
    }
    b.cancel = clocks[1].filter(|&t| t < horizon_ns);
    b.amend = clocks[2].filter(|&t| t < horizon_ns);
    if selected.is_none() {
        b.qr = super::condition::coordinates(
            counts, lag, horizon_ns, moments, [buy, sell], *imbalance,
        )?;
    }
    let mut service = [[0.;2];3];
    if selected.is_some() {
        let [carry,renewal] = crate::joint::response::conditional_carry(params,memory,&base,
            [lag,horizon_ns,release],moments.packet,moments.strength)?;
        service = [counts[2],carry,renewal].map(|flow| [sell,buy].map(|i| flow[i]*moments.lots[i]));
    }
    Ok((((horizon_ns, lag, release),queue),selected,service))
}
pub(crate) fn external_book(
    book: &crate::facts::Book,
    at: u64,
    gross_lots: Option<i64>,
    own: &std::collections::BTreeMap<(i64, i64), i128>,
) -> Result<BookCut> {
    let mut b = BookCut {
        at,
        ..Default::default()
    };
    for s in 0..2 {
        // Before a funded domain exists we need only the external touch.
        // Never copy the entire ladder as a substitute for a missing bound.
        let mut remaining = gross_lots.unwrap_or_default().max(1);
        let mut levels = Vec::new();
        let mut add = |(&price, &size): (&i64, &i64)| -> Result<bool> {
            if price % book.units.tick != 0 || size % book.units.lot != 0 {
                return Err("Unknown: depth off contract lattice".into());
            }
            let q = i128::from(size)
                - own
                    .get(&(if s == 0 { 1 } else { -1 }, price))
                    .copied()
                    .unwrap_or(0);
            if q > 0 {
                let lots = i64::try_from(q).map_err(|_| "level overflow")? / book.units.lot;
                if lots <= 0 || q % i128::from(book.units.lot) != 0 {
                    return Err("Unknown: external quantity off lattice".into());
                }
                levels.push((price/book.units.tick,lots));
                remaining = remaining.saturating_sub(lots);
            }
            Ok(remaining <= 0)
        };
        if s == 0 {
            for v in book.bids.iter().rev() {
                if add(v)? {
                    break;
                }
            }
        } else {
            for v in book.asks.iter() {
                if add(v)? {
                    break;
                }
            }
        }
        (b.price[s], b.depth[s]) = *levels.first().ok_or("Unknown: no external depth")?;
        b.levels[s] = std::sync::Arc::new(levels);
        if b.depth[s] <= 0 {
            return Err("Unknown: no external depth".into());
        }
    }
    for (&(side, price), &amount) in own {
        if amount > 0 && price % book.units.tick == 0 {
            b.bind_working(usize::from(side < 0), price / book.units.tick);
        }
    }
    Ok(b)
}

pub(crate) fn origin_clocks<'a>(
    b: &mut BookCut, model: &Model, memory: &[Vec<f64>], features: &[f64],
    contract: &crate::contracts::Contract, inventory: i64,
    orders: impl Iterator<Item=&'a super::execution::OrderBelief>,
) -> Result<OriginClocks> {
    let working = service_demand(orders, b);
    let minimum = minimum_touch(b,contract);
    condition_cut(b, model, memory, features, model.command_clocks_ns(), None, None, minimum, inventory, working).map(|(clocks, _, _)| clocks)
}

// Pending support is an ordered union of integer intervals. Only the
// scorer walks the ranks. It checks deadlines and charges visited paths.
#[derive(Default)]
struct RankSupport {
    // In-flight Post: service is enclosed, never assigned an invented rank.
    post_envelope: bool,
    posterior: Vec<(i64,f64)>,
    ranges: Vec<(i64,i64)>,
    range_count: usize,
}
impl RankSupport {
    fn len(&self) -> usize { self.posterior.len() + self.range_count }
    fn iter(&self) -> impl Iterator<Item=(i64,f64)> + '_ {
        // Test the two endpoints first. No monotonicity is assumed:
        // every interior rank is still needed to certify a winner.
        let front = self.ranges.first().map(|span| span.0);
        let back = self.ranges.last().map(|span| span.1).filter(|z| Some(*z) != front);
        let middle = self.ranges.iter().flat_map(|&(lo,hi)| lo..=hi)
            .filter(move |z| Some(*z) != front && Some(*z) != back);
        self.posterior.iter().copied().chain(front.into_iter().chain(back).chain(middle).map(|z| (z,1.)))
    }
    fn modal(&self) -> Option<i64> {
        // Unit support weights break ties at the last rank, as before.
        self.ranges.last().map(|&(_,hi)| hi).or_else(||
            self.posterior.iter().max_by(|x,y| x.1.total_cmp(&y.1)).map(|v| v.0))
    }
}

struct Cut {
    capital_share: f64,
    first: usize,
    pair_handoff: [[f64;3];3],
    horizon: u64,
    lag: u64,
    timed: [bool; 3],
    outcomes: [(Option<f64>, Option<f64>); 3],
    tilt: [f64; 2],
    placement_shift: [f64; 2],
    q: Query,
    e: Economics,
    old: [Option<Leg>; 2],
    queue: [RankSupport; 2],
    robust_fifo: [bool; 2],
    baseline: Option<RankPages<KeepValue>>,
    branches: BranchValues,
}
fn prepare(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    pricing: bool,
    work: &mut dyn SolverWork,
    evidence: &mut ScanEvidence,
) -> Result<(Cut, [f64; 2])> {
    let clock = m.execution.confirmation_latency.as_ref();
    evidence.termination_missing = clock.is_none_or(|law| law.basis[2].termination_share.is_none());
    for i in 0..3 {
        evidence.outcome_missing[i] = clock.is_none_or(|law| {
            law.basis[i].rejection_share.is_none() || (i == 2 && law.basis[i].termination_share.is_none())
        });
        if let Some(law) = clock {
            evidence.answer_mass_ppm[i] = law.answered[i].last()
                .map(|p| (p.point * 1e6).round() as u64);
            evidence.clock_source[i] = law.basis[i].source;
            evidence.rejection_source[i] = law.basis[i].rejection_source;
            evidence.channel_samples[i] = law.basis[i].channel_samples;
            evidence.own_samples[i] = law.basis[i].own_samples;
        }
    }
    let clocks = m.command_clocks_ns();
    evidence.operation_ns = clocks;
    evidence.timing_missing = clocks.map(|t| t.is_none());
    if c.official_mark.price_atoms <= 0
        || c.official_mark.receive_ns > c.now_ns
        || c.isolated_basis.is_some_and(|[lo, hi]| lo > hi)
    {
        return Err("Unknown: accounting boundary".into());
    }
    // A native top may only narrow public support when its update
    // follows a continuous depth cut. Final Maker checks still require
    // the independently validated depth and execution evidence.
    if !c.depth.usable() {
        return Err(c.depth.reason().into());
    }
    let top = c.economic_bbo.ok_or("Unknown: depth has no current consistent ticker")?;
    let mut b = surface.current();
    // A private transition suspends new origins until an aligned book.
    // The current ladder still supports a conditional economic cut. Never
    // train from it or grant sending authority on an ambiguous display.
    let mut conditional_features = None;
    let native_only = b.at == 0 && !c.depth.book_matches();
    if b.at == 0 && c.book.receive_ns != 0 && surface.current_ns() == c.book.receive_ns {
        if native_only {
            // Only continuity survives the private transition. Neither side
            // has a usable ladder. Populate both from the validated ticker
            // below, leaving feature availability to State::cut_features.
            if !surface.ticker_after_transition(top.receive_ns) {
                return Err("Unknown: native touch predates private transition".into());
            }
            b.at = c.book.receive_ns;
        } else {
            b = external_book(c.book, c.book.receive_ns, c.ladder_lots, c.display_bound)?;
            if c.pending.is_empty() && c.orders.is_empty() && !surface.unchanged_external(&b) {
                return Err("Unknown: surface lacks active depth cut".into());
            }
        }
        // External quantity is monotone in own display at each price.
        // Equal endpoint ladders prove equality throughout the funded sweep.
        // observe_book independently censors ambiguous feature prefixes.
        let independent = c.display_ambiguous && c.depth.full() && c.features.is_some()
            && external_book(c.book, c.book.receive_ns, c.ladder_lots, c.display_certain)
                .is_ok_and(|other| other.levels == b.levels);
        evidence.conditional_book = c.display_ambiguous && !independent;
        if !native_only && c.features.is_none() && c.display_ambiguous {
            conditional_features = m.market.features.iter().map(|feature| match feature {
                super::model::MarketFeature::Intercept => Some(1.),
                super::model::MarketFeature::DepthImbalance { levels } =>
                    super::market::depth_imbalance(c.book, *levels, c.display_bound).ok().flatten(),
            }).collect::<Option<Vec<_>>>();
        }
        if evidence.conditional_book && !pricing {
            return Err("Unknown: unresolved command display".into());
        }
    }
    if b.at == 0 {
        return Err("Unknown: surface lacks active depth cut".into());
    }
    if b.at != c.book.receive_ns {
        return Err("Unknown: surface depth timestamp mismatch".into());
    }
    if !native_only && b.price != [c.touch.bid_ticks, c.touch.ask_ticks] {
        return Err("Unknown: surface depth price mismatch".into());
    }
    if !c.depth.full() {
        // Keep multi-level QR imbalance at its own observation watermark.
        // Replace executable prices and sizes atomically. Never carry stale
        // deep capacity into the initial inventory sweep.
        for (s, (price, size)) in [(top.bid, top.bid_quantity), (top.ask, top.ask_quantity)]
            .into_iter().enumerate()
        {
            if c.tick_atoms <= 0 || c.lot_atoms <= 0 || price <= 0 || size <= 0
                || price % c.tick_atoms != 0 || size % c.lot_atoms != 0
            {
                return Err("Unknown: native touch off contract lattice".into());
            }
            // The intact side already excludes own obligations, even if
            // the best raw level belongs entirely to the Trader.
            if c.depth.ladder(s) { continue; }
            let ticks = price / c.tick_atoms;
            // The native level cannot restore capacity reserved for an
            // unconfirmed Post, Cancel or either price of an Amend.
            let own = c.display_bound.get(&(if s == 0 { 1 } else { -1 }, price))
                .copied().unwrap_or(0);
            let available = i128::from(size) - own;
            let lot = i128::from(c.lot_atoms);
            if available <= 0 || available % lot != 0 {
                return Err("Unknown: no external quantity at native touch".into());
            }
            let external = i64::try_from(available/lot).map_err(|_|"Unknown: external touch overflow")?;
            b.price[s] = ticks;
            b.depth[s] = external;
            b.levels[s] = Default::default();
            // A native observation can condition the path distribution
            // without proving that this quantity is still executable.
            // The starting sweep reads levels, never the conditioning size.
            if c.depth.sweep_touch(s) {
                b.levels[s] = std::sync::Arc::new(vec![(ticks, external)]);
            }
        }
    }
    evidence.quote_ticks = Some(b.price);
    b.working = [None; 2];
    b.resting = [false; 2];
    let mut rank_envelope = [false; 2];
    for order in c.orders.iter().filter(|o| !o.reduce_only && o.remaining_lots > 0) {
        let s = usize::from(order.side < 0);
        // No historical reconstruction can supply missing current FIFO evidence.
        if !c.depth.ladder(s) && !(c.depth.touch()[s] && order.price_ticks == b.price[s])
            && !order.queue_track.as_ref().is_some_and(|track| track.reached)
        {
            // A newer ticker at or ahead of our price without intervening
            // service proves neither the removal attribution nor an exact
            // rank. Freeze this generation. Other-side actions must win
            // across every reachable rank, including complete cancellation
            // ahead. Never use the ticker quantity as a posterior.
            let behind = if s == 0 { order.price_ticks < b.price[s] }
                else { order.price_ticks > b.price[s] };
            let frozen = (order.price_ticks == b.price[s] && c.depth.post_anchor(s).is_some())
                || (behind && c.depth.may_freeze_behind(s)
                    && order.conditioned_effect_ms.is_some() && order.same_level_ahead_lots.is_some());
            if order.resting && !order.command_pending && frozen
                && (order.awaiting_rank() || order.queue_ahead.is_some())
            {
                rank_envelope[s] = true;
            } else {
                evidence.depth_omitted[s] += 1;
                return Err("Unknown: existing FIFO lacks aligned level".into());
            }
        }
        b.bind_working(s, order.price_ticks);
    }
    let minimum = minimum_touch(&b,c.contract);
    if let Some(o) = &mut evidence.opening {
        o.touch_ticks = Some(b.price);
        o.external_lots = Some(b.depth);
        o.minimum_touch_lots = minimum;
        o.tick_picobp = fixed(1e4 / b.mid());
        let spread = (b.price[1]-b.price[0]) as f64 * c.money_per_lot_tick;
        o.spread_pico = fixed(spread);
        if let Some(basis) = clock.map(|law| &law.basis[0])
            && basis.rejection_source == super::model::ShareSource::OwnAnswers {
            o.observed_post_refusal_pico = basis.rejection_share.and_then(fixed);
        }
    }
    let working = service_demand(c.orders.iter(), &b);
    evidence.service_demand = working;
    // Zero drift is explicitly unsupported until a common path law exists.
    evidence.fair_microticks=[microticks(b.mid());3];
    // Only build command prefixes that can be consumed on this cut.
    // Keep the physical clocks intact for timing diagnostics.
    let mut path_clocks = clocks;
    // A fixed generation has no Cancel/Amend prefix. Rebuilding
    // either prefix would discard otherwise usable same-clock paths.
    // An in-flight command still owns its full response uncertainty.
    let has_order = !c.pending.is_empty() || c.orders.iter().any(|o|
        o.remaining_lots > 0 && !o.reduce_only && (!o.awaiting_rank() || o.removal_pending())
            && !rank_envelope[usize::from(o.side < 0)]);
    if !has_order || !c.cancel_allowed || evidence.outcome_missing[1] { path_clocks[1] = None; }
    if !has_order || !c.amend_allowed || evidence.outcome_missing[2] { path_clocks[2] = None; }
    let query_started=std::time::Instant::now();
    let deadline = work.time_left().and_then(|d|query_started.checked_add(d));
    let (((h,l,release),queue_label), selected, service) = condition_cut(&mut b,m,&c.memory_h,
        c.features.as_deref().or(conditional_features.as_deref()).ok_or("Unknown: features")?,path_clocks,evidence.opening.as_mut(),
        Some((surface,c,deadline,work)),minimum,c.inventory_lots,working)
        .inspect_err(|_| {
            evidence.interval_query_ns = query_started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
            evidence.incompatible_origins = surface.incompatible() as u64;
        })?;
    evidence.clocks_ns = Some([l,h,release]);
    let placement_shift = m.execution.placement_risk.shift(h,b.resting);
    if let Some(o) = &mut evidence.opening {
        o.min_touch_coverage_pico = std::array::from_fn(|s| {
            let volume = o.flow_microlots[0][s]? as f64 * 1e-6;
            fixed(volume / (b.depth[s] as f64 + o.minimum_touch_lots[s]? as f64))
        });
        o.placement_shift_pico = placement_shift.map(fixed);
        o.tilt_pico = m.execution.price_residual.tilt.map(fixed);
        o.tilt_labels = m.execution.price_residual.labels;
    }
    evidence.timing_missing = clocks.map(|t| t.is_none_or(|v| v >= h));
    if pricing {
        let x = Surface::coordinates(&b);
        let values = x.map(|v| (v * 1e9).round());
        if values.iter().all(|v| v.abs() < i64::MAX as f64) {
            let [a,b,c,d,e,f,g,h,i,j] = values.map(|v|v as i64);
            evidence.features_nano = Some([a,b,c,d,e,f,g]);
            evidence.response_features_nano = Some([h,i,j]);
        }
    }
    // The selected window is the sole source of both path and clock evidence.
    let (mut q, exclusions) = selected.ok_or("Unknown: path horizon mismatch")?;
    q.association = std::array::from_fn(|k|m.execution.placement_risk.association(h,k));
    q.deadline = deadline;
    // The frozen forecast consumes clocks, ranks and the projected book.
    // Only the live scan consumes path diagnostics.
    if pricing {
        evidence.queue_window = c.reductions.is_empty() && queue_label == Some([l,h,release]);
        evidence.match_excluded = exclusions.map(|count| count as u64);
        evidence.incompatible_origins = surface.incompatible() as u64;
        evidence.matched = q.paths() as u64;
        evidence.interval_query_ns=query_started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
        evidence.interval_views=q.rebuilt;
        evidence.duplicate_origins=q.duplicate;
        (evidence.release_identified,evidence.release_eligible)=q.release_coverage();
        evidence.path_move_microticks = microticks(q.expected_move());
        evidence.fair_microticks = q.fair_ticks().map(microticks);
        evidence.variance_microticks_squared = q.price_variance().map(microticks);
        evidence.weighted_paths = evidence.matched;
        evidence.effective_milli = (q.effective_paths() * 1e3).round() as u64;
        evidence.max_weight_ppm = (q.max_weight() * 1e6).round() as u64;
    }
    q.service = [service[0],service[1]];
    if q.b.resting.contains(&true) {
        evidence.timing_missing[1] |= q.b.cancel.is_none();
        evidence.timing_missing[2] |= q.b.amend.is_none();
    }
    let e = Economics {
        wealth: c.economic_wealth.ok_or("Unknown: wealth")?.lower,
        tick: c.money_per_lot_tick,
        inventory: c.inventory_lots,
    };
    work.charge(q.paths())?;
    let reservation = q.reservations(e, minimum, work)?;
    if pricing { evidence.reservation_microticks = reservation.map(microticks); }
    if !c.protective {
        let mut target = [None; 2];
        for s in 0..2 {
            if c.pending.iter().any(|p| usize::from(p.side < 0) == s)
                || (q.b.resting[s] && !c.amend_allowed) { continue; }
            target[s] = Some(reservation[s]);
        }
        q.project_prices(surface,target,work)?;
        evidence.interval_views=q.rebuilt;
        evidence.interval_query_ns=query_started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
    }
    let mut old = [None; 2];
    // Charge capacity growth, including the merged tail. Charging one
    // atom per push misses Vec's spare capacity and repeats admission
    // checks even for pushes that do not allocate.
    let push_rank = |ranks: &mut Vec<(i64, f64)>, atom, work: &mut dyn SolverWork| -> Result<()> {
        if ranks.len() == ranks.capacity() {
            let extra = ranks.len().max(1);
            let bytes = extra.checked_mul(std::mem::size_of::<(i64, f64)>())
                .ok_or("Unknown: FIFO rank byte overflow")?;
            work.reserve(bytes)?;
            ranks.try_reserve_exact(extra).map_err(|_| "Unknown: FIFO rank allocation")?;
        }
        ranks.push(atom);
        Ok(())
    };
    q.protection_ns = c.protection_ns.filter(|&delay| delay < h);
    let mut queue = [RankSupport::default(),RankSupport::default()];
    let mut live_side = [false;2];
    let mut pending_service = [None; 2];
    for pending in &c.pending {
        let s = usize::from(pending.side < 0);
        if pending.waiting {
            // A dependent child is still local. Reserve its side without
            // assigning venue fills to a command which has never left.
            evidence.locked_side[s] = true;
            // Waiting has no current venue service. Include the funded
            // successor in capital through dependency resolution.
            let total = pending.post.map(|(_,_,n)| n).or(pending.amend.map(|(_,n)| n));
            if let Some(n) = total {
                q.pending_amend_remaining[s] = q.pending_amend_remaining[s]
                    .max(n.saturating_sub(pending.booked_filled_lots).max(0));
            }
            continue;
        }
        evidence.locked_side[s] = true;
        if std::mem::replace(&mut live_side[s], true) {
            return Err("Unknown: unresolved pending command sequence".into());
        }
        if pending.fully_filled_generation == Some(pending.order_generation)
            && pending.amend.is_none() { continue; }
        let order = c.orders.iter().find(|o| o.order_id == pending.order_id
            && o.generation == pending.order_generation && o.side == pending.side
            && o.remaining_lots > 0).ok_or("Unknown: pending generation missing")?;
        work.charge(q.paths())?;
        if let Some((_, total)) = pending.amend {
            // Even when both prices have zero service, a larger successor
            // can change the capital denominator of the unlocked sibling.
            q.pending_amend_remaining[s] = q.pending_amend_remaining[s]
                .max(total.saturating_sub(pending.booked_filled_lots));
        }
        let no_service = q.no_service_at(s, order.price_ticks, e.inventory);
        pending_service[s] = Some((order.price_ticks, no_service));
        if !no_service || pending.amend.is_some_and(|(px,_)|
            px != order.price_ticks && !q.no_service_at(s, px, e.inventory))
        {
            if !pricing { return Err("Unknown: unresolved command forecast".into()); }
            evidence.pending_dependency[s] = true;
        }
    }
    // Renewal can distinguish ranks which have identical service through
    // H+R. Bind its actual observation before merging any posterior tail.
    for s in 0..2 { evidence.locked_side[s] |= rank_envelope[s]; }
    let mut rank_independent = [false; 2];
    for order in c.orders.iter().filter(|o| o.awaiting_rank()) {
        let s = usize::from(order.side < 0);
        // Deferred reductions contain only a depth fall, never unreported
        // service. A genuine entry wait still has no confirmed queue cut.
        if !evidence.locked_side[s] && order.removal_pending() && !order.command_pending
            && order.conditioned_effect_ms.is_some() && c.depth.ladder(s)
        {
            work.charge(q.paths().saturating_mul(2))?;
            rank_independent[s] = q.rank_irrelevant(s, order.price_ticks, e.inventory);
        }
        evidence.locked_side[s] |= !rank_independent[s];
    }
    if pricing {
        let (levels,bytes) = q.depth_workspace(e.inventory);
        work.charge(levels)?;
        work.reserve(bytes)?;
        q.price_depth(e,c.contract).inspect_err(|reason| {
            if *reason == "Unknown: insufficient starting liquidation depth" {
                evidence.exit_uncovered += 1;
            }
        })?;
        q.bind_trade_sizes(&m.market)?;
        if !c.protective && c.reductions.is_empty() && evidence.locked_side != [true; 2]
            && let Some(tail) = release.checked_mul(2)
            && validate_clocks(c.now_ns,l,h,tail,c.funding_review_limit_ns,
                c.earliest_funding_ns).is_ok()
        {
            let started = std::time::Instant::now();
            evidence.renewal_paths = q.renewals(surface, service[2],evidence.locked_side,
                clock.and_then(|law| law.basis[0].rejection_share).map(|r| 1. - r), work)? as u64;
            evidence.renewal_query_ns = started.elapsed().as_nanos().try_into().unwrap_or(u64::MAX);
        }
    }
    let b = &q.b;
    for o in c.orders.iter().filter(|o| o.remaining_lots > 0) {
        let s = usize::from(o.side < 0);
        if o.reduce_only || old[s].is_some()
            || ((!o.resting || o.command_pending) && !c.pending.iter().any(|p|
                p.order_id == o.order_id && p.order_generation == o.generation && p.side == o.side)) {
            return Err("Unknown: unresolved existing order".into());
        }
        let k = (0..GRID).rev()
            .find(|&k| b.px(s, k) == o.price_ticks && (k == GRID - 1 && b.working[s].is_some()
                || k < GRID - 1 && !(0..k).any(|i| b.px(s, i) == o.price_ticks)))
            .ok_or("Unknown: working price outside evidence")?;
        old[s] = Some(Leg {
            k,
            n: o.remaining_lots,
        });
        // Pricing exit depth and renewal does not change the observed prints.
        if rank_independent[s] || (evidence.locked_side[s] && pending_service[s]
            .filter(|&(px, _)| px == o.price_ticks)
            .map_or_else(|| q.no_service_at(s, o.price_ticks, e.inventory), |(_, zero)| zero)) {
            // No future service cannot resolve a possible earlier fill.
            if let Some(belief) = o.queue_ahead.as_ref() {
                belief.validate()?;
                for (_, unreported, _) in belief.joint_atoms() {
                    work.charge(1)?;
                    if unreported > 0 { return Err("Unknown: unreported fill".into()); }
                }
            }
            // The full obligation remains in DesiredState, capital and risk.
            // Rank zero represents the common zero incumbent fill. A
            // replacement still uses its own queue and outcome mixture.
            push_rank(&mut queue[s].posterior, (0, 1.), work)?;
            continue;
        }
        // A Post cannot revert to a prior generation. Its applied branch
        // already encloses every rank and its rejection means absence.
        // Avoid constructing an unused joint rank grid for this case.
        if evidence.pending_dependency[s] && o.queue_ahead.is_none()
            && c.pending.iter().any(|p| !p.waiting && p.post.is_some()
                && p.order_id==o.order_id && p.order_generation==o.generation)
            && !q.no_hold_service(s,o.price_ticks)
        {
            queue[s].post_envelope=true;
            continue;
        }
        if rank_envelope[s] || o.awaiting_rank() || (evidence.pending_dependency[s] && o.queue_ahead.is_none()) {
            work.charge(q.paths())?;
            if !pricing && q.rank_ceiling(s,k,e.inventory) > 0 {
                return Err("Unknown: pending FIFO has no probability law".into());
            }
            // Count the union before allocation. A deep one-price print may
            // be far larger than the order and the solver budget combined.
            // Only a confirmed generation with a strictly later depth
            // frame has this bound. A still-unconfirmed Post may join
            // behind liquidity arriving after the decision cut.
            let ceiling = if o.awaiting_rank() {
                o.same_level_ahead_lots
            } else if rank_envelope[s] {
                // Later arrivals cannot increase the incumbent's FIFO
                // position. Retain the whole prior support as an upper
                // bound, without assigning prior weights to new ranks.
                let belief = o.queue_ahead.as_ref().ok_or("Unknown: FIFO posterior")?;
                belief.validate()?;
                let mut upper = None;
                for (rank,unreported,mass) in belief.joint_atoms() {
                    work.charge(1)?;
                    if unreported > 0 { return Err("Unknown: unreported fill".into()); }
                    if mass > 0. { upper = Some(upper.map_or(rank, |z: i64| z.max(rank))); }
                }
                Some(upper.ok_or("Unknown: FIFO posterior")?)
            } else { None };
            let spans = q.locked_rank_changes(s,k,o.remaining_lots,ceiling,e.inventory,work)?;
            work.charge(spans.len())?;
            let count = spans.iter().fold(0usize, |n,&(lo,hi)|
                n.saturating_add(usize::try_from(hi-lo).unwrap_or(usize::MAX)).saturating_add(1));
            if count > work.remaining() / q.paths().max(1) {
                return Err("Unknown: pending FIFO rank budget".into());
            }
            queue[s].ranges = spans;
            queue[s].range_count = count;
            evidence.fifo_classes[s] = count as u64;
            continue;
        }
        let belief = o.queue_ahead.as_ref().ok_or("Unknown: FIFO posterior")?;
        belief.validate()?;
        work.charge(q.paths())?;
        let ceiling = q.rank_ceiling(s, k, e.inventory);
        let mut tail = 0.;
        for (z, u, w) in belief.joint_atoms() {
            work.charge(1)?;
            if u > 0 { return Err("Unknown: unreported fill".into()); }
            if w == 0. { continue; }
            evidence.fifo_atoms[s] += 1;
            if z >= ceiling {
                tail += w;
                continue;
            }
            push_rank(&mut queue[s].posterior, (z, w), work)?;
        }
        if tail > 0. {
            push_rank(&mut queue[s].posterior, (ceiling, tail), work)?;
        }
        evidence.fifo_classes[s] = queue[s].len() as u64;
    }
    for s in 0..2 {
        if old[s].is_none() {
            push_rank(&mut queue[s].posterior, (0, 1.), work)?;
        }
    }
    let ranks = queue[0].len().checked_mul(queue[1].len()).ok_or("Unknown: FIFO product overflow")?;
    ranks.checked_mul(q.paths()).ok_or("Unknown: FIFO path product overflow")?;
    let law = m
        .execution
        .confirmation_latency
        .as_ref()
        .ok_or("Unknown: command law")?;
    let baseline = pricing.then(|| RankPages::new(ranks,q.paths()));
    // A posterior is a probability law over the observed depth changes and
    // prints. Before the removal odds are privately identified it is formed
    // under unit odds (`market_refresh`), the base law of entry placement,
    // and is integrated like any other posterior. Only a rank span, which
    // carries no probabilities, takes the minimum over its ranks.
    let robust_fifo = queue.each_ref().map(|side| side.len() > 1 && side.range_count > 0);
    evidence.robust_fifo = robust_fifo.contains(&true);
    let (num,den) = c.contract.initial_margin_rate();
    let capital_share = (b.mid()*e.tick/e.wealth)*(num as f64/den as f64);
    if pricing && !(capital_share.is_finite() && capital_share > 0. && h > 0) {
        return Err("Unknown: capital opportunity clock".into());
    }
    if pricing && !c.protective && c.inventory_lots == 0
        && c.pending.is_empty() && c.reductions.is_empty() && old == [None,None]
        && !evidence.conditional_book && c.request_headroom >= 2
        && let (Some(bid),Some(ask),Some(gross)) = (c.bid_lots,c.ask_lots,c.ladder_lots)
        && let Some(reject) = law.basis[0].rejection_share
        && (0.0..=1.).contains(&reject) && (0.0..=1.).contains(&c.pair_handoff[0][0])
    {
        q.refill = Some(super::surface::refill::Refill {
            capacity:[bid,ask], gross, accept:1.-reject, second:c.pair_handoff[0][0],
            protection:c.protection_ns, capital_share,
        });
    }
    Ok((Cut {
        capital_share,
        first: usize::from(c.inventory_lots > 0),
        pair_handoff: c.pair_handoff,
        robust_fifo,
        branches: BranchValues::default(),
        baseline,
        horizon: h,
        lag: l,
        timed: evidence.timing_missing.map(|missing| !missing),
        outcomes: std::array::from_fn(|i| {
            (law.basis[i].rejection_share, law.basis[i].termination_share)
        }),
        tilt: m.execution.price_residual.tilt,
        placement_shift,
        q,
        e,
        old,
        queue,
    }, reservation))
}
type Proposal = [Option<Move>; 2];

/// A command rejection leaves the old order; an amend termination
/// leaves no order. The resulting action, not its probability or the
/// submitted plan, determines every path moment at a fixed FIFO rank.
/// One scan owns one cut, one calibrated law.
type BranchResult = std::result::Result<Score, &'static str>;
// A rank is a joint FIFO state. Allocate only reached pages. A single
// rank's paths stay contiguous so Keep and proposal use identical weights.
// Never initialize the rank product before checking the solver deadline.
struct RankPages<T> {
    pages: Vec<Vec<T>>,
    ranks: usize,
    width: usize,
    per_page: usize,
}
impl<T> RankPages<T> {
    fn new(ranks:usize,width:usize) -> Self {
        let bytes = width.saturating_mul(std::mem::size_of::<T>()).max(1);
        Self { pages: Vec::new(), ranks, width, per_page: (16384 / bytes).max(1) }
    }
    fn page(&mut self, rank:usize, work:&mut dyn SolverWork) -> Result<(&mut Vec<T>,usize)> {
        let i = rank / self.per_page;
        if rank >= self.ranks || i > self.pages.len() || self.width == 0 {
            return Err("Unknown: nonsequential FIFO workspace".into());
        }
        if i == self.pages.len() {
            let count = (self.ranks - i*self.per_page).min(self.per_page)
                .checked_mul(self.width).ok_or("Unknown: FIFO page overflow")?;
            let extra = if self.pages.len() == self.pages.capacity() { i.max(1) } else { 0 };
            super::inventory::reserve_solver_buffers(work,&[
                (count,std::mem::size_of::<T>()),(extra,std::mem::size_of::<Vec<T>>())])?;
            let mut page = Vec::new();
            if self.pages.try_reserve_exact(extra).is_err() || page.try_reserve_exact(count).is_err() {
                work.refuse(super::inventory::ResourceRefusal::Memory);
                return Err("Unknown: FIFO page allocation".into());
            }
            self.pages.push(page);
        }
        Ok((&mut self.pages[i], (rank % self.per_page)*self.width))
    }
}
#[derive(Default)]
struct BranchValues(Vec<(Proposal, RankPages<BranchResult>)>, Option<usize>);

impl BranchValues {
    // The two dispatch sequences are adjacent. Reuse one rank vector
    // for their joint applied branch, independent of the number of prices.
    fn joint(&mut self, action: Proposal, ranks: usize, work: &mut dyn SolverWork) -> Result<usize> {
        if let Some(i) = self.1 {
            if self.0[i].0 != action {
                self.0[i].0 = action;
                for page in &mut self.0[i].1.pages { page.clear(); }
            }
            return Ok(i);
        }
        let index = self.slot(action,ranks,work)?;
        self.1 = Some(index);
        Ok(index)
    }
    fn slot(&mut self, action: Proposal, ranks: usize, work: &mut dyn SolverWork) -> Result<usize> {
        let index = match self.0.iter().position(|(key, _)| *key == action) {
            Some(i) => i,
            None => {
                if self.0.len() == self.0.capacity() {
                    let extra = self.0.len().max(1);
                    super::inventory::reserve_solver_items::<(Proposal, RankPages<BranchResult>)>(work,extra)?;
                    self.0.try_reserve_exact(extra).map_err(|_| {
                        work.refuse(super::inventory::ResourceRefusal::Memory);
                        "Unknown: branch valuation workspace"
                    })?;
                }
                self.0.push((action, RankPages::new(ranks,1)));
                self.0.len() - 1
            }
        };
        Ok(index)
    }

    fn value(
        &mut self, index: usize, rank: usize, paths: usize,
        work: &mut dyn SolverWork,
        compute: impl FnOnce(&mut dyn SolverWork) -> std::result::Result<Score, &'static str>,
    ) -> Result<Score> {
        let (values,offset) = self.0[index].1.page(rank,work)?;
        // Every nonzero branch visits queue pairs in the same order.
        // A depth refusal is intrinsic to the branch. Budget refusals
        // can also occur inside missing-mass integration. Never cache them.
        if offset == values.len() {
            work.charge(paths)?;
            let prior = work.refusals();
            let value = compute(work);
            if work.refusals().since(prior).is_some() {
                return Err("Unknown: conditional branch resource budget".into());
            }
            if let Err(reason @ ("Unknown: conditional execution deadline"
                | "Unknown: release work budget")) = value {
                // Some work meters have no refusal counter. Incomplete
                // integration is never reusable as a structural refusal.
                return Err(reason.into());
            }
            values.push(value);
        } else {
            work.charge(1)?;
        }
        values.get(offset).ok_or("Unknown: missing FIFO branch")?.map_err(Into::into)
    }
}

#[test]
fn branch_values_share_only_the_same_outcome_and_rank() {
    let mut cache = BranchValues::default();
    let mut work = 100usize;
    let leg = Move::post(Leg { k: 0, n: 3 });
    let bid = cache.slot([Some(leg), None], 2, &mut work).unwrap();
    let repeated = cache.slot([Some(leg), None], 2, &mut work).unwrap();
    let ask = cache.slot([None, Some(leg)], 2, &mut work).unwrap();
    assert_eq!(bid, repeated);
    assert_ne!(bid, ask);
    let priced = |_: &mut dyn SolverWork| Ok(Score { gain: 2., ..Default::default() });
    assert_eq!(cache.value(bid, 0, 7, &mut work, priced).unwrap().gain, 2.);
    assert_eq!(cache.value(repeated, 0, 7, &mut work, |_| panic!()).unwrap().gain, 2.);
    assert!(cache.value(bid, 1, 7, &mut work, |_| Err("depth")).is_err());
    assert!(cache.value(repeated, 1, 7, &mut work, |_| panic!()).is_err());
    let mut exhausted = 0usize;
    assert!(cache.value(ask, 0, 7, &mut exhausted, priced).is_err());
    assert!(cache.value(ask, 0, 7, &mut work, |_| Err("Unknown: release work budget")).is_err());
    assert!(cache.value(ask, 0, 7, &mut work, priced).is_ok());
}

impl Cut {
    #[cfg(test)]
    fn score(
        &mut self,
        a: Proposal,
        work: &mut dyn SolverWork,
    ) -> Result<(Interval, Score)> {
        self.score_candidate(a,work,false)?.ok_or_else(|| "missing complete candidate score".into())
    }
    fn score_candidate(&mut self, a: Proposal, work: &mut dyn SolverWork,
        reject_by_rank: bool) -> Result<Option<(Interval, Score)>> {
        let score = self.integrate_ranks(a, work, reject_by_rank).inspect_err(|why|{
            if why=="Unknown: conditional execution deadline" && work.time_left().is_some_and(|v|v.is_zero()) {
                work.refuse(super::inventory::ResourceRefusal::Work);
            }
        })?;
        score.map(|s| Ok((arithmetic_bounds(&s)?, s))).transpose()
    }
    fn integrate(&mut self, a: Proposal, work: &mut dyn SolverWork) -> Result<Score> {
        self.integrate_ranks(a,work,false)?.ok_or_else(|| "missing complete forecast".into())
    }
    fn integrate_ranks(&mut self, a: Proposal, work: &mut dyn SolverWork,
        reject_by_rank: bool) -> Result<Option<Score>> {
        if self.queue.iter().any(|q| q.post_envelope) {
            return Err("Unknown: pending Post requires conditional envelope".into());
        }
        // Conditional on the price path, venue command outcomes precede
        // service after the latency boundary. A rejection keeps the old order.
        let operation = |s:usize, m:Move| if m.new.is_none() { 1 }
            else if self.old[s].is_some() { 2 } else { 0 };
        let proposed = a;
        let second_write = a[self.first].zip(a[1-self.first]).map(|(first,second)|
            self.pair_handoff[operation(self.first,first)][operation(1-self.first,second)]);
        // Carry both probability measures through the same branch traversal.
        // Never invert a small delivery probability to recover conditional gain.
        let distribution = |s: usize| -> Result<[(Option<Move>, f64, f64); 3]> {
            let Some(p) = a[s] else {
                return Ok([(None, 1., 1.), (None, 0., 0.), (None, 0., 0.)]);
            };
            let i = if p.new.is_none() {
                1
            } else if self.old[s].is_some() {
                2
            } else {
                0
            };
            // The common market horizon uses the Post clock;
            // executing an operation requires its own published clock.
            if !self.timed[i] {
                return Err("Unknown: operation has no response clock".into());
            }
            let (r, t) = self.outcomes[i];
            let reject = r.ok_or("Unknown: command rejection share")?;
            let stop = if i == 2 {
                t.ok_or("Unknown: amendment termination share")?
            } else {
                0.
            };
            let unavailable = reject + stop;
            if !(0.0..=1.0).contains(&reject) || !(0.0..=1.0).contains(&stop)
                || unavailable > 1.
            {
                return Err("Unknown: invalid command outcome probabilities".into());
            }
            // No handoff and a venue refusal both leave the generation
            // unchanged. Only dispatched amendments can terminate it.
            let sent = if s == self.first { 1. } else { second_write.unwrap_or(1.) };
            if !(0.0..=1.0).contains(&sent) { return Err("Unknown: invalid joint dispatch law".into()); }
            Ok([
                (Some(p), sent * (1. - unavailable), 1. - unavailable),
                (None, (1. - sent) + sent * reject, reject),
                (
                    Some(Move {
                        change: true,
                        termination: true,
                        ..Default::default()
                    }),
                    sent * stop, stop,
                ),
            ])
        };
        // Only rejection and termination can map distinct proposals
        // to the same effective branch. Two accepted posts are unique.
        let bids = distribution(0)?;
        let asks = distribution(1)?;
        let ranks = self.queue[0].len() * self.queue[1].len();
        // At most applied, rejected and terminated per command.
        let mut branches = [([None; 2], 0., 0., 0., None); 3 * 3];
        let mut used = 0;
        for (bid, p, pb) in bids {
            for (ask, r, pa) in asks {
                if p == 0. || r == 0. { continue; }
                if p * r == 0. { return Err("Unknown: command probability underflow".into()); }
                let action = [bid, ask];
                // A rejection retains any existing order and its inventory risk.
                let reusable = self.baseline.is_some() && (0..2).any(|s| match action[s] {
                    None if self.old[s].is_none() => self.outcomes[0].0.is_some_and(|r| r > 0.),
                    None => self.outcomes[1..].iter().any(|(r, _)| r.is_some_and(|x| x > 0.)),
                    Some(p) => p.new.is_none() && self.outcomes[2].1.is_some_and(|t| t > 0.),
                });
                let slot = if self.baseline.is_some() && action.iter().all(Option::is_some) && action == a {
                    Some(self.branches.joint(action,ranks,work)?)
                } else if reusable || (self.baseline.is_some() && action.contains(&None)) {
                    Some(self.branches.slot(action, ranks, work)?)
                } else { None };
                branches[used] = (action, p, r, pb * pa, slot);
                used += 1;
            }
        }
        let amend_trace = [0, 1].map(|s| self.old[s].is_some() && a[s].is_some_and(|op| op.new.is_some()));
        let cancel_trace = a.map(|p| p.is_some_and(|op| op.new.is_none()));
        let mut result = Score::default();
        let uncertain = self.robust_fifo.map(|v| v && self.baseline.is_some());
        let robust = uncertain.contains(&true);
        // Keep each unknown rank fixed while integrating the other side's
        // identified posterior. Rank pages follow this same traversal for
        // every proposal on the cut, irrespective of dispatch priority.
        let outer = usize::from(uncertain == [false, true]);
        let inner = 1 - outer;
        let mut range = [f64::INFINITY, f64::NEG_INFINITY];
        let mut worst = None::<Interval>;
        let mut minimum_rate = f64::INFINITY;
        for (i, (x, px)) in self.queue[outer].iter().enumerate() {
            let mut scenario = Score::default();
            for (j, (y, py)) in self.queue[inner].iter().enumerate() {
                let rank = i * self.queue[inner].len() + j;
                let ranks_by_side = if outer == 0 { [x, y] } else { [y, x] };
                let mass = (if uncertain[outer] { 1. } else { px })
                    * (if uncertain[inner] { 1. } else { py });
                let baseline = if let Some(cache) = &mut self.baseline {
                    if self.e.inventory == 0 && self.old == [None, None] {
                        // A flat book with no incumbent has no Keep cash
                        // on any path. No rank page or path solve needed.
                        Some(&[] as &[KeepValue])
                    } else {
                        let (page,start) = cache.page(rank,work)?;
                        let end = start+self.q.paths();
                        if start == page.len() {
                            work.charge(self.q.paths())?;
                            page.resize_with(end,KeepValue::new);
                        }
                        Some(page.get(start..end).ok_or("Unknown: missing Keep rank")?)
                    }
                } else { None };
                // Nonzero posterior atoms whose product underflows cannot
                // be skipped: the branch cache uses dense rank coordinates.
                if mass == 0. { return Err("Unknown: FIFO probability underflow".into()); }
                for &(a, p, r, both, slot) in &branches[..used] {
                    if work.time_left().is_some_and(|t| t.is_zero()) {
                        work.refuse(super::inventory::ResourceRefusal::Work);
                        return Err("Unknown: conditional execution deadline".into());
                    }
                    let actions = std::array::from_fn(|s| {
                        let mut v = a[s].unwrap_or_default();
                        v.cancel_trace = baseline.is_none() && cancel_trace[s];
                        v.amend_trace = baseline.is_none() && amend_trace[s];
                        v.old = self.old[s].map(|l| (l, ranks_by_side[s]));
                        v
                    });
                    let evaluate = |budget: &mut dyn SolverWork| {
                        if baseline.is_some() && self.q.bounded_post(actions) {
                            // The interval names what it could not bound.
                            // An expired budget is never that evidence.
                            self.q.opening_interval(actions,self.e,self.tilt,self.placement_shift,baseline,budget)
                                .map_err(|reason| if budget.time_left().is_some_and(|d| d.is_zero()) {
                                    "Unknown: conditional execution deadline"
                                } else { reason })
                        } else {
                            self.q.tilted_metered(actions,self.e,self.tilt,self.placement_shift,baseline,budget)
                        }
                    };
                    let score = if let Some(slot) = slot {
                        self.branches.value(slot, rank, self.q.paths(), work, evaluate)?
                    } else {
                        work.charge(self.q.paths())?;
                        evaluate(work)?
                    };
                    let w = mass * (p * r);
                    if w == 0. { return Err("Unknown: joint execution probability underflow".into()); }
                    if baseline.is_some() {
                        let result = if robust { &mut scenario } else { &mut result };
                        result.bounded |= score.bounded;
                        result.both_sent_gain += (mass * both) * score.gain;
                        result.inherited_maker += w * score.inherited_maker;
                        result.renewal_gain += w * score.renewal_gain;
                        result.avoided_sweep += w * score.avoided_sweep;
                        result.renewal_loss += w * score.renewal_loss;
                        result.renewal_lot_seconds += w * score.renewal_lot_seconds;
                        result.reserved_lot_seconds += w * score.reserved_lot_seconds;
                        result.release_lot_seconds += w * score.release_lot_seconds;
                        for g in 0..4 { result.outcomes[g] += w * score.outcomes[g]; }
                        result.add_utility(w, arithmetic_bounds(&score)?)?;
                        result.entry_spread += w * score.entry_spread;
                        result.movement += w * score.movement;
                        result.reverse_maker += w * score.reverse_maker;
                        result.exit_needed += w * score.exit_needed;
                        result.reverse_fill += w * score.reverse_fill;
                        result.reverse_complete += w * score.reverse_complete;
                        for i in 0..2 {
                            result.signed_mass[i] += w * score.signed_mass[i];
                            result.service_edge[i] += w * score.service_edge[i];
                            result.service_move[i] += w * score.service_move[i];
                            result.service_age_ns[i] += w * score.service_age_ns[i];
                            for j in 0..3 {
                                result.adverse[i][j]+=w*score.adverse[i][j];
                                for bin in 0..2 {
                                    result.timed_response[i][bin][j]+=w*score.timed_response[i][bin][j];
                                }
                            }
                            result.unobserved_service[i] |= score.unobserved_service[i];
                            result.lots[i] += w * score.lots[i];
                            result.mark[i] += w * score.mark[i];
                        }
                        result.initial_credit += w * score.initial_credit;
                        result.maker_notional += w * score.maker_notional;
                        result.raw_cash += w * score.raw_cash;
                        result.release_cost += w * score.release_cost;
                        result.net_cash += w * score.net_cash;
                        result.joint += w * score.joint;
                        for side in 0..2 { result.fills[side] += w * score.fills[side]; }
                        result.gain += w * score.gain;
                        result.keep_cash += w * score.keep_cash;
                        result.stress += w * score.stress;
                        for i in 0..2 {
                            result.hold_cash[i] += w * score.hold_cash[i];
                            result.released_cash[i] += w * score.released_cash[i];
                        }
                        result.hold_gain += w * score.hold_gain;
                        result.marked_gain += w * score.marked_gain;
                        result.inventory_lot_seconds += w * score.inventory_lot_seconds;
                        result.occupied_seconds += w * score.occupied_seconds;
                        result.carried += w * score.carried;
                        result.waiting += w * score.waiting;
                        result.hold_exposure += w * score.hold_exposure;
                        result.exposure += w * score.exposure;
                        result.remaining += w * score.remaining;
                        continue;
                    }
                    for i in 0..2 {
                        result.lots[i] += w * score.lots[i];
                        result.fills[i] += w * score.fills[i];
                        result.lots2[i] += w * score.lots2[i];
                        result.mark[i] += w * score.mark[i];
                        for j in 0..2 {
                            result.cumulative[i][j] += w * score.cumulative[i][j];
                            result.sensitivity[i][j] += w * score.sensitivity[i][j];
                        }
                    }
                    for g in 0..4 { result.outcomes[g] += w * score.outcomes[g]; }
                    result.joint += w * score.joint;
                    if proposed==a && Query::pair_kind(actions).is_some() {
                        for g in 0..4 { result.installed[g] += w * score.outcomes[g]; }
                    }
                    result.cross += w * score.cross;
                }
                if robust && (uncertain[inner] || j + 1 == self.queue[inner].len()) {
                    // The binding cash scenario and the binding rate
                    // scenario need not be the same FIFO pair.
                    minimum_rate = minimum_rate.min(scenario.capital_rate(self.horizon, self.capital_share)?);
                    let bound = arithmetic_bounds(&scenario)?;
                    // The minimum over admissible ranks is no larger
                    // than this fully integrated scenario. Never publish
                    // a partial score as the minimum or use it for sizing.
                    if reject_by_rank && bound.upper <= 0. { return Ok(None); }
                    worst = Some(match worst {
                        None => bound,
                        Some(v) => Interval::new(v.lower.min(bound.lower), v.upper.min(bound.upper))?,
                    });
                    if scenario.gain < range[0] { result = scenario; }
                    range = [range[0].min(scenario.gain),range[1].max(scenario.gain)];
                    scenario = Score::default();
                }
            }
        }
        if robust {
            result.arithmetic = worst;
            result.rank_range = Some(range);
            result.rate = minimum_rate.is_finite().then_some(minimum_rate);
        } else if self.baseline.is_some() {
            // For an identified law take the ratio of expectations.
            result.rate = Some(result.capital_rate(self.horizon, self.capital_share)?);
        }
        result.second_write = second_write;
        result.first_side = self.first;
        Ok(Some(result))
    }
}

fn proposal(
    c: &ControlInputs<'_>, a: Proposal, b: &BookCut, first: usize,
    working: [Option<&super::execution::OrderBelief>; 2],
) -> Result<Candidate> {
    let count = usize::from(a[0].is_some()) + usize::from(a[1].is_some());
    let mut commands = Vec::with_capacity(count);
    let mut legs = Vec::with_capacity(count);
    let mut next = c.next_order_id;
    let mut risk = false;
    // Command ids, order ids and legal prefixes follow the scored order.
    for s in [first,1-first] {
        let Some(p) = a[s] else { continue };
        let side = if s == 0 { 1 } else { -1 };
        let old = working[s];
        let (action, leg) = match (old, p.new) {
            (Some(o), None) => (
                Action::Cancel {
                    key: OrderKey {
                        id: o.order_id,
                        generation: o.generation,
                    },
                },
                JointLeg::Cancel {
                    order_id: o.order_id,
                },
            ),
            (Some(o), Some(l)) => {
                let price = b.px(s, l.k);
                let total_lots = o.filled_lots.checked_add(l.n).ok_or("quantity overflow")?;
                risk = true;
                (
                    Action::Amend {
                        key: OrderKey {
                            id: o.order_id,
                            generation: o.generation,
                        },
                        new_generation: o
                            .generation
                            .checked_add(1)
                            .ok_or("order generation overflow")?,
                        price,
                        total_lots,
                    },
                    JointLeg::Amend {
                        order_id: o.order_id,
                        price_ticks: price,
                        total_lots,
                    },
                )
            }
            (None, Some(l)) => {
                let key = OrderKey {
                    id: next,
                    generation: 0,
                };
                next = next.checked_add(1).ok_or("order id overflow")?;
                let price = b.px(s, l.k);
                risk = true;
                (
                    Action::Post {
                        key,
                        side,
                        price,
                        lots: l.n,
                    },
                    JointLeg::Post {
                        side,
                        price_ticks: price,
                        lots: l.n,
                    },
                )
            }
            _ => return Err("invalid cancel".into()),
        };
        commands.push(Command {
            id: c
                .next_command_id
                .checked_add(commands.len() as u64)
                .ok_or("command id overflow")?,
            action,
        });
        legs.push(leg)
    }
    Ok(Candidate {
        kind: CandidateKind::Joint { legs },
        plan: Plan { commands },
        risk_increasing: risk,
    })
}
fn prioritize_edge(prices: &mut [Leg], targets: &[Option<(f64,i64)>; GRID]) {
    let edge = |l: &Leg| targets[l.k].map_or(f64::NEG_INFINITY, |v| v.0);
    prices.sort_by(|x,y| edge(y).total_cmp(&edge(x)));
}

#[test]
fn spread_moves_with_service_and_keeps_missing_evidence_distinct() {
    let mut prices = [0,1,2].map(|k| Leg{k,n:1});
    let mut targets = [None;GRID];
    targets[0] = Some((0.5,1));
    targets[1] = Some((1.,2));
    prioritize_edge(&mut prices,&targets);
    assert_eq!(prices.map(|l|l.k),[1,0,2]);
    targets[1] = Some((-1.,1));
    prioritize_edge(&mut prices,&targets);
    assert_eq!(prices.map(|l|l.k),[0,1,2]);
}

// Keep is already the baseline. For a partial fill with both orders
// present, price the best single change that leaves the unwind untouched
// before a joint replacement. None means no command on that generation.
fn prioritize_inherited_queue(plans: &mut [Proposal], inventory: i64, live: [Option<Leg>;2]) {
    let keep = match live {
        [Some(_),None] => 0,
        [None,Some(_)] => 1,
        [Some(_),Some(_)] if inventory != 0 => usize::from(inventory > 0),
        _ => return,
    };
    if let Some(i) = plans.iter().position(|p| p[keep].is_none()
        && p[1-keep].is_some_and(|m| m.new.is_some())) {
        plans[..=i].rotate_right(1);
    }
}

#[test]
fn partial_fill_prioritizes_unchanged_reverse_generation_on_both_sides() {
    let leg = Leg{k:0,n:2};
    let post = Some(Move::post(leg));
    for q in [-1,1] {
        let mut plans = [[post,post],[post,None],[None,post]];
        prioritize_inherited_queue(&mut plans,q,[Some(leg);2]);
        assert!(plans[0][usize::from(q>0)].is_none());
        assert_eq!(plans[1],[post,post]);
    }
}

// Promote an existing refinement point before a budget stop can hide it.
// Never amend the reducing queue, increase through flat, or round up a
// residual below the exchange minimum. Final funding and scoring are unchanged.
fn promote_cover(
    candidates: &mut Vec<Proposal>, inventory: i64, resting: [Option<Leg>; 2],
    prices: &[Vec<Leg>; 2], limits: &[[Option<(Leg, i64, Option<i64>)>; GRID]; 2],
) -> Option<(usize, Leg)> {
    let side = usize::from(inventory > 0);
    if inventory == 0 || resting[side].is_some() { return None; }
    let cover = prices[side].iter().find_map(|&leg| {
        let (_, cap, _) = limits[side][leg.k]?;
        let n = inventory.saturating_abs().min(cap);
        (n >= leg.n).then_some(Leg { n, ..leg })
    })?;
    let mut one = [None; 2];
    one[side] = Some(Move::post(cover));
    if let Some(i) = candidates.iter().position(|p| *p == one) {
        candidates.remove(i);
    }
    candidates.insert(0, one);
    Some((side, cover))
}

#[test]
fn vacant_cover_precedes_replacement_without_crossing_flat_or_duplicating_a_seed() {
    let leg = Leg { k: 0, n: 3 };
    let prices = [vec![leg],vec![leg]];
    let mut limits = [[None; GRID]; 2];
    for s in 0..2 { limits[s][0] = Some((leg, 7, None)); }
    for (inventory, side, expected) in [(5,1,5),(-10,0,7)] {
        let mut orders = [None; 2];
        orders[1-side] = Some(leg);
        let mut plans = vec![[Some(Move::post(leg));2]];
        let target = Leg { n: expected, ..leg };
        for _ in 0..2 {
            assert_eq!(promote_cover(&mut plans, inventory, orders, &prices, &limits), Some((side,target)));
            assert_eq!(plans.len(),2);
            assert_eq!(plans[0][side].unwrap().new,Some(target));
            assert!(plans[0][1-side].is_none());
        }
        orders[side] = Some(leg);
        assert!(promote_cover(&mut plans,inventory,orders,&prices,&limits).is_none());
    }
    for q in [-2,0,2] {
        let mut plans = Vec::new();
        assert!(promote_cover(&mut plans,q,[None;2],&prices,&limits).is_none());
        assert!(plans.is_empty());
    }
}

fn lattice_neighbors(center: [i64;2], lo: [i64;2], hi: [i64;2]) -> impl Iterator<Item=[i64;2]> {
    (-1i64..=1).flat_map(move |db| (-1i64..=1).filter_map(move |da| {
        let n = [center[0].checked_add(db)?, center[1].checked_add(da)?];
        (n != center && (0..2).all(|s| (lo[s]..=hi[s]).contains(&n[s]))).then_some(n)
    }))
}

#[test]
fn joint_stencil_is_bounded_distinct_and_respects_each_axis() {
    let all: std::collections::BTreeSet<_> = lattice_neighbors([3,5],[1,2],[8,9]).collect();
    assert_eq!(all.len(), 8);
    assert!(all.contains(&[2,6]) && !all.contains(&[3,5]));
    assert_eq!(lattice_neighbors([1,i64::MAX],[1,2],[1,i64::MAX]).collect::<Vec<_>>(),
        vec![[1,i64::MAX-1]]);
    assert_eq!(lattice_neighbors([2,2],[2,2],[2,2]).count(),0);
}

fn charge_refinement(
    work: &mut dyn SolverWork,
    result: &mut Selection,
    paths: usize,
) -> Result<()> {
    let before = work.refusals();
    work.charge(paths).inspect_err(|_| {
        if result.choice.is_some()
            && work.refusals().since(before) == Some(super::inventory::ResourceRefusal::Work)
        {
            work.recovered();
            result.stopped_positive = true;
        }
    })
}
fn economic_verdict(m: &Score, arithmetic: Interval) -> EconomicVerdict {
    use EconomicVerdict::*;
    if arithmetic.lower <= 0. && arithmetic.upper > 0. { Numerical }
    else if m.gain <= 0. { Nonpositive }
    else { Eligible }
}

fn scaled(v: f64, scale: f64) -> Option<i64> {
    let n = (v * scale).round();
    (n.abs() < i64::MAX as f64).then_some(n as i64)
}
fn microticks(px: f64) -> Option<i64> { scaled(px, 1e6) }
fn fixed(v: f64) -> Option<i64> { scaled(v, 1e12) }
impl super::select::PricedTotals {
    // Stream before legality, quota, trace truncation and winner selection.
    fn observe(&mut self, m: &Score, tick: f64) {
        self.rows += 1;
        self.pairs += u64::from(m.second_write.is_some());
        if m.bounded {
            self.incomplete_service += 1;
            for missing in &mut self.missing { *missing += 1; }
            return;
        }
        let complete = !m.unobserved_service.contains(&true);
        self.incomplete_service += u64::from(!complete);
        self.positive_hold += u64::from(m.hold_gain > 0.);
        self.positive_marked += u64::from(m.marked_gain > 0.);
        self.positive_final += u64::from(m.gain > 0.);
        self.lost_to_terminal += u64::from(m.marked_gain > 0. && m.gain - m.renewal_gain <= 0.);
        self.lost_to_dispatch += u64::from(m.second_write.is_some() && m.both_sent_gain > 0. && m.gain <= 0.);
        let values = [
            Some(m.entry_spread), Some(m.movement), Some(m.reverse_maker - m.inherited_maker),
            Some(m.inherited_maker),
            Some(m.stress), Some(m.net_cash - m.keep_cash), Some(m.hold_gain),
            Some(m.marked_gain), Some(m.gain), m.second_write, m.second_write.map(|_| m.both_sent_gain),
            m.second_write.map(|_| m.gain - m.both_sent_gain),
            complete.then(|| tick * m.service_edge.iter().sum::<f64>()),
            complete.then(|| tick * m.service_move.iter().sum::<f64>()),
            complete.then_some(m.inventory_lot_seconds), Some(m.remaining),
            Some(m.avoided_sweep), Some(m.renewal_loss), Some(m.renewal_lot_seconds), m.rate, Some(m.renewal_gain),
        ];
        for (i, v) in values.into_iter().enumerate() {
            if let Some(n) = v.and_then(fixed) { self.sums_pico[i] += i128::from(n); }
            else { self.missing[i] += 1; }
        }
    }
}
fn release_parts(m: &Score) -> [Option<i64>;5] {
    if m.bounded { return [None;5]; }
    [m.hold_cash[0],m.hold_cash[1],m.hold_gain,m.released_cash[0],m.released_cash[1]].map(fixed)
}
fn candidate_audit(index: usize, plan: [i64;4], m: &Score, interval: Interval, legs: [Option<bool>;2]) -> CandidateAudit {
    let verdict = economic_verdict(m, interval);
    let ratio = |a: f64, b: f64| if b > 0. { fixed(a / b) } else { None };
    // A bound certifies utility only. Do not estimate point statistics
    // from its placeholders and then erase them from the audit.
    let point = !m.bounded;
    let timed = point && !m.unobserved_service.contains(&true);
    let gain = fixed(m.gain);
    CandidateAudit {
        joint_outcomes_pico: point.then(|| m.outcomes.map(fixed)),
        expected_lots_pico: point.then(|| m.lots.map(fixed)),
        standalone_pico: [None;2],
        interaction_pico: None,
        first_side: m.second_write.map(|_| m.first_side as u8),
        second_write_pico: m.second_write.and_then(fixed),
        both_sent_gain_pico: (point && m.second_write.is_some()).then(|| fixed(m.both_sent_gain)).flatten(),
        executable_gain_pico: gain,
        capital_rate_pico: m.rate.and_then(fixed),
        renewal_pico: if !point { [None; 4] } else { [m.avoided_sweep,m.renewal_loss,m.renewal_lot_seconds,m.renewal_gain].map(fixed) },
        inherited_reverse_pico: if point { ratio(m.carried, m.exit_needed) } else { None },
        inventory_time_pico: if !timed { None } else {
            fixed(m.occupied_seconds).zip(fixed(m.inventory_lot_seconds)).map(|(t, n)| [t, n])
        },
        hold_exposure_pico: if !timed {
            None
        } else {
            fixed(m.hold_exposure)
        },
        adverse_microticks: [0,1].map(|s| {
            if m.bounded || m.lots[s]<=0. {return None;}
            let [l,h,r]=m.adverse[s].map(|x|microticks(x/m.lots[s]));
            Some([l?,h?,r?])
        }),
        timed_response_microticks: [0,1].map(|s|m.timed_response[s].map(|[n,h,r]|{
            if m.bounded || m.unobserved_service[s] || n<=0. {return None;}
            Some([microticks(h/n)?,microticks(r/n)?])
        })),
        service_by_side: std::array::from_fn(|i| {
            if !point || m.unobserved_service[i] || m.lots[i] <= 0. { return None; }
            let ns = (m.service_age_ns[i] / m.lots[i]).round();
            if !ns.is_finite() || ns < 0. || ns >= i64::MAX as f64 { return None; }
            Some([ratio(m.service_edge[i],m.lots[i])?, ratio(m.service_move[i],m.lots[i])?, ns as i64])
        }),
        signed_fill_mass_pico: point.then(|| m.signed_mass.map(fixed)),
        touch_coverage_pico: None,
        execution_pico: point.then(|| [ratio(m.mark[0],m.lots[0]),ratio(-m.mark[1],m.lots[1]),
            fixed(m.exit_needed),ratio(m.reverse_fill,m.exit_needed),ratio(m.reverse_complete,m.exit_needed),
            fixed(m.marked_gain-(m.gain-m.renewal_gain)),fixed(m.net_cash-m.keep_cash)]),
        index, plan, verdict, legs,
        cash_positive: point && m.net_cash > 0., cash_over_keep: point && m.net_cash > m.keep_cash,
        gain_positive: m.gain > 0.,
        fills_pico: if point { [m.fills[0],m.fills[1],m.joint].map(fixed) } else { [None; 3] },
        release_pico: release_parts(m),
        cash_pico: if !point { [None; 10] } else { [m.raw_cash,m.release_cost,m.net_cash,m.keep_cash,
            m.initial_credit,m.entry_spread,m.movement,m.reverse_maker,m.stress,m.remaining].map(fixed) },
        utility_pico: [gain, if point { fixed(m.marked_gain) } else { None }],
        fifo_range_pico: m.rank_range.map(|range| range.map(fixed)),
        arithmetic_pico: [interval.lower,interval.upper].map(fixed),
    }
}

#[test]
fn audit_separates_net_cash_from_advantage_and_non_atomic_legs() {
    let mut score = Score { net_cash: 1., gain: -1., ..Score::default() };
    let check = |m: &Score, legs| candidate_audit(1,[1,2,1,2],m,
        Interval::point(m.gain),legs);
    let cash = check(&score,[None,None]);
    assert!(cash.cash_positive && !cash.gain_positive);
    assert_eq!(cash.verdict,EconomicVerdict::Nonpositive);
    score.gain = 1.;
    assert_eq!(check(&score,[Some(false),Some(true)]).verdict,EconomicVerdict::Eligible);
    assert_eq!(check(&score,[None,None]).verdict,EconomicVerdict::Eligible);
}

fn attribution(score: &Score) -> Option<[i64;4]> {
    if score.bounded { return None; }
    let values = [score.gain,
        score.marked_gain, score.stress, score.remaining].map(|x| (x*1e12).round());
    values.iter().all(|x| x.abs() < i64::MAX as f64).then(|| values.map(|x| x as i64))
}
fn cash_parts(score: &Score) -> Option<[i64; 5]> {
    if score.bounded { return None; }
    let parts = [score.initial_credit, score.entry_spread,
        score.movement, score.reverse_maker, -score.stress].map(|x| (x * 1e12).round());
    parts.iter().all(|x| x.abs() < i64::MAX as f64).then(|| parts.map(|x| x as i64))
}
fn record_moments(evidence: &mut ScanEvidence, score: &Score) {
    if score.bounded {
        // A support certificate is not a point prediction. Never train
        // a zero-fill or zero-cash observation from missing moments.
        evidence.economics = None;
        evidence.attribution_pico = None;
        evidence.cash_parts_pico = None;
        evidence.release_pico = [None;5];
        evidence.fills_ppm = None;
        return;
    }
    let values = [score.raw_cash, score.release_cost, score.net_cash];
    evidence.economics = values.iter().all(|v| v.is_finite() && (v * 1e12).abs() < i64::MAX as f64)
        .then(|| values.map(|v| (v * 1e12).round() as i64));
    evidence.attribution_pico = attribution(score);
    evidence.cash_parts_pico = cash_parts(score);
    evidence.release_pico = release_parts(score);
    let probabilities = [score.fills[0], score.fills[1], score.joint];
    evidence.fills_ppm = probabilities.iter().all(|p| p.is_finite() && (0.0..=1.0).contains(p))
        .then(|| probabilities.map(|v| (v * 1e6).round() as u64));
}

fn post_mixture(applied: Interval, booked:i64, share:Option<f64>,
    absent:impl FnOnce()->Result<Interval>) -> Result<Interval> {
    if booked>0 || share==Some(0.) { return Ok(applied); }
    pending_mixture(applied,absent()?,share)
}

#[test]
fn pending_post_never_uses_an_incumbent_rank_law() {
    let applied=Interval::new(-1.,2.).unwrap();
    let absent=Interval::point(3.);
    assert_eq!(post_mixture(applied,1,None,||panic!()).unwrap(),applied);
    assert_eq!(post_mixture(applied,0,Some(0.),||panic!()).unwrap(),applied);
    assert_eq!(post_mixture(applied,0,None,||Ok(absent)).unwrap(),applied.hull(absent));
    assert_eq!(post_mixture(applied,0,Some(1.),||Ok(absent)).unwrap(),absent);
    assert!(post_mixture(applied,0,None,||Err("missing".into())).is_err());
}

// Use the conditional answer law only while its survival is identified.
// Missing dependence is bounded without redistributing its probability.
fn pending_mixture(applied: Interval, rejected: Interval, share: Option<f64>) -> Result<Interval> {
    let Some(p) = share else { return Ok(applied.hull(rejected)); };
    if !(0.0..=1.0).contains(&p) { return Err("Unknown: pending rejection share".into()); }
    applied.mul(Interval::point(1.).sub(Interval::point(p))?)?.add(rejected.scale(p)?)
}

#[test]
fn pending_rejection_has_mass_only_when_identified() {
    let applied = Interval::point(-1.);
    let rejected = Interval::point(3.);
    let mix = pending_mixture(applied, rejected, Some(0.5)).unwrap();
    assert!(mix.contains(1.) && mix.lower > 0.);
    assert_eq!(pending_mixture(applied,rejected,None).unwrap(), applied.hull(rejected));
    assert!(pending_mixture(applied,rejected,Some(f64::NAN)).is_err());
}

fn funding_refusal(reason: &str) -> bool {
    matches!(reason, "reachable prefix exceeds equity"
        | "contingent loss exceeds authorized resources")
        || reason.starts_with("incremental obligation exceeds available margin (")
}

// Only propose a verified interior point. A non-funding refusal does
// not identify a size boundary. This search never prunes independent
// service knots or implies that the whole legal domain is monotone.
fn funded_size(lo: [i64;2], target: [i64;2],
    mut fits: impl FnMut([i64;2]) -> Result<Option<bool>>) -> Result<Option<[i64;2]>>
{
    let width = [0,1].map(|s| target[s].saturating_sub(lo[s]).max(0));
    let scale = width[0].max(width[1]);
    if scale < 2 || fits(target)? != Some(false) || fits(lo)? != Some(true) {
        return Ok(None);
    }
    let lots = |step: i64| [0,1].map(|s| {
        lo[s] + (i128::from(width[s]) * i128::from(step) / i128::from(scale)) as i64
    });
    let (mut lower,mut upper) = (0,scale);
    while upper-lower > 1 {
        let mid = lower + (upper-lower)/2;
        match fits(lots(mid))? {
            Some(true) => lower = mid,
            Some(false) => upper = mid,
            None => break,
        }
    }
    Ok((lower > 0).then(|| lots(lower)))
}

pub(crate) fn select(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    keep: Candidate,
    legal: impl Fn(&Candidate, &mut dyn SolverWork) -> Result<Option<super::select::FundingAudit>>,
    work: &mut dyn SolverWork,
    evidence: &mut ScanEvidence,
    result: &mut Selection,
) -> Result<()> {
    work.reserve(super::surface::SCRATCH_BYTES)?;
    if c.inventory_lots == 0 && c.orders.is_empty() && c.pending.is_empty() && c.reductions.is_empty() {
        evidence.opening = Some(super::select::OpeningEvidence {
            parameters_sha256: crate::journal::parse_hex(&m.market.parameters_sha256),
            path_counts: surface.path_counts(),
            capacity_lots: [c.bid_lots, c.ask_lots],
            request_headroom: c.request_headroom,
            ..Default::default()
        });
    }
    let (mut cut, reservation) = prepare(surface, c, m, true, work, evidence)?;
    let b = cut.q.b.clone();
    evidence.anchor_ticks = Some([0, 1].map(|s| std::array::from_fn(|k| b.px(s,k))));
    *result = Selection {
        economic: Some(keep.clone()),
        valued: vec![Valued {
            candidate: keep,
            score: Interval::point(0.),
        }],
        valued_count: 1,
        ..Default::default()
    };
    evidence.economic_gain_pico = Some(0);
    result.coverage.matched_rows = cut.q.paths();
    // All proposals and their independent prefixes refer to these same
    // generations. Dispatch order changes IDs, never the operation type.
    let working = [1, -1].map(|side| c.orders.iter()
        .find(|o| o.side == side && o.remaining_lots > 0));
    let build = |a, first| proposal(c, a, &b, first, working);
    // The exchange filter applies to the command total. The service
    // model and inventory limits use the remaining quantity after fills.
    let filled = working.map(|order| order.map_or(0, |o| o.filled_lots));
    let max_total = c.contract.limits.max_quantity / c.lot_atoms;
    evidence.fifo_unavailable = c.fifo_ready.map(|ready| !ready);
    evidence.preserve_reserve = c.preserve_reserve;
    let remaining_cap = [0, 1].map(|s| {
        if !c.fifo_ready[s] { return None; }
        let extra = if c.preserve_reserve[s] { 0 } else { [c.bid_lots, c.ask_lots][s]? };
        let available = extra.saturating_add(cut.old[s].map_or(0, |l| l.n));
        Some(available.min(max_total.saturating_sub(filled[s])))
    });
    let mut limits = [[None; GRID]; 2];
    let mut targets = [[None::<(f64, i64)>; GRID]; 2];
    let mut endpoints = [[0; GRID]; 2];
    let mut prices: [Vec<Leg>; 2] = Default::default();
    let mut candidates = Vec::new();
    let single = |s: usize, leg: Move| {
        let mut pair = [None; 2];
        pair[s] = Some(leg);
        pair
    };
    // With no inventory, preserve a live queue and complete the vacant
    // side first. With inventory, price the release side first.
    let ask_first = match cut.old {
        [Some(_), None] => true,
        [None, Some(_)] => false,
        _ => false,
    };
    let order = if c.inventory_lots > 0 || (c.inventory_lots == 0 && ask_first) {
        [1, 0]
    } else {
        [0, 1]
    };
    for s in order {
        if evidence.locked_side[s] { continue; }
        let stats = &mut result.coverage.sides[s];
        if cut.old[s].is_some() && c.cancel_allowed {
            candidates.push(single(
                s,
                Move {
                    change: true,
                    ..Default::default()
                },
            ))
        }
        if c.protective || cut.old[s].is_some() && !c.amend_allowed { continue; }
        let op = if cut.old[s].is_some() { 2 } else { 0 };
        if evidence.timing_missing[op] || evidence.outcome_missing[op] {
            evidence.operation_missing[op] += 1;
            result.model_unidentified = true;
            continue;
        }
        let Some(cap) = remaining_cap[s] else { continue };
        // No service scan for off-target grid points. Preserve the actual
        // queue, touch and the inventory-adjusted service boundary.
        let center = reservation[s];
        let local = [center.floor(), center.ceil()];
        let boundary = b.px(s, GRID-2);
        let mut grid = [(0usize, 0i64, 0_f64); GRID];
        let mut count = 0;
        for k in 0..GRID {
            let price = b.px(s,k);
            if c.preserve_reserve[s] && b.working[s] != Some(price) { continue; }
            if price.abs_diff(b.price[s]) > 1 && price != boundary && b.working[s] != Some(price)
                && !local.contains(&(price as f64)) { continue; }
            let duplicate = if b.working[s] == Some(price) {
                k != GRID - 1
            } else { (0..k).any(|previous| b.px(s, previous) == price) };
            if duplicate
                || price <= 0
                || if s == 0 {
                    price >= b.price[1]
                } else {
                    price <= b.price[0]
                }
            {
                continue;
            }
            grid[count] = (k, price, (price as f64 - center).abs());
            count += 1;
        }
        grid[..count].sort_unstable_by(|x,y| x.2.total_cmp(&y.2).then(x.0.cmp(&y.0)));
        for &(k, price, _) in &grid[..count] {
            work.charge(1)?;
            stats.prices += 1;
            // Improving inside the spread has a known empty public queue.
            // At the native touch require that side's own rank evidence.
            let Some(atoms) = price.checked_mul(c.tick_atoms) else {
                stats.no_legal_quantity += 1;
                continue;
            };
            let probe_uncovered = !(b.price[0] < price && price < b.price[1])
                && !c.book.coverage.as_ref()
                    .is_some_and(|cover| (cover.bid_floor..=cover.ask_ceiling).contains(&atoms));
            let fresh_touch = cut.old[s].is_none() && price == b.price[s]
                && c.depth.post_anchor(s).is_some_and(|a| a.lots == b.depth[s]);
            if probe_uncovered || !(fresh_touch || c.depth.permits(s, price, b.price)) {
                evidence.depth_omitted[s] += 1;
                stats.uncovered += 1;
                continue;
            }
            let minimum_total = c.contract.minimum_post_lots(atoms)?;
            let min = minimum_total.saturating_sub(filled[s]).max(1);
            if min > cap {
                stats.no_legal_quantity += 1;
                continue;
            }
            let leg = Leg { k, n: min };
            work.charge(cut.q.paths())?;
            let mut audit = super::select::ServiceEvidence { minimum_lots: min, ..Default::default() };
            let profile = cut.q.service_profile(s,leg,cap,cut.e,reservation[s],&mut audit);
            if let Some(o) = &mut evidence.opening { o.service[s][k] = Some(audit); }
            let Some((max_service, profile)) = profile else {
                stats.uncovered += 1;
                continue;
            };
            // An inventory-reducing order can join the queue in H and
            // first execute during R. Its H forecast remains zero. Reprice
            // the actual rank, survivor and capital before admission.
            if max_service == 0 {
                stats.uncovered += 1;
                evidence.no_service_by_side[s] += 1;
                result.coverage.no_service += 1;
                continue;
            }
            // Include possible carried service after H in the fresh size cap.
            // Amendments must still consider the outstanding generation.
            let mut refine_cap = if cut.old[s].is_none() {
                // One lot beyond saturation distinguishes full execution
                // from a survivor which can retain priority after H.
                cap.min(max_service.saturating_add(1).max(min))
            } else {
                cap
            };
            if profile.renewable && cut.old[s].is_none() {
                refine_cap = refine_cap.max(c.inventory_lots.saturating_abs().min(cap));
            }
            // The lattice has no proposed price. Resolve its upper edge
            // with the writer's exact same-price standalone obligation:
            // higher residuals cannot release old principal, reduce exit
            // liability or recover prepaid credit. Never infer a capacity
            // from contingent stress, a missing proof or an unrelated gate.
            let unchanged_n = cut.old[s].filter(|old| old.k == k).map(|old| old.n);
            let mut upper = refine_cap;
            let mut lower = min - 1;
            let mut probe_n = upper;
            while lower < upper {
                if unchanged_n == Some(probe_n) { break; }
                let probe = build(single(s, Move::post(Leg { k, n: probe_n })), s)?;
                let before = work.refusals();
                match legal(&probe, work) {
                    Ok(Some(_)) => lower = probe_n,
                    Err(why) if work.refused_since(before) => return Err(why),
                    Err(why) if why == "reachable prefix exceeds equity"
                        || why.starts_with("incremental obligation exceeds available margin (") => {
                        upper = probe_n - 1;
                    }
                    _ => break,
                }
                probe_n = upper - (upper - lower) / 2;
            }
            if upper < refine_cap {
                evidence.price_capacity_reduced[s] += 1;
                if upper < min {
                    stats.no_legal_quantity += 1;
                    continue;
                }
                refine_cap = upper;
            }
            prices[s].push(leg);
            if profile.bytes() != 0 { work.reserve(profile.bytes())?; }
            endpoints[s][k] = profile.max_hold;
            work.charge(cut.q.paths())?;
            targets[s][k] = profile.target(min,cut.e);
            // One more legal same-price quote after complete service.
            // This is a proposal on this cut, not a promise about future
            // margin or a reduction of the allowed position limit.
            let refill = cap.checked_sub(min).filter(|&n| n > min && n < refine_cap);
            limits[s][k] = Some((leg, refine_cap, refill));
        }
    }
    // The best identified executable edge sets each side's spread and size.
    // Stable ties preserve reservation proximity. Unknown support can still
    // enter the full bounded comparison, never as a measured zero.
    for s in 0..2 {
        prioritize_edge(&mut prices[s], &targets[s]);
    }
    let target_size = |s: usize, l: Leg, cap: i64| {
        targets[s][l.k].map_or(l.n, |v| v.1.clamp(l.n, cap))
    };
    result.coverage.reference_lots = (0..2).filter_map(|s| {
        let l = *prices[s].first()?;
        Some(target_size(s,l,limits[s][l.k]?.1))
    }).max().unwrap_or_default();
    let resting = cut.old;
    let unchanged = |s: usize, l: Leg| resting[s].is_some_and(|o| o.k == l.k && o.n == l.n);
    let cancels = std::mem::take(&mut candidates);
    // Visit inventory-adjusted sizes before the legal floors.
    for at_target in [true, false] {
        for idx in 0..prices[0].len().max(prices[1].len()) {
            for s in order {
                let Some(&leg) = prices[s].get(idx) else {
                    continue;
                };
                let cap = limits[s][leg.k].ok_or("missing price quantity bounds")?.1;
                let target = target_size(s, leg, cap);
                let n = if at_target { target } else { leg.n };
                if !at_target && target == n {
                    continue;
                }
                let l = Leg { n, ..leg };
                if !unchanged(s, l) {
                    candidates.push(single(s, Move::post(l)));
                }
            }
        }
    }
    // One-sided perturbations of the leading pair, plus the native
    // touch pair. Reuse this same ordered domain for seeds and sizing.
    let mut pairs = Vec::new();
    if let (Some(&bid), Some(&ask)) = (prices[0].first(), prices[1].first()) {
        let mut add = |i: usize, j: usize, x: Leg, y: Leg| {
            if b.px(0,x.k) >= b.px(1,y.k) {
                result.coverage.pair_crossed += 1;
            } else {
                pairs.push(((i+j, [i,j][order[0]]), [x,y]));
            }
        };
        for (i, &x) in prices[0].iter().enumerate() { add(i,0,x,ask); }
        for (j, &y) in prices[1].iter().enumerate().skip(1) { add(0,j,bid,y); }
        let touch = [0,1].map(|s| prices[s].iter().position(|l| b.px(s,l.k) == b.price[s]));
        if let [Some(i),Some(j)] = touch && i != 0 && j != 0 {
            add(i,j,prices[0][i],prices[1][j]);
        }
        pairs.sort_unstable_by_key(|p| p.0);
    }
    // Existing size remains reserved through an amend. Only a growth
    // consumes additional lots. A simultaneous bid and ask cannot be
    // a pure unwind, so gross is a lower bound on reserved principal.
    let fits_joint = |lots: [i64; 2]| {
        let extra = [0, 1].map(|s| lots[s].saturating_sub(resting[s].map_or(0, |l| l.n)).max(0));
        c.joint_extra_lots.is_none_or(|cap| i128::from(extra[0]) + i128::from(extra[1]) <= i128::from(cap))
    };
    let mut seeds = Vec::new();
    let mut prefix = 0;
    {
        for at_target in [true, false] {
            let leg = |s: usize, l: Leg| {
                let cap = limits[s][l.k]?.1;
                let n = if at_target { target_size(s, l, cap) } else { l.n };
                let next = Leg { n, ..l };
                (!unchanged(s, next)).then_some(next)
            };
            if let Some((x,y)) = pairs.iter().find_map(|&(_, [bid,ask])| {
                Some((leg(0,bid)?, leg(1,ask)?))
            }) {
                let mut legs = [x, y];
                if !fits_joint([x.n, y.n]) {
                    evidence.joint_principal_excluded += 1;
                    let lo = [0, 1].map(|s| limits[s][legs[s].k].unwrap().0.n);
                    let Some(point) = funded_size(lo, [x.n, y.n], |lots| {
                        work.charge(1)?;
                        Ok(Some(fits_joint(lots)))
                    })? else { continue };
                    for s in 0..2 { legs[s].n = point[s]; }
                    if (0..2).any(|s| unchanged(s, legs[s])) { continue; }
                    evidence.margin_proposals += 1;
                }
                let pair = legs.map(|l| Some(Move::post(l)));
                if !seeds.contains(&pair) {
                    // Evaluate a seed's standalone plans once, before the
                    // joint proposal, promoting each from refinement if needed.
                    for side in order {
                        let one = single(side, pair[side].unwrap());
                        if candidates[..prefix].contains(&one) { continue; }
                        if let Some(i) = candidates.iter().position(|p| p == &one) {
                            candidates.remove(i);
                        }
                        candidates.insert(prefix,one);
                        prefix += 1;
                    }
                    candidates.insert(prefix,pair);
                    prefix += 1;
                    seeds.push(pair);
                }
            }
        }
    }
    // Reprice only same-session coordinates still inside today's domain.
    // An unchanged target consumes neither an amend nor a new FIFO position.
    let warm = [0, 1].map(|s| {
        let (px, n) = c.previous_quotes[s]?;
        let &leg = prices[s].iter().find(|l| b.px(s, l.k) == px)?;
        let cap = limits[s][leg.k]?.1;
        let next = Leg { n, ..leg };
        (n >= leg.n && n <= cap && !unchanged(s, next)).then_some(Move::post(next))
    });
    if warm != [None; 2] {
        evidence.warm_start = true;
        if let [Some(x), Some(y)] = warm && !candidates.contains(&warm) {
            for (s, m) in [(0,x), (1,y)] {
                let one = single(s,m);
                if !candidates[..prefix].contains(&one) {
                    if let Some(i) = candidates.iter().position(|p| p == &one) { candidates.remove(i); }
                    candidates.insert(prefix, one);
                    prefix += 1;
                }
            }
        }
        if !candidates.contains(&warm) {
            candidates.insert(prefix, warm);
            if warm.iter().all(Option::is_some) { seeds.push(warm); }
        }
    }
    evidence.joint_prices = prices.each_ref().map(|v| v.len() as u64);
    let mut visited_sizes: Vec<Vec<[i64; 2]>> = vec![Vec::new(); pairs.len()];
    for &(_, legs) in &pairs {
        let plan = legs.map(|l| Some(Move::post(l)));
        if !(0..2).any(|s| unchanged(s, legs[s])) {
            if !seeds.contains(&plan) {
                candidates.push(plan);
                seeds.push(plan);
            }
        }
    }
    prioritize_inherited_queue(&mut candidates, c.inventory_lots, resting);
    let promoted_cover = promote_cover(&mut candidates,c.inventory_lots,resting,&prices,&limits);
    result.coverage.pairs = seeds.len() as u64;
    candidates.extend(cancels);
    // Bounded diagnostic prefix. The optimizer may visit more rows.
    const TRACE_ROWS: usize = 2 * (7 * GRID + 1) + (GRID + 1) * (GRID + 1) + 12;
    let mut trace = [([0_i64; 5], None::<[i64; 2]>); TRACE_ROWS];
    let mut traced = 0;
    let mut rejected_index = None;
    result.coverage.plans = 1;
    result.coverage.valued = 1;
    let mut seen = [[false; GRID]; 2];
    let mut best_objective = (0., 0.);
    let mut economic_objective = (0., 0.);
    let mut winning = None;
    // Each price pair owns a size optimum. Indices remain stable when
    // pairs are sorted by the joint seed value.
    let mut centers = [[None::<[i64; 2]>; GRID]; GRID];
    let mut joint_rank = [[f64::NEG_INFINITY; GRID]; GRID];
    let mut priced_rate = [f64::NEG_INFINITY; TRACE_ROWS];
    // Only cache successful legal prefix checks within this immutable cut.
    let mut prefix_checks = [Vec::new(), Vec::new()];
    // For a fixed cut, side and Move identify the same standalone command
    // (including its generation and ID) in either dispatch order. Never
    // turn a pricing failure or a work refusal into an illegal prefix.
    #[derive(Clone, Copy)]
    enum Standalone {
        Unchecked,
        Rejected,
        Admitted,
        Deferred(bool, f64),
        Priced(bool, f64),
    }
    let mut singles: [Vec<(Move, Standalone)>; 2] = [Vec::new(), Vec::new()];
    let mut volume: f64 = 0.;
    let mut inventory_time = None::<f64>;
    let mut capacity = [[None; 4]; 3];
    let mut rank = [[f64::NEG_INFINITY; GRID]; 2];
    let mut best_rejected = f64::NEG_INFINITY;
    result.coverage.visited = 1;
    let mut knot_count = [0; 2];
    // Modal positions are shared proposal inputs. The actual scorer
    // integrates the complete rank law on every price and size.
    let modal = [0, 1].map(|s| cut.old[s].and_then(|l| cut.queue[s].modal().map(|z| (l,z))));
    // These proofs and delivery probabilities depend on the frozen cut,
    // never on the candidate quantity or the sibling's dispatch order.
    let mut pending_law = [None; 2];
    let mut no_hold = [false; 2];
    for pending in &c.pending {
        let s = usize::from(pending.side < 0);
        if pending.waiting || !evidence.pending_dependency[s] { continue; }
        let op = if pending.post.is_some() { 0 } else if pending.amend.is_some() { 2 } else { 1 };
        let share = m.execution.confirmation_latency.as_ref().and_then(|law| {
            let basis = &law.basis[op];
            let sent = pending.sent_ns?;
            if pending.booked_filled_lots != 0 || sent > c.now_ns
                || basis.rejection_source != super::model::ShareSource::OwnAnswers { return None; }
            let origin = if basis.local_samples == 0 { sent } else { pending.decision_ns };
            let age = c.now_ns.checked_sub(origin)? as f64 * 1e-9;
            law.unanswered_rejection(op, age)
        });
        pending_law[s] = Some((op, share));
        if !cut.queue[s].post_envelope && let Some(old) = cut.old[s] {
            work.charge(cut.q.paths())?;
            let price = b.px(s, old.k);
            no_hold[s] = cut.q.no_hold_service(s, price)
                && pending.amend.is_none_or(|(px,_)| px == price || cut.q.no_hold_service(s, px));
        }
    }
    // The pending generation and its possible replacement are properties
    // of the cut. A release-independent candidate never consumes this proof.
    let conditional_book = evidence.conditional_book;
    let pending_dependency = evidence.pending_dependency;
    let has_pending = conditional_book || pending_dependency.contains(&true);
    let mut dependency = None;
    let resolve_dependency = |cut: &Cut| {
        if conditional_book { return Err("Unknown: conditional book evidence"); }
        let mut live = c.pending.iter().filter(|p|
            !p.waiting && pending_dependency[usize::from(p.side < 0)]);
        let pending = live.next().ok_or("Unknown: conditional book evidence")?;
        if live.next().is_some() { return Err("Unknown: no independently writable side"); }
        let s = usize::from(pending.side < 0);
        let old = cut.old[s].ok_or("Unknown: pending generation")?;
        let successor = match pending.amend {
            Some((px, total)) if total > pending.booked_filled_lots => {
                let n = total.saturating_sub(pending.booked_filled_lots);
                let k = if px == b.px(s, old.k) { old.k } else {
                    cut.q.supported_anchor(s, px).ok_or("Unknown: pending successor anchor")?
                };
                Some(Leg { k, n })
            }
            _ => None,
        };
        Ok((s, pending.booked_filled_lots, old, successor))
    };
    let envelope_only_when_dependent = pending_law.iter().flatten()
        .any(|&(op, share)| op == 0 || share == Some(0.));
    let end = 2 + pairs.len();
    use super::surface::prospect::{Intent, CLASSES};
    let opening_cut = cut.e.inventory == 0 && cut.old == [None, None] && surface.origin_at(b.at);
    let mut prospect = None::<((f64, f64), Intent)>;
    'search: for phase in 0.. {
        if phase == 1 {
            // Order refinements by full joint floor/seed value. Unpriced
            // pairs remain in the domain even when both marginals lose.
            pairs.sort_by(|(_, a), (_, b)| joint_rank[b[0].k][b[1].k]
                .total_cmp(&joint_rank[a[0].k][a[1].k]));
            for (i, (_, legs)) in pairs.iter().enumerate() {
                visited_sizes[i].clear();
                visited_sizes[i].push(legs.map(|l| l.n));
            }
            for s in order {
                prices[s].sort_by(|x, y| rank[s][y.k].total_cmp(&rank[s][x.k]));
                for &leg in &prices[s] {
                    let k = leg.k;
                    let (_, cap, refill) = limits[s][k].unwrap();
                    let reducing =
                        (s == 1 && c.inventory_lots > 0) || (s == 0 && c.inventory_lots < 0);
                    // A first-lot mark cannot bound later lots: service
                    // selects a different path mixture at each size.
                    if cap == leg.n {
                        continue;
                    }
                    let mut sizes = vec![endpoints[s][k]];
                    if let Some(old) = cut.old[s] {
                        sizes.push(old.n);
                    }
                    if reducing {
                        sizes.push(c.inventory_lots.saturating_abs());
                    }
                    sizes.extend(refill);
                    sizes.push(cap);
                    sizes.sort_unstable();
                    sizes.dedup();
                    for n in sizes {
                        if n <= leg.n || n > cap || n == target_size(s, leg, cap) {
                            continue;
                        }
                        let l = Leg { n, ..leg };
                        if promoted_cover != Some((s,l)) && !unchanged(s, l) && warm[s] != Some(Move::post(l)) && !seeds.iter().any(|pair| pair[s] == Some(Move::post(l))) {
                            candidates.push(single(s, Move::post(l)));
                        }
                    }
                }
            }
        }
        // Freeze the independent breakpoints. Standalone checks generated
        // later by one price pair must not expand another pair recursively.
        if phase == 2 { knot_count = singles.each_ref().map(|v| v.len()); }
        if (2..end).contains(&phase) {
            let i = phase - 2;
            let (_, min) = pairs[i];
            let lo = min.map(|l| l.n);
            let hi = [0, 1].map(|s| limits[s][min[s].k].unwrap().1);
            if lo == hi { continue; }
            if let Err(reason) = charge_refinement(work, result, cut.q.paths()) {
                if result.stopped_positive { break 'search; }
                return Err(reason);
            }
            // Curvature is a proposal only. All comparisons use the full
            // outcome mixture and matched Keep, including opposite fills.
            let before = work.refusals();
            let mut sizes = match cut.q.joint_sizes(min, hi, modal, cut.e,work) {
                Ok(sizes)=>sizes,
                Err(reason)=>{
                    if reason=="Unknown: conditional execution deadline" {work.refuse(super::inventory::ResourceRefusal::Work);}
                    if result.choice.is_some() && work.refusals().since(before)==Some(super::inventory::ResourceRefusal::Work) {
                        work.recovered();
                        result.stopped_positive=true;
                        break 'search;
                    }
                    return Err(reason.into());
                }
            };
            evidence.price_pairs_refined += 1;
            sizes.push([0, 1].map(|s| target_size(s, min[s], hi[s])));
            // Use the writer's actual obligations overlay. In particular
            // an Amend does not release the old order's principal and a
            // sibling is not interchangeable with a frozen reservation.
            let prior = work.refusals();
            let funded = funded_size(lo,hi,|lots| {
                let pair = [0,1].map(|s| {
                    let leg = Leg { n: lots[s], ..min[s] };
                    (!unchanged(s,leg)).then(|| Move::post(leg))
                });
                if pair == [None,None] { return Ok(None); }
                let probe = build(pair, order[0])?;
                match legal(&probe,work) {
                    Ok(Some(_)) => Ok(Some(true)),
                    Ok(None) => Ok(None),
                    Err(why) if work.refused_since(prior) => Err(why),
                    Err(why) => Ok(funding_refusal(&why).then_some(false)),
                }
            });
            match funded {
                Ok(Some(point)) => {
                    // The joint funding boundary can be tighter than
                    // either independent cap. Compare the adjacent refill
                    // opportunities on each side and together. These are
                    // proposals only; no residual amount is mandated.
                    let refill = [0,1].map(|s| point[s].saturating_sub(lo[s]).max(lo[s]));
                    if refill != point {
                        sizes.push(refill);
                        for s in order {
                            let mut one = point;
                            one[s] = refill[s];
                            sizes.push(one);
                        }
                    }
                    sizes.push(point);
                    evidence.margin_proposals += 1;
                }
                Ok(None) => {}
                Err(_) if result.choice.is_some() && work.refusals().since(prior)
                    == Some(super::inventory::ResourceRefusal::Work) => {
                    work.recovered();
                    result.stopped_positive = true;
                    break 'search;
                }
                Err(why) => return Err(why),
            }
            // Include a joint interior point even when the independent
            // breakpoints were not priced or coincide with a seed.
            let refill = [0,1].map(|s| limits[s][min[s].k].unwrap().2.unwrap_or(hi[s]));
            if refill != hi { sizes.push(refill); }
            sizes.push(hi);
            // Project service knots onto q + bid - ask = 0, clipped to
            // both legal intervals. Include both ends of each size axis.
            for s in order {
                let knots = singles[s][..knot_count[s]].iter().filter_map(|(m, _)| m.new)
                    .filter(|l| l.k == min[s].k).map(|l| l.n);
                for n in [lo[s], hi[s]].into_iter().chain(knots) {
                    let mut v = lo;
                    v[s] = n;
                    sizes.push(v);
                    let reverse = if s == 0 { n.saturating_add(c.inventory_lots) }
                        else { n.saturating_sub(c.inventory_lots) };
                    v[1-s] = reverse.clamp(lo[1-s], hi[1-s]);
                    sizes.push(v);
                }
            }
            for lots in sizes {
                if visited_sizes[i].contains(&lots) { continue; }
                let legs = [0, 1].map(|s| Leg { n: lots[s], ..min[s] });
                if (0..2).any(|s| !(lo[s]..=hi[s]).contains(&lots[s]) || unchanged(s, legs[s])) {
                    continue;
                }
                let plan = legs.map(|l| Some(Move::post(l)));
                if !seeds.contains(&plan) {
                    visited_sizes[i].push(lots);
                    candidates.push(plan);
                }
            }
            result.coverage.pairs += candidates.len() as u64;
        }
        // One bounded lattice stencil per priced pair, after every pair
        // has had its continuous and service-knot proposals. Stream one
        // stencil at a time. Never walk the lot axis up to the capital cap.
        if phase >= end {
            let i = phase - end;
            if i > 0 && i >= pairs.len() { break; }
            if let Some(&(_, legs)) = pairs.get(i)
                && let Some(center) = centers[legs[0].k][legs[1].k]
            {
                if let Err(reason) = charge_refinement(work, result, 1) {
                    if result.stopped_positive { break 'search; }
                    return Err(reason);
                }
                let hi = [0,1].map(|s| limits[s][legs[s].k].unwrap().1);
                for lots in lattice_neighbors(center, legs.map(|l| l.n), hi) {
                    if visited_sizes[i].contains(&lots) { continue; }
                    let next = [0,1].map(|s| Leg { n: lots[s], ..legs[s] });
                    if (0..2).any(|s| unchanged(s, next[s])) { continue; }
                    let plan = next.map(|l| Some(Move::post(l)));
                    if !seeds.contains(&plan) { candidates.push(plan); }
                }
                result.coverage.pairs += candidates.len() as u64;
            }
        }
        if phase == end {
            let previous = candidates.len();
            // Include mixed cancel/quote decisions without requiring either
            // standalone action to make money.
            for s in order {
                if let Some(&(cancel, _)) = singles[s].iter().find(|(m, _)| m.new.is_none()) {
                    for &(other, _) in &singles[1-s] {
                        if s == 1 && other.new.is_none() { continue; }
                        let mut plan = single(s, cancel);
                        plan[1-s] = Some(other);
                        if !candidates.contains(&plan) { candidates.push(plan); }
                    }
                }
            }
            result.coverage.pairs += (candidates.len() - previous) as u64;
        }
        // Apply the same necessary bound to warm starts, refinements
        // and neighbors. Neither single-side moves nor cancels are gated.
        candidates.retain(|a| {
            let [Some(x), Some(y)] = a.map(|m| m.and_then(|v| v.new)) else { return true };
            if fits_joint([x.n, y.n]) { return true; }
            evidence.joint_principal_excluded += 1;
            result.coverage.pairs = result.coverage.pairs.saturating_sub(1);
            false
        });
        // The writer always prioritizes a cancel over a risk-increasing
        // command. Only same-priority peers have two executable orders.
        let dispatch = |a: &Proposal| match *a {
            [Some(b), Some(s)] if b.new.is_none() != s.new.is_none() =>
                ([usize::from(s.new.is_none()),0],1),
            [Some(_),Some(_)] => (order,2),
            _ => (order,1),
        };
        let ordered = candidates.iter().filter(|a| dispatch(a).1 == 2).count() as u64;
        result.coverage.plans += candidates.len() as u64 + ordered;
        result.coverage.pairs += ordered;
        'candidate: for ([bid,ask],first) in candidates.drain(..).flat_map(|a| {
            let (sides,n) = dispatch(&a);
            sides.into_iter().take(n).map(move |first| (a,first))
        }) {
            cut.first = first;
            if result.choice.is_some()
                && (work.remaining() == 0
                    || work.time_left().is_some_and(|t| {
                        (result.coverage.pairs_valued > 0 || bid.is_none() || ask.is_none()) && t <= work.elapsed()
                            / u32::try_from(result.coverage.visited).unwrap_or(u32::MAX)
                    }))
            {
                result.stopped_positive = true;
                break 'search;
            }
            result.coverage.visited += 1;

            let a = [bid, ask];
            let [[bk, bn], [ak, an]] = a.map(|leg| match leg {
                None => [-1, 0],
                Some(m) => m.new.map_or([0, 0], |l| [l.k as i64 + 1, l.n]),
            });
            let index = traced;
            let mut discard = ([0; 5], None);
            let row = trace.get_mut(index).unwrap_or(&mut discard);
            row.0 = [bk, bn, ak, an, 0];
            traced += 1;
            // Cache standalone results, including missing and inadmissible plans.
            let single = (bid.is_some() != ask.is_some()).then(|| {
                let s = usize::from(bid.is_none());
                singles[s].push((a[s].unwrap(), Standalone::Unchecked));
                s
            });
            if a.iter().enumerate().any(|(s, leg)| match leg {
                None => false,
                Some(m) if m.new.is_none() => !c.cancel_allowed,
                Some(_) => working[s].is_some() && !c.amend_allowed,
            }) {
                row.0[4] = 1;
                if let Some(s) = single {
                    evidence.single_illegal[s] += 1;
                    singles[s].last_mut().unwrap().1 = Standalone::Rejected;
                }
                result.coverage.mandate_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            let before = work.refusals();
            // A later candidate cannot invalidate a fully priced and admitted
            // plan. Only a work stop is recoverable here. Allocation failures
            // still abort; the commit and dispatch deadlines remain independent.
            let finish = |work: &mut dyn SolverWork, result: &mut Selection| {
                if result.choice.is_some()
                    && work.refusals().since(before)
                        == Some(super::inventory::ResourceRefusal::Work)
                {
                    work.recovered();
                    result.stopped_positive = true;
                    result.coverage.visited -= 1;
                    true
                } else {
                    false
                }
            };
            // Only a locked sibling excludes any joint use of this
            // standalone result. Pending-command bounds and standalone
            // legs of joint plans always require a complete valuation.
            let reject_by_rank = single.is_some_and(|s| evidence.locked_side[1-s]
                && cut.queue[1-s].range_count > 1)
                && !has_pending;
            let invariant = !has_pending || !conditional_book && (0..2).all(|s| {
                if !evidence.pending_dependency[s] { return true; }
                let reverse = cut.old[1-s].map_or(0, |v| v.n)
                    .max(a[1-s].and_then(|m| m.new).map_or(0, |v| v.n));
                let aligned = if s == 0 { c.inventory_lots } else { c.inventory_lots.saturating_neg() };
                no_hold[s] && aligned >= reverse
            });
            // A pending Post has no predecessor. A Cancel/Amend still
            // requires predecessor ranks unless rejection has zero mass.
            let envelope_only = !invariant && envelope_only_when_dependent;
            let ranked = if envelope_only { None } else { Some(match cut.score_candidate(a, work, reject_by_rank) {
                Ok(Some(v)) => v,
                Ok(None) => {
                    row.0[4] = 19;
                    if let Some(s) = single { evidence.single_nonpositive[s] += 1; }
                    result.coverage.nonpositive_gain += 1;
                    continue;
                }
                Err(reason) => {
                    if finish(work, result) {
                        break 'search;
                    }
                    if work.refused_since(before) {
                        return Err(reason);
                    }
                    if let Some(s) = single { evidence.single_unknown[s] += 1; }
                    for (s, leg) in a.into_iter().enumerate() {
                        let Some(leg) = leg else { continue };
                        let op = if leg.new.is_none() { 1 } else if cut.old[s].is_some() { 2 } else { 0 };
                        if evidence.timing_missing[op] || evidence.outcome_missing[op] {
                            evidence.operation_missing[op] += 1;
                        }
                    }
                    result.model_unidentified = true;
                    if reason == "Unknown: terminal depth" {
                        row.0[4] = 5;
                        evidence.exit_uncovered += 1;
                        result.coverage.terminal_unavailable += 1;
                    } else {
                        row.0[4] = match reason.as_str() {
                            "Unknown: operation has no response clock" => 12,
                            "Unknown: command rejection share" => 13,
                            "Unknown: amendment termination share" => 14,
                            "Unknown: entry queue coverage" => 15,
                            "Unknown: invalid terminal price" => {
                                evidence.invalid_terminal_price += 1;
                                16
                            }
                            "Unknown: reverse queue coverage" => {
                                evidence.reverse_queue_missing += 1;
                                17
                            }
                            _ => 6,
                        };
                        result.coverage.score_unavailable += 1;
                    }
                    result.omitted_count += 1;
                    if result.omitted.is_empty() {
                        result.omitted.push((build(a, first)?, reason))
                    }
                    continue;
                }
            }) };
            let mut priced = ranked;
            if has_pending {
                // A change confined to release cannot affect the comparison
                // when neither Keep nor any outcome needs that release side.
                if invariant {
                    evidence.pending_invariant += 1;
                } else {
                    // A locally waiting child is locked and funded but
                    // has no exchange service. Only a live dependency
                    // requires conditional outcome integration.
                    let bounds = (|| -> Result<Interval> {
                        let (s, booked, old, successor) = (*dependency.get_or_insert_with(|| resolve_dependency(&cut)))?;
                        if a[s].is_some() { return Err("Unknown: no independently writable side".into()); }
                        let side = 1-s;
                        let change = a[side].ok_or("Unknown: missing sibling action")?;
                        let incumbent = cut.old[side];
                        let kind = if change.new.is_none() { 1 } else if incumbent.is_some() { 2 } else { 0 };
                        let (reject,terminate) = cut.outcomes[kind];
                        let reject = reject.ok_or("Unknown: sibling rejection probability")?;
                        let stop = if kind == 2 { terminate.ok_or("Unknown: sibling termination probability")? } else { 0. };
                        if !(0.0..=1.).contains(&reject) || !(0.0..=1.-reject).contains(&stop) {
                            return Err("Unknown: sibling command law".into());
                        }
                        let mut conditional = |generation: Leg, next: Option<Leg>| -> Result<Interval> {
                            let mut integrated = None::<Interval>;
                            for (rank,weight) in cut.queue[side].iter() {
                                if weight == 0. { continue; }
                                let mut envelope = |mut sibling: Move| -> Result<Interval> {
                                    sibling.old = incumbent.map(|leg|(leg,rank));
                                    let mut bound = cut.q.pending_action_bounds(s,generation,next,sibling,
                                        cut.e,cut.tilt,cut.placement_shift[side],work)?;
                                    if let Some(new) = next && new != generation {
                                        bound = bound.hull(cut.q.pending_action_bounds(s,new,None,sibling,
                                            cut.e,cut.tilt,cut.placement_shift[side],work)?);
                                    }
                                    Ok(bound)
                                };
                                let keep = if incumbent.is_some() { envelope(Move::default())? }
                                    else { Interval::point(0.) };
                                // A rejection leaves both actions identical.
                                let mut gain = Interval::point(0.);
                                if reject + stop < 1. {
                                    gain = envelope(change)?.sub(keep)?.scale(1.-reject-stop)?;
                                }
                                if stop > 0. {
                                    let terminal = Move { change:true, termination:true, ..Default::default() };
                                    gain = gain.add(envelope(terminal)?.sub(keep)?.scale(stop)?)?;
                                }
                                integrated = Some(if cut.robust_fifo[side] {
                                    integrated.map_or(gain,|prior| prior.hull(gain))
                                } else {
                                    integrated.unwrap_or(Interval::point(0.)).add(gain.scale(weight)?)?
                                });
                            }
                            integrated.ok_or_else(|| "Unknown: sibling rank support".into())
                        };
                        let applied = conditional(old,successor)?;
                        let (op, share) = pending_law[s].ok_or("Unknown: pending law missing")?;
                        // A rejected Post never occupied the queue. A rejected
                        // Cancel/Amend retains the original rank law, already
                        // integrated in score. Termination and partial service
                        // remain inside the non-rejection envelope.
                        if op == 0 {
                            post_mixture(applied, booked, share,
                                || conditional(Leg { n: 0, ..old },None))
                        } else {
                            if share == Some(0.) { return Ok(applied); }
                            let (rejected,_)=ranked.ok_or("Unknown: missing predecessor rank law")?;
                            pending_mixture(applied,rejected,share)
                        }
                    })();
                    if bounds.as_ref().is_err_and(|why| why == "Unknown: conditional execution deadline")
                        && !work.refused_since(before) {
                        work.refuse(super::inventory::ResourceRefusal::Work);
                    }
                    if work.refused_since(before) {
                        if finish(work, result) { break 'search; }
                        return Err("Unknown: pending branch work".into());
                    }
                    if let Ok(range) = bounds && range.lower > 0. {
                        let mut moments = Score::default();
                        // A pending fill can alter the capital path as well
                        // as cash. Bound all inventory between the two
                        // one-sided extremes over H and both release spans.
                        let value = range.lower;
                        let remaining = [0, 1].map(|s| cut.old[s].map_or(0, |x| x.n)
                            .max(cut.q.pending_amend_remaining[s])
                            .max(a[s].and_then(|x| x.new).map_or(0, |x| x.n)) as f64);
                        let held = cut.e.inventory as f64;
                        let reserved = super::surface::capital_lots(held, remaining);
                        let extreme = (held + remaining[0]).max(remaining[1] - held);
                        let [_,h,release] = evidence.clocks_ns.ok_or("Unknown: pending capital clocks")?;
                        let spans = if evidence.renewal_paths > 0 { 2. } else { 1. };
                        // A surviving reverse order can overshoot flat
                        // during R. Its reachable endpoints are a subset
                        // of the original endpoints. Renewal is reducing.
                        let lot_ns = (h as f64 + release as f64) * reserved
                            + (spans - 1.) * release as f64 * extreme;
                        let upper = (h as f64 + cut.capital_share * lot_ns) * 1e-9;
                        moments.rate = (upper.is_finite() && upper > 0.)
                            .then(|| value/upper).filter(|v| v.is_finite());
                        moments.unobserved_service = [true;2];
                        moments.bounded = true;
                        moments.arithmetic = Some(range);
                        moments.gain = value;
                        priced=Some((range,moments));
                        evidence.pending_robust += 1;
                    } else {
                        evidence.pending_deferred += 1;
                        row.0[4] = 18;
                        result.coverage.refused += 1;
                        continue;
                    }
                }
            }
            let (score,moments)=priced.ok_or("Unknown: missing conditional value")?;
            let value=moments.gain;
            // A conditional comparison must be complete before publishing
            // an economic target, even when no command can be admitted.
            evidence.economic_valued += 1;
            evidence.all_priced.observe(&moments, cut.e.tick);
            // Rank utility per capital-adjusted second, with raw utility
            // only as a tie-break. Risk and execution costs are in gain.
            // capital_rate, the FIFO minimum and the pending bound each
            // publish only finite rates. Missing remains unresolved.
            let Some(rate) = moments.rate else {
                result.numerical_unresolved = true;
                result.coverage.refused += 1;
                row.0[4] = 8;
                continue;
            };
            let objective = (rate, value);
            // arithmetic_bounds encloses gain, including conservative FIFO.
            // Pending envelopes use the lower endpoint itself. Keep the rate
            // check because a positive gain can underflow on division.
            let estimated = score.lower > 0. && rate > 0.;
            // The estimate is the maximum of a search over a few overlapping
            // windows. Freeze the best single opening Post of an origin cut
            // before its class is consulted, so the record measures the
            // estimate itself and can reopen a class which is not trading.
            if estimated && opening_cut && let Some(s) = single
                && let Some(leg) = a[s].and_then(|m| m.new) && leg.k < CLASSES
                && prospect.is_none_or(|(best, _)| objective > best)
                && let Some(gain_pico) = fixed(value)
            {
                prospect = Some((objective, Intent { at: b.at, side: s as u8, slot: leg.k as u8,
                    lots: leg.n, gain_pico }));
            }
            // A Post which can increase the absolute position needs the
            // prospective record of its price class. Reductions, Cancels
            // and Keep stand on the estimate alone.
            let qualified = a.iter().enumerate().all(|(s, m)| {
                let Some(leg) = m.and_then(|m| m.new) else { return true };
                let held = if s == 0 { -cut.e.inventory } else { cut.e.inventory };
                if leg.n <= held { return true; }
                (0..CLASSES).find(|&j| b.px(s, j) == b.px(s, leg.k))
                    .is_some_and(|class| surface.qualified(class))
            });
            evidence.unqualified += u64::from(estimated && !qualified);
            let improves = estimated && qualified;
            let turnover = if moments.bounded { 0. } else { moments.maker_notional };
            let duration = (!moments.unobserved_service.contains(&true)
                && moments.inventory_lot_seconds.is_finite()).then_some(moments.inventory_lot_seconds);
            let wins = improves && (objective > best_objective
                || (objective == best_objective
                    && (duration.zip(inventory_time).is_some_and(|(t,prev)| t < prev)
                        || (duration == inventory_time
                            && c.volume_rate.is_some_and(|v| v > 0.)
                            && volume.is_finite() && turnover.is_finite() && turnover > volume))));
            let unresolved = score.lower <= 0. && score.upper > 0.;
            // Phase zero orders the single-price search. A legal pair can
            // still move its lattice center until the stencil is generated.
            // Unresolved rows and the first legal alternative affect LiveStatus.
            let steers_search = match a.map(|m| m.and_then(|v| v.new)) {
                [Some(x), Some(y)] => phase < end && rate > joint_rank[x.k][y.k],
                _ => single.is_some_and(|s| phase == 0 && a[s].and_then(|m| m.new)
                    .is_some_and(|l| l.k < GRID && rate > rank[s][l.k])),
            };
            let trace_value = || if moments.bounded { None } else {
                fixed(moments.net_cash).zip(fixed(value)).map(|(cash, gain)| [cash, gain])
            };
            let economic_best = improves && objective > economic_objective;
            if !wins && !economic_best && !unresolved && !steers_search && result.valued_count > 1 {
                if let Some(s) = single {
                    // Pricing survives pruning. A later pair must still prove
                    // the prefix legal before using its standalone evidence.
                    singles[s].last_mut().unwrap().1 = Standalone::Deferred(improves, value);
                }
                row.0[4] = 20; // priced, admission not required
                row.1 = trace_value();
                continue;
            }
            // Allocate commands only for a retained target or an actual
            // admission. Pruned standalone moves remain available by value.
            let candidate = build(a, first)?;
            if economic_best {
                economic_objective = objective;
                result.economic = Some(candidate.clone());
                evidence.economic_gain_pico = fixed(value);
            }
            // Admission is downstream of pricing. A refused intention
            // cannot displace an already authorized single-side action.
            if !quota_admits(c, &candidate.plan, &mut capacity)? {
                row.0[4] = 2;
                if let Some(s) = single {
                    evidence.single_illegal[s] += 1;
                    singles[s].last_mut().unwrap().1 = Standalone::Rejected;
                }
                result.coverage.quota_refused += 1;
                result.coverage.refused += 1;
                continue;
            }
            // A known illegal prefix rules out both dispatch orders before
            // any combined margin calculation. Never infer this from price.
            let mut prior_index = [None; 2];
            if let [Some(left), Some(right)] = a {
                for (s, leg) in [left, right].into_iter().enumerate() {
                    let Some(i) = singles[s].iter().position(|(p, _)| *p == leg) else { continue };
                    if matches!(singles[s][i].1, Standalone::Rejected) {
                        evidence.pair_blocked[s] += 1;
                        row.0[4] = 4;
                        result.coverage.unsafe_pair += 1;
                        result.coverage.refused += 1;
                        continue 'candidate;
                    }
                    prior_index[s] = Some(i);
                }
            }
            let funding = legal(&candidate, work);
            if let Err(reason) = funding {
                if finish(work, result) {
                    break 'search;
                }
                if work.refused_since(before) {
                    return Err(reason);
                }
                row.0[4] = 3;
                if funding_refusal(&reason) {
                    if let Some(s) = single { evidence.funding_refused[s] += 1; }
                    else { evidence.pair_funding_refused += 1; }
                }
                result.coverage.legal_refused += 1;
                // Preserve the first actual admission failure for each shape.
                // Keep missing evidence separate from exchange rejections.
                result.coverage.first_refusal[single.unwrap_or(2)].get_or_insert(reason);
                if let Some(s) = single {
                    evidence.single_illegal[s] += 1;
                    singles[s].last_mut().unwrap().1 = Standalone::Rejected;
                }
                result.coverage.refused += 1;
                continue;
            }
            evidence.legal += 1;
            // integrate_ranks already prices every positive-mass dispatch,
            // rejection and termination branch. An independent order's
            // forecast is diagnostic. Its legal prefixes remain mandatory,
            // even for zero estimated probability.
            let mut legs = [None;2];
            let mut standalone_gain = [None; 2];
            if bid.is_some() && ask.is_some() {
                for s in 0..2 {
                    let leg = a[s].unwrap();
                    let prior = prior_index[s].and_then(|i| singles[s].get_mut(i));
                    let status = prior.as_ref().map_or(Standalone::Unchecked, |x| x.1);
                    if matches!(status, Standalone::Admitted) { continue; }
                    let Standalone::Priced(positive, gain) = status else {
                        if prefix_checks[s].contains(&leg) { continue; }
                        let mut one = [None; 2];
                        one[s] = Some(leg);
                        // The pair passed the same permissions and each
                        // window charges nonnegative additive costs. Prefix
                        // inventory and margin still require a separate check.
                        let plan = build(one, s)?;
                        if legal(&plan, work).is_err() {
                            if finish(work, result) { break 'search; }
                            if work.refused_since(before) { return Err("Unknown: prefix work".into()); }
                            if let Some(entry) = prior { entry.1 = Standalone::Rejected; }
                            evidence.pair_blocked[s] += 1;
                            row.0[4] = 4;
                            result.coverage.unsafe_pair += 1;
                            result.coverage.refused += 1;
                            continue 'candidate;
                        }
                        if let Some(entry) = prior {
                            if let Standalone::Deferred(positive, gain) = status {
                                entry.1 = Standalone::Priced(positive, gain);
                                legs[s] = Some(positive);
                                standalone_gain[s] = Some(gain);
                            } else {
                                entry.1 = Standalone::Admitted;
                            }
                            continue;
                        }
                        // Only legs never enumerated alone need separate storage.
                        if prefix_checks[s].len() == prefix_checks[s].capacity() {
                            let extra = prefix_checks[s].len().max(1);
                            super::inventory::reserve_solver_items::<Move>(work,extra)?;
                            prefix_checks[s].try_reserve_exact(extra).map_err(|_| "Unknown: prefix cache")?;
                        }
                        prefix_checks[s].push(leg);
                        continue;
                    };
                    legs[s] = Some(positive);
                    standalone_gain[s] = Some(gain);

                }
            }
            let interaction = if !moments.bounded && let [Some(left), Some(right)] = standalone_gain {
                let delta = moments.both_sent_gain - (left + right);
                if delta.is_finite() {
                    evidence.interaction_counts[if delta < 0. { 0 } else if delta > 0. { 2 } else { 1 }] += 1;
                    Some(delta)
                } else { None }
            } else { None };
            evidence.positive_cash += u64::from(!moments.bounded && moments.net_cash > moments.keep_cash);
            // Count eligible diagnostic rows. Only the final winner is materialized.
            if moments.net_cash > 0. || moments.net_cash > moments.keep_cash || value > 0. {
                evidence.omitted_positive_audits += 1;
            } else if let Some(o) = &mut evidence.opening {
                o.omitted_nonpositive += 1;
            }
            if let Some(slot) = priced_rate.get_mut(index) { *slot = rate; }
            row.1 = trace_value();
            if improves {
                row.0[4] = 9;
                result.coverage.positive_gain += 1;
            } else {
                if unresolved {
                    row.0[4] = 8;
                    if let Some(s) = single { evidence.single_numerical[s] += 1; }
                    result.coverage.numerical_gain += 1;
                } else {
                    row.0[4] = 7;
                    if let Some(s) = single { evidence.single_nonpositive[s] += 1; }
                    result.coverage.nonpositive_gain += 1;
                }
                if value > best_rejected {
                    best_rejected = value;
                    evidence.rejected_attribution_pico = attribution(&moments);
                    evidence.rejected_cash_parts_pico = cash_parts(&moments);
                    evidence.rejected_release_pico = release_parts(&moments);
                    rejected_index = Some(index);
                    if cut.e.inventory == 0 && cut.old == [None, None] {
                        let scaled = [
                            moments.fills[0] + moments.fills[1] - moments.joint,
                            moments.entry_spread,
                            moments.raw_cash - moments.entry_spread,
                            -moments.release_cost,
                        ].map(|v| (v * 1e9).round());
                        result.coverage.rejected_opening_nano = (!moments.bounded && scaled.iter()
                            .all(|v| v.abs() < i64::MAX as f64))
                            .then(|| scaled.map(|v| v as i64));
                    }
                    if result.choice.is_none() { record_moments(evidence, &moments); }
                    result.coverage.best_rejected_pico = fixed(value);
                }
            }
            if let Some(s) = single {
                singles[s].last_mut().unwrap().1 = Standalone::Priced(improves, value);
                let leg = a[s].unwrap();
                let k = leg.new.map_or(GRID, |l| l.k);
                if k < GRID && phase == 0 {
                    rank[s][k] = rank[s][k].max(rate);
                }
            } else if let [Some(x), Some(y)] = a.map(|m| m.and_then(|v| v.new)) {
                if rate > joint_rank[x.k][y.k] {
                    joint_rank[x.k][y.k] = rate;
                    centers[x.k][y.k] = Some([x.n, y.n]);
                }
            }
            if bid.is_some() && ask.is_some() {
                result.coverage.pairs_valued += 1
            }
            result.valued_count += 1;
            result.coverage.valued += 1;
            for s in 0..2 {
                if let Some(l) = a[s].and_then(|m| m.new) {
                    if !seen[s][l.k] {
                        seen[s][l.k] = true;
                        result.coverage.sides[s].valued += 1
                    }
                    if unresolved {
                        result.numerical_unresolved_posts[1 - s] = true
                    }
                }
            }
            if unresolved {
                result.numerical_unresolved = true
            }
            if legs.contains(&Some(false)) {
                result.coverage.pair_nonpositive_leg += 1;
                result.coverage.pair_positive_mixed += u64::from(improves);
            }
            if wins {
                let v = Valued { candidate, score };
                best_objective = objective;
                winning = Some((a, moments, index, [bk,bn,ak,an], score, legs, standalone_gain, interaction));
                evidence.funding = funding.ok().flatten();
                inventory_time = duration;
                volume = turnover;
                record_moments(evidence, &moments);
                result.diagnostics = (!moments.bounded && [
                    turnover,
                    moments.waiting,
                    moments.exposure,
                    moments.remaining,
                ]
                .iter()
                .all(|v| v.is_finite() && *v >= 0.))
                .then_some(super::select::QuoteDiagnostics {
                    maker_notional: turnover,
                    release_wait_seconds: moments.waiting,
                    inventory_lots_squared_seconds: moments.exposure,
                    terminal_lots: moments.remaining,
                });
                result.valued.truncate(1);
                result.valued.push(v);
                result.choice = Some(1)

            }
        }
    }
    if result.coverage.sides.iter().any(|s| s.uncovered > 0) {
        result.model_unidentified = true
    }
    evidence.prospect = prospect.map(|(_, intent)| intent);
    evidence.prospect_outcomes = cut.q.scored_prospects();
    // Diagnostics are outside the search. Hold price, other leg, FIFO and
    // path law fixed. Do not compare plans that differ in two dimensions.
    if let Some((plan, chosen, index, coords, score, legs, gains, interaction)) = winning {
        let mut audit = candidate_audit(index, coords, &chosen, score, legs);
        audit.standalone_pico = gains.map(|gain| gain.and_then(fixed));
        audit.interaction_pico = interaction.and_then(fixed);
        if let Some(o) = &evidence.opening {
            audit.touch_coverage_pico = Some(std::array::from_fn(|s| {
                let leg = plan[s]?.new?;
                if leg.k != 0 { return None; }
                let volume = o.flow_microlots[0][s]? as f64 * 1e-6;
                fixed(volume / (b.depth[s] as f64 + leg.n as f64))
            }));
        }
        // The decision log consumes winner independently of scan pagination.
        // Keep the legacy serialized vector readable, with at most one row.
        if work.memory_left().is_none_or(|left| left >= std::mem::size_of::<CandidateAudit>() as u64)
            && result.coverage.positive_audits.try_reserve_exact(1).is_ok()
        {
            result.coverage.positive_audits.push(audit.clone());
            evidence.omitted_positive_audits -= 1;
        }
        result.coverage.winner = Some(audit);
        for s in 0..2 {
            let Some(leg) = plan[s].and_then(|m| m.new) else { continue };
            let Some((minimum, refinement, _)) = limits[s][leg.k] else { continue };
            let Some(cap) = remaining_cap[s] else { continue };
            let other = 2 * (1-s);
            // A finite stored rate means both full admission and independent
            // prefixes passed. A priced-only row is not a legal size witness.
            let mut largest = leg.n;
            let mut best_rate = f64::NEG_INFINITY;
            let mut larger_alternative = None;
            let mut near = None;
            for ((r, values), &rate) in trace.iter().zip(&priced_rate).take(traced) {
                if !rate.is_finite() || r[2*s] != coords[2*s]
                    || r[other..other+2] != coords[other..other+2] { continue; }
                let lots = r[2*s+1];
                largest = largest.max(lots);
                if near.is_none() && lots.abs_diff(leg.n) == 1 {
                    near = values.map(|v| (lots, v));
                }
                if lots > leg.n && !rate.total_cmp(&best_rate).is_lt() {
                    best_rate = rate;
                    larger_alternative = Some(super::select::SizeAlternative {
                        lots, verdict: r[4], capital_rate_pico: fixed(rate),
                        executable_gain_pico: values.map(|v|v[1]), net_cash_pico: values.map(|v|v[0]),
                    });
                }
            }
            let audit = evidence.sizes[s].insert(super::select::SizeAudit {
                minimum_lots: minimum.n, capacity_lots: cap, refinement_limit_lots: refinement,
                largest_checked_legal_lots: largest, larger_alternative, adjacent_lots: None,
                delta_cash_pico: None, delta_utility_pico: None,
            });
            if let Some((n, [cash, gain])) = near {
                let delta = |v: i64, center: f64| {
                    let at = fixed(center)?;
                    if n > leg.n { v.checked_sub(at) } else { at.checked_sub(v) }
                };
                audit.adjacent_lots = Some(n);
                if !chosen.bounded { audit.delta_cash_pico = delta(cash, chosen.net_cash); }
                audit.delta_utility_pico = delta(gain, chosen.gain);
            }
        }
    }
    // Export only visited rows, as a complete pair of aligned vectors.
    // Diagnostics must not consume the solver's admission or invalidate a winner.
    let visited_rows = traced;
    let traced = traced.min(TRACE_ROWS);
    let bytes = traced.saturating_mul(std::mem::size_of::<([i64; 5], Option<[i64; 2]>)>());
    let coverage = &mut result.coverage;
    if work.memory_left().is_none_or(|left| bytes as u64 <= left)
        && coverage.candidates.try_reserve_exact(traced).is_ok()
        && coverage.candidate_values_pico.try_reserve_exact(traced).is_ok()
    {
        coverage.rejected_index = rejected_index.filter(|&i| i < traced);
        for &(plan, value) in &trace[..traced] {
            coverage.candidates.push(plan);
            coverage.candidate_values_pico.push(value);
        }
    } else {
        coverage.rejected_index = None;
        coverage.candidates = Vec::new();
        coverage.candidate_values_pico = Vec::new();
    }
    evidence.trace_omitted = visited_rows - coverage.candidates.len();
    Ok(())
}
pub(crate) fn forecasts(
    surface: &Surface,
    c: &ControlInputs<'_>,
    m: &Model,
    outcome: &mut FillForecastOutcome,
    work: &mut dyn SolverWork,
) -> Result<()> {
    work.charge(1)?;
    work.reserve(super::surface::SCRATCH_BYTES)?;
    let (mut cut, _) = prepare(surface, c, m, false, work, &mut ScanEvidence::default())?;
    outcome.queue_states = (cut.queue[0].len() * cut.queue[1].len()) as u64;
    let orders = &mut outcome.orders;
    let mut a = [None, None];
    for order in orders.iter() {
        let s = usize::from(order.side < 0);
        a[s] = match order.change {
            ForecastChange::Keep => None,
            ForecastChange::Cancel => Some(Move { change: true, ..Default::default() }),
            ForecastChange::Place(n) => {
                let k = (0..GRID).find(|&k| cut.q.b.px(s, k) == order.price_ticks
                    && (cut.q.b.working[s] != Some(order.price_ticks) || k == GRID - 1))
                    .ok_or("unsupported forecast price")?;
                // The forecast pass reads quantities only, never cash.
                Some(Move::post(Leg { k, n }))
            }
        };
    }
    if a.iter().all(Option::is_some) {
        cut.first = usize::from(orders[0].side < 0);
    }
    let score = cut.integrate(a, work)?;
    let applied = cut.tilt;
    cut.tilt = [0.; 2];
    // Only placements use the operation-specific odds adjustment.
    let unchanged = cut.q.association == [0.;9] && applied == cut.tilt
        && (0..2).all(|s| {
            cut.placement_shift[s] == 0. || a[s].is_none_or(|p| p.new.is_none())
        });
    cut.q.association = [0.;9];
    cut.placement_shift = [0.; 2];
    let base = if unchanged {
        Some(score)
    } else {
        match cut.integrate(a, work) {
            Ok(base) => Some(base),
            Err(error) => {
                outcome.base_error = Some(error);
                None
            }
        }
    };
    let h = cut.horizon;
    let endpoint = c.now_ns.checked_add(h).ok_or("forecast time")?;
    for o in orders.iter_mut() {
        let s = usize::from(o.side < 0);
        let cancel = matches!(o.change,ForecastChange::Cancel);
        let lag = if cancel {
            cut.q.b.cancel.ok_or("Unknown: no cancel clock")?
        } else if matches!(o.change, ForecastChange::Place(_)) && cut.old[s].is_some() {
            cut.q.b.amend.ok_or("Unknown: no amend clock")?
        } else { cut.lag };
        o.endpoint_ns = endpoint;
        let moments = |v: &Score, tilt| FillForecastMoments {
            probability: v.fills[s].clamp(0., 1.),
            lots: v.lots[s],
            lots_squared: v.lots2[s],
            lot_mark_ticks: v.mark[s],
            lot_mark_sensitivity: Some(v.sensitivity[s]),
            applied_tilt: Some(tilt),
            error: 0.,
            trace: Some(super::select::FillTrace {
                levels: if cancel || h - lag < 2 {
                    vec![(lag,v.cumulative[s][0]),(h,v.fills[s])]
                } else {
                    vec![(lag,v.cumulative[s][0]),(lag+(h-lag)/2,v.cumulative[s][1]),(h,v.fills[s])]
                },
            }),
        };
        o.base = base.as_ref().map(|v| moments(v, [0.; 2]));
        o.corrected = Some(moments(&score, applied));
    }
    outcome.joint = (orders.len() == 2).then_some(JointFillForecast {
        installed_public: base.and_then(|v| {
            let mass = v.installed.iter().sum::<f64>();
            (mass>0. && mass.is_finite()).then(||v.installed.map(|p|p/mass))
        }),
        probability: score.joint.clamp(0., 1.),
        lots: score.cross,
        error: 0.,
    });
    Ok(())
}

#[test]
fn rejected_post_scales_paired_gain_on_the_same_path_population() {
    super::surface::paired_fixture(|q| {
        let e = Economics { wealth: 100., tick: 1., inventory: 0 };
        let mut cut = Cut {
            capital_share: 0.01,
            first: 0, pair_handoff: [[1.;3];3],
            horizon: 8, lag: 2, timed: [true; 3],
            outcomes: [(Some(0.),Some(0.));3],
            tilt: [0.;2], placement_shift: [0.;2], q, e, old: [None;2],
            queue: [vec![(0,1.)],vec![(0,1.)]].map(|posterior| RankSupport { posterior, ..Default::default() }),
            baseline: Some(RankPages::new(1,2)),
            branches: BranchValues::default(), robust_fifo: [false; 2],
        };
        let proposal = [Some(Move::post(Leg { k: 0, n: 2 })),None];
        let mut work = 1000usize;
        let (_, all) = cut.score(proposal, &mut work).unwrap();
        assert_eq!(all.fills, [1.,0.]);
        assert!(all.gain > 0.);
        cut.outcomes[0].0 = Some(0.5);
        let (interval, half) = cut.score(proposal, &mut work).unwrap();
        assert_eq!(half.net_cash, 0.5*all.net_cash);
        assert_eq!(half.gain, 0.5*all.gain);
        let audit = candidate_audit(0,[1,2,-1,0],&half,interval,[None,None]);
        assert_eq!(audit.fills_pico,[Some(500_000_000_000),Some(0),Some(0)]);
        assert!(audit.cash_over_keep && audit.gain_positive);
        // One lot at 99, H mid 100, release mids 100 and 102 with
        // equal weight. Rejection halves both gross marked cash values.
        assert_eq!(all.hold_cash,[1.,0.]);
        assert_eq!(all.released_cash,[2.,0.]);
        assert_eq!(audit.release_pico[0], Some(500_000_000_000));
        assert_eq!(audit.release_pico[1], Some(0));
        assert_eq!(audit.release_pico[3], Some(1_000_000_000_000));
        assert_eq!(audit.release_pico[4], Some(0));
        assert_eq!(half.keep_cash, 0.);
        assert!(interval.lower > 0. && interval.upper >= half.gain);
        cut.outcomes[0].0 = Some(1.);
        let (_, rejected) = cut.score(proposal, &mut work).unwrap();
        assert_eq!((rejected.net_cash, rejected.gain), (0.,0.));
    });
}

#[test]
fn opening_post_prices_reverse_service_and_terminal_risk() {
    super::surface::opening_fixture(|q| {
        let mut cut = Cut {
            capital_share: 0.01,
            first: 0, pair_handoff: [[1.;3];3],
            horizon: 8, lag: 2, timed: [true; 3],
            outcomes: [(Some(0.25),Some(0.));3],
            tilt: [0.;2], placement_shift: [0.;2], q,
            e: Economics { wealth: 100., tick: 1., inventory: 0 },
            old: [None;2], queue: [vec![(0,1.)],vec![(0,1.)]].map(|posterior| RankSupport { posterior, ..Default::default() }),
            baseline: Some(RankPages::new(1,2)),
            branches: BranchValues::default(), robust_fifo: [false; 2],
        };
        let price = |cut: &mut Cut| {
            let action = [Some(Move::post(Leg { k: 0, n: 1 })),None];
            cut.score(action, &mut 1000usize).unwrap()
        };
        let (interval, score) = price(&mut cut);
        assert!(interval.lower > 0.);
        // One lot of capacity with unit Poisson intensity. Any positive
        // service clears the reverse; zero service pays the sweep.
        let served = 1. - (-1_f64).exp();
        assert!((score.net_cash - 0.75 * (served * 2.)).abs() < 1e-14);
        assert_eq!(score.keep_cash, 0.);
        assert!((score.remaining - 0.75 * (1. - served)).abs() < 1e-14);
        let audit = candidate_audit(0,[1,1,-1,0],&score,interval,[None,None]);
        assert_eq!(audit.verdict, EconomicVerdict::Eligible);
        assert_eq!(audit.execution_pico.unwrap()[..5],
            [Some(0),None,Some(750_000_000_000),fixed(served),fixed(served)]);
    });
}

#[test]
fn fifo_posterior_and_unidentified_support_use_distinct_economic_values() {
    super::surface::opening_fixture(|q| {
        let old = Leg { k: 0, n: 1 };
        let mut cut = Cut {
            capital_share: 0.01,
            first: 0, pair_handoff: [[1.;3];3],
            horizon: 8, lag: 2, timed: [true; 3], outcomes: [(Some(0.),Some(0.));3],
            tilt: [0.;2], placement_shift: [0.;2], q,
            e: Economics { wealth: 100., tick: 1., inventory: 0 },
            old: [Some(old),None], queue: [vec![(0,0.25),(3,0.75)],vec![(0,1.)]].map(|posterior| RankSupport { posterior, ..Default::default() }),
            baseline: Some(RankPages::new(2,2)),
            branches: BranchValues::default(), robust_fifo: [false; 2],
        };
        let cancel = [Some(Move { change:true, ..Default::default() }),None];
        let (_, average) = cut.score(cancel, &mut 1000usize).unwrap();
        cut.robust_fifo = [true, false];
        let (_, conservative) = cut.score(cancel, &mut 1000usize).unwrap();
        let [low,high] = conservative.rank_range.unwrap();
        assert!(low < 0. && high == 0.);
        assert_eq!(conservative.gain, low);
        assert_eq!(average.gain, low*0.25);
        assert_eq!(average.keep_cash, conservative.keep_cash*0.25);
    });
}

#[test]
fn both_posts_one_post_and_neither_are_priced_on_the_same_path() {
    super::surface::two_sided_fixture(|q| {
        let mut cut = Cut {
            capital_share: 0.01,
            first: 0, pair_handoff: [[1.;3];3],
            horizon: 8, lag: 2, timed: [true; 3], outcomes: [(Some(0.),Some(0.));3],
            tilt: [0.;2], placement_shift: [0.;2], q,
            e: Economics { wealth: 100., tick: 1., inventory: 0 },
            old: [None;2], queue: [vec![(0,1.)],vec![(0,1.)]].map(|posterior| RankSupport { posterior, ..Default::default() }),
            baseline: Some(RankPages::new(1,2)),
            branches: BranchValues::default(), robust_fifo: [false; 2],
        };
        let post = Some(Move::post(Leg { k: 0, n: 1 }));
        let price = |cut: &mut Cut, a| cut.score(a, &mut 1000usize).unwrap().1;
        let both = price(&mut cut, [post,post]);
        let bid = price(&mut cut, [post,None]);
        let ask = price(&mut cut, [None,post]);
        assert_eq!(both.exposure, 0.);
        assert!(bid.exposure > 0. && ask.exposure > 0.);
        cut.outcomes[0].0 = Some(0.5);
        let mixed = price(&mut cut, [post,post]);
        assert_eq!((mixed.fills, mixed.joint), ([0.5,0.5],0.25));
        assert_eq!(mixed.gain, (both.gain + bid.gain + ask.gain)*0.25);
        assert_eq!(mixed.exposure, (bid.exposure + ask.exposure)*0.25);
        cut.outcomes[0].0 = Some(1.);
        let failed = price(&mut cut, [post,post]);
        assert_eq!((failed.gain,failed.exposure), (0.,0.));
    });
}
