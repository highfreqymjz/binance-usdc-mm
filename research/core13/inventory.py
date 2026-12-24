from pathlib import Path
p=Path('crates/mm-core/src/joint/service_moments.rs')
s=p.read_text().replace('    pub states: usize,','    pub states: usize,\n    terminal: BTreeMap<[u64;2],f64>,')
a=s.index('    /// Common stopping')
b=s.index('\n}',a)
s=s[:a]+'''    /// All amounts in tick-lots. The continuation is marked relative to
    /// terminal mid and supplied on the actual reachable inventory support.
    pub fn value(&self,edge:[f64;2],initial:i64,costs:f64,
        mut continuation:impl FnMut(i64,[u64;2])->Result<f64>)->Result<f64> {
        let mut v=edge[0]*self.fill[0]+edge[1]*self.fill[1]+self.fill_price[0]-self.fill_price[1]-costs;
        if self.terminal.is_empty() || !self.probability.is_finite() || self.probability<=0. {
            return Err("missing terminal law".into());
        }
        for (&f,&p) in &self.terminal {
            let q=i64::try_from(initial as i128+f[0] as i128-f[1] as i128).map_err(|_|"inventory overflow")?;
            v+=p*continuation(q,f)?;
        }
        if !v.is_finite(){return Err("invalid continuation".into());}
        Ok(v)
    }'''+s[b:]
s=s.replace('        if law.initial.len()', '''        self.validate(law,share)?;
        self.resolve(ahead, [0; 2], [false; 2], self.cap, share, Some(law))
    }
    fn validate(&self, law:&ServiceDynamics,share:[f64;2])->Result<()>{
        if law.initial.len()''').replace('        self.resolve(ahead, [0; 2], [false; 2], self.cap, share, Some(law))\n    }\n\n    pub fn build','        Ok(())\n    }\n\n    pub fn build')
s=s.replace('        let total = mass(ranks','        self.integrate(ranks,remaining,tilt,None)\n    }\n    pub fn evolving_posterior(&self,ranks:&[JointRank],remaining:[u64;2],share:[f64;2],law:&ServiceDynamics)->Result<Settlement>{\n        self.validate(law,share)?;\n        self.integrate(ranks,remaining,share,Some(law))\n    }\n    fn integrate(&self,ranks:&[JointRank],remaining:[u64;2],tilt:[f64;2],dynamics:Option<&ServiceDynamics>)->Result<Settlement>{\n        let total = mass(ranks').replace('r.consumed, cap, tilt, None','r.consumed, cap, tilt, dynamics').replace('            sum.cross += w * x.cross;', '''            for (fills,p) in x.terminal {
                *sum.terminal.entry(fills).or_default()+=w*p;
            }
            sum.cross += w * x.cross;''').replace('let f = [0, 1].map(|s| hidden[s] as f64 + y[s].saturating_sub(ahead[s]) as f64);','''let fills=[0,1].map(|s|hidden[s]+y[s].saturating_sub(ahead[s]));
                *out.terminal.entry(fills).or_default()+=p;
                let f=fills.map(|v|v as f64);''')
s=s.replace('a.value([2., 0.], 0., 2., 0.)','a.value([2., 0.],0,0.,|q,_|Ok(-(q as f64).powi(2)))').replace('f.value([0.5; 2], 0., 0., 0.)','f.value([0.5; 2],0,0.,|_,_|Ok(0.))')
p.write_text(s)
