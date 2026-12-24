from pathlib import Path
import subprocess
p=Path('crates/mm-core/src/joint/online.rs')
orig=subprocess.check_output(['git','show','HEAD:'+str(p)],text=True)
s=p.read_text()
z=orig[orig.index('    /// The minimizer x'):orig.index('    /// Solve RᵀR x')]
z=z[:z.index('    #[allow')] + '''    pub(super) fn project(r:&[f64], unconstrained:usize, y:&[f64])->Result<Vec<f64>> {
        let mut x=Vec::new();
        let mut held=Vec::new();
        let mut information=Vec::new();
        let factor=&mut Vec::new();
        let free=&mut Vec::new();
        let offset=&mut Vec::new();
''' + z[z.index('        let n = y.len();'):]
z=z.replace('return Ok(None);','return Ok(x);').replace('timing::FACE','timing::SWEEP').replace('let face = if singular','if singular')
z=z[:z.index('                factor.clear();')]+'''                free.clear();
                free.extend((0..n).filter(|&j| !held[j]));
                factor.clear();
                for row in r.chunks_exact(n) {
                    let target=(0..n).filter(|&j|held[j]).map(|j|row[j]*y[j]).sum::<f64>();
                    for &j in free.iter() {
                        factor.push(row[j]);
                        offset[j]+=row[j]*target;
                    }
                }
                let mut reduced:Vec<_>=free.iter().map(|&j|offset[j]).collect();
                Identified::rectangular(factor,free.len(),n).apply(&mut reduced)?;
                for (&j,v) in free.iter().zip(reduced) { offset[j]=v; }
            } else {
                Self::factor_free(r, &held, factor, free)?;
                Self::backsolve_free(factor, &held, free, offset, |k| y[k])?;
            }
''' + z[z.index('            // The first bound'):]
z=z.replace('let mut release = None;\n            let mut lowest = 0.0;', 'let mut release = Vec::new();')
z=z[:z.index('                if multiplier < lowest')] + '''                if multiplier < 0. { release.push(a); }
            }
            if release.is_empty() || value >= released_at { return Ok(x); }
            // Move along the projected negative gradient on the whole
            // violating block before refactoring. The exact line minimum
            // gives a feasible descent witness even on a singular face.
            released_at=value;
            let mut direction = vec![0.;n];
            for &j in &release { direction[j] = -gradient(j); }
            let scale=release.iter().map(|&j|direction[j]).fold(0.,f64::max);
            for &j in &release { direction[j]/=scale; }
            let slope=release.iter().map(|&j|direction[j]*direction[j]).sum::<f64>();
            let length=r.chunks_exact(n).map(|row| release.iter().map(|&j|row[j]*direction[j]).sum::<f64>())
                .fold(0_f64, f64::hypot);
            let step=(scale/length)*(slope/length);
            if !step.is_finite() || step<=0. {return Err("unrepresentable Fisher block step".into());}
            for j in release { held[j]=false; x[j]=step*direction[j]; }
''' + z[z.index('        }\n    }\n    /// Orthogonal row'):]
s=s[:s.index('    /// Bound-constrained')] + z + s[s.index('    /// Solve RᵀR x'):]
s=s.replace('        let width=n;', '        Self::rectangular(r,n,n)\n    }\n    fn rectangular(r:&[f64],width:usize,n:usize)->Self {')
p.write_text(s)
