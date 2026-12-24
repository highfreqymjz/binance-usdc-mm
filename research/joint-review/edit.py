from pathlib import Path
p=Path('crates/mm-core/src/control/fair.rs')
s=p.read_text().replace('    pub lag_increase: [f64; 2],\n    pub lag_decrease: [f64; 2],\n','').replace('    pub projected_depth: [Option<f64>; 2],','    pub external_depth: [Option<i64>; 2],')
s=s.replace('    counts: Counts,','    counts: Counts,\n    levels: Vec<[EventLaw; 2]>,').replace("pub(crate) struct ServiceClock<'a> {","""/// Native marks are retained only for the current decision. Missing mass
/// stays missing and is not assigned a price change or a volume.
#[derive(Default)]
pub(super) struct EventLaw {
    pub marks: Vec<(f64, f64, f64)>, // ordinary lots, mid jump, cut weight
    depth_channels: Vec<(usize, f64)>,
}

pub(crate) struct ServiceClock<'a> {
    levels: Vec<[EventLaw; 2]>,""")
s=s.replace('    pub(super) fn service_knots','''    pub(super) fn event_law(&self, r: &Release, s: usize) -> Option<&EventLaw> {
        self.levels.get(r.channel / 6)?.get(s)
    }

    pub(super) fn depth_at(&self, row: &LevelForecast, s: usize, t: u64) -> Option<f64> {
        let law = self.event_law(row.release[s].as_ref()?, s)?;
        let mut depth = row.external_depth[s]? as f64;
        // The net depth channels already include trades. Never deduct them twice.
        if t > 0 {
            for &(channel, signed_lots) in &law.depth_channels {
                depth += self.count(channel, t)? * signed_lots;
            }
        }
        (depth >= 0. && depth.is_finite()).then_some(depth)
    }

    pub(super) fn service_knots''').replace('let Integrals { operator, base, counts }','let Integrals { operator, base, counts, levels }').replace('            memory: &i.memory,','            levels,\n            memory: &i.memory,')
s=s.replace('struct ServiceClass {','struct ServiceClass {\n    marks: Vec<(f64, f64, f64)>,').replace('                totals.volume +=','''                let jump = (mark.bid_change_ticks as f64 + mark.ask_change_ticks as f64) * 0.5;
                totals.marks.push((n as f64, jump, *w));
                totals.volume +=''')
s=s.replace('        cut: &crate::joint::response::ImpactCut,','        events: &mut EventLaw,\n        cut: &crate::joint::response::ImpactCut,').replace('            total += weight * class.volume;', '''            events.marks.extend(class.marks.iter().map(|&(n,j,w)| (n,j,w*weight)));
            total += weight * class.volume;''')
a=s.index('                let Some(depth) = i.external_ladder')
b=s.index('\n            }',a)
s=s[:a]+'''                level.external_depth[s] = i.external_ladder.get(d).and_then(|row| row[s]);'''+s[b:]
s=s.replace('        let mut ladder = Vec::new();','        let mut ladder = Vec::new();\n        let mut levels = Vec::new();').replace('            let mut row = LevelForecast {','            let mut events = [EventLaw::default(), EventLaw::default()];\n            let mut row = LevelForecast {').replace('                lag_increase: [0.; 2],\n                lag_decrease: [0.; 2],\n','').replace('projected_depth: [None; 2]','external_depth: [None; 2]')
a=s.index('                    let target = if increase')
b=s.index('\n                }',a)
s=s[:a]+'''                    events[usize::from(!bid)].depth_channels.push((j, if increase { lots } else { -lots }));'''+s[b:]
s=s.replace('self.level_service(&cut, level, s)?','self.level_service(&mut events[s], &cut, level, s)?').replace('            ladder.push(row);','            levels.push(events);\n            ladder.push(row);')
a=s.index('            || ladder.iter().any(|row| {')
b=s.index('            || !impact_se_ticks',a)
s=s[:a]+s[b:]
s=s.replace('operator: op, base, counts: integrals','operator: op, base, counts: integrals, levels')
p.write_text(s)
p=p.with_name('passage.rs')
s=p.read_text().replace('                let ahead = row.projected_depth[s]?;\n','').replace('                    let index = knots.binary_search','                    let ahead = clock.depth_at(row,s,delay_ns)?;\n                    let index = knots.binary_search')
p.write_text(s)
p=p.with_name('risk.rs')
s=p.read_text().replace('            Some(o) if o.queue_ahead.as_ref().is_none_or(|q| q.validate().is_err()) => None,\n','')
p.write_text(s)
