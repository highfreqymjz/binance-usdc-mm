from pathlib import Path
p=Path('crates/mm-core/src/control/fair/calibration.rs')
s=p.read_text()
def replace(a,b,r=''):
 global s
 start=s.index(a)
 s=s[:start]+r+s[s.index(b,start):]
replace('    #[serde(skip)]\n    probes:', '    opened: Option')
replace('        // Evaluation endpoints only.', '        if due.is_empty()')
replace('            if pricing {\n                if probe_due','        }\n        self.opened = live','            self.pending.insert(h,origin);\n')
replace('        if !self.measured_probes','        serde_json::Value::Array(rows)')
replace('                if probe {','                let score = self.scores')
replace('fn committed_cut_keeps_its_own_probe_labels_after_drain()', '    assert_eq!(cut.drain_research(),serde_json::json!([]));','''fn committed_cut_keeps_its_own_selected_labels_after_drain(){
    let mut state=Calibration::default();
    state.drain_research();
    let append=|state:&mut Calibration,id:u64|{
        let panels=std::sync::Arc::make_mut(state.research.as_mut().unwrap());
        let entry=panels.entry("test".into()).or_default().entry((1,true)).or_default();
        entry.0+=1;
        entry.2.push_back(std::sync::Arc::new(serde_json::json!({"id":id})));
    };
    append(&mut state,1);
    let mut cut=state.clone();
    append(&mut state,2);
    assert_eq!(cut.drain_research()[0]["selected_labels"].as_array().unwrap().len(),1);
    assert_eq!(state.drain_research()[0]["selected_labels"].as_array().unwrap().len(),2);
''')
s=s.replace(', measured_probes: std::mem::take(&mut self.measured_probes)','').replace('.chain(self.probes.values_mut())','').replace('            let pricing = self.public_ns.contains(&h) && !self.pending.contains_key(&h);\n','').replace('if pricing { self.window_failure = Some((h, error)); }','self.window_failure = Some((h, error));').replace('pricing && selected','selected').replace('if !pricing { None } else { match op','match op').replace('            }};\n            // An empty','            };\n            // An empty').replace(', probe:bool','').replace('if !probe { self.expired += 1; }','self.expired += 1;').replace('advance(h,o,false)','advance(h,o)')
s=''.join(l for l in s.splitlines(True) if 'self.probes.' not in l and 'self.measured_probes.' not in l)
p.write_text(s)
p=Path('verification/study_comparison.py')
s=p.read_text()
replace('                if probe_ms is None:', '    labels.sort','                labels.extend(item["selected_labels"])\n')
replace('    parser.add_argument("--probe-ms"', '    args =')
p.write_text(s.replace(', probe_ms=None','').replace(', probe_ms, missing',', missing').replace('probe_ms=probe_ms, ','').replace(',args.probe_ms',''))
