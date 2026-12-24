from pathlib import Path
p=Path('crates/mm-core/src/control/passage.rs')
s=p.read_text()
i=s.index('    pub(super) fn ahead')
s=s[:i]+'''    /// Exposure to isolated public prints that pass the initial queue.
    /// This is a local flow score, not a private fill or a cumulative order P&L.
    /// The same mark carries both its volume and mid jump. No multiplication
    /// of a marginal crossing estimate by an unconditional price prediction.
    pub(super) fn marked_flow(&self, marks: &[(f64,f64,f64)], per_mark: f64,
                              lots: i64, sign: f64, net_width: f64) -> Option<MarkedFlow> {
        if lots <= 0 || self.remaining.is_some_and(|n| n < lots)
            || !(per_mark > 0. && per_mark.is_finite() && net_width.is_finite()) {
            return None;
        }
        let &(end, volume) = self.knots.last()?;
        let mut flow = MarkedFlow::default();
        for b in self.branches.iter() {
            let rate = b.probability * (volume-b.consumed) / per_mark / (end as f64 * 1e-9);
            for &(ordinary,jump,weight) in marks {
                let mass = rate * weight;
                let reach = (ordinary-b.ahead).clamp(0.,lots as f64);
                flow.observed_rate += mass;
                flow.lot_rate += mass * reach;
                flow.adverse_rate -= mass * reach * sign * jump;
            }
        }
        flow.net_rate = flow.lot_rate * net_width - flow.adverse_rate;
        (flow.observed_rate.is_finite() && flow.observed_rate>0. && flow.lot_rate>0.
            && flow.net_rate.is_finite()).then_some(flow)
    }

'''+s[i:]
s+='''
#[derive(Default, Copy, Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct MarkedFlow {
    pub observed_rate: f64,
    pub lot_rate: f64,
    pub adverse_rate: f64,
    pub net_rate: f64,
}

#[test]
fn same_marginals_opposite_queue_selection() {
    let q = Passage::linear(1.,1.,0,1_000_000_000);
    let law = [(1.,1.,0.5),(2.,-1.,0.5)];
    let x = q.marked_flow(&law,1.,1,1.,0.5).unwrap();
    let y = q.marked_flow(&[(1.,-1.,0.5),(2.,1.,0.5)],1.,1,1.,0.5).unwrap();
    assert_eq!(x.lot_rate,y.lot_rate);
    assert_eq!((x.net_rate,y.net_rate),(-0.25,0.75));
    assert_eq!(q.marked_flow(&law,1.,1,-1.,0.5),Some(y));
    assert!(q.marked_flow(&[(1.,1.,1.)],1.,1,1.,0.5).is_none());
}

#[test]
fn tail_is_capped_before_weighting_and_missing_mass_stays_missing() {
    let q=Passage::linear(4.,1.,0,1_000_000_000);
    let x=q.marked_flow(&[(10.,-1.,0.25)],1.,2,1.,0.5).unwrap();
    assert_eq!((x.observed_rate,x.lot_rate,x.net_rate),(0.25,0.5,-0.25));
}
'''
p.write_text(s)
p=p.with_name('quote.rs')
s=p.read_text()
a=s.index('pub struct Priority {')
b=s.index('// Pre-reserve',a)
s=s[:a]+'''pub struct Priority {
    pub keep: Option<super::passage::MarkedFlow>,
    pub replace: Option<super::passage::MarkedFlow>,
}

// Both choices have already passed independent risk and funding constraints.
// Compare the public opportunity carried by aligned (volume, jump) marks.
// The full block's average inventory cost is conservative for partial fills
// by convexity. Do not add the same unconditional price move a second time.
fn opportunity(
    clock: &super::fair::ServiceClock<'_>, i: &ControlInputs<'_>, f: &Fair,
    risk: &[super::risk::SideRisk;2], s: usize, before: i64,
    price: i64, lots: i64, entry: super::passage::Entry<'_>,
) -> Option<super::passage::MarkedFlow> {
    if lots<=0 || !i.depth.ladder(s) || f.partial_depth { return None; }
    let row=f.ladder.get(super::risk::distance(i,s,price)?)?;
    let release=row.release[s].as_ref()?;
    let law=clock.event_law(release,s)?;
    let queue=super::passage::Passage::at(clock,row,s,entry)?;
    let sign=[1.,-1.][s];
    let width=sign*(f.mid-price as f64) - risk[s].required_width()
        - super::risk::reservation_cost(risk,s,before,lots,f);
    queue.marked_flow(&law.marks,release.lots_per_mark,lots,sign,width)
}

impl Priority {
    fn improves(self) -> bool {
        matches!((self.keep,self.replace),(Some(a),Some(b)) if b.net_rate>0. && b.net_rate>a.net_rate)
    }
}

'''+s[b:]
a=s.index('        let retain = can_keep')
b=s.index('        } else if size[s] <= 0',a)
s=s[:a]+'''        sides[s] = if size[s] <= 0'''+s[b+len('        } else if size[s] <= 0'):]
a=s.index('    // Both legs see the same')
s=s[:a]+'''    // Compare funded blocks, never an unfunded wish. An unidentified
    // improvement cannot displace an independently admissible generation.
    for s in 0..2 {
        let (Some(o),Side::Quote {price,lots})=(old[s],sides[s]) else { continue };
        if !can_keep[s] || !i.contract.capabilities.amend_loses_priority { continue; }
        use super::passage::Entry;
        let check=Priority {
            keep: opportunity(&clock,i,&fair,&keep,s,before[s],o.price_ticks,held[s],Entry::Resting(o)),
            replace: opportunity(&clock,i,&fair,&risk,s,before[s],price,lots,Entry::Planned),
        };
        priority_checks[s]=Some(check);
        if !check.improves() {
            sides[s]=Side::Hold;
            size[s]=held[s];
            eligibility[s]=Eligibility::RetainPriority;
        }
    }
'''+s[a:]
a=s.index('fn worth_resizing')
b=s.index('    // Long 154',a)
s=s[:a]+'''#[test]
fn replacement_requires_identified_positive_increment_and_funding() {
    let flow=|net_rate| Some(super::passage::MarkedFlow {net_rate,..Default::default()});
    let better=|keep,replace| Priority {keep,replace}.improves();
    assert!(!better(None,flow(2.)));
    assert!(!better(flow(2.),None));
    assert!(!better(flow(2.),flow(2.)));
    assert!(!better(flow(-2.),flow(-1.)));
    assert!(better(flow(2.),flow(3.)));
'''+s[b:]
p.write_text(s)
