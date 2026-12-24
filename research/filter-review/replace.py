from pathlib import Path
d=Path('crates/mm-core/src/control')
p=d/'fair.rs'
s=p.read_text().replace('/// Native marks are retained only for the current decision. Missing mass\n/// stays missing and is not assigned a price change or a volume.','/// Signed depth counts, evaluated separately at each effective delay.')
for line in ['    pub marks: Vec<(f64, f64, f64)>, // ordinary lots, mid jump, cut weight','    marks: Vec<(f64, f64, f64)>,','                let jump = (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64) * 0.5;','                totals.marks.push((n as f64, jump, *w));','        events: &mut EventLaw,','            events.marks.extend(class.marks.iter().map(|&(n,j,w)| (n,j,w*weight)));']:
    s=s.replace(line+'\n','')
s=s.replace('self.level_service(&mut events[s], &cut, level, s)?','self.level_service(&cut, level, s)?').replace('pub(super) struct EventLaw','struct EventLaw').replace('pub(super) fn event_law','fn event_law')
s=s.replace("pub(crate) struct ServiceClock<'a> {","pub(crate) struct ServiceClock<'a> {\n    pub(super) paths: Option<&'a [super::model::ServicePath]>,").replace('            levels,\n            memory:', '            levels,\n            paths:model.execution.service.as_ref().map(|s|s.paths.as_slice()),\n            memory:')
p.write_text(s)
p=d/'risk.rs'
s=p.read_text().replace('fn block_cost(risk:', 'pub(super) fn block_cost(risk:')
s=s.replace('fn integer_block(mut lo: i64, mut hi: i64, value: impl Fn(i64) -> f64) -> i64 {','pub(super) fn peak(mut lo:i64, mut hi:i64, mut value: impl FnMut(i64)->f64) -> Option<(i64,f64)> {')
a=s.index('pub(super) fn peak(')
b=s.index('fn reachable_room',a)
t=s[a:b].replace('return 0;', 'return None;').replace('    if best.is_finite() && best > 0. { lo } else { 0 }','''    best.is_finite().then_some((lo,best))
}

fn integer_block(lo:i64,hi:i64,value:impl Fn(i64)->f64) -> i64 {
    peak(lo,hi,value).filter(|&(_,v)|v>0.).map_or(0,|(n,_)|n)''')
p.write_text(s[:a]+t+s[b:])
p=d/'quote.rs'
s=p.read_text().replace('MarkedFlow','PathValue')
a=s.index('// Both choices have already')
b=s.index('fn opportunity',a)
s=s[:a]+'''// The native pressure path stops at a BBO move. Its next move marks
// inventory continuation. These increments already contain the price move.
'''+s[b:]
s=s.replace('    let row=f.ladder.get(super::risk::distance(i,s,price)?)?;', '    let distance=super::risk::distance(i,s,price)?;\n    let row=f.ladder.get(distance)?;').replace('    let law=clock.event_law(release,s)?;\n','')
s=s.replace('''    let width=sign*(f.mid-price as f64) - risk[s].required_width()
        - super::risk::reservation_cost(risk,s,before,lots,f);
    queue.marked_flow(&law.marks,release.lots_per_mark,lots,sign,width,bound)''','''    let width=sign*(f.mid-price as f64) - risk[s].required_width();
    let paths=clock.paths?.iter().filter(|p| p.side==s && p.distance==distance as i64);
    queue.path_value(paths,release.lots_per_mark,lots,sign,width,bound,
        |z|super::risk::block_cost(risk,s,before,z,f))''')
s=s.replace('map(|v|v.net_rate)','map(|v|v.lower_rate)').replace('|v| v.net_rate>0.', '|v| v.lower_rate>0.').replace('PathValue {net_rate,lower_rate:', 'PathValue {lower_rate:')
p.write_text(s)
p=d/'passage.rs'
s=p.read_text()
a=s.index('    /// Exposure to isolated')
b=s.index('    pub(super) fn capped',a)
s=s[:a]+'''    /// One cumulative public path per price spell. No independent-mark
    /// reset of queue ahead and no trade allocated twice. Before-entry
    /// prints are excluded using native millisecond intervals. A delayed
    /// branch ending after the move has no remaining opportunity.
    pub(super) fn path_value<'a>(
        &self,paths:impl Iterator<Item=&'a super::model::ServicePath>,
        per_mark:f64,lots:i64,sign:f64,width:f64,bound:Option<f64>,
        mut cost:impl FnMut(i64)->f64,
    )->Option<PathValue>{
        if lots<=0 || self.remaining.is_some_and(|n|n<lots)
            || !per_mark.is_finite() || per_mark<=0. || !width.is_finite() {return None}
        let &(end,volume)=self.knots.last()?;
        let mut value=PathValue::default();
        let mut denominator=0.;
        let mut costs=std::collections::BTreeMap::new();
        costs.insert(0,0.);
        for p in paths {
            denominator+=p.weight*p.prints.len() as f64;
            let first=sign*p.jump_twice as f64/2.;
            let future=sign*p.continuation_twice as f64/2.;
            let mut charge=|z| *costs.entry(z).or_insert_with(||cost(z));
            for b in self.branches.iter(){
                let rank=b.ahead.ceil() as i64;
                let (front,back)=match bound {
                    Some(a) if a>=b.ahead && a.is_finite()=>(0,a.ceil() as i64),
                    Some(_)=>return None,
                    None=>(rank,rank),
                };
                let mut early=0i64;
                let mut possible=0i64;
                for &(ms,v) in &p.prints{
                    let t=ms.checked_mul(1_000_000)?;
                    if t>b.delay_ns && ms<p.duration_ms {early=early.checked_add(v)?;}
                    if t.checked_add(1_000_000)?>b.delay_ns {possible=possible.checked_add(v)?;}
                }
                let fill=|v:i64,a:i64|v.saturating_sub(a).clamp(0,lots);
                let (lo,hi)=(fill(early,back),fill(possible,front));
                if hi==0 {continue}
                let mass=b.probability*p.weight;
                let z=fill(early,rank);
                value.strict_lots+=mass*z as f64;
                value.possible_lots+=mass*fill(possible,rank) as f64;
                value.immediate+=mass*z as f64*(width+first);
                value.continuation+=mass*z as f64*future;
                value.inventory+=mass*charge(z);
                // Net value is concave in the executed prefix, so the
                // minimum is at an endpoint. A maximum can be interior.
                let mut net=|n:i64|n as f64*(width+first+future)-charge(n);
                let (l,h)=(net(lo),net(hi));
                if !l.is_finite() || !h.is_finite(){return None}
                value.lower_rate+=mass*l.min(h);
                value.upper_rate+=mass*super::risk::peak(lo,hi,net)?.1;
            }
        }
        // Convert expected mark intensity to price-spell intensity using
        // the weighted print count, not the number of price spells.
        if denominator<=0. || !denominator.is_finite() || value.possible_lots<=0. {return None}
        let scale=volume/per_mark/(end as f64*1e-9)/denominator;
        for x in [&mut value.strict_lots,&mut value.possible_lots,&mut value.immediate,
                  &mut value.continuation,&mut value.inventory,&mut value.lower_rate,&mut value.upper_rate] {
            *x*=scale;
            if !x.is_finite(){return None}
        }
        Some(value)
    }

'''+s[b:]
s=s[:s.index('pub struct MarkedFlow')]+'''pub struct PathValue {
    pub strict_lots:f64,
    pub possible_lots:f64,
    pub immediate:f64,
    pub continuation:f64,
    pub inventory:f64,
    pub lower_rate:f64,
    pub upper_rate:f64,
}

#[cfg(test)]
mod cumulative {
    use super::*;
    use crate::control::model::ServicePath;
    fn path(v:&[i64],jump:i64,next:i64)->ServicePath {
        ServicePath {side:0,distance:0,prints:v.iter().enumerate().map(|(i,&n)|(i as u64+1,n)).collect(),
            duration_ms:v.len() as u64+1,jump_twice:jump,continuation_twice:next,weight:1.}
    }
    #[test]
    fn four_prints_cross_and_charge_only_reached_prefix(){
        let q=Passage::linear(100.,4.,0,1_000_000_000);
        let p=path(&[30,30,30,30],-2,2);
        let v=q.path_value([&p].into_iter(),1.,100,1.,0.5,None,|x|(x*x) as f64).unwrap();
        assert_eq!((v.strict_lots,v.immediate,v.continuation,v.inventory),(20.,-10.,20.,400.));
        assert_eq!((v.lower_rate,v.upper_rate),(-390.,-390.));
    }
    #[test]
    fn same_ms_has_no_preferred_order_and_rank_maximum_can_be_interior(){
        let q=Passage::linear(0.,1.,0,1_000_000_000);
        let mut p=path(&[10],0,0);
        p.duration_ms=1;
        let v=q.path_value([&p].into_iter(),1.,10,1.,6.,Some(10.),|n|(n*n) as f64).unwrap();
        assert_eq!((v.strict_lots,v.possible_lots,v.lower_rate,v.upper_rate),(0.,10.,-40.,9.));
    }
    #[test]
    fn delay_excludes_early_service(){
        let q=Passage::linear(2.,3.,2_000_000,1_000_000_000);
        let p=path(&[30,4,3],-1,1);
        let v=q.path_value([&p].into_iter(),1.,9,1.,1.,None,|_|0.).unwrap();
        assert_eq!((v.strict_lots,v.possible_lots),(1.,5.));
        assert_eq!((v.lower_rate,v.upper_rate),(1.,5.));
        let late=Passage::linear(0.,3.,5_000_000,1_000_000_000);
        assert!(late.path_value([&p].into_iter(),1.,9,1.,1.,None,|_|0.).is_none());
    }
}
'''
p.write_text(s)
