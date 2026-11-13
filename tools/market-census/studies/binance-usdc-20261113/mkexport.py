import json, sys
# Per-symbol export inputs (scratch only): the shadow example with the
# recording-inferred units substituted, and an observation-only spec.
ex = json.load(open(sys.argv[1]))
out = sys.argv[2]
U = {'BTCUSDC':(1,3,1,68000),'ETHUSDC':(2,3,1,1930),'SOLUSDC':(4,2,100,78),'XRPUSDC':(4,1,1,1.0),
     'BNBUSDC':(3,2,10,632),'DOGEUSDC':(6,0,10,0.0634)}
for s,(pd,qd,tick,px) in U.items():
    c = json.loads(json.dumps(ex))
    for k in ('binding','core'):
        ct = c[k]['contract']
        ct['identity']['instrument'] = s
        ct['limits']['symbol'] = s
        ct['limits']['units'] = {"price_decimals":pd,"quantity_decimals":qd,"tick":tick,"lot":1}
        ct['limits']['min_price'] = tick
        ct['limits']['max_quantity'] = 2**53
        ct['money_decimals'] = max(pd+qd, 4)
    c['core']['maximum_book_levels'] = 1_000_000
    c['core']['mandate']['max_absolute_quantity_atoms'] = 2**53
    json.dump(c, open(f"{out}/service-{s}.json","w"), indent=1)
    atoms = round(px * 10**pd)
    spec = {"features": ["BestBid", "MarkPrice"], "observation": ["Conditioned", "Conditioned"],
            "initial": {"mode": 0, "coordinates": [float(atoms//tick), float(atoms//tick)]},
            "initial_flow": "keep",
            "support": {"minimum_spread_ticks": 1, "maximum_spread_ticks": 1000, "maximum_order_lots": 1,
                        "maximum_inventory_lots": 1, "minimum_reference": int(atoms*0.7), "maximum_reference": int(atoms*1.3),
                        "minimum_official_mark": int(atoms*0.7), "maximum_official_mark": int(atoms*1.3),
                        "max_step_seconds": 0.05, "max_steps": 100000, "tolerance": 1e-6,
                        "maximum_money_projection_error": 1e-9},
            "maximum_market_age_ns": 3_000_000_000}
    json.dump(spec, open(f"{out}/spec-{s}.json","w"), indent=1)
