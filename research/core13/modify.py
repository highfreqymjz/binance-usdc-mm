from pathlib import Path
p=Path('crates/mm-core/src/joint/service_moments.rs')
s=p.read_text().replace('impl Kernel {','''/// Project each exponential mode onto the two passive service rates.
/// Histories meeting at one queue cell share their conditional first moment.
pub struct ServiceDynamics {
    pub base: [f64;2],
    pub initial: Vec<[f64;2]>,
    pub beta: Vec<f64>,
    pub impulses: Vec<[[f64;2];2]>,
}
impl ServiceDynamics {
    pub fn rates(&self, memory:&[[f64;2]]) -> [f64;2] {
        [0,1].map(|i|self.base[i]+memory.iter().map(|x|x[i]).sum::<f64>())
    }
}
impl Kernel {
    pub fn evolving(&self, ahead:[u64;2], law:&ServiceDynamics, share:[f64;2])->Result<Settlement>{
        if law.initial.len()!=law.beta.len() || law.impulses.len()!=law.beta.len()
            || law.beta.iter().chain(&share).any(|x|!x.is_finite()||*x<=0.)
            || law.base.iter().chain(law.initial.iter().flatten()).chain(law.impulses.iter().flatten().flatten()).any(|x|!x.is_finite()||*x<0.) {
            return Err("invalid service dynamics".into());
        }
        self.resolve(ahead,[0;2],[false;2],self.cap,share,Some(law))
    }
''').replace('self.cap, tilt)','self.cap, tilt,None)').replace('r.consumed, cap, tilt)?','r.consumed, cap, tilt,None)?')
a=s.index('    fn resolve(')
b=s.index('        let scale =',a)
c=s.index('        let mut out',b)
scale=s[b:c]
s=s[:a]+s[a:b].replace('        tilt: [f64; 2],','        weights: [f64; 2],\n        dynamics: Option<&ServiceDynamics>,').replace('tilt[s]','weights[s]')+s[c:]
s=s.replace('let mut pending = BTreeMap::from([([0u64; 2], 1.)]);','''let mut pending = BTreeMap::from([([0u64; 2], (1f64,dynamics.map_or_else(Vec::new,|l|l.initial.clone())))]);''').replace('while let Some((state, prob)) = pending.pop_first() {','''while let Some((state, (prob,mut mem))) = pending.pop_first() {
            for x in mem.iter_mut().flatten(){*x/=prob;}
            let mut intensity=0.;
            let tilt=if let Some(law)=dynamics {
                let r=law.rates(&mem);
                intensity=r[0]+r[1];
                if !intensity.is_finite()||intensity<=0. {return Err("missing path intensity".into());}
                [0,1].map(|i|r[i]/intensity/weights[i])
            }else{weights};
'''+scale)
s=s.replace('            for (&(delta, stop), &[w, m, d]) in cells {','''            // Local exponential race. Sum all saturated repeats analytically
            // before exiting this cell, including their excitation impulses.
            if let Some(law)=dynamics {
                let mut repeat=[0.;2];
                let mut marks=0.;
                for (&(delta,stop),v) in cells {
                    if stop {continue;}
                    let w=v[0]*scale(delta,false);
                    for i in 0..2 {
                        if delta[i]>0 { marks+=w; if next(delta)==state {repeat[i]+=w;} }
                    }
                }
                for (k,h) in mem.iter_mut().enumerate() {
                    for i in 0..2 {
                        *&mut h[i]=(leaving*h[i]+repeat[0]*law.impulses[k][0][i]+repeat[1]*law.impulses[k][1][i])/(leaving+law.beta[k]*marks/intensity);
                    }
                }
            }
            for (&(delta, stop), &[w, m, d]) in cells {''').replace('*&mut h[i]','h[i]').replace('*pending.entry(y).or_default() += p;','''let (mass,acc)=pending.entry(y).or_insert_with(||(0.,vec![[0.;2];mem.len()]));
                    *mass+=p;
                    if let Some(law)=dynamics {
                        for (k,h) in acc.iter_mut().enumerate() {
                            for i in 0..2 {
                                let mut v=mem[k][i];
                                for j in 0..2 { if delta[j]>0 {v+=law.impulses[k][j][i];} }
                                h[i]+=p*v;
                            }
                        }
                    }''')
p.write_text(s)
p=Path('crates/mm-core/src/engine/market_refresh.rs')
s=p.read_text().replace('pub fn public_service_rates(&self) -> Result<[f64;2]>','pub fn public_service_dynamics(&self) -> Result<crate::joint::service_moments::ServiceDynamics>')
a=s.index('        let rates=',s.index('pub fn public_service_dynamics'))
b=s.index('\n    }',a)
s=s[:a]+'''        use crate::joint::hawkes::EventKind;
        let idx=[p.channel_index(EventKind::ConsumeBid).ok_or("missing bid")?,
            p.channel_index(EventKind::ConsumeAsk).ok_or("missing ask")?];
        let base=p.baseline(&z)?;
        Ok(crate::joint::service_moments::ServiceDynamics {
            base:idx.map(|i|base[i]),beta:p.beta.clone(),
            initial:(0..p.beta.len()).map(|k|idx.map(|i|p.excitation[i].iter().zip(&h).map(|(a,v)|a[k]*v[k]).sum())).collect(),
            impulses:p.beta.iter().enumerate().map(|(k,b)|idx.map(|j|idx.map(|i|p.excitation[i][j][k]*b))).collect(),
        })'''+s[b:]
p.write_text(s)
p=Path('crates/exchange-connectors/src/research/conditional.rs')
s=p.read_text().replace('public_service_rates','public_service_dynamics').replace('rates.and_then(|r| {','rates.and_then(|law| {\n            let r=law.rates(&law.initial);').replace('self.kernel.settle([0; 2], tilt).map(|x| (r, values(&x)))','''let frozen=self.kernel.settle([0; 2], tilt)?;
            self.kernel.evolving([0;2],&law,self.share).map(|x| (r, values(&frozen),values(&x)))''')
p.write_text(s)
