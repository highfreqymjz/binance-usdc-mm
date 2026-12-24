from pathlib import Path
def edit(f,a,b):
 p=Path(f)
 s=p.read_text()
 assert a in s,a
 p.write_text(s.replace(a,b,1))
f='crates/mm-core/src/joint/service_moments.rs'
edit(f,'    mass(atoms.iter().map(|a| a.weight))?;\n    if !atoms','''    Kernel::build(&[atoms],cap)?.settle(ahead,[1.;2])
}

/// Four conditional rows indexed by the sides with strict service so far.
/// A single row is the independence control used in research.
pub struct Kernel {
    rows: Vec<BTreeMap<([u64;2],bool),[f64;3]>>,
    cap:[u64;2],
    count:usize,
}
impl Kernel {
pub fn build(laws:&[&[Atom]],cap:[u64;2])->Result<Self>{
    if !matches!(laws.len(),1|4) || cap.contains(&0){return Err("missing conditional support".into());}
    let mut rows=Vec::new();
    let mut count=0;
    for &atoms in laws {
    count+=atoms.len();
    mass(atoms.iter().map(|a| a.weight))?;
    if !atoms''')
edit(f,'    let mut out = Settlement::default();','''        rows.push(cells);
    }
    Ok(Self{rows,cap,count})
}
pub fn settle(&self,ahead:[u64;2],tilt:[f64;2])->Result<Settlement>{
    let cap=self.cap;
    if (0..2).any(|s|ahead[s]>cap[s] || !tilt[s].is_finite() || tilt[s]<0.) {
        return Err("unsupported rank or rate".into());
    }
    let scale=|d:[u64;2],stop:bool|match (stop,d[0]>0,d[1]>0){
        (false,true,false)=>tilt[0],
        (false,false,true)=>tilt[1],
        _=>1.,
    };
    let mut out = Settlement::default();''')
edit(f,'        out.states += 1;','''        out.states += 1;
        let mask=usize::from(state[0]>0)+2*usize::from(state[1]>0);
        let cells=&self.rows[if self.rows.len()==1 {0}else{mask}];''')
edit(f,'(stop || next(delta) != state).then_some(x[0])','(stop || next(delta) != state).then_some(x[0]*scale(delta,stop))')
edit(f,') in &cells {',') in cells {')
edit(f,'let p = prob * (w / leaving);','let p = prob * (w*scale(delta,stop) / leaving);\n            if p==0. {continue;}')
edit(f,'(atoms.len() as f64)','(self.count as f64)')
edit(f,'    Ok(out)\n}\n\n#[cfg(test)]','    Ok(out)\n}\n}\n\n#[cfg(test)]')
edit(f,'|| cap.contains(&0)','')
f='crates/mm-core/src/engine/market_refresh.rs'
edit(f,'    pub(super) fn public_mid','''    /// Current passive bid/ask consumption intensities at the committed cut.
    pub fn public_service_rates(&self) -> Result<[f64;2]> {
        let (_,z)=self.visible_market_cut()?;
        let model=self.model.as_deref().filter(|_|self.model_unavailable.is_none()).ok_or("no active model")?;
        let m=self.market.as_deref().ok_or("no market")?;
        let p=&model.market.parameters;
        let h=Self::decayed_memory(model,m,self.clock_ns)?;
        let rates=crate::joint::hawkes::Memory::excited_rates(p,&h,p.baseline(&z)?)?;
        use crate::joint::hawkes::EventKind;
        Ok([rates[p.channel_index(EventKind::ConsumeBid).ok_or("missing bid")?],
            rates[p.channel_index(EventKind::ConsumeAsk).ok_or("missing ask")?]])
    }

    pub(super) fn public_mid''')
