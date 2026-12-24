from pathlib import Path
def edit(f,*pairs):
 p=Path('crates/mm-core/src/'+f+'.rs')
 s=p.read_text()
 for a,b in pairs:
  assert a in s,a
  s=s.replace(a,b)
 p.write_text(s)
edit('control/model',('''        if let Some(cached) = self.basis_sha256_cache.get() {
            return Ok(cached.clone());
        }
        let hash = self.market.basis_sha256()?;
        let _ = self.basis_sha256_cache.set(hash.clone());
        Ok(hash)''','''        self.market_basis_ref().map(str::to_owned)
    }
    pub(crate) fn market_basis_ref(&self) -> Result<&str> {
        if self.basis_sha256_cache.get().is_none() {
            let _ = self.basis_sha256_cache.set(self.market.basis_sha256()?);
        }
        self.basis_sha256_cache.get().map(String::as_str).ok_or_else(|| "missing market identity".into())'''))
edit('control/fair/calibration',('model.market_basis_sha256()?','model.market_basis_ref()?'),('self.basis = basis;', 'self.basis = basis.to_owned();'))
edit('engine/realized',('m.market_basis_sha256().ok()', 'm.market_basis_ref().ok()'),('advance(basis.as_deref(), now, cut)','advance(basis, now, cut)'))
edit('joint/online',('''        let mut x=vec![0.;n];
        let mut p=vec![0.;n];
        let mut residual''','''        // Store contiguous nonzero runs once. All runs of a row share
        // one inner product, including disjoint target and shared columns.
        let mut runs = Vec::new();
        let mut ends = Vec::with_capacity(rows.len());
        for &(base,row) in rows {
            let mut j=0;
            while j<row.len() {
                if row[j]==0. { j+=1; continue; }
                let start=j;
                while j<row.len() && row[j]!=0. { j+=1; }
                runs.push((base+start,&row[start..j]));
            }
            ends.push(runs.len());
        }
        let mut x=vec![0.;n];
        let mut p=vec![0.;n];
        let mut residual'''),('''            for &(i,row) in rows {
                let v=dot(row,&x[i..]);
                for (a,&b) in residual[i..].iter_mut().zip(row) { *a-=b*v; }
            }''','''            let mut start=0;
            for &end in &ends {
                let row=&runs[start..end];
                let v=row.iter().flat_map(|&(i,r)|r.iter().zip(&x[i..]).map(|(a,b)|a*b)).sum::<f64>();
                if v!=0. {
                    for &(i,r) in row {
                        for (a,&b) in residual[i..].iter_mut().zip(r) { *a-=b*v; }
                    }
                }
                start=end;
            }'''),('''            let curvature=rows.iter().map(|&(i,row)|dot(row,&p[i..]).powi(2)).sum::<f64>();
            let mut step=dot(&residual,&p)/curvature;''','''            let mut start=0;
            let mut curvature=0.;
            for &end in &ends {
                let v=runs[start..end].iter().flat_map(|&(i,r)|r.iter().zip(&p[i..]).map(|(a,b)|a*b)).sum::<f64>();
                curvature+=v*v;
                start=end;
            }
            let mut step=dot(&residual,&p)/curvature;'''))
edit('control/passage/paired',('struct Outcome {','''struct Outcome {
    // Observable service interval before rank truncation for a resting leg.
    service: Option<[i64;2]>,'''),('out[0] = Outcome {','out[0] = Outcome {\n                service: None,'),('out[2] = Outcome {','out[2] = Outcome {\n                service: None,'),('out[1] = Outcome {','out[1] = Outcome {\n                service: (!l.unsettled).then_some(self.old.volume),'),('''                area[id] += dt as f64 * 1e-3 * (exposure(initial, limits, rates) - base);''','''                let mut risk=exposure(initial,limits,rates);
                // Condition on the same rank at both ends of a print.
                // The peer must have a known fill. Within the millisecond
                // take the worse reachable exposure for each atom.
                for (s,action) in [b,a].into_iter().enumerate() {
                    let peer=limits[1-s];
                    if limits[s][0]==limits[s][1] || peer[0]!=peer[1] { continue; }
                    let Some(volume)=after[s][action].service else {continue};
                    let Some(leg)=choices[s].old.as_ref() else {continue};
                    let Some(ranks)=leg.ranks.as_ref() else {continue};
                    let v0=before[s][action].service.map_or(0,|v|v[0]);
                    let mut mass=0.;
                    let mut expected=0.;
                    for &(ahead,cdf,_) in ranks.iter() {
                        let mut f=limits;
                        f[s]=[v0,volume[1]].map(|v|(v-ahead).clamp(0,leg.lots));
                        expected+=(cdf-mass)*exposure(initial,f,rates);
                        mass=cdf;
                    }
                    risk=expected/mass;
                }
                area[id] += dt as f64 * 1e-3 * (risk - base);'''))
