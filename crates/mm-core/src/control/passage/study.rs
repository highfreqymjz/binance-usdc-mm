//! Prequential public proxy at the publication clock. The two forecasts
//! differ only in their weights. Never read by the order selector.
use super::{
    exit::{Command, Order, Policy, Reports, Slot, value_once},
    paired::mark,
};
use crate::contracts::Contract;
use crate::control::{
    fair::support_ns,
    model::{Book, Cut, Model, ResidualLaw, Window},
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Origin {
    pub sequence: u64,
    pub received: u64,
    pub ms: u64,
    pub book: Book,
    pub age_ns: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Probe {
    origin: Origin,
    lots: [i64; 2],
    end_ns: u64,
    delay_ns: u64,
}

impl Probe {
    fn new(origin: Origin, model: &Model, contract: &Contract) -> Option<Self> {
        let end_ns = support_ns(model.public_response.as_ref().ok()?.maximum_seconds).ok()?;
        let clock = model.execution.confirmation_latency.as_ref()?.clock(0);
        let delay_ns = super::arrival(clock.last()?.0, u64::MAX)?;
        let units = contract.units();
        let mut lots = [0; 2];
        for (s, n) in lots.iter_mut().enumerate() {
            *n = contract
                .minimum_post_lots(origin.book.best[s].checked_mul(units.tick)?)
                .ok()?;
            if *n > contract.limits.max_quantity / units.lot {
                return None;
            }
        }
        Some(Self {
            origin,
            lots,
            end_ns,
            delay_ns,
        })
    }

    // A fixed pair of touch posts against flat/no orders, with no subsequent
    // quote decisions. This isolates the service law from the live selector.
    fn observe(self, w: Window<'_>, scratch: &mut Reports) -> Option<[f64; 5]> {
        let book = self.origin.book;
        let mut slots = [Slot::default(); 2];
        for s in 0..2 {
            let order = Order {
                price: w.start.book.best[s],
                ahead: book.shown[s],
                left: self.lots[s],
                opaque: false,
            };
            slots[s].pending = Some((
                self.delay_ns,
                Command::Enter {
                    order,
                    amend: false,
                },
            ));
        }
        let policy = Policy {
            switch_ns: self.end_ns,
            end_ns: self.end_ns,
            post_ns: None,
            cancel_ns: None,
            report_ns: self.end_ns,
            rates: [0.; 2],
            current: book,
            size: &|_, _, _| None,
            commands_first: false,
            bucket_end: false,
            through: true,
        };
        let out = value_once(w, slots, 0, &policy, scratch)?;
        let [b, a] = out.fills.map(|x| x as f64);
        let dm = mark(w);
        Some([b, a, b * dm, a * dm, out.score()?])
    }
}

fn imbalance(book: Book) -> f64 {
    let [b, a] = book.shown.map(|n| n as f64);
    (b - a) / (b + a)
}

fn kernel(x: Origin, c: Cut, m: Option<f64>) -> f64 {
    let age = m.map_or(1., |m| {
        let u = |a: u64| a as f64 / (a as f64 + m);
        1. - (u(x.age_ns) - u(c.age_ns)).abs()
    });
    age * (1. - 0.5 * (imbalance(x.book) - imbalance(c.book)).abs())
}

#[derive(Clone, Copy, Debug, Serialize)]
struct Frozen {
    probe: Probe,
    samples: usize,
    base: [f64; 5],
    kernel: [f64; 5],
}

// Arrays are bid/ask fill lots, bid/ask F*delta_mid and the joint marked
// gross increment. Each matched label enters both loss totals exactly once.
#[derive(Default, Debug, Clone, Serialize)]
pub struct Forward {
    available_cuts: usize,
    retained_events: usize,
    longest_sealed_ms: u64,
    required_ns: Option<u64>,
    complete_cuts: usize,
    work_budget_ns: u64,
    published_cuts: usize,
    event_budget: Option<usize>,
    pending: Option<Frozen>,
    last: Option<(Frozen, [f64; 5])>,
    matured: u64,
    censored: u64,
    unsupported: u64,
    kernel_unavailable: u64,
    actual: [f64; 5],
    predicted_base: [f64; 5],
    predicted_kernel: [f64; 5],
    squared_error_base: [f64; 5],
    squared_error_kernel: [f64; 5],
}

impl Forward {
    pub fn interrupt(&mut self) {
        if self.pending.take().is_some() {
            self.censored += 1;
        }
    }

    pub fn publish(
        &mut self,
        law: &mut ResidualLaw,
        origin: Option<Origin>,
        model: Option<&Model>,
        contract: &Contract,
        budget_ns: u64,
    ) {
        // Always settle against uncompressed facts before choosing new representatives.
        self.settle(law);
        self.available_cuts = law.cuts.len();
        self.retained_events = law.events.len();
        self.work_budget_ns = budget_ns;
        self.longest_sealed_ms = law.cuts.iter()
            .map(|c| c.frontier_ms.saturating_sub(c.ms)).max().unwrap_or_default();
        self.required_ns = model.and_then(|m| m.public_response.as_ref().ok())
            .and_then(|r| support_ns(r.maximum_seconds).ok());
        self.complete_cuts = self.required_ns.map_or(0, |end| law.cuts.iter()
            .filter(|c| c.ms.checked_add(end / 1_000_000).is_some_and(|last| last < c.frontier_ms))
            .count());
        self.event_budget = None;
        if let Some(model) = model
            && let Ok(response) = &model.public_response
            && let Ok(end) = support_ns(response.maximum_seconds)
            && let Some(w) = law.cuts.iter().find_map(|&c| law.window(c, end))
        {
            let c = w.start;
            let x = Origin {
                book: c.book,
                sequence: c.sequence,
                received: c.received,
                age_ns: c.age_ns,
                ms: c.ms,
            };
            if let Some(probe) = Probe::new(x, model, contract) {
                let start = std::time::Instant::now();
                let result = std::hint::black_box(probe.observe(w, &mut Reports::default()));
                let elapsed = start.elapsed().as_nanos().max(1);
                if result.is_some() {
                    // Three action digits on each side. Two arrival endpoints
                    // per side and both tie orders. Additional posterior
                    // atoms remain subject to the actual decision deadline.
                    let budget = (u128::from(budget_ns) * (1 + w.events.len() as u128)
                        / (elapsed * 9 * 8))
                        .min(usize::MAX as u128) as usize;
                    self.event_budget = Some(budget);
                    super::support::compact(law, end, budget);
                }
            }
        }
        self.published_cuts = law.cuts.len();
        if self.pending.is_some() {
            return;
        }
        let Some(probe) = origin
            .zip(model)
            .and_then(|(x, m)| Probe::new(x, m, contract))
        else {
            return;
        };
        if self.last.is_some_and(|(f, _)| {
            probe.origin.ms <= f.probe.origin.ms.saturating_add(f.probe.end_ns / 1_000_000)
        }) {
            return;
        }
        self.freeze(law, probe);
    }

    fn freeze(&mut self, law: &ResidualLaw, probe: Probe) {
        let x = probe.origin;
        let mut scratch = Reports::default();
        let mut mass = [0.; 2];
        let mut sums = [[0.; 5]; 2];
        let mut samples = 0;
        let mut d = None;
        for &c in &law.cuts {
            if c.sequence >= x.sequence
                || c.book.spread() != x.book.spread()
                || c.ms.saturating_add(probe.end_ns / 1_000_000) >= x.ms
            {
                continue;
            }
            let Some(w) = law.window(c, probe.end_ns) else {
                continue;
            };
            let Some(y) = probe.observe(w, &mut scratch) else {
                self.unsupported += 1;
                return;
            };
            let shift = d.get_or_insert(c.decay);
            let rebase = (*shift - c.decay).min(0.).exp();
            *shift = shift.max(c.decay);
            let b = (c.decay - *shift).exp();
            for (j, weight) in [b, b * kernel(x, c, law.mean_life_ns)]
                .into_iter()
                .enumerate()
            {
                mass[j] = mass[j] * rebase + weight;
                for (sum, obs) in sums[j].iter_mut().zip(y) {
                    *sum = *sum * rebase + weight * obs;
                }
            }
            samples += 1;
        }
        if mass[0] <= 0. {
            self.unsupported += 1;
            return;
        }
        if mass[1] <= 0. {
            self.kernel_unavailable += 1;
            return;
        }
        self.pending = Some(Frozen {
            probe,
            samples,
            base: sums[0].map(|v| v / mass[0]),
            kernel: sums[1].map(|v| v / mass[1]),
        });
    }

    fn settle(&mut self, law: &ResidualLaw) {
        let Some(f) = self.pending else {
            return;
        };
        let x = f.probe.origin;
        let Some(&cut) = law.cuts.iter().find(|c| c.sequence == x.sequence) else {
            if law
                .cuts
                .iter()
                .any(|c| c.ms > x.ms && c.sequence > x.sequence)
            {
                self.interrupt();
            }
            return;
        };
        if cut.book != x.book || cut.ms != x.ms || cut.received != x.received {
            self.interrupt();
            return;
        }
        let Some(w) = law.window(cut, f.probe.end_ns) else {
            return;
        };
        let Some(y) = f.probe.observe(w, &mut Reports::default()) else {
            self.interrupt();
            return;
        };
        self.pending = None;
        self.last = Some((f, y));
        self.matured += 1;
        for (i, v) in y.into_iter().enumerate() {
            self.actual[i] += v;
            self.predicted_base[i] += f.base[i];
            self.predicted_kernel[i] += f.kernel[i];
            self.squared_error_base[i] += (f.base[i] - v).powi(2);
            self.squared_error_kernel[i] += (f.kernel[i] - v).powi(2);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::model::{Change, ServiceEvent};
    fn sample() -> (ResidualLaw, Probe) {
        let book = Book {
            best: [99, 101],
            shown: [1, 3],
        };
        let probe = Probe {
            origin: Origin {
                sequence: 5,
                received: 10,
                ms: 10,
                book,
                age_ns: 0,
            },
            lots: [1; 2],
            end_ns: 2_000_000,
            delay_ns: 0,
        };
        let mut law = ResidualLaw {
            mean_life_ns: Some(10.),
            ..Default::default()
        };
        for j in 0..3 {
            let from = law.events.len();
            let start = j * 5;
            if j != 1 {
                law.events.push(ServiceEvent {
                    ms: start + 1,
                    sequence: j * 2 + 2,
                    received: start + 1,
                    run: j,
                    change: Change::Print {
                        side: 0,
                        price: 99,
                        lots: 2,
                    },
                    decay: 0.,
                });
            }
            law.cuts.push(Cut {
                spell: Default::default(),
                ms: start,
                received: start,
                sequence: j * 2 + 1,
                book: if j == 1 {
                    Book {
                        shown: [3, 1],
                        ..book
                    }
                } else {
                    book
                },
                age_ns: if j == 1 { 10 } else { 0 },
                decay: 0.,
                from,
                until: law.events.len(),
                frontier_ms: start + 3,
            });
        }
        (law, probe)
    }

    #[test]
    fn same_history_no_lookahead_score_once_only_after_both_streams_close() {
        let (mut law, probe) = sample();
        let mut f = Forward::default();
        f.freeze(&law, probe);
        let frozen = f.pending.unwrap();
        assert_eq!(frozen.samples, 2);
        assert_eq!(frozen.base[0], 0.5);
        assert_eq!(frozen.kernel[0], 0.8);
        law.cuts[2].frontier_ms = 12;
        f.settle(&law);
        assert_eq!(f.matured, 0);
        law.cuts[2].frontier_ms = 13;
        f.settle(&law);
        f.settle(&law);
        assert_eq!(
            (f.matured, f.actual[0], f.squared_error_base[0]),
            (1, 1., 0.25)
        );
        assert!((f.squared_error_kernel[0] - 0.04).abs() < 1e-12);
    }

    #[test]
    fn no_age_support_removes_only_age_and_gaps_censor() {
        let (mut law, probe) = sample();
        law.mean_life_ns = None;
        let mut f = Forward::default();
        f.freeze(&law, probe);
        assert_eq!(f.pending.unwrap().kernel[0], 2. / 3.);
        f.interrupt();
        f.settle(&law);
        assert_eq!((f.censored, f.matured), (1, 0));
    }
}
