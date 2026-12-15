//! Conditional ordinary-service allocation learned from actual order steps.
//! S | c ~ Binomial(V, p_c) is the declared exchangeable-lot allocation
//! approximation. V is the public ordinary quantity. Front-of-queue Keep
//! exposures identify F=min(S,Q), including zeros and right censoring at Q.
//! Applying this service before FIFO at other queue positions assumes that
//! allocation is independent of queue position within the same condition.
//! Conditions retain side, distance and quantities. The fitted allocation
//! is applied to each public price mark under the explicit approximation
//! that allocation is independent of that mark given these conditions.
//! The parent law of every condition is one (maintainer decision
//! 2026-12-09), layered structural prior → public evidence → private row:
//! * the structural prior p = 1 (`PUBLIC_FIFO_ALLOCATION`). Its source is the
//!   venue's matching rule: Binance USDⓈ-M futures match by price-time
//!   priority, so an ordinary print at a price executes against the
//!   displayed queue at that price from the front. The non-displayed retail
//!   price-improvement (RPI) orders are not in the ordinary quantity `nq`;
//! * the public evidence shrunk toward it (`PublicServiceLaw`, learned by
//!   `joint::service_base::PublicServiceLearner` from identified prints at
//!   the touch): p̃ = (s + S)/(s + N) where the shrinkage strength s is
//!   identified, else the prior;
//! * the private row where one exists at exactly its condition.
//!
//! p = 1 is a structural prior, not a claim that public aggregate service
//! is the own order's service (final design §3; SYSTEM_INVARIANTS: own effective
//! service is a conditional distribution calibrated on real order
//! lifecycles): the queue position uncertainty is carried by the FIFO belief
//! π_A, and departures by the public and private layers. It does not apply
//! to an own order still in flight or not yet effective (the kernel's order
//! state), nor across an aggregate-trade window that spans the effect of an
//! own cancel or amend (the old generation can still fill before it).
//!
//! Current state: a private row is the censored-binomial maximum-likelihood
//! fit of the private calibration (`learner::service`), published only when
//! it is identified (p̂ inside (0, 1), converged, positive observed
//! information, more likely than each boundary the observations allow) and
//! not frozen by its budget; an unidentified or frozen cohort publishes no
//! row and gives way to the parent law. A published row replaces the parent
//! at its own condition; it is not shrunk toward it.

use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCondition {
    pub side: usize,
    pub distance_ticks: i64,
    pub order_lots: u64,
    pub ordinary_lots: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRow {
    pub condition: ServiceCondition,
    pub allocation_probability: f64,
    pub observations: u64,
    pub censored: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalServiceLaw {
    pub rows: Vec<ServiceRow>,
    /// The public layer of the parent law; None before the public learner
    /// published one.
    pub public: Option<PublicServiceLaw>,
}

/// The public layer of the service allocation (`joint::service_base`):
/// per (resting side, ordinary lots) at the touch, the discounted served
/// and ordinary lots S, N of the identified prints and their time blocks,
/// and the shared shrinkage strength s toward the structural prior. p̃ =
/// (s·1 + S)/(s + N) is a shrinkage estimate with prior mean 1 in
/// pseudo-count form; it is not a conjugate posterior (a Beta prior with
/// mean 1 is a point mass). s is None until a block with served < ordinary
/// identified it: the structural prior applies everywhere until then.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLaw {
    pub strength: Option<f64>,
    pub cells: Vec<PublicServiceCell>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceCell {
    pub side: usize,
    pub ordinary_lots: u64,
    pub served: f64,
    pub ordinary: f64,
    /// The effective number of independent blocks, N²/Σρ²N_b² (the block is
    /// the unit of evidence; unequal or discounted blocks count less).
    pub effective_blocks: f64,
}

impl PublicServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if self.strength.is_some_and(|s| !(s.is_finite() && s > 0.0))
            || self.cells.windows(2).any(|pair| (pair[0].side, pair[0].ordinary_lots) >= (pair[1].side, pair[1].ordinary_lots))
            || self.cells.iter().any(|cell| cell.side > 1 || cell.ordinary_lots == 0
                || !(cell.ordinary.is_finite() && cell.ordinary > 0.0)
                || !(cell.served.is_finite() && cell.served >= 0.0 && cell.served <= cell.ordinary * (1.0 + 4.0 * f64::EPSILON))
                || !(cell.effective_blocks.is_finite() && cell.effective_blocks > 0.0))
        {
            return Err("invalid public service law".into());
        }
        Ok(())
    }

    /// Whether the later public layer `later` refutes this installed one
    /// (the evidence-driven refresh of the published model):
    /// a strength identified only in `later` refutes it; otherwise, over the
    /// cells of either layer, Σ (p̃_later − p̃_installed)² / v with
    /// v = p̃_later (1 − p̃_later) / B_later, B the cell's effective blocks
    /// (the block, not the lot, is the unit of evidence), refutes it when it
    /// exceeds the number of cells tested: the moment estimate of a positive
    /// between-layer variance (`statistics::departure_identified`). A cell whose later p̃ has no
    /// variance (p̃ = 1, or no blocks) refutes when the two differ beyond
    /// the relative f64 resolution of the shares (4ε of the larger, the
    /// rounding of their few operations). Without any cell to test nothing
    /// is refuted.
    pub fn refuted_by(&self, later: &Self) -> Result<bool> {
        match (self.strength, later.strength) {
            (None, None) => return Ok(false),
            (None, Some(_)) => return Ok(true),
            _ => {}
        }
        // Both ledgers are sorted and unique. A merge join avoids a
        // duplicate key vector and a linear rescan per later cell.
        let key = |c: &PublicServiceCell| (c.side, c.ordinary_lots);
        let share = |law: &Self, cell: Option<&PublicServiceCell>| {
            law.strength.zip(cell).map_or(PUBLIC_FIFO_ALLOCATION,
                |(s,c)| ((s + c.served) / (s + c.ordinary)).min(1.))
        };
        let (mut old, mut new) = (self.cells.iter().peekable(), later.cells.iter().peekable());
        let (mut statistic, mut degrees) = (0.0, 0usize);
        while let Some(k) = old.peek().map(|c| key(c)).into_iter()
            .chain(new.peek().map(|c| key(c))).min() {
            let a = old.next_if(|c| key(c) == k);
            let b = new.next_if(|c| key(c) == k);
            let (installed, current) = (share(self, a), share(later, b));
            let blocks = b.map_or(0., |cell| cell.effective_blocks);
            let variance = current * (1.0 - current) / blocks;
            if variance.is_finite() && variance > 0.0 {
                statistic += (current - installed).powi(2) / variance;
                degrees += 1;
            } else if (current - installed).abs() > 4.0 * f64::EPSILON * current.abs().max(installed.abs()) {
                return Ok(true);
            }
        }
        Ok(crate::joint::statistics::departure_identified(statistic, degrees))
    }

    /// p̃ at the condition's side and ordinary lots, distance 0 only; None
    /// where the public layer does not apply (no identified strength, no
    /// cell, off the touch).
    pub fn probability(&self, condition: ServiceCondition) -> Option<f64> {
        let strength = self.strength?;
        if condition.distance_ticks != 0 {
            return None;
        }
        let index = self.cells.binary_search_by_key(&(condition.side, condition.ordinary_lots),
            |cell| (cell.side, cell.ordinary_lots)).ok()?;
        let cell = &self.cells[index];
        Some(((strength + cell.served) / (strength + cell.ordinary)).min(1.0))
    }
}

impl ConditionalServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if self.rows.windows(2).any(|rows| rows[0].condition >= rows[1].condition)
            || self.rows.iter().any(|row| row.condition.side > 1
                || row.condition.order_lots == 0 || row.condition.ordinary_lots == 0
                || row.condition.ordinary_lots > (1u64 << 53)
                || !row.allocation_probability.is_finite()
                || !(0.0..=1.0).contains(&row.allocation_probability)
                || row.observations == 0 || row.censored > row.observations)
        {
            return Err("invalid conditional service law".into());
        }
        if let Some(public) = &self.public {
            public.validate()?;
        }
        Ok(())
    }

    /// The fitted row at exactly this condition, if any.
    pub fn probability(&self, condition: ServiceCondition) -> Option<f64> {
        self.rows.binary_search_by_key(&condition, |row| row.condition).ok()
            .map(|index| self.rows[index].allocation_probability)
    }

    /// The ordinary lots at which a print at (`side`, `distance_ticks`) on an
    /// order of `order_lots` has an allocation probability of its own (a
    /// private row at that condition, or a public cell of the side at the
    /// touch), ascending: at every other quantity `allocation_probability`
    /// is the structural prior `PUBLIC_FIFO_ALLOCATION`.
    pub fn allocated_quantities(
        &self, side: usize, distance_ticks: i64, order_lots: u64, minimum: u64,
    ) -> impl Iterator<Item = u64> + '_ {
        // validate() establishes strict order in each source. Merge their
        // matching subsequences directly, visiting a shared quantity once.
        let start = ServiceCondition { side, distance_ticks, order_lots, ordinary_lots: minimum };
        let first = self.rows.partition_point(|r| r.condition < start);
        let mut private = self.rows[first..].iter()
            .take_while(move |row| (row.condition.side, row.condition.distance_ticks, row.condition.order_lots)
                == (side, distance_ticks, order_lots))
            .map(|row| row.condition.ordinary_lots).peekable();
        let cells = self.public.as_ref().filter(|law| law.strength.is_some() && distance_ticks == 0)
            .map_or(&[][..], |law| law.cells.as_slice());
        let first = cells.partition_point(|c| (c.side, c.ordinary_lots) < (side, minimum));
        let mut public = cells[first..].iter().take_while(move |c| c.side == side)
            .map(|cell| cell.ordinary_lots).peekable();
        std::iter::from_fn(move || match (private.peek(), public.peek()) {
            (Some(a), Some(b)) if a == b => { public.next(); private.next() }
            (Some(a), Some(b)) if a < b => private.next(),
            (_, Some(_)) => public.next(),
            _ => private.next(),
        })
    }

    /// The allocation probability the production law uses: the private row
    /// at exactly this condition where one exists, else the public layer
    /// (`PublicServiceLaw::probability`) where it applies, else the
    /// structural prior `PUBLIC_FIFO_ALLOCATION`.
    pub fn allocation_probability(&self, condition: ServiceCondition) -> f64 {
        self.probability(condition)
            .or_else(|| self.public.as_ref().and_then(|public| public.probability(condition)))
            .unwrap_or(PUBLIC_FIFO_ALLOCATION)
    }
}

/// The structural prior of the allocation of an ordinary print's lots to
/// the displayed FIFO queue at its price: price-time priority executes every
/// ordinary lot against that queue from the front.
pub const PUBLIC_FIFO_ALLOCATION: f64 = 1.0;

/// Distribution of min(Binomial(n,p), cap). Beyond cap the physical
/// FIFO successor is identical. Sum from the mode, with one accumulator
/// for the entire saturated tail rather than a vector of length n+1.
pub(crate) fn service_distribution(n:u64,p:f64,cap:u64,work:&mut dyn crate::control::inventory::SolverWork)->Result<Vec<(u64,f64)>> {
    if !p.is_finite() || !(0.0..=1.0).contains(&p) || n>(1u64<<53) {
        return Err("invalid service distribution".into());
    }
    let cap=cap.min(n);
    let deterministic=p==0. || p==1. || cap==0;
    if !deterministic && (n as f64 * (-p).ln_1p()).exp() == 0. {
        return Err("Unknown: unresolved service lower tail".into());
    }
    let len=if deterministic {1} else {usize::try_from(cap+1).map_err(|_|"service support overflow")?};
    work.charge(len)?;
    crate::control::inventory::reserve_solver_items::<(u64,f64)>(work,len)?;
    if deterministic { return Ok(vec![(if p==0. {0}else{cap},1.)]); }
    let mut weights=Vec::new();
    weights.try_reserve_exact(len).map_err(|_|crate::control::inventory::allocation_refused(work,"service support"))?;
    weights.extend((0..=cap).map(|k|(k,0.)));
    let mode=(((n as f64+1.)*p).floor() as u64).min(n);
    if mode >= cap {
        // Sum the smaller side. Here the saturation probability is
        // substantial, so subtraction never cancels a rare service tail.
        // O(cap) even when the modal print is millions of lots away.
        let mut log_mass = n as f64 * (-p).ln_1p();
        let odds = p.ln() - (-p).ln_1p();
        let mut sum = 0.;
        let mut correction = 0.;
        for k in 0..cap {
            let mass = log_mass.exp();
            if !(mass > 0. && mass.is_finite()) {
                return Err("Unknown: unresolved service lower tail".into());
            }
            weights[k as usize].1 = mass;
            let y = mass - correction;
            let next = sum + y;
            correction = (next - sum) - y;
            sum = next;
            log_mass += ((n-k) as f64).ln() - ((k+1) as f64).ln() + odds;
        }
        if !(sum < 1.) { return Err("Unknown: service complement unresolved".into()); }
        weights[cap as usize].1 = 1. - sum;
        return Ok(weights);
    }
    weights[mode as usize].1=1.;
    let mut w=1.;
    for k in mode..n {
        work.charge(1)?;
        w*=((n-k) as f64*p)/((k+1) as f64*(1.-p));
        if w==0. {break;}
        weights[(k+1).min(cap) as usize].1+=w;
    }
    w=1.;
    for k in (1..=mode).rev() {
        work.charge(1)?;
        w*=(k as f64*(1.-p))/((n-k+1) as f64*p);
        if w==0. {break;}
        weights[(k-1).min(cap) as usize].1+=w;
    }
    let total=weights.iter().map(|e|e.1).sum::<f64>();
    if !total.is_finite() || total<=0. {return Err("Unknown: invalid service mass".into());}
    for (_,mass) in &mut weights {*mass/=total;}
    if weights.iter().any(|e| !(e.1 > 0. && e.1.is_finite())) {
        return Err("Unknown: conditional FIFO support underflows".into());
    }
    Ok(weights)
}
