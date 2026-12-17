//! Frozen origin forecasts and realized path labels stay immutable. The
//! coordinates used for a new decision change with the fitted law.
use super::{Sample, Surface, X};
use crate::Result;
use crate::joint::hawkes::Parameters;
use crate::control::{
    condition::{self, MarkMoments},
    model::MarketLaw,
};
use std::sync::Arc;

// Immutable per publication. Reconstructing an alternate grid must
// verify the CURRENT basis, not compare an origin to its own digest.
#[derive(Debug)]
pub(super) struct Projection {
    parameters: Parameters,
    basis: [u8;32],
    moments: MarkMoments,
    directions: [usize;2],
}

impl Sample {
    pub(super) fn alternate(&self, projection: &Projection, [lag, h, r]: [u64; 3]) -> Result<(Self,[f64;2])> {
        let mut row = self.clone();
        row.lag = lag;
        row.h = h;
        row.release_ns = r;
        row.start.cancel = row.start.cancel.filter(|&v| v < h);
        row.start.amend = row.start.amend.filter(|&v| v < h);
        let (x,flow) = row.projected_coordinates(&projection.parameters, &projection.basis,
            projection.moments, projection.directions)?;
        row.x = x;
        row.start.qr.copy_from_slice(&row.x[..5]);
        Ok((row,flow))
    }

    fn projected_coordinates(
        &self,
        parameters: &Parameters,
        basis: &[u8; 32],
        moments: MarkMoments,
        directions: [usize; 2],
    ) -> Result<(X,[f64;2])> {
        if &self.origin_basis != basis {
            return Err("unreconstructable path memory".into());
        }
        let imbalance = self.start.qr[4];
        let base = parameters.baseline(&[1., imbalance])?;
        let counts = crate::joint::response::conditional_marks(
            parameters,
            &self.origin_memory,
            &base,
            [self.lag, self.h, self.release_ns],
            moments.packet,
            moments.strength,
        )?;
        let mut x = Surface::coordinates(&self.start);
        x[..5].copy_from_slice(&condition::coordinates(
            counts, self.lag, self.h, moments, directions, imbalance,
        )?);
        let [buy,sell] = directions;
        Ok((x,[sell,buy].map(|i| counts[1][i]*moments.lots[i])))
    }
}

impl Surface {
    pub(in crate::control) fn bound_to(&self, law: &MarketLaw) -> bool {
        self.parameter_hash == law.parameters_sha256
            && self.market_origin == law.time_origin_ns
            && self.instrument == law.instrument
            && self.features == law.features
    }

    pub(crate) fn bind_market(&mut self, law: &MarketLaw) -> Result<()> {
        if self.bound_to(law) && self.timeline.law.is_some() {
            return Ok(());
        }
        // Match MarketLaw::shares_memory_basis. Mark probabilities, baseline
        // and excitation change predictions, not the stored memory definition.
        let channels: Vec<_> = law
            .parameters
            .channels
            .iter()
            .map(|c| (c.kind, c.mark_scale))
            .collect();
        let hash = crate::joint::controller::fingerprint(&(
            &law.instrument,
            law.time_origin_ns,
            &law.features,
            &law.parameters.beta,
            channels,
        ))?;
        let basis = crate::journal::parse_hex(&hash).ok_or("invalid memory fingerprint")?;
        let moments = condition::moments(law)?;
        let directions = [
            law.channel_for_aggressor(1)?,
            law.channel_for_aggressor(-1)?,
        ];
        let project = |row: &mut Sample| {
            let x = row.projected_coordinates(&law.parameters, &basis, moments, directions);
            row.projected = x.is_ok();
            if let Ok((x,_)) = x {
                row.x = x;
            }
        };
        // Deterministic bounded work once per parameter change. No future
        // prices or service are used in the coordinate transform.
        let mut scale = super::scale::Scale::default();
        self.unprojected = 0;
        for row in Arc::make_mut(&mut self.samples).iter_mut() {
            let row = Arc::make_mut(row);
            project(row);
            if row.projected {
                scale.learn(row);
            } else {
                self.unprojected += 1;
            }
        }
        for row in Arc::make_mut(&mut self.active) {
            project(row);
        }
        self.timeline.law = Some(Arc::new(Projection {
            parameters: law.parameters.clone(), basis, moments, directions,
        }));
        self.scale = Arc::new(scale);
        if self.origin_basis != basis {
            self.recent_clocks = None;
            self.indexed_clocks = None;
        }
        self.origin_basis = basis;
        self.market_origin = law.time_origin_ns;
        self.features.clone_from(&law.features);
        self.instrument.clone_from(&law.instrument);
        self.parameter_hash.clone_from(&law.parameters_sha256);
        Ok(())
    }
}

#[test]
fn queue_change_during_packet_freezes_its_own_origin_once() {
    use super::{BookCut, fixture_law};
    let mut surface = Surface::default();
    let law = fixture_law();
    surface.bind_market(&law).unwrap();
    let mut book = BookCut {
        at: 1,
        price: [99, 100],
        depth: [2, 2],
        ..Default::default()
    };
    for (at, queue) in [(1, None), (2, Some([2, 16, 32])), (3, Some([2, 16, 32]))] {
        book.at = at;
        book.depth[0] = at as i64 + 1;
        surface.observe_clocks(
            book.clone(),
            Some(((8, 2, 8), queue)),
            vec![vec![0.]; 2],
            &law, 0,
            |s, _| Some(book.depth[s]),
        );
    }
    assert_eq!(surface.started, 2);
    assert_eq!(surface.additional_labels, 1);
    assert_eq!(surface.active[0].start.at, 1);
    let queue = &surface.active[1];
    assert_eq!((queue.start.at, queue.h, queue.release_ns), (2, 16, 32));
    assert_eq!(queue.start.depth, [3, 2]);
    book.at = 50;
    surface.observe(book, None, vec![], &law, |_, _| Some(2));
    assert_eq!(surface.matured, 2);
}

#[test]
fn short_prior_clock_can_restart_while_long_primary_is_covered() {
    use super::{BookCut, fixture_law};
    let mut surface = Surface::default();
    let law = fixture_law();
    surface.bind_market(&law).unwrap();
    for (at, h) in [(1, 8), (2, 32), (17, 32), (18, 32)] {
        let book = BookCut {
            at,
            price: [99, 100],
            depth: [2, 2],
            ..Default::default()
        };
        surface.observe_clocks(
            book,
            Some(((h, 2, h), None)),
            vec![vec![0.]; 2],
            &law, 0,
            |_, _| Some(2),
        );
    }
    assert_eq!(surface.matured, 1);
    assert_eq!(surface.started, 3);
    assert_eq!(surface.active.len(), 2);
    assert_eq!(surface.active[1].start.at, 17);
    assert_eq!(surface.active[1].h, 8);
}
