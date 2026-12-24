from pathlib import Path
c=Path('crates/exchange-connectors/src')
l=c/'model_lifecycle/learner.rs'
s=l.read_text().replace('struct ObservedMemory {','struct ObservedMemory {\n    receipt_ns: u64,').replace('origin_ns, trades: 0, last_sequence:', 'receipt_ns: origin_ns, origin_ns, trades: 0, last_sequence:').replace('memory.raw.advance(&law.parameters, law.model_time(at)?)?;', 'memory.raw.advance(&law.parameters, law.model_time(at)?)?;\n        memory.receipt_ns = at;')
s=s.replace('let formed_ns = state.clock_ns.max(law.time_origin_ns);','''// The writer clock may have overtaken frames waiting in the socket queue.
    // Publish at the actual receipt frontier. Core advances after replay.
    let formed_ns = observed.receipt_ns;
    if observed.raw.time != law.model_time(formed_ns)? || formed_ns > state.clock_ns {
        return Err("candidate receipt frontier differs from memory".into());
    }''').replace('let mut memory = observed.raw;\n    memory.advance(&law.parameters, law.model_time(formed_ns)?)?;', 'let memory = observed.raw;')
l.write_text(s)
f=c/'model_lifecycle.rs'
s=f.read_text().replace('pub struct Timings {','''pub struct Timings {
    #[serde(default)]
    pub host_total_ns: u64,
    #[serde(default)]
    pub consume_total_ns: u64,
    #[serde(default)]
    pub finish_total_ns: u64,
    #[serde(default)]
    pub consume_calls: u64,''').replace('self.status.timings.host_tick_last_ns = tick_ns;', '''self.status.timings.host_total_ns = self.status.timings.host_total_ns.saturating_add(tick_ns);
                self.status.timings.host_tick_last_ns = tick_ns;''').replace('self.status.timings.consume_last_ns = Some(consume_ns);','''let t = &mut self.status.timings;
                t.consume_total_ns = t.consume_total_ns.saturating_add(consume_ns);
                t.consume_calls = t.consume_calls.saturating_add(1);
                t.consume_last_ns = Some(consume_ns);''').replace('self.finish(engine.state(), now_ns, &mut notes);','''let finish = std::time::Instant::now();
        self.finish(engine.state(), now_ns, &mut notes);
        self.status.timings.finish_total_ns = self.status.timings.finish_total_ns.saturating_add(elapsed_ns(finish));''')
f.write_text(s)
f=c/'research.rs'
f.write_text(f.read_text().replace('"fit_diagnostics": status.', '"timings": status.timings,\n        "fit_diagnostics": status.'))
j=Path('crates/mm-core/src/joint')
f=j/'online.rs'
s=f.read_text()
a=s.index('    /// The minimizer x')
b=s.index('    /// Solve RᵀR x',a)
s=s[:a]+'''    /// Bound-constrained least squares in square-root coordinates.
    /// Maintain R(x-y) and minimize exactly along each nonzero column.
    /// Check projected stationarity against a fresh residual every sweep.
    pub(super) fn project(r: &[f64], free: usize, y: &[f64]) -> Result<Vec<f64>> {
        let n = y.len();
        if n == 0 || n.checked_mul(n) != Some(r.len()) || free > n
            || r.iter().chain(y).any(|v| !v.is_finite()) {
            return Err("invalid Fisher projection".into());
        }
        let mut x = y.to_vec();
        for v in &mut x[free..] { *v = v.max(0.); }
        let mut columns = Vec::new();
        for j in 0..n {
            let mut entries: Vec<_> = (0..=j).filter_map(|i| {
                let v = r[i*n+j];
                (v != 0.).then_some((i,v))
            }).collect();
            if entries.is_empty() { continue; }
            let norm = entries.iter().fold(0_f64, |a, &(_,v)| a.hypot(v));
            if !norm.is_finite() { return Err("Fisher column overflow".into()); }
            for (_,v) in &mut entries { *v /= norm; }
            columns.push((j,norm,entries));
        }
        let mut residual = vec![0.;n];
        let mut previous = f64::INFINITY;
        loop {
            let _sweep = super::timing::SWEEP.start();
            residual.fill(0.);
            for &(j,norm,ref col) in &columns {
                let d = (x[j]-y[j])*norm;
                for &(i,w) in col { residual[i] += w*d; }
            }
            let loss = residual.iter().fold(0_f64, |a,&v| a.hypot(v));
            if !loss.is_finite() { return Err("nonfinite Fisher residual".into()); }
            let step = |j:usize, norm:f64, col:&[(usize,f64)], residual:&[f64]| {
                let d = -col.iter().map(|&(i,w)| w*residual[i]).sum::<f64>();
                if j < free { d } else { d.max(-x[j]*norm) }
            };
            if columns.iter().all(|&(j,norm,ref col)| {
                step(j,norm,col,&residual).abs() <= f64::EPSILON.sqrt()*loss
            }) { return Ok(x); }
            if loss >= previous { return Err("unresolved Fisher stationarity".into()); }
            previous = loss;
            for &(j,norm,ref col) in &columns {
                let d = -col.iter().map(|&(i,w)| w*residual[i]).sum::<f64>();
                let next = x[j]+d/norm;
                if !next.is_finite() { return Err("Fisher coordinate overflow".into()); }
                let old = x[j];
                x[j] = if j < free { next } else { next.max(0.) };
                let change = (x[j]-old)*norm;
                for &(i,w) in col { residual[i] += w*change; }
            }
        }
    }
'''+s[b:]
a=s.index('        Self::rectangular(r,n,n)')
b=s.index('        if width==0',a)
s=s[:a]+'        let width=n;\n'+s[b:]
a=s.index('fn constrained_singular_projection')
b=s.index('#[test]',a)
s=s[:a]+'''fn constrained_singular_projection_moves_the_free_intercept() {
    assert_eq!(ProjectedNaturalGradient::project(&[1.,1.,0.,0.],1,&[1.,-2.]).unwrap(),[-1.,0.]);
}

'''+s[b:]
s=s[:s.index('fn constrained_rectangular_metric')] + '''fn constrained_columns_handle_extreme_units_and_zero_information() {
    for v in [1e-250,1e250] {
        assert_eq!(ProjectedNaturalGradient::project(&[v,v,0.,0.],1,&[1.,-2.]).unwrap(),[-1.,0.]);
    }
    assert_eq!(ProjectedNaturalGradient::project(&[0.;4],0,&[-1.,2.]).unwrap(),[0.,2.]);
}
'''
f.write_text(s)
f=j/'timing.rs'
f.write_text(f.read_text().replace('FACE','SWEEP').replace('face_in_direction','projection_sweep'))
f=j/'hawkes/batch/scoring.rs'
s=f.read_text()
a=s.index('            let mut projected = Vec::new();')
b=s.index('            for j in 0..constrained { projected',a)
s=s[:a]+'''            let mut projected = Qr::project(&self.factor, free, &delta).ok()?;
'''+s[b:]
f.write_text(s)
