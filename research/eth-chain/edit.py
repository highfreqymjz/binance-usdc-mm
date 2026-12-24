from pathlib import Path
import textwrap
base=Path('crates/mm-core/src')
p=base/'control/execution.rs'
s=p.read_text()
def cut(a,b):
 global s
 i=s.index(a);j=s.index(b,i);s=s[:i]+s[j:]
cut('    /// (exchange ms of a depth update, best bid','    /// Work units')
cut('        // Never carry a pre-bridge best','        if removal_ahead_odds.is_some_and')
cut('    /// Last strictly preceding observation.','    /// The throughput probe')
cut('#[cfg(test)]\n#[test]\nfn equal_time_and_delayed_prints','#[test]\nfn resting_entry_waits')
s=s.replace('installed when the print is observed and `resting_best_ticks` the\n    /// resting side\'s best price then:', 'installed when the print is observed and `distance_ticks` from the\n    /// same strictly preceding external BBO used by the public tape:')
s=s.replace('resting_best_ticks: Option<i64>', 'distance_ticks: Option<u64>')
cut('        let resting_best_ticks = self.resting_best_before_print','        let allocation =')
s=s.replace('let best = resting_best_ticks?;', 'let distance = i64::try_from(distance_ticks?).ok()?;').replace('service?.public_print(side, if side == 0 { best - price_ticks } else { price_ticks - best },','service?.public_print(side, distance,')
p.write_text(s)
p=base/'engine/event_reducer.rs'
s=p.read_text()
cut('                        // The allocation law in force at the print','                        self.execution.observe_trade(')
s=s.replace('service, resting_best,','installed.and_then(|model| model.execution.service.as_ref()), self.public_prints.trade_distance,')
s=s.replace('                        self.execution.observe_trade(','''                        let installed = self.model.as_ref().filter(|_| self.model_unavailable.is_none());
                        self.execution.observe_trade(''')
a=s.index('            Event::BookDelta(delta) => {')
b=s.index('            Event::BookInvalid { reason }',a)
body=textwrap.dedent(s[s.index('                self.clock(delta.receive_ns)',a):s.rindex('            }',a,b)])
s=s[:a]+'''            Event::BookDelta(delta) => self.reduce_depth(delta)?,
'''+s[b:]
i=s.index('    pub(super) fn reduce_event(')
s=s[:i]+'''    // The journal owns the frame. Borrow its levels through the same
    // reducer as standalone deltas instead of cloning both sides.
    pub(super) fn apply_depth_fact(&mut self, delta: &crate::facts::Delta) -> Result<()> {
        self.begin_reduction(false);
        self.reduce_depth(delta)?;
        self.advance_sequence()
    }

    fn reduce_depth(&mut self, delta: &crate::facts::Delta) -> Result<()> {
'''+textwrap.indent(body,'        ')+'''        Ok(())
    }

    fn begin_reduction(&mut self, session_transition: bool) {
        self.invalidate_decision_inputs();
        if !session_transition { self.service_stop = None; }
    }

'''+s[i:]
s=s.replace('''        self.invalidate_decision_inputs();
        if !matches!(event, Event::BeginSession | Event::AuthorizeHandback { .. }) {
            self.service_stop = None;
        }''','''        self.begin_reduction(matches!(event, Event::BeginSession | Event::AuthorizeHandback { .. }));''')
p.write_text(s)
p=base/'engine/event_commit.rs'
s=p.read_text().replace('Fact::BookDelta(d) => Event::BookDelta(d.clone()),','''Fact::BookDelta(d) => {
                    self.apply_depth_fact(d)?;
                    continue;
                }''')
p.write_text(s)
p=base/'engine.rs'
s=p.read_text().replace('STATE_VERSION: u32 = 280','STATE_VERSION: u32 = 281')
s=s.replace('''        let head: Vec<&str> = shell_text.split('"').nth(1).into_iter().collect();
        self.committed(event, next, sequence, hash, class, started, phases, mark, &head)''','''        let head = shell_text.split('"').nth(1);
        self.committed(event, next, sequence, hash, class, started, phases, mark, head.as_slice())''')
p.write_text(s)
p=Path('crates/exchange-connectors/src/stream.rs')
s=p.read_text().replace('let mut backlog = true;', 'let mut backlog = true;\n            let mut first_link = 0usize;')
s=s.replace('''                for link in &mut links {
                    let feed = &mut link.feed;''','''                // Rotate the first reader after a saturated round. Preserve
                // socket registration tokens, per-link FIFO and probe state.
                let (left, right) = links.split_at_mut(first_link);
                for link in right.iter_mut().chain(left.iter_mut()) {
                    let feed = &mut link.feed;''')
s=s.replace('''                let now = Instant::now();
                for link in &mut links {
                    if now.saturating_duration_since(link.last_message)''','''                first_link = if backlog { (first_link + 1) % links.len() } else { 0 };
                let now = Instant::now();
                for link in &mut links {
                    if now.saturating_duration_since(link.last_message)''')
p.write_text(s)
