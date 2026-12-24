from pathlib import Path
p=Path('crates/mm-core/src/control/execution.rs')
s=p.read_text()
s=s.replace('    pub pending_prints: Vec<Print>,','''    pub pending_prints: Vec<Print>,
    // Only cuts not yet passed by the continuous aggregate-trade stream.
    // The posterior before each cut is shared across state transactions.
    open_cuts: imbl::Vector<Arc<(QueueWindow, i64)>>,''')
s=s.replace('settled: QueueBelief::point(0), pending_prints: Vec::new(),','settled: QueueBelief::point(0), pending_prints: Vec::new(), open_cuts: Default::default(),').replace('reached: false, settled, pending_prints: Vec::new(),','reached: false, settled, pending_prints: Vec::new(), open_cuts: Default::default(),')
s=s.replace('                track.pending_prints.clear();','                track.pending_prints.clear();\n                track.open_cuts.clear();')
s=s.replace('                if track.first_depth_after_effect.is_none()', '''                track.seal_before(self.continuous_prints.map(|(_, last)| last));
                if track.first_depth_after_effect.is_none()''')
s=s.replace('''                                    if !track.history_has_room(&work) {''','''                                    if !track.remember(window, now, self.continuous_prints.map(|(_, last)| last), &work) {''')
s=s.replace('''                        track.pending_prints.retain(|&(ms, ..)| ms > to);''','''                        track.open_cuts.clear();
                        track.pending_prints.retain(|&(ms, ..)| ms > to);''')
s=s.replace('''            if !track.history_has_room(work) { return Ok(QueueRest::Unknown); }''','''            if !track.remember(window, level_now, Some(last), work) { return Ok(QueueRest::Unknown); }''')
s=s.replace('''        Ok(QueueRest::Placed(Box::new(track)))''','''        if !track.history_has_room(work) { return Ok(QueueRest::Unknown); }
        Ok(QueueRest::Placed(Box::new(track)))''')
s=s.replace('''                    // Closed depth cannot establish ordering for a late or tied print.
                    order.queue_ahead = None;
                    order.queue_track = None;
                    break 'order;''','''                    if !track.correct_print((ms, lots, p), &mut work)? {
                        order.queue_ahead = None;
                        order.queue_track = None;
                        break 'order;
                    }''')
s=s.replace('''        work.has_room(self.pending_prints.len())
    }''','''        let slots = self.open_cuts.iter().fold(self.pending_prints.len(), |n, cut| {
            n.saturating_add(1).saturating_add(cut.0.before.joint_len())
                .saturating_add(cut.0.prints.len())
        });
        work.has_room(slots)
    }

    fn seal_before(&mut self, frontier: Option<u64>) {
        if let Some(ms) = frontier {
            while self.open_cuts.front().is_some_and(|cut| cut.0.to_ms < ms) {
                self.open_cuts.pop_front();
            }
        }
    }

    fn remember(&mut self, window: QueueWindow, depth: i64, frontier: Option<u64>, work: &FilterWork) -> bool {
        self.seal_before(frontier);
        if frontier.is_none_or(|ms| ms <= window.to_ms) {
            self.open_cuts.push_back(Arc::new((window, depth)));
        }
        self.history_has_room(work)
    }

    // Recondition from the pre-fall distribution. Serving the current
    // posterior directly would count a delayed execution again as a cancel.
    // A failed correction invalidates the whole track at the caller.
    fn correct_print(&mut self, print: Print, work: &mut FilterWork) -> Result<bool> {
        let ms = print.0;
        self.seal_before(Some(ms));
        let Some(first) = self.open_cuts.front() else { return Ok(false) };
        if ms <= first.0.from_ms || ms >= first.0.to_ms || self.reached {
            return Ok(false);
        }
        let mut at = first.0.from_ms;
        let mut level = first.0.level_before_lots;
        let mut belief = first.0.before.clone();
        let mut removals = first.0.removals_before;
        for (i, cut) in self.open_cuts.iter_mut().enumerate() {
            if work.admit_cost(1, cut.0.prints.len().saturating_add(1)).is_none() {
                return Ok(false);
            }
            let (window, after) = Arc::make_mut(cut);
            if window.from_ms != at || window.level_before_lots != level { return Ok(false); }
            if i == 0 {
                if window.prints.try_reserve(1).is_err() { return Ok(false); }
                window.prints.push(print);
            }
            window.before = belief;
            window.removals_before = removals;
            let Some((mut next, added)) = window.settle(window.frozen_odds, work)? else {
                return Ok(false);
            };
            next.cap(*after);
            belief = next;
            removals = removals.plus(added);
            level = *after;
            at = window.to_ms;
        }
        if self.depth_ms != Some(at) || self.others_level_lots != Some(level)
            || !self.history_has_room(work) { return Ok(false); }
        self.settled = belief;
        self.ahead_removals = removals;
        self.printed_lots = self.printed_lots.checked_add(print.1).ok_or("FIFO service overflow")?;
        Ok(true)
    }''')
# One correction mechanism for both completed and deferred windows.
a=s.index('                    let Some((ms, lots, p)) = print_ms.zip')
b=s.index('                }\n                if order.queue_track.as_ref()',a)
s=s[:a]+'''                    if !job.can_resume(&mut work) { break 'order; }
                    let pending = Arc::make_mut(&mut job);
                    if !pending.step(&mut work, 1)? { break 'order; }
                    let ReductionEnd::Settled(track) = pending.finish(&mut work, print_ms)?
                        else { break 'order };
                    order.queue_ahead = Some(track.settled.clone());
                    order.queue_track = Some(*track);
'''+s[b:]
a=s.index('    fn latest_fall(')
b=s.index('    fn closing_depth(',a)
s=s[:a]+s[b:]
s=s.replace('finish(&mut work,None)?','finish(&mut work, self.continuous_prints.map(|(_, last)| last))?')
s=s.replace('mut correction: Option<Print>) -> Result<ReductionEnd>', 'frontier: Option<u64>) -> Result<ReductionEnd>')
a=s.index('        let correcting = correction.is_some();')
b=s.index('            if self.cursor !=',a)
s=s[:a]+'''        if !track.remember(self.window.clone(), self.closing_depth(), frontier, work) {
            return Ok(ReductionEnd::Lost);
        }
        {
'''+s[b:]
a=s.index('            if let Some(print) = correction.filter')
b=s.index('                let refusals = work.refusals;',a)
s=s[:a]+'''            if depth < level {
'''+s[b:]
s=s.replace('if correcting || work.refusals == refusals','if work.refusals == refusals').replace('if correction.is_none() && track.history_has_room(work)','if track.history_has_room(work)')
s=s.replace('            let mut window = QueueWindow {\n                frozen_odds: odds, before: track.settled.clone(),','            let window = QueueWindow {\n                frozen_odds: odds, before: track.settled.clone(),')
s=s.replace('''            track.others_level_lots = Some(depth);
            track.depth_ms = Some(to_ms);''','''            if !track.remember(window, depth, frontier, work) { return Ok(ReductionEnd::Lost); }
            track.others_level_lots = Some(depth);
            track.depth_ms = Some(to_ms);''')
p.write_text(s)
