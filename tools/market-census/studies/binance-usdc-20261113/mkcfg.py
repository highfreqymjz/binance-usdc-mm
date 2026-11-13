import json, sys, os
# Units inferred from the recording (units.py): price decimals, tick and
# quantity step seen in every depth level and snapshot; not exchangeInfo.
U = {
 'BTCUSDC': dict(pd=1, qd=3, tick=1, lot=1, order=1),      # 0.1 USDC tick, 0.001 BTC; order 0.001 BTC ~ 68 USDC
 'ETHUSDC': dict(pd=2, qd=3, tick=1, lot=1, order=50),     # 0.01 tick; order 0.05 ETH ~ 96 USDC
 'SOLUSDC': dict(pd=4, qd=2, tick=100, lot=1, order=100),  # 0.01 tick; order 1.00 SOL ~ 78 USDC
 'XRPUSDC': dict(pd=4, qd=1, tick=1, lot=1, order=1000),   # 0.0001 tick; order 100.0 XRP ~ 100 USDC
 'BNBUSDC': dict(pd=3, qd=2, tick=10, lot=1, order=15),    # 0.01 tick; order 0.15 BNB ~ 95 USDC
 'DOGEUSDC': dict(pd=6, qd=0, tick=10, lot=1, order=1500), # 0.00001 tick; order 1500 DOGE ~ 95 USDC
}
out = sys.argv[1]
for s, u in U.items():
    tick = u['tick'] / 10**u['pd']
    lot = u['lot'] / 10**u['qd']
    units = {"price_decimals": u['pd'], "quantity_decimals": u['qd'], "tick": u['tick'], "lot": u['lot']}
    o = u['order']
    bins = {"imbalance_permille": [-600, -200, 200, 600], "spread_cap": 3,
            "volume_lots": [float(o), float(10*o), float(100*o)], "reference_bp": [],
            "since_change_ms": [100, 1000, 10000]}
    for q in ['estimate', 'back', 'front']:
        plan = {"sampling": {"symbol": s, "tick": tick, "lot": lot, "order_lots": float(o),
                 "interval_ms": 1000, "maximum_rest_ms": 30000, "levels": [1, 0, -1],
                 "match_ms": 2000, "latency_ms": 150, "horizons_s": [1.0, 5.0, 60.0],
                 "bins": bins, "queue": q, "units": units},
                "options": {"horizons_s": [1.0, 5.0, 60.0], "block_ns": 300_000_000_000, "z": 1.645,
                 "prior_mean_bp": -1.0, "prior_samples": 20.0, "minimum_blocks": 6,
                 "interval": [0.1, 0.9], "holdout_fraction": 0.3}}
        # Estimation: 04-05 h files, decisions before 06:00:00 UTC, no
        # sample whose 60 s horizon reaches it. Control: 06 h file, from it.
        split = 1794549600000
        est = json.loads(json.dumps(plan)); est["sampling"]["until_ms"] = split
        ctl = json.loads(json.dumps(plan)); ctl["sampling"]["from_ms"] = split
        json.dump(est, open(f"{out}/plan-{s}-{q}.json", "w"), indent=1)
        json.dump(ctl, open(f"{out}/plan-ctl-{s}-{q}.json", "w"), indent=1)
    for fee in [0, 500]:
        p = {"symbol": s, "tick": tick, "lot": lot, "order_lots": float(o),
             "maximum_inventory_lots": float(5*o), "inventory_skew_ticks": 1,
             "match_ms": 2000, "latency_ms": 150, "maker_fee_millibp": fee, "taker_fee_millibp": 4000,
             "gate_margin_millibp": 100, "block_ms": 60000, "bootstrap": 2000, "seed": 7,
             "markout_s": 60.0, "per_fill_horizons_s": [1.0, 5.0, 60.0],
             "bootstrap_block_lengths": [1, 5, 10, 20], "queue_models": ["estimate", "back", "front"],
             "units": units, "from_ms": 1794549600000}
        json.dump(p, open(f"{out}/paired-{s}-fee{fee}.json", "w"), indent=1)
