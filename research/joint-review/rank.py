from pathlib import Path
p=Path('crates/mm-core/src/control/passage.rs')
s=p.read_text().replace('    pub(super) fn ahead','''    pub(super) fn capped(mut self,lots:i64) -> Option<Self> {
        if lots<=0 {return None}
        self.remaining=Some(self.remaining.map_or(lots,|n| n.min(lots)));
        Some(self)
    }

    pub(super) fn ahead''')
s=s.replace('        net_width: f64,','        net_width: f64,\n        current_bound: Option<f64>,').replace('                flow.observed_rate += mass;', '''                // Enclose all cancellation allocations consistent with the
                // external bound. A profitable mark contributes most from
                // the front, a losing one from the back (and vice versa).
                let payoff=mass*(net_width+sign*jump);
                let (lo,hi)=match current_bound {
                    Some(bound) => ((ordinary-bound).clamp(0.,lots as f64), ordinary.min(lots as f64)),
                    None => (reach,reach),
                };
                flow.upper_rate+=(payoff*lo).max(payoff*hi);
                flow.lower_rate+=(payoff*lo).min(payoff*hi);
                flow.observed_rate += mass;''').replace('            && flow.net_rate.is_finite())','            && flow.lower_rate.is_finite() && flow.upper_rate.is_finite()\n            && flow.net_rate.is_finite())').replace('    pub net_rate: f64,','    pub net_rate: f64,\n    pub lower_rate: f64,\n    pub upper_rate: f64,')
s=s.replace(', 0.5).unwrap();',', 0.5,None).unwrap();').replace(', 0.5)\n        .unwrap();',', 0.5,None)\n        .unwrap();').replace(', 0.5), Some(y)',', 0.5,None), Some(y)').replace(', 0.5).is_none()',', 0.5,None).is_none()')
s+='''
#[test]
fn rank_uncertainty_can_reverse_sign() {
    let law=[(1.,1.,0.5),(2.,-1.,0.5)];
    let q=Passage::linear(1.,10.,0,10_000_000_000);
    let x=q.marked_flow(&law,1.,1,1.,0.5,Some(1.)).unwrap();
    assert_eq!((x.lower_rate,x.net_rate,x.upper_rate),(-0.25,-0.25,0.5));
    let limited=q.capped(2).unwrap();
    assert_eq!(limited.time(3.),None);
    assert!(limited.integral(2.,3.)>=5.);
}
'''
p.write_text(s)
p=p.with_name('risk.rs')
s=p.read_text().replace('super::quote::Side::Quote { price, .. } if f.entry_clock_supported','super::quote::Side::Quote { price, lots } if f.entry_clock_supported').replace('distance(i, r, price).and_then(|d| Passage::at(clock, f.ladder.get(d)?, r, Entry::Planned)),','distance(i, r, price).and_then(|d| Passage::at(clock, f.ladder.get(d)?, r, Entry::Planned)?.capped(lots)),')
p.write_text(s)
p=p.with_name('quote.rs')
s=p.read_text().replace('    let queue=super::passage','''    let bound=match &entry {
        super::passage::Entry::Resting(o)=>Some(o.queue_ahead_lots?.upper),
        _=>None,
    };
    let queue=super::passage''').replace('release.lots_per_mark,lots,sign,width)','release.lots_per_mark,lots,sign,width,bound)').replace('b.net_rate>0. && b.net_rate>a.net_rate','b.lower_rate>0. && b.lower_rate>a.upper_rate').replace('MarkedFlow {net_rate,..Default','MarkedFlow {net_rate,lower_rate:net_rate,upper_rate:net_rate,..Default')
a=s.index('    // Compare funded blocks')
b=s.index('    // Both legs see',a)
c=s.index('    for s in 0..2 {\n        // Normalize after',b)
block=s[b:c]
block=block.replace('    let original = sides;', '    let original = sides;')
block=block.replace('        risk[s].risk_limit_lots = limits[s];\n','')
s=s[:a]+'''    // A projection only shrinks a quote or moves it to Hold/Withdraw.
    // A retained order can only be withdrawn. Recheck the peer whenever
    // its proposed reverse quantity changes, without an iteration cutoff.
    let final_limits = loop {
'''+''.join('    '+line for line in block.splitlines(True))+'''        if sides != original {continue}
        for s in 0..2 {
            let Side::Quote {price,lots}=sides[s] else {continue};
            use super::passage::Entry;
            let current=old[s].filter(|_|can_keep[s]);
            if current.is_none() && lots<=closing[s] {continue}
            let check=Priority {
                keep: current.and_then(|o| opportunity(&clock,i,&fair,&keep,s,before[s],
                    o.price_ticks,held[s],Entry::Resting(o))),
                replace: opportunity(&clock,i,&fair,&risk,s,before[s],price,lots,Entry::Planned),
            };
            priority_checks[s]=Some(check);
            if current.is_some() {
                if !check.improves() {
                    sides[s]=Side::Hold;
                    size[s]=held[s];
                    eligibility[s]=Eligibility::RetainPriority;
                }
            } else if !check.replace.is_some_and(|v| v.net_rate>0.) {
                // No fresh exposure on an unidentified or nonpositive
                // aligned opportunity. Do not obstruct pure liquidation.
                eligibility[s]=if check.replace.is_none() { Eligibility::ResponseUnavailable }
                    else { Eligibility::RiskLimited };
                sides[s]=Side::Withdraw;
                size[s]=0;
            }
        }
        if sides==original {break limits}
    };
    for s in 0..2 {
        if eligibility[s]!=Eligibility::Pending {risk[s].risk_limit_lots=final_limits[s];}
    }
'''+s[c:]
p.write_text(s)
