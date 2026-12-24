from pathlib import Path
p=Path('crates/mm-core/src/control/quote.rs')
s=p.read_text().replace('    let row=f.ladder.get(super::risk::distance(i,s,price)?)?;', '    let row=f.ladder.get(super::risk::distance(i,s,price)?)?;')
s=s.replace('    let can_keep = [0, 1].map(|s| held[s] > 0 && renewal_lots[s].is_some_and(|limit| held[s] <= limit));\n    let mut priority_checks = [None; 2];','''    use super::passage::Entry;
    let incumbent = [0,1].map(|s| old[s].filter(|_| !pending[s]).and_then(|o|
        opportunity(&clock,i,&fair,&keep,s,before[s],o.price_ticks,held[s],Entry::Resting(o))));
    let mut priority_checks = incumbent.map(|keep| keep.map(|v| Priority {keep:Some(v),replace:None}));
    let can_keep = [0,1].map(|s| held[s]>0 && renewal_lots[s].is_some_and(|limit| held[s]<=limit)
        && (held[s]<=closing[s] || incumbent[s].is_none_or(|v| v.upper_rate>0.)));''')
s=s.replace('        if risk[s].risk_limit_lots == 0 {','''        if held[s]>closing[s] && incumbent[s].is_some_and(|v| v.upper_rate<=0.) {
            sides[s]=Side::Withdraw;
            size[s]=0;
            eligibility[s]=Eligibility::RiskLimited;
            continue;
        }
        if risk[s].risk_limit_lots == 0 {''')
a=s.index('        // A deeper rounded limit')
b=s.index('    };\n    let need =',a)
s=s[:a]+'''        // Rank scarce opening capital on the same supported mark law as
        // replacement. Missing evidence is ineligible for new exposure.
        let value = [0,1].map(|s| {
            if add[s]==0 {return None}
            opportunity(&clock,i,&fair,&risk,s,before[s],prices[s],
                minimum[s]+held[s],Entry::Planned).map(|v|v.net_rate).filter(|v| *v>0.)
        });
        usize::from(value[1]>value[0])
'''+s[b:]
s=s.replace('            use super::passage::Entry;\n','').replace('                keep: current.and_then(|o| opportunity(&clock,i,&fair,&keep,s,before[s],\n                    o.price_ticks,held[s],Entry::Resting(o))),','                keep: incumbent[s],')
s=s.replace('        // Do not give up a safe queue position for an improvement that\n        // would already fail the next renewal on this same market cut.\n','')
a=s.index('    for s in 0..2 {\n        // Normalize after')
b=s.index('        if eligibility[s] == Eligibility::RetainPriority {',a)
norm=s[a:b]
s=s[:a]+'    for s in 0..2 {\n'+s[b:]
a=s.index('    // A projection only shrinks')
s=s[:a]+norm.replace('Normalize after all projections','Normalize after funding')+'    }\n'+s[a:]
s=s.replace('        if sides != original {continue}\n        for s in 0..2 {','''        if sides != original {continue}
        for s in 0..2 {''')
p.write_text(s)
