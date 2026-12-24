from pathlib import Path
p=Path('crates/mm-core/src/joint/online.rs')
s=p.read_text().replace('        let mut transitions=0;\n        let dot=', '''        let mut transitions=0;
        // Propagate R*x using the R*p already evaluated for curvature.
        // Re-anchor at every bound and before accepting any solution.
        let mut image=vec![0.;ends.len()];
        let mut ray=vec![0.;ends.len()];
        let mut exact=true;
        let mut rebuild=false;
        let dot=''').replace('                for &end in &ends {\n                    let row=&runs[start..end];\n                    let v=row_dot(row,&x);','''                for (slot,&end) in image.iter_mut().zip(&ends) {
                    let row=&runs[start..end];
                    if rebuild {*slot=row_dot(row,&x);}
                    let v=*slot;''').replace('            if residual.iter().any(|g|!g.is_finite())','''            if rebuild {exact=true; rebuild=false;}
            if residual.iter().any(|g|!g.is_finite())''').replace('                let mut released=false;', '''                if !exact {rebuild=true;prev=0.;continue;}
                let mut released=false;''').replace('                let predicted_twice=dot(score,&x)', '''                if !exact {rebuild=true;prev=0.;continue;}
                let predicted_twice=dot(score,&x)''').replace('            for &end in &ends {\n                let v=row_dot(&runs[start..end],&p);','''            for (slot,&end) in ray.iter_mut().zip(&ends) {
                let v=row_dot(&runs[start..end],&p);
                *slot=v;''').replace('                x[j]=if hit==Some(j){lower[j]}else{v.max(lower[j])};','''                if v<lower[j] {rebuild=true;}
                x[j]=if hit==Some(j){lower[j]}else{v.max(lower[j])};''').replace('            prev=if hit.is_some(){0.}else{norm2};','''            exact=false;
            rebuild|=hit.is_some();
            if !rebuild {
                for (v,d) in image.iter_mut().zip(&ray) {*v+=step*d;}
            }
            prev=if rebuild {0.}else{norm2};''')
assert 'if !exact' in s and 'let mut image' in s
p.write_text(s)
