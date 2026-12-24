from pathlib import Path
base=Path('crates/mm-core/src')
p=base/'engine/margin.rs'
s=p.read_text()
a=s.index('        let (side, ticks, lots) = match')
b=s.index('        let s = usize::from(side < 0);',a)
body=s[a:b].replace('let (side, ticks, lots) = match &intent.command.action','Ok(match action').replace('        };\n','        })\n')
s=s[:a]+'''        let (side,ticks,lots)=self.maker_terms(&intent.command.action)?;
'''+s[b:]
s=s.replace('    pub(super) fn maker_admission(','''    fn maker_terms(&self,action:&Action) -> std::result::Result<(i64,i64,i64),MakerAdmission> {
'''+body+'''    }

    pub(super) fn maker_admission(''')
s=s.replace('            let mut view=self.clone();\n            for id','            let mut view=self.clone();\n            let mut signed=[None;2];\n            for id')
s=s.replace('                let order=view.orders.get_mut(&Self::command_order_id(&local.command))','''                if matches!(local.command.action, Action::Post{..}|Action::Amend{..}) {
                    let (dir,_,n)=self.maker_terms(&local.command.action)?;
                    if n<=0 || signed[usize::from(dir<0)].replace(n).is_some() {
                        return Err(refused("inconsistent signed maker blocks".into()));
                    }
                }
                let order=view.orders.get_mut(&Self::command_order_id(&local.command))''')
s=s.replace('&control.continuation, pricing.planned_prices,','&control.continuation, pricing.planned_prices, signed,')
p.write_text(s)
p=base/'engine/decision_commit.rs'
s=p.read_text().replace('let next = crate::control::select::current_target(&inputs,&model,&control.continuation,original.price_ticks)?;', '''let signed=original.sides.map(|side| match side {
                    Side::Quote {lots,..}=>Some(lots),
                    _=>None,
                });
                let next = crate::control::select::current_target(&inputs,&model,&control.continuation,original.price_ticks,signed)?;''')
p.write_text(s)
p=base/'control/select.rs'
s=p.read_text().replace('    prices: [i64; 2],\n) -> Result<super::quote::Target>', '    prices: [i64; 2],\n    signed: [Option<i64>; 2],\n) -> Result<super::quote::Target>').replace('target_at(inputs, model, continuation, Some(prices))','target_at(inputs, model, continuation, Some((prices,signed)))').replace('price_bounds: Option<[i64; 2]>,','price_bounds: Option<([i64;2],[Option<i64>;2])>,')
p.write_text(s)
p=base/'control/quote.rs'
s=p.read_text().replace('    /// A larger allowance at the same price never increases an already\n    /// signed order. Withdraw and Hold have distinct execution semantics.', '''    /// Conditional mark selection need not be monotone in quantity.
    /// Revalidate the actual signed remainder, not a larger optimal block.''').replace('price == p && n > 0 && n <= lots','price == p && n > 0 && n == lots').replace('    assert!(Side::Quote { price: 500, lots: 13 }.covers(order));','    assert!(order.covers(order));\n    assert!(!Side::Quote { price: 500, lots: 13 }.covers(order));')
s=s.replace('signed_prices: Option<[i64; 2]>,','signed: Option<([i64;2],[Option<i64>;2])>,').replace('if let Some(limit) = signed_prices','if let Some((limit,_)) = signed').replace('        let limit = (rules.max_quantity / lot)\n            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))\n            .max(0);','''        let venue = (rules.max_quantity / lot)
            .saturating_sub(old[s].map_or(0, |o| o.filled_lots))
            .max(0);
        let limit = signed.and_then(|(_,blocks)| blocks[s]).map_or(venue,|n| n.min(venue));''')
p.write_text(s)
