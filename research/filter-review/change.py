from pathlib import Path
pub=Path('crates/exchange-connectors/src/model_lifecycle/public_learner.rs')
core=Path('crates/mm-core/src')
p=pub.with_suffix('')/'official_mark.rs'
s=p.read_text()
i=s.index('    /// Best moves `(ms, resting side')
j=s.index('    /// The (bid, ask) ticks',i)
s=s[:i]+'''    /// Distinct native milliseconds, closed only by the trade watermark.
    #[serde(skip)]
    pending_moves: std::collections::VecDeque<(u64, [i64;2])>,
'''+s[j:]
s=s.replace('    /// The resting best of `resting_side` moved to `price_ticks`.\n    BestMoved { resting_side: usize, price_ticks: i64 },','''    BestMoved { ms:u64, best:[i64;2] },
    Print { ms:u64, side:usize, price:i64, lots:i64 },
    IncompletePath,''')
s=s.replace('        self.moves_placed_through_ms = None;\n','')
i=s.index('    /// No node is open:')
j=s.index('    /// A worse closing best',i)
s=s[:i]+'''    // Absence of a visible print does not certify a quiet matching engine.
    // Pending moves are bounded by the same retention/pressure check as quotes.
    fn place_moves_before(&mut self, ms: u64) {
        while let Some(&(stamp, best)) = self.pending_moves.front() {
            if stamp >= ms { break; }
            self.pending_moves.pop_front();
            self.push_event(IdentifiedEvent::BestMoved { ms:stamp, best });
        }
    }

'''+s[j:]
i=s.index('        if let Some((last_bid, last_ask)) = self.last_best')
j=s.index('        self.last_best = Some((bid, ask));',i)
s=s[:i]+'''        if self.last_best.is_some_and(|b| b!=(bid,ask)) {
            if let Some(last)=self.pending_moves.back_mut().filter(|m|m.0==ms) {
                last.1=[bid,ask];
            } else if self.pending_moves.try_reserve(1).is_ok() {
                self.pending_moves.push_back((ms,[bid,ask]));
            } else {
                self.pending_moves.clear();
                self.pending_break=true;
                self.identified_services_refused=self.identified_services_refused.saturating_add(1);
            }
        }
'''+s[j:]
s=s.replace('        self.place_moves_when_quiet();\n','').replace('            self.guard_node_order(ms);\n','')
s=s.replace('                for trade in node { self.settle_quantity(trade); }','                self.push_event(IdentifiedEvent::IncompletePath);\n                for trade in node { self.settle_quantity(trade); }')
s=s.replace('            let side = node[0].side;', '''            // Count ordinary volume once even when no ticker was emitted
            // for that print. Do not infer a net reduction on such a node.
            if before.3.is_some() {
                for trade in &node {
                    match trade.aligned_quantities {
                        Some((_,Some(lots),price)) if lots>0 =>
                            self.push_event(IdentifiedEvent::Print {ms,side:trade.side,price,lots}),
                        Some((_,Some(0),_))=>{},
                        _=>self.push_event(IdentifiedEvent::IncompletePath),
                    }
                }
            }
            let side = node[0].side;''')
s=s.replace('if (!self.open.is_empty() || self.quotes.len() > 1) && memory_short()', 'if (!self.open.is_empty() || !self.pending_moves.is_empty() || self.quotes.len() > 1) && memory_short()')
p.write_text(s)
p=pub
s=p.read_text().replace('''                official_mark::IdentifiedEvent::BestMoved { resting_side, price_ticks } => {
                    self.public_service.best_moved(resting_side, price_ticks, receive_ns)?;
                }''','''                official_mark::IdentifiedEvent::BestMoved {ms,best} =>
                    self.public_service.move_book(ms,best,receive_ns)?,
                official_mark::IdentifiedEvent::Print {ms,side,price,lots} =>
                    self.public_service.print(ms,side,price,lots)?,
                official_mark::IdentifiedEvent::IncompletePath => self.public_service.break_path(),''')
p.write_text(s)
p=core/'control/model.rs'
s=p.read_text().replace('pub use service::{PublicServiceCell, PublicServiceLaw};','pub use service::{PublicServiceCell, PublicServiceLaw, ServicePath};').replace('MODEL_SCHEMA_VERSION: u32 = 105','MODEL_SCHEMA_VERSION: u32 = 106')
i=s.index('        // The first normalized publications')
j=s.index('\n    }',i)
s=s[:i]+'''        self.schema_version == MODEL_SCHEMA_VERSION'''+s[j:]
p.write_text(s)
p=core/'control/model/service.rs'
s=p.read_text().replace('    pub cells: Vec<PublicServiceCell>,','''    pub cells: Vec<PublicServiceCell>,
    pub paths: Vec<ServicePath>,''')
s=s.replace('impl PublicServiceLaw {','''/// One completed public price spell, followed to the next distinct move.
/// The last millisecond is ambiguous. Its prints provide a volume interval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServicePath {
    pub side: usize,
    pub distance: i64,
    pub duration_ms: u64,
    pub prints: Vec<(u64,i64)>,
    pub jump_twice: i64,
    pub continuation_twice: i64,
    pub weight: f64,
}

impl PublicServiceLaw {''')
s=s.replace('        if self.cells.windows(2)', '''        if self.paths.iter().any(|p| p.side>1 || p.distance<0 || p.duration_ms==0 ||
            !p.weight.is_finite() || p.weight<=0. || p.prints.is_empty() ||
            p.prints.iter().any(|&(t,v)|t==0 || t>p.duration_ms || v<=0) ||
            p.prints.windows(2).any(|w|w[0].0>w[1].0) ||
            p.prints.iter().try_fold(0i64,|a,x|a.checked_add(x.1)).is_none()) {
            return Err("invalid cumulative service path".into());
        }
        if self.cells.windows(2)''').replace('Ok(self.cells.len() != later.cells.len()', 'Ok(self.paths!=later.paths || self.cells.len() != later.cells.len()')
p.write_text(s)
