from pathlib import Path
d=Path('crates/mm-core/src/control/passage')
p=d/'paired.rs'
s=p.read_text().replace('    cash: f64,\n}', '''    // Exact affine lower envelope for new/cancel fills. Settled resting
    // orders integrate the existing rank posterior once in the intercept.
    intercept: f64,
    slope: f64,
}

struct JointCash {
    legs: [Outcome; 2],
    initial: i64,
}
impl JointCash {
    // At fixed terminal inventory, increasing either fill requires
    // increasing the other by the same amount. Choose the adverse end.
    fn at(&self, q:i64)->f64 {
        let [b,a]=self.legs;
        let d=i128::from(q)-i128::from(self.initial);
        let k=usize::from(b.slope+a.slope<0.);
        let x=i128::from(b.fill[k]);
        let y=i128::from(a.fill[k])+d;
        let buy=if k==0 { x.max(y) } else { x.min(y) };
        b.intercept+a.intercept+b.slope*buy as f64+a.slope*(buy-d) as f64
    }
    fn kink(&self)->Option<i64> {
        let [b,a]=self.legs;
        let k=usize::from(b.slope+a.slope<0.);
        self.initial.checked_add(b.fill[k]-a.fill[k])
    }
}''')
s=s.replace('cash: old_edge.min(0.) * self.retiring[0] as f64,','intercept: 0., slope: old_edge,').replace('cash: expected * old_edge,','intercept: if l.unsettled {0.} else {expected * old_edge},\n                slope: if l.unsettled {old_edge} else {0.},')
a=s.index('            let cash = if retired')
b=s.index('            };\n        }\n        out',a)
s=s[:a]+'''            out[2] = Outcome {
                fill: [min_fill, total],
                intercept: 0.,
                slope: if retired == 0 { edge } else { old_edge.min(edge) },
'''+s[b:]
s=s.replace('            if lo == initial && hi == initial {','            let cash=JointCash {legs:[bid,ask],initial};\n            if lo == initial && hi == initial {').replace('bid.cash + ask.cash - area[id]', 'cash.at(initial) - area[id]')
s=s.replace('            let continuation = tape.least_net(i, lo, hi, rates, [left, right])?;\n            let net = cash.at(initial) - area[id] + continuation - (prior.gain - prior.area);','''            let mut joint=tape.least_net(i,lo,hi,rates,[left,right],|q|cash.at(q))?;
            let kink=cash.kink()?;
            if lo<kink && kink<hi && kink!=0 {
                let e=tail(kink)?;
                joint=joint.min(cash.at(kink)+e.gain-e.area);
            }
            let net=joint-area[id]-(prior.gain-prior.area);''')
s=s.replace('[net(lo), net(hi)])','[net(lo), net(hi)], |_|0.)')
p.write_text(s)
p=d/'exit.rs'
s=p.read_text().replace('        ends: [Exit; 2],','        ends: [Exit; 2],\n        cash: impl Fn(i64)->f64,').replace('let mut least = (ends[0].gain - ends[0].area).min(ends[1].gain - ends[1].area);','let mut least = (cash(lo)+ends[0].gain - ends[0].area).min(cash(hi)+ends[1].gain - ends[1].area);').replace('least = least.min(0.);','least = least.min(cash(0));').replace('least = least.min(x.gain - x.area * rates[s] * 0.5);','least = least.min(cash(if s==0 {knot} else {-knot})+x.gain - x.area * rates[s] * 0.5);')
p.write_text(s)
