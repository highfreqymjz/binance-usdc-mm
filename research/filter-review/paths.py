from pathlib import Path
p=Path('crates/mm-core/src/joint/service_base.rs')
s=p.read_text().replace('PublicServiceCell, PublicServiceLaw','PublicServiceCell, PublicServiceLaw, ServicePath')
s=s.replace('pub struct PublicServiceLearner {','''pub struct PublicServiceLearner {
    // No half-observed spell crosses a checkpoint or a source break.
    #[serde(skip)]
    start: Option<(u64,[i64;2])>,
    #[serde(skip)]
    volume: std::collections::BTreeMap<(usize,i64),Vec<(u64,i64)>>,
    #[serde(skip)]
    waiting: Vec<ServicePath>,
    paths: Vec<ServicePath>,''')
s=s.replace('    pub fn interrupt(&mut self) {','''    pub fn break_path(&mut self) {
        self.start=None;
        self.volume.clear();
        self.waiting.clear();
    }

    pub fn print(&mut self, ms:u64, side:usize, price:i64, lots:i64) -> Result<()> {
        let Some((start,best))=self.start else {return Ok(())};
        if side>1 || price<=0 || lots<=0 || ms<=start {
            self.break_path();
            return Ok(());
        }
        let distance=if side==0 {best[0]-price} else {price-best[1]};
        if distance<0 {
            // A better print cannot be attributed to the old queue.
            self.break_path();
            return Ok(());
        }
        let v=self.volume.entry((side,distance)).or_default();
        if v.last().is_some_and(|x|x.0>ms-start) || v.try_reserve(1).is_err() {
            self.refused_blocks+=1;
            self.break_path();
        } else {
            v.push((ms-start,lots));
        }
        Ok(())
    }

    pub fn move_book(&mut self,ms:u64,best:[i64;2],now_ns:u64)->Result<()> {
        if best[0]<=0 || best[1]<=best[0] {return Err("invalid price spell".into())}
        let old=self.start;
        if old.is_some_and(|(t,_)|t>=ms) {
            self.interrupt();
            return Ok(());
        }
        if old.is_some_and(|(_,b)|b==best) {return Ok(())}
        for s in 0..2 {
            if old.is_none_or(|(_,b)|b[s]!=best[s]) {self.best_moved(s,best[s],now_ns)?;}
        }
        self.start=Some((ms,best));
        let Some((start,prior))=old else {return Ok(())};
        let jump=(best[0]-prior[0]).checked_add(best[1]-prior[1]).ok_or("price jump overflow")?;
        self.discount_to(now_ns);
        if self.paths.try_reserve(self.waiting.len()).is_err() ||
            self.waiting.try_reserve(self.volume.len()).is_err() {
            self.refused_blocks+=1;
            self.break_path();
            return Ok(());
        }
        for mut path in self.waiting.drain(..) {
            path.continuation_twice=jump;
            self.paths.push(path);
        }
        for ((side,distance),prints) in std::mem::take(&mut self.volume) {
            if prints.last().is_some_and(|x|x.0>ms-start) {
                self.break_path();
                return Err("service beyond price spell".into());
            }
            self.waiting.push(ServicePath {side,distance,duration_ms:ms-start,prints,
                jump_twice:jump,continuation_twice:0,weight:1.});
        }
        Ok(())
    }

    pub fn interrupt(&mut self) {
        self.break_path();''')
s=s.replace('            for cell in &mut self.cells {','''            self.paths.retain_mut(|p| { p.weight*=rho; p.weight>0. });
            for cell in &mut self.cells {''')
s=s.replace('        PublicServiceLaw {\n            cells:', '        PublicServiceLaw {\n            paths:self.paths.clone(),\n            cells:')
s+='''
#[test]
fn price_spell_requires_following_move_and_never_bridges_a_gap() {
    let mut x=PublicServiceLearner::default();
    x.move_book(10,[100,101],1).unwrap();
    for ms in 11..=14 {x.print(ms,0,100,30).unwrap();}
    x.move_book(14,[99,100],2).unwrap();
    assert!(x.law().paths.is_empty());
    x.move_book(15,[100,101],3).unwrap();
    let model=x.law();
    model.validate().unwrap();
    let p=&model.paths[0];
    assert_eq!(p.prints,[(1,30),(2,30),(3,30),(4,30)]);
    assert_eq!((p.jump_twice,p.continuation_twice),(-2,2));
    x.print(16,0,100,50).unwrap();
    x.move_book(17,[99,100],4).unwrap();
    x.interrupt();
    x.move_book(20,[98,99],5).unwrap();
    assert_eq!(x.law().paths.len(),1);
}
'''
p.write_text(s)
p=Path('crates/mm-core/src/control/model.rs')
s=p.read_text().replace('/// Version 105 measures exchange-node jumps from the strict predecessor.\n/// Receipt residuals have different first and second moments.','/// Version 106 carries watermark-closed public volume and continuation paths.')
p.write_text(s)
