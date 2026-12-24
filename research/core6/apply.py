from pathlib import Path
j=Path('crates/mm-core/src/joint')
p=j/'online.rs'
s=Path('../core6/pre.rs').read_text()
s=s[:s.index('    /// The minimizer x')]+Path('../core6/solve').read_text()+s[s.index('    /// Solve RᵀR x'):]
s=s.replace('        Self::rectangular(r,n,n)\n    }\n    fn rectangular(r:&[f64],width:usize,n:usize)->Self {','        let width=n;')
p.write_text(s)
p=j/'hawkes/batch/scoring.rs'
s=Path('../core6/pre_score.rs').read_text().replace('        Qr::solve_identified(&self.factor, &mut delta).ok()?;','')
s=s[:s.index('        if (0..constrained).any(|j| delta')]+'''        let mut lower=vec![f64::NEG_INFINITY;delta.len()];
        for j in 0..constrained { lower[free+j]= -distance(j); }
        let mut groups=Vec::with_capacity(n+1);
        let k=b/n;
        let width=n*self.bases;
        for i in 0..n {
            let first=free+n+self.bases+i*width;
            groups.push((i*k..(i+1)*k).chain([free+i]).chain(first..first+width).collect());
        }
        groups.push((b..free).chain(free+n..free+n+self.bases).collect());
        delta=Qr::bounded(&self.factor,&delta,&lower,&groups).inspect_err(|e|eprintln!("{e}")).ok()?;
'''+s[s.index('        delta[b..].rotate_right'):]
p.write_text(s)
