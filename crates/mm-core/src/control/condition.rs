//! Fixed-book conditional flow shared by path observation and pricing.
use crate::{Result, joint::hawkes::{MarkLaw, Memory, Parameters}};
use super::model::MarketLaw;

#[derive(Clone, Copy, Debug)]
pub(super) struct MarkMoments {
    pub lots: [f64; 2],
    pub strength: [f64; 2],
    pub packet: f64,
}

// The first moments depend on the marked quantities and packet histogram.
// A new baseline, decay basis or excitation tensor alone does not change them.
struct MomentCache {
    marks: [MarkLaw; 2],
    scales: [f64; 2],
    packets: Vec<(u64, u64)>,
    value: MarkMoments,
}

thread_local! {
    static MOMENTS: std::cell::RefCell<Option<MomentCache>> =
        const { std::cell::RefCell::new(None) };
}

pub(super) fn moments(law: &MarketLaw) -> Result<MarkMoments> {
    let p = &law.parameters;
    let [a, b] = p.channels.as_slice() else { return Err("expected two aggressor channels".into()); };
    let scales = [a.mark_scale, b.mark_scale];
    MOMENTS.with(|slot| {
        let mut cache = slot.borrow_mut();
        if let Some(previous) = cache.as_mut()
            && previous.scales == scales && previous.marks[0] == a.marks && previous.marks[1] == b.marks
        {
            if previous.packets != p.packet_sizes {
                previous.value.packet = p.packet_mean()?;
                previous.packets.clone_from(&p.packet_sizes);
            }
            return Ok(previous.value);
        }
        let value = MarkMoments {
            lots: [a.marks.mean_lots()?, b.marks.mean_lots()?],
            strength: [a.marks.mean_strength(a.mark_scale)?, b.marks.mean_strength(b.mark_scale)?],
            packet: p.packet_mean()?,
        };
        *cache = Some(MomentCache {
            marks: [a.marks.clone(), b.marks.clone()], scales, packets: p.packet_sizes.clone(), value,
        });
        Ok(value)
    })
}

pub(crate) fn intensities(
    law: &MarketLaw, memory: &[Vec<f64>], features: &[f64],
) -> Result<(Vec<f64>, Vec<f64>)> {
    let p = &law.parameters;
    Memory::validate_coordinates(p, memory)?;
    let base = p.baseline(features)?;
    let rates = Memory::excited_rates(p, memory, base.clone())?;
    Ok((base, rates))
}

/// First dyadic endpoints for the entry clock and the two distinct
/// passive exit directions. Each normalized channel integral is its
/// expected packet-equivalent flow, including mixed-direction packets.
/// This first moment never substitutes for observed FIFO service.
pub(super) fn packet_windows(
    p: &Parameters, memory: &[Vec<f64>], base: &[f64], rate: f64,
    lag: u64, moments: MarkMoments,
) -> Result<([u64; 2], [[f64; 2]; 3])> {
    if !lag.is_power_of_two() || !rate.is_finite() || rate <= 0.
        || !moments.packet.is_finite() || moments.packet < 1. {
        return Err("Unknown: no packet clock".into());
    }
    let double = |t: u64| t.checked_mul(2).ok_or("Unknown: packet clock overflow");
    let first = double(lag)?;
    // The instantaneous rate seeds the search only. Verify both neighbors
    // with integrated future excitation and memory at the release origin.
    let guess = ((lag as f64 + 1e9 / rate).ceil() as u64)
        .checked_next_power_of_two().unwrap_or(1 << 63).max(first);
    let mut pair = [guess; 2];
    let evaluate = |[h, r]: [u64; 2]| crate::joint::response::conditional_marks(
        p, memory, base, [lag, h, r], moments.packet, moments.strength,
    );
    let mut counts = evaluate(pair)?;
    for phase in 0..2 {
        // Entry can occur on either side. A buy fill requires a buy
        // aggressor for passive exit, and a sell fill a sell aggressor.
        // Price every action and Keep at one shared terminal cut.
        let enough = |m: &[[f64; 2]; 3]| if phase == 0 {
            m[1].iter().sum::<f64>() >= moments.packet
        } else {
            m[2].iter().all(|&n| n >= moments.packet)
        };
        let trial = |mut pair: [u64;2], t| {
            pair[phase..].fill(t);
            pair
        };
        if !enough(&counts) {
            loop {
                pair = trial(pair, double(pair[phase])?);
                counts = evaluate(pair)?;
                if enough(&counts) { break; }
            }
        } else {
            while pair[phase] > first {
                let shorter = trial(pair, pair[phase] / 2);
                let next = evaluate(shorter)?;
                if !enough(&next) { break; }
                pair = shorter;
                counts = next;
            }
        }
    }
    Ok((pair, counts))
}

pub(super) fn coordinates(
    [waiting, live, exit]: [[f64; 2]; 3], lag: u64, horizon_ns: u64, moments: MarkMoments,
    [buy, sell]: [usize; 2], imbalance: f64,
) -> Result<[f64; 5]> {
    let lots = moments.lots;
    let pressure = |counts: [f64; 2], units: [f64; 2]| {
        let positive = counts[buy] * units[buy];
        let negative = counts[sell] * units[sell];
        (positive - negative) / (positive + negative)
    };
    let x = [
        pressure(waiting, [1.; 2]),
        ((live[buy] + live[sell]) / ((horizon_ns - lag) as f64 * 1e-9)).ln_1p(),
        pressure(live, lots),
        pressure(exit, lots),
        imbalance,
    ];
    if x.iter().any(|v| !v.is_finite()) { return Err("Unknown: nonfinite QR coordinate".into()); }
    Ok(x)
}

#[test]
fn packet_clock_preserves_long_exposure_and_counts_packets_once() {
    let p = crate::joint::response::conditional_flow_tests::parameters();
    let moments = MarkMoments { packet: 2., strength: [0.25; 2], lots: [3.5; 2] };
    let lag = 1 << 21;
    let (pair, counts) = packet_windows(&p, &[vec![0.],vec![0.]],
        &[0.05, 0.01], 0.06, lag, moments).unwrap();
    assert_eq!(pair, [1 << 34, 1 << 37]);
    for phase in [1,2] {
        assert!((counts[phase][0] - 0.1 * (pair[phase - 1] - lag) as f64 * 1e-9).abs() < 1e-12);
    }
}

#[test]
fn release_clock_propagates_the_decaying_burst_and_checks_both_neighbors() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.excitation[0][0][0] = 0.25;
    let moments = MarkMoments { packet: 2., strength: [0.25; 2], lots: [3.5; 2] };
    let lag = 1 << 21;
    let memory = [vec![6.],vec![0.]];
    let base = [0.1,0.1];
    let ([h,r], counts) = packet_windows(&p, &memory, &base, 1.7, lag, moments).unwrap();
    assert!(r > h);
    for (phase, clocks) in [(1,[lag,h/2,r]), (2,[lag,h,r/2])] {
        let shorter = crate::joint::response::conditional_marks(&p, &memory, &base,
            clocks, moments.packet, moments.strength).unwrap();
        let exposure = |x: [f64; 2]| if phase == 1 { x[0] + x[1] } else { x[0].min(x[1]) };
        assert!(exposure(shorter[phase]) < moments.packet);
        assert!(exposure(counts[phase]) >= moments.packet);
    }
}

#[test]
fn equal_total_flow_changes_passive_exit_exposure() {
    let p = crate::joint::response::conditional_flow_tests::parameters();
    let moments = MarkMoments { packet: 2., strength: [0.25; 2], lots: [3.5; 2] };
    let solve = |base: [f64; 2]| packet_windows(&p, &[vec![0.],vec![0.]],
        &base, 10., 1 << 21, moments).unwrap();
    let ([h,r], _) = solve([5.,5.]);
    let (a, ca) = solve([9.,1.]);
    let (b, cb) = solve([1.,9.]);
    assert_eq!(a, b);
    assert_eq!(a[0], h);
    assert!(a[1] > r);
    assert!(ca[2][0] > ca[2][1] && cb[2][0] < cb[2][1]);
}

/// A second observation scale. Extrapolate the packet windows' *mean* lot
/// rates to residual FIFO service, entry and inventory demand. This proposes
/// clocks only. Recompute the actual integrated law at those endpoints.
/// Both actions share the same cut, even under highly asymmetric flow.
pub(super) fn queue_label(
    [lag,h,r]: [u64;3], depth: [i64;2], spread: i64, channels: [usize;2],
    counts: [[f64;2];3], moments: MarkMoments, minimum: [Option<i64>;2],
    inventory: i64, working: [Option<(i64, i64)>; 2],
) -> Option<[u64;3]> {
    let stretch = |t: u64, phase: usize, side: usize| {
        let i = channels[side];
        // Account for offsetting inventory before estimating the demand
        // created by a fill on the other side. Positive means this side
        // would reduce the current position.
        let signed = if side == 0 { inventory.saturating_neg() } else { inventory };
        let release = signed.max(0);
        let (ahead, remaining) = working[side].unwrap_or((depth[side], 0));
        let demand = if phase == 1 {
            // The first serviceable lot changes the decision state. Waiting
            // for the slowest full order exposes unrelated market regimes.
            if remaining == 0 && spread > 1 { return Some(t); }
            ahead.checked_add(1)?
        } else {
            // A withdrawn generation is replaced at external touch.
            // A funded survivor keeps its own outstanding prefix.
            let other = working[1-side].map(|(_, n)| n).or(minimum[1-side])?;
            let residual = other.saturating_add(signed).max(0);
            let fresh = if residual > 0 { depth[side].checked_add(residual)? } else { 0 };
            let carried = if inventory == 0 && working[1-side].is_some() && remaining <= other {
                remaining
            } else { remaining.min(release) };
            let carry = if carried > 0 {
                ahead.checked_add(carried)?
            } else { 0 };
            fresh.max(carry)
        };
        if ahead < 0 || remaining < 0 || demand < 0 { return None; }
        if demand == 0 { return Some(t); }
        let lots = counts[phase][i] * moments.lots[i];
        if !lots.is_finite() || lots <= 0. { return None; }
        let ns = lag as f64 + (t-lag) as f64 * (demand as f64 / lots);
        (ns.ceil() as u64).checked_next_power_of_two().map(|v| v.max(t))
    };
    // First service can occur on either side. The shared release window
    // must still cover either residual direction, including the slow one.
    let hold = stretch(h,1,0)?.min(stretch(h,1,1)?);
    let release = stretch(r,2,0)?.max(stretch(r,2,1)?);
    hold.checked_add(release)?;
    (hold != h || release != r).then_some([lag,hold,release])
}

#[test]
fn reverse_clock_nets_existing_inventory_before_extrapolating_queue() {
    for (q, channels, depth) in [(10,[0,1],[1000,0]),(-10,[1,0],[0,1000])] {
        let moments = MarkMoments { packet: 1., strength: [1.;2], lots: [1.;2] };
        // A ten-lot fill can only flatten. The deep opposite queue
        // affects H, but must not inflate the subsequent R.
        let clocks = queue_label([1,8,8],depth,1,channels,
            [[1.;2],[1024.;2],[1.,20.]],moments,[Some(10);2],q,[None;2]);
        assert_eq!(clocks,None);
    }
}
