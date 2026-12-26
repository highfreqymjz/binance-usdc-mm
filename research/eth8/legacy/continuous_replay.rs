use super::{Side, action_set, select_actions};
use crate::{
    control::passage::{exit::Tape, paired},
    joint::service_base::PublicServiceLearner,
};
use std::{collections::VecDeque, env, fs, io::Write};
const MS: i64 = 1_000_000;
const H: u64 = 5_000_000_000;
const SIGN: [i64; 2] = [1, -1];
type Book = [i64; 5];

fn read<const N: usize>(it: &mut impl Iterator<Item = i64>) -> Vec<[i64; N]> {
    (0..it.next().unwrap())
        .map(|_| std::array::from_fn(|_| it.next().unwrap()))
        .collect()
}
fn at(b: &[Book], t: i64) -> Book {
    b[b.partition_point(|x| x[0] * MS <= t).saturating_sub(1)]
}
fn mid(b: Book) -> f64 {
    (b[1] + b[2]) as f64 / 2.
}
#[derive(Default, Copy, Clone)]
struct Order {
    px: i64,
    left: i64,
    ahead: i64,
}
impl Order {
    fn take(&mut self, s: usize, p: i64, n: i64) -> i64 {
        if self.left == 0 || n == 0 || SIGN[s] * (p - self.px) > 0 {
            return 0;
        }
        if p != self.px {
            self.ahead = 0
        }
        let a = n.min(self.ahead);
        self.ahead -= a;
        let u = self.left.min(n - a);
        self.left -= u;
        u
    }
}
#[derive(Default)]
struct Account {
    orders: [Order; 2],
    // Exchange-side rank belongs to the matcher. Decisions only see
    // receipt-side displayed depth and subsequent public prints.
    visible: [Order; 2],
    active_at: [i64; 2],
    observed: usize,
    q: i64,
    cash: i64,
    closed: i64,
    area: f64,
    last: i64,
    start: i64,
    filled: i64,
    fifo: VecDeque<(i64, i64, i64)>,
    edge: f64,
    adverse: f64,
    tail: f64,
    tail_lots: i64,
    max_age: f64,
    through: i64,
    opens: i64,
    exits: i64,
    tests: i64,
    delta: f64,
    changes: i64,
    dd: f64,
    peak: f64,
    rejected: i64,
    decomposition: [f64; 4],
    shadow: Option<(usize, Order, Order, i64)>,
    rated: i64,
    positive: i64,
}
impl Account {
    fn advance(&mut self, t: i64) {
        assert!(t >= self.last);
        self.area += (self.q * self.q) as f64 * ((t - self.last) as f64 / 1e9);
        self.last = t;
    }
    fn equity(&mut self, m: f64) -> f64 {
        let e = self.cash as f64 + self.q as f64 * m;
        self.peak = self.peak.max(e);
        self.dd = self.dd.max(self.peak - e);
        e
    }
    fn age(&mut self, t: i64, u: i64, n: i64, g: f64) {
        let a = (t - u) as f64 / 1e9;
        self.max_age = self.max_age.max(a);
        if a >= 300. {
            self.tail += g;
            self.tail_lots += n;
        }
    }
    // Only accounting reads later mids. None of these fields enter actions.
    fn attribute(&mut self, b: &[Book], open: (i64, i64), close: (i64, Option<i64>), signed: i64) {
        let (t, p) = open;
        let (u, fill) = close;
        let before = mid(at(b, t - 1));
        let last = u - i64::from(fill.is_some());
        let one = mid(at(b, (t + 1_000_000_000).min(last)));
        let end = mid(at(b, last));
        let terms = [
            before - p as f64,
            one - before,
            end - one,
            fill.map_or(0., |x| x as f64 - end),
        ];
        for (x, v) in self.decomposition.iter_mut().zip(terms) {
            *x += signed as f64 * v;
        }
    }
    fn trade(&mut self, b: &[Book], end: i64, t: i64, s: usize, p: i64, n: i64) {
        if let Some((k, a, r, d)) = &mut self.shadow
            && *k == s
        {
            *d += a.take(s, p, n) - r.take(s, p, n);
        }
        let px = self.orders[s].px;
        let v = self.orders[s].take(s, p, n);
        if v == 0 {
            return;
        }
        self.advance(t);
        let sign = SIGN[s];
        self.cash -= sign * v * px;
        self.filled += v;
        if px != p {
            self.through += v;
        }
        let m = mid(at(b, t - 1));
        let m1 = mid(at(b, (t + 1_000_000_000).min(end)));
        self.edge += (sign * v) as f64 * (m - px as f64);
        self.adverse += (sign * v) as f64 * (m1 - m);
        if self.q == 0 {
            self.start = t
        }
        if self.q * sign < 0 {
            let done = v.min(self.q.abs());
            self.exits += done;
            if v > done {
                self.start = t;
                self.opens += v - done;
                self.fifo.push_back((t, px, v - done));
            }
            let mut left = done;
            while left > 0 {
                let (u, entry, qty) = self.fifo.pop_front().unwrap();
                let z = left.min(qty);
                let g = sign * z * (entry - px);
                self.closed += g;
                self.attribute(b, (u, entry), (t, Some(px)), -sign * z);
                self.age(t, u, z, g as f64);
                if qty > z {
                    self.fifo.push_front((u, entry, qty - z))
                }
                left -= z;
            }
        } else {
            self.opens += v;
            self.fifo.push_back((t, px, v))
        }
        self.q += sign * v;
        assert!(self.q.abs() <= 14);
        self.equity(m);
    }
    fn settle(&mut self, m: f64) {
        if let Some((s, o, _, d)) = self.shadow.take() {
            self.tests += 1;
            self.changes += i64::from(d != 0);
            self.delta += (d * SIGN[s]) as f64 * (m - o.px as f64);
        }
        self.equity(m);
    }
}
fn depth(row: &[i64], p: i64) -> Option<i64> {
    let j = p - row[0] + 1;
    if j < 1 {
        return None;
    }
    row.get(j as usize).copied()
}
#[derive(Clone, Copy)]
struct Probe {
    index: usize,
    side: usize,
    px: i64,
    size: i64,
    rank: i64,
    key: usize,
    wide: bool,
    selected: bool,
    mean: [f64; 2],
    cross: [f64; 2],
}
#[derive(Default, Clone, Copy)]
struct Scores {
    count: i64,
    qty: i64,
    realized: f64,
    gross: f64,
    mean: [f64; 2],
    cross: [f64; 2],
    gross_pred: [f64; 2],
}
impl Scores {
    fn update(&mut self, p: Probe, qty: i64, change: f64, edge: f64) {
        self.count += 1;
        self.qty += qty;
        self.realized += qty as f64 * change;
        self.gross += qty as f64 * (change + edge);
        for k in 0..2 {
            self.mean[k] += p.mean[k];
            self.cross[k] += p.cross[k];
            self.gross_pred[k] += p.cross[k] + edge * p.mean[k];
        }
    }
}
fn bucket(s: usize, shown: [i64; 2], deep: bool) -> usize {
    usize::from(shown[s] > shown[1 - s]) + 2 * usize::from(deep)
}
fn mature(
    queue: &mut VecDeque<Probe>,
    metrics: &mut [[Scores; 4]; 4],
    w: &[[i64; 8]],
    g: usize,
    t: &[[i64; 4]],
    b: &[Book],
    end: i64,
) {
    let [_, ms, _, _, _, _, _, n] = w[g];
    while let Some(&p) = queue.front() {
        if p.index + 2 > g {
            break;
        }
        let begin = w[p.index][0];
        let until = w[p.index + 1][0];
        if n == 0 || t[n as usize - 1][0] * MS < until || ms * MS < until {
            break;
        }
        queue.pop_front();
        if begin >= until || until >= end {
            continue;
        }
        let s = p.side;
        let book = at(b, begin);
        let mut filled = 0;
        if SIGN[s] * (p.px - book[1 + s]) < 0 {
            let rel = SIGN[s] * (p.px - book[2 - s]);
            let ahead = if rel > 0 {
                0
            } else if rel == 0 {
                book[4 - s]
            } else {
                p.rank
            };
            let mut order = Order {
                px: p.px,
                ahead,
                left: p.size,
            };
            let seen = &t[..n as usize];
            for &[u, side, px, lots] in &seen[seen.partition_point(|x| x[0] * MS < begin)..] {
                if u * MS >= until {
                    break;
                }
                if side as usize != s {
                    filled += order.take(s, px, lots)
                }
            }
        }
        let m = |i: usize| (w[i][2] + w[i][3]) as f64 / 2.;
        let change = SIGN[s] as f64 * (m(p.index + 2) - m(p.index));
        let edge = SIGN[s] as f64 * (m(p.index) - p.px as f64);
        metrics[0][p.key].update(p, filled, change, edge);
        if p.selected {
            metrics[1][p.key].update(p, filled, change, edge);
            metrics[2 + usize::from(p.wide)][p.key].update(p, filled, change, edge);
        }
    }
}

fn run(file: &std::path::Path, output: &mut impl Write) {
    let data = fs::read_to_string(file).unwrap();
    let mut it = data
        .split_ascii_whitespace()
        .map(|s| s.parse::<i64>().unwrap());
    let b = read::<5>(&mut it);
    let t = read::<4>(&mut it);
    let d: Vec<[Vec<i64>; 2]> = (0..it.next().unwrap())
        .map(|_| {
            std::array::from_fn(|_| {
                let n = it.next().unwrap();
                it.by_ref().take(n as usize).collect()
            })
        })
        .collect();
    let w = read::<8>(&mut it);
    assert!(it.next().is_none());
    let alt = fs::read_to_string(file.with_extension("venue"))
        .ok()
        .map(|s| {
            read::<4>(
                &mut s
                    .split_ascii_whitespace()
                    .map(|x| x.parse::<i64>().unwrap()),
            )
        });
    let name = file.file_stem().unwrap().to_str().unwrap();
    // Test-only, ex ante proposals before simulating the next trade.
    let mut audit = env::var_os("ETH9").map(|_| std::io::BufWriter::new(fs::File::create(file.with_extension("actions")).unwrap()));
    let mut learner = PublicServiceLearner::default();
    let mut scenarios = vec![
        "shadow",
        "debit",
        "spread",
        "both",
        "cal",
        "cal_pin",
        "joint",
        "zero",
        "touch",
        "reset",
        "pin",
        "fixed",
        "late",
        "unknown",
        "ordinary",
        "fixed_pin",
        "fixed_reset",
    ];
    if alt.is_some() {
        scenarios.extend(["venue", "venue_fixed"])
    }
    let mut books: Vec<_> = scenarios
        .iter()
        .map(|_| (Account::default(), 0usize))
        .collect();
    let end = b.last().unwrap()[0].min(t.last().unwrap()[0]) * MS;
    let mut seen = 0;
    let mut law = learner.law();
    let mut cap = [0.; 2];
    let mut avg_spread = 0.;
    let mut last_ms = 0;
    let mut queue = VecDeque::new();
    let mut metrics = [[Scores::default(); 4]; 4];
    for (g, &[arrival, ms, ask, bid, av, bv, i, n]) in w.iter().enumerate() {
        if arrival >= end {
            break;
        }
        mature(&mut queue, &mut metrics, &w, g, &t, &b, end);
        let best = [bid, ask];
        let shown = [bv, av];
        let m = (ask + bid) as f64 / 2.;
        while seen < n as usize && t[seen][0] <= ms {
            let [u, s, p, v] = t[seen];
            seen += 1;
            if v > 0 {
                learner.print(u as u64, 1 - s as usize, p, v).unwrap()
            }
        }
        if ms >= last_ms {
            learner
                .move_book(ms as u64, best, Some(shown), arrival as u64)
                .unwrap();
            last_ms = ms;
        } else {
            learner.break_path();
            continue;
        }
        if g % 16 == 0 {
            learner.retain_recent_spells(128);
            law = learner.law();
            let mut weight = 0.;
            cap = [0.; 2];
            avg_spread = 0.;
            for x in law.paths.iter() {
                assert!((x.start_ms + x.duration_ms + x.continuation_ms) <= ms as u64);
                if x.side == 0 && x.distance == 0 {
                    weight += x.weight;
                    avg_spread += x.weight * (x.best[1] - x.best[0]) as f64;
                }
                cap[x.side] += x.weight * x.prints.iter().map(|a| a.1).sum::<i64>() as f64;
            }
            if weight > 0. {
                avg_spread /= weight;
                cap = cap.map(|x| (x / weight).ceil())
            }
        }
        let ready = !law.paths.is_empty();
        let rows = &d[i as usize];
        let level = |s: usize, p: i64| {
            if p == best[s] {
                Some(shown[s])
            } else {
                depth(&rows[1 - s], p)
            }
        };
        let capacity = [0, 1].map(|s| {
            let mut total = 0;
            let mut z = best[s];
            while let Some(x) = level(s, z) {
                total += x;
                if total >= cap[s] as i64 {
                    return z;
                }
                z -= SIGN[s]
            }
            best[s]
        });
        for (&mode, (a, j)) in scenarios.iter().zip(&mut books) {
            let tr = if mode.starts_with("venue") {
                alt.as_ref().unwrap()
            } else {
                &t
            };
            let shift = if mode == "late" { MS - 1 } else { 0 };
            let advance = |a: &mut Account, j: &mut usize, until: i64| {
                while *j < tr.len() && tr[*j][0] * MS + shift < until {
                    let [u, s, p, v] = tr[*j];
                    *j += 1;
                    a.trade(&b, end, u * MS + shift, 1 - s as usize, p, v)
                }
            };
            advance(a, j, ms * MS);
            let q = a.q;
            let prior = a.orders;
            while a.observed < n as usize && t[a.observed][0] < ms {
                let [u, side, price, lots] = t[a.observed];
                let s = 1 - side as usize;
                if u * MS >= a.active_at[s] {
                    a.visible[s].take(s, price, lots);
                }
                a.observed += 1;
            }
            let closing = [(-q).max(0), q.max(0)];
            let old = prior.map(|o| o.left);
            let current = old.map(|l| usize::from(l > 0));
            let fixed = mode.starts_with("fixed") || mode == "venue_fixed";
            let px = [0, 1].map(|s| {
                if fixed {
                    if s == 0 {
                        (m - 23.5).floor() as i64
                    } else {
                        (m + 23.5).ceil() as i64
                    }
                } else if mode == "touch" || closing[s] > 0 || old[s] > 0 {
                    best[s]
                } else {
                    capacity[s]
                }
            });
            let size = [0, 1].map(|s| {
                let z = (2_000_000 + px[s] - 1) / px[s];
                if closing[s] > 0 {
                    if mode != "ordinary" || z <= closing[s] {
                        closing[s]
                    } else {
                        0
                    }
                } else if z + SIGN[s] * q <= 14 {
                    z
                } else {
                    0
                }
            });
            let mut act = current;
            if fixed {
                for s in 0..2 {
                    act[s] = if old[s] > 0
                        && (prior[s].px == px[s] || (mode != "fixed" && closing[s] > 0))
                    {
                        1
                    } else if size[s] > 0 {
                        2
                    } else {
                        0
                    };
                }
            } else if ready {
                let sides = [0, 1].map(|s| {
                    if size[s] > 0 {
                        Side::Quote {
                            price: px[s],
                            lots: size[s],
                        }
                    } else {
                        Side::Hold
                    }
                });
                let (base, allow) = action_set(sides, old, closing, old.map(|n| n > 0), [true; 2]);
                let choices = [0, 1].map(|s| {
                    let leg = |p: i64, lots: i64, h: i64, rest: bool| {
                        if lots == 0 {
                            return None;
                        }
                        let distance = SIGN[s] * (best[s] - p);
                        if distance < 0 {
                            return paired::Leg::unserved(lots);
                        }
                        let haircut = if q == 0 && matches!(mode, "spread" | "both") {
                            ((ask - bid) as f64 - avg_spread).max(0.) * 0.5
                        } else {
                            0.
                        };
                        let edge = SIGN[s] as f64 * (m - p as f64) - haircut;
                        if rest {
                            paired::observed_leg(h, distance as usize, lots, edge)
                        } else {
                            paired::Leg::planned(
                                &[(0., 1.)],
                                H,
                                |_| Some(h as f64),
                                distance as usize,
                                lots,
                                edge,
                            )
                        }
                    };
                    paired::Choices {
                        old: leg(prior[s].px, old[s], a.visible[s].ahead, true),
                        new: leg(px[s], size[s], level(s, px[s]).unwrap_or(0), false),
                        cancel_ns: Some(0),
                    }
                });
                let rate = if mode == "zero" { 0. } else { 1. / 70. };
                let aged = Tape::published(&law.paths, [Some(0); 2], 28, H)
                    .unwrap()
                    .at_age(q, (q != 0).then_some((arrival - a.start) as u64));
                if let Some((mut v, trace)) =
                    paired::evaluate(&aged, choices, q, [rate; 2], Some(shown))
                {
                    if q == 0 && matches!(mode, "debit" | "both") {
                        for (id, value) in v.iter_mut().enumerate() {
                            if let Some(score) = value {
                                for s in 0..2 {
                                    if [id % 3, id / 3][s] != 2 {
                                        continue;
                                    }
                                    let r = metrics[1][bucket(s, shown, px[s] != best[s])];
                                    if r.count > 0 {
                                        *score -=
                                            ((r.gross_pred[0] - r.gross) / r.count as f64).max(0.);
                                    }
                                }
                            }
                        }
                    }
                    a.rated += 1;
                    act = select_actions(v, current, base, allow, usize::from(q > 0));
                    if mode == "shadow" {
                        if let Some(k) = trace.moments {
                            for s in 0..2 {
                                if size[s] == 0 {
                                    continue;
                                }
                                let cross = if s == 0 {
                                    k.price_cross[0]
                                } else {
                                    [-k.price_cross[1][1], -k.price_cross[1][0]]
                                };
                                queue.push_back(Probe {
                                    index: g,
                                    side: s,
                                    px: px[s],
                                    size: size[s],
                                    rank: level(s, px[s]).unwrap(),
                                    key: bucket(s, shown, px[s] != best[s]),
                                    wide: (ask - bid) as f64 > avg_spread,
                                    selected: act[s] == 2,
                                    mean: k.mean[s],
                                    cross,
                                });
                            }
                        }
                    }
                    if mode.starts_with("cal") && q == 0 {
                        for s in 0..2 {
                            if act[s] == 2
                                && metrics[1][bucket(s, shown, px[s] != best[s])].gross <= 0.
                            {
                                act[s] = current[s];
                            }
                        }
                    }
                    if q == 0 && act.contains(&2) {
                        a.positive += 1;
                    }
                }
            }
            if let Some(log)=audit.as_mut() && matches!(mode,"shadow"|"joint") {
                writeln!(log,"{g} {mode} {q} {} {} {} {} {} {}",act[0],act[1],px[0],px[1],size[0],size[1]).unwrap();
            }
            if mode == "shadow" {
                continue;
            }
            advance(a, j, arrival);
            let book = at(&b, arrival);
            a.settle(mid(book));
            if a.q != q || a.orders.map(|o| o.left) != old {
                continue;
            }
            for s in 0..2 {
                let o = prior[s];
                let sign = SIGN[s];
                let touch = book[2 - s];
                let ahead = |p: i64| {
                    if sign * (p - touch) > 0 {
                        0
                    } else if p == touch {
                        book[4 - s]
                    } else if mode == "unknown" {
                        i64::MAX / 4
                    } else {
                        level(s, p).unwrap_or(i64::MAX / 4)
                    }
                };
                if closing[s] > 0 && old[s] > 0 {
                    let mut fresh = o;
                    fresh.ahead = ahead(o.px);
                    if sign * (o.px - book[1 + s]) < 0
                        && level(s, o.px).is_some()
                        && o.left * o.px >= 2_000_000
                    {
                        a.shadow = Some((s, o, fresh, 0));
                        if mode == "reset" || mode == "fixed_reset" {
                            a.active_at[s] = arrival;
                            a.visible[s] = Order {
                                ahead: level(s, o.px).unwrap(),
                                ..fresh
                            };
                            a.orders[s] = fresh;
                            continue;
                        }
                    }
                    if mode == "pin" || mode == "cal_pin" || (fixed && mode != "fixed") {
                        continue;
                    }
                }
                if act[s] == 1 {
                    continue;
                }
                a.orders[s] = Order::default();
                if act[s] == 2 {
                    if sign * (px[s] - book[1 + s]) >= 0
                        || (a.orders[1 - s].left > 0 && sign * (px[s] - a.orders[1 - s].px) >= 0)
                    {
                        a.rejected += 1;
                        continue;
                    }
                    assert!(size[s] > 0);
                    a.active_at[s] = arrival;
                    a.visible[s] = Order {
                        px: px[s],
                        left: size[s],
                        ahead: level(s, px[s]).unwrap_or(i64::MAX / 4),
                    };
                    a.orders[s] = Order {
                        px: px[s],
                        left: size[s],
                        ahead: ahead(px[s]),
                    };
                }
            }
        }
    }
    let mut score_file = fs::File::create(file.with_extension("scores")).unwrap();
    for (kind, z) in metrics.iter().enumerate() {
        for (k, r) in z.iter().enumerate() {
            writeln!(
                score_file,
                "{name},{kind},{k},{},{},{},{},{},{},{},{},{},{}",
                r.count,
                r.qty,
                r.realized,
                r.gross,
                r.mean[0],
                r.mean[1],
                r.cross[0],
                r.cross[1],
                r.gross_pred[0],
                r.gross_pred[1]
            )
            .unwrap();
        }
    }
    for (mode, (mut a, mut j)) in scenarios.into_iter().zip(books) {
        if mode == "shadow" {
            continue;
        }
        let tr = if mode.starts_with("venue") {
            alt.as_ref().unwrap()
        } else {
            &t
        };
        let shift = if mode == "late" { MS - 1 } else { 0 };
        while j < tr.len() && tr[j][0] * MS + shift < end {
            let [u, s, p, v] = tr[j];
            j += 1;
            a.trade(&b, end, u * MS + shift, 1 - s as usize, p, v)
        }
        let last = at(&b, end);
        let m = mid(last);
        a.advance(end);
        a.settle(m);
        let e = a.equity(m);
        let residual = e - a.closed as f64;
        let mut sum = 0.;
        for (u, p, n) in a.fifo.clone() {
            let g = (a.q.signum() * n) as f64 * (m - p as f64);
            sum += g;
            a.attribute(&b, (u, p), (end, None), a.q.signum() * n);
            a.age(end, u, n, g)
        }
        assert_eq!(residual, sum);
        assert_eq!(a.decomposition.iter().sum::<f64>(), e);
        assert_eq!(a.opens - a.exits, a.q.abs());
        let touch = a.cash + a.q * last[if a.q > 0 { 2 } else { 1 }];
        write!(output, "{name},{mode}").unwrap();
        for v in [
            a.filled,
            a.through,
            a.q,
            a.exits,
            a.tests,
            a.changes,
            a.rejected,
            a.rated,
            a.positive,
            a.tail_lots,
        ] {
            write!(output, ",{v}").unwrap()
        }
        for v in [
            e,
            a.closed as f64,
            residual,
            touch as f64,
            a.edge,
            a.adverse,
            e - a.edge - a.adverse,
            a.tail,
            a.delta,
            a.dd,
            a.decomposition[0],
            a.decomposition[1],
            a.decomposition[2],
            a.decomposition[3],
        ] {
            write!(output, ",{:.9}", v * 1e-5).unwrap()
        }
        writeln!(output, ",{},{}", a.area, a.max_age).unwrap()
    }
}
#[test]
#[ignore = "requires receipt-indexed public capture"]
fn continuous_eth() {
    let root = std::path::PathBuf::from(env::var("ETH8").unwrap());
    let mut files: Vec<_> = fs::read_dir(root)
        .unwrap()
        .map(|x| x.unwrap().path())
        .filter(|x| x.extension().is_some_and(|v| v == "txt"))
        .collect();
    files.sort();
    for f in files {
        let mut output = Vec::new();
        run(&f, &mut output);
        fs::write(f.with_extension("csv"), output).unwrap();
        eprintln!("done {:?}", f);
    }
}

#[test]
fn calibration_needs_both_public_watermarks() {
    let mut pending = VecDeque::from([Probe {
        index: 0,
        side: 0,
        px: 100,
        size: 2,
        rank: 1,
        key: 0,
        wide: false,
        selected: true,
        mean: [0., 1.],
        cross: [-1., 0.],
    }]);
    let b = [[1, 102, 100, 1, 1]];
    let trades = [[2, 1, 100, 2], [4, 1, 100, 2]];
    let mut w = [
        [MS, 1, 102, 100, 1, 1, 0, 0],
        [3 * MS, 3, 101, 99, 1, 1, 0, 1],
        [5 * MS, 5, 100, 98, 1, 1, 0, 1],
    ];
    let mut scores = [[Scores::default(); 4]; 4];
    mature(&mut pending, &mut scores, &w, 2, &trades, &b, 6 * MS);
    assert_eq!(scores[1][0].count, 0);
    w[2][7] = 2;
    mature(&mut pending, &mut scores, &w, 2, &trades, &b, 6 * MS);
    mature(&mut pending, &mut scores, &w, 2, &trades, &b, 6 * MS);
    assert_eq!(scores[1][0].count, 1);
    assert_eq!(scores[1][0].qty, 1);
    assert_eq!(scores[1][0].gross, -1.);
}

#[test]
fn partial_flip_separates_closed_and_censored_lots() {
    let mut a = Account::default();
    a.orders = [
        Order {
            px: 100,
            left: 3,
            ahead: 1,
        },
        Order {
            px: 104,
            left: 3,
            ahead: 0,
        },
    ];
    let b = [[1, 102, 100, 1, 1], [3, 104, 102, 1, 1]];
    a.trade(&b, 6 * MS, 2 * MS, 0, 100, 3);
    a.trade(&b, 6 * MS, 4 * MS, 1, 104, 3);
    assert_eq!((a.closed, a.q, a.start), (8, -1, 4 * MS));
    assert_eq!(a.fifo, VecDeque::from([(4 * MS, 104, 1)]));
    assert_eq!(a.equity(103.), 9.);
}
