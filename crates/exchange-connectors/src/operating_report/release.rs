//! Local booking-clock exposure between reconciled cuts. A batch is
//! indivisible. Never infer a fill order or flat interval inside it.
use crate::Result;
use serde::Serialize;

#[derive(Debug, Clone, Serialize, Default)]
pub struct InventoryRelease {
    pub long_ns: u64,
    pub short_ns: u64,
    pub flat_ns: u64,
    pub absolute_quantity_atom_ns: u128,
    pub peak_absolute_quantity_atoms: u64,
    pub added_quantity_atoms: u128,
    pub released_quantity_atoms: u128,
    pub quantity_weighted_observed_seconds: Option<f64>,
    pub multi_fill_batches: usize,
    pub sign_reversals: usize,
    pub current_direction_observed_ns: Option<u64>,
    pub inherited_observed_ns: Option<u64>,
    pub inherited_released: Option<bool>,
    pub outstanding_observed_ns: Option<u64>,
    pub completed_spells: usize,
    pub completed_mean_seconds: Option<f64>,
    pub completed_second_seconds_squared: Option<f64>,
    pub completed_max_ns: Option<u64>,
}

#[derive(Clone)]
pub(crate) struct Clock {
    start: u64,
    last: u64,
    onset: u64,
    direction_since: u64,
    position: i64,
    initial: u64,
    inherited: bool,
    duration: u64,
    squared: u128,
    out: InventoryRelease,
}

impl Clock {
    pub(crate) fn new(start: u64, position: i64) -> Self {
        let initial = position.unsigned_abs();
        Self {
            start,
            last: start,
            onset: start,
            direction_since: start,
            position,
            initial,
            inherited: initial != 0,
            duration: 0,
            squared: 0,
            out: InventoryRelease {
                peak_absolute_quantity_atoms: initial,
                ..Default::default()
            },
        }
    }

    fn accrue(&mut self, now: u64) -> Result<()> {
        let dt = now
            .checked_sub(self.last)
            .ok_or("inventory booking clock regressed")?;
        self.last = now;
        // Nonoverlapping slices total at most u64::MAX nanoseconds.
        match self.position.signum() {
            1 => self.out.long_ns += dt,
            -1 => self.out.short_ns += dt,
            _ => self.out.flat_ns += dt,
        }
        self.out.absolute_quantity_atom_ns +=
            u128::from(self.position.unsigned_abs()) * u128::from(dt);
        Ok(())
    }

    pub(crate) fn batch(&mut self, now: u64, net: i128, fills: usize) -> Result<()> {
        self.accrue(now)?;
        self.out.multi_fill_batches += usize::from(fills > 1);
        let next = i128::from(self.position)
            .checked_add(net)
            .and_then(|q| i64::try_from(q).ok())
            .ok_or("booked inventory exceeds quantity range")?;
        let prior = self.position.unsigned_abs();
        let after = next.unsigned_abs();
        let changed = self.position.signum() != next.signum();
        if changed { self.direction_since = now; }
        let retained = if changed { 0 } else { prior.min(after) };
        self.out.released_quantity_atoms += u128::from(prior - retained);
        self.out.added_quantity_atoms += u128::from(after - retained);
        self.out.peak_absolute_quantity_atoms = self.out.peak_absolute_quantity_atoms.max(after);
        self.out.sign_reversals += usize::from(changed && prior > 0 && after > 0);
        if prior > 0 && after == 0 {
            let ns = now - self.onset;
            if self.inherited {
                self.out.inherited_observed_ns = Some(ns);
                self.out.inherited_released = Some(true);
                self.inherited = false;
            } else {
                self.out.completed_spells += 1;
                self.out.completed_max_ns = Some(self.out.completed_max_ns.unwrap_or(0).max(ns));
                self.duration += ns;
                self.squared += u128::from(ns) * u128::from(ns);
            }
        }
        if prior == 0 && after > 0 {
            self.onset = now;
        }
        self.position = next;
        Ok(())
    }

    pub(crate) fn finish(mut self, now: u64, position: i64) -> Result<InventoryRelease> {
        self.accrue(now)?;
        let out = &mut self.out;
        let exposed = u128::from(self.initial) + out.added_quantity_atoms;
        if self.position != position
            || exposed != out.released_quantity_atoms + u128::from(position.unsigned_abs())
            || out.long_ns + out.short_ns + out.flat_ns != now - self.start
        {
            return Err("booked inventory does not reconcile to operating cuts".into());
        }
        if position != 0 {
            out.current_direction_observed_ns = Some(now - self.direction_since);
            out.outstanding_observed_ns = Some(now - self.onset);
            if self.inherited {
                out.inherited_observed_ns = out.outstanding_observed_ns;
                out.inherited_released = Some(false);
            }
        }
        // The two censored durations coincide for a carried position
        // that never closed. It contributes just once to observed time.
        let accounted = self.duration
            + out.inherited_observed_ns.unwrap_or(0)
            + if self.inherited {
                0
            } else {
                out.outstanding_observed_ns.unwrap_or(0)
            };
        if accounted != out.long_ns + out.short_ns {
            return Err("inventory spell durations do not reconcile".into());
        }
        if exposed != 0 {
            out.quantity_weighted_observed_seconds =
                Some(out.absolute_quantity_atom_ns as f64 / exposed as f64 / 1e9);
        }
        if out.completed_spells != 0 {
            out.completed_mean_seconds =
                Some(self.duration as f64 / out.completed_spells as f64 / 1e9);
            out.completed_second_seconds_squared =
                Some(self.squared as f64 / out.completed_spells as f64 / 1e18);
        }
        Ok(self.out)
    }
}

#[test]
fn reversal_changes_direction_without_fabricating_flat() {
    let mut clock = Clock::new(0, 0);
    clock.batch(1, 100, 1).unwrap();
    clock.batch(6, -120, 1).unwrap();
    let out = clock.finish(9, -20).unwrap();
    assert_eq!((out.released_quantity_atoms, out.added_quantity_atoms), (100, 120));
    assert_eq!((out.sign_reversals, out.completed_spells), (1, 0));
    assert_eq!(out.current_direction_observed_ns, Some(3));
    assert_eq!(out.outstanding_observed_ns, Some(8));
}
