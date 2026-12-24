from pathlib import Path
base=Path('crates/mm-core/src')
p=base/'engine.rs'
s=p.read_text().replace('pub source_epochs: BTreeMap<String, u64>,','pub source_epochs: Arc<BTreeMap<String, u64>>,')
p.write_text(s)
p=base/'engine/initialization.rs'
p.write_text(p.read_text().replace('source_epochs: BTreeMap::new(),','source_epochs: Default::default(),'))
p=base/'engine/account.rs'
p.write_text(p.read_text().replace('state.source_epochs = a.source_epochs;','state.source_epochs = a.source_epochs.into();'))
p=base/'engine/event_commit.rs'
s=p.read_text()
a=s.index('        if self\n            .source_epochs')
b=s.index('        if let Some((sequence',a)
s=s[:a]+'''        let epoch = self.source_epochs.get(&frame.source).copied();
        if epoch.is_some_and(|held| held > frame.epoch) {
            return Err("canonical source epoch regression".into());
        }
'''+s[b:]
s=s.replace('        self.source_epochs.insert(frame.source.clone(), frame.epoch);','''        if epoch != Some(frame.epoch) {
            Arc::make_mut(&mut self.source_epochs).insert(frame.source.clone(), frame.epoch);
        }''')
p.write_text(s)
p=base/'control/execution.rs'
s=p.read_text()
a=s.index('                            track.pending_prints.sort_by(')
b=s.index('                            let window = QueueWindow',a)
s=s[:a]+'''                            // The continuous tape is already in native order.
                            // A tied print has no proven placement relative to
                            // this depth cut, regardless of publication order.
                            let split = track.pending_prints.partition_point(|p| p.0 < to);
                            if track.pending_prints.get(split).is_some_and(|p| p.0 == to) {
                                expansion_refused = true;
                            }
                            let prints = track.pending_prints.drain(..split).collect();
'''+s[b:]
s=s.replace('''                            match window.settle(removal_ahead_odds, &mut work)? {''','''                            match if expansion_refused { None } else { window.settle(removal_ahead_odds, &mut work)? } {''')
s=s.replace('''        let mut prints: Vec<Print> = self.prints.iter().copied().collect();
        prints.sort_by(|a, b| (a.0, a.1).cmp(&(b.0, b.1)));''','''        let prints: Vec<Print> = self.prints.iter().copied().collect();
        if prints.windows(2).any(|w| w[0].0 > w[1].0) {
            return Ok(QueueRest::Missing("entry_print_regression"));
        }
        if prints.iter().any(|p| p.0 >= from && self.updates.binary_search_by_key(&p.0, |x| x.0).is_ok()) {
            return Ok(QueueRest::Missing("entry_depth_print_tie"));
        }''')
s=s.replace('''                    track.pending_prints.push((ms, lots, p));''','''                    if track.pending_prints.last().is_some_and(|p| p.0 > ms) {
                        order.queue_ahead = None;
                        order.queue_track = None;
                        break 'order;
                    }
                    track.pending_prints.push((ms, lots, p));''')
p.write_text(s)
