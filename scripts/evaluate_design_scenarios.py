#!/usr/bin/env python3
"""Reproduce hypothetical economics in FINAL_SYSTEM_DESIGN sections 11-14.

No account/network access. All inputs below are illustrative assumptions, not
market observations, fee schedules, configured risk limits, or forecasts.
V_all counts each executed buy/sell notional once. Edge includes all variable
trading costs and inventory P&L; only operating cost is subtracted here.
"""
from decimal import Decimal, ROUND_CEILING
import json

D = Decimal
BPS = D(10000)


def profit(volume, edge_bps, operating_cost):
    return volume * edge_bps / BPS - operating_cost


def breakeven_volume(edge_bps, operating_cost, target_profit=D(0)):
    if edge_bps <= 0:
        return None
    return BPS * (operating_cost + target_profit) / edge_bps


def scenarios():
    cost = D(3)
    edges = [D('-.5'), D('.2'), D('.5'), D(1)]
    volumes = [D(10000), D(50000), D(200000)]
    matrix = [
        {'volume_all': v, 'profit_at_edges': [profit(v, e, cost) for e in edges],
         'breakeven_edge_bps': BPS * cost / v}
        for v in volumes
    ]
    hurdle = [
        {'edge_bps': e, 'breakeven_volume': breakeven_volume(e, cost),
         'volume_for_10_net': breakeven_volume(e, cost, D(10))}
        for e in edges if e > 0
    ]
    frequency = []
    for n in (50, 250, 1000):
        cycles, hours, notional, fill_rate = D(n), D(12), D(100), D('.2')
        posts = 2 * cycles / fill_rate
        cancels = posts - 2 * cycles
        frequency.append({
            'round_trips': n, 'volume_all_approx': 2 * cycles * notional,
            'filled_orders': 2 * cycles, 'cycles_per_active_hour': cycles / hours,
            'seconds_per_cycle': hours * 3600 / cycles, 'posts': posts,
            'cancels': cancels, 'requests': posts + cancels,
            'requests_per_active_second': (posts + cancels) / (hours * 3600),
        })
    capital = [
        {'equity_assumption': c, 'turnover': D(200000) / c,
         'daily_return_percent_assumption': D(7) / c * 100}
        for c in (D(1000), D(3000), D(5000))
    ]
    fees = [
        {'maker_fee_assumption_bps': m, 'taker_fee_assumption_bps': D(4),
         'maker_volume_share': D('.9'), 'mixed_fee_bps': D('.9')*m + D('.1')*4,
         'pre_fee_edge_needed_for_point5': D('.5') + D('.9')*m + D('.1')*4}
        for m in (D(0), D(1), D(2))
    ]
    loss = D(1000) * D('.02') + D(1000) * D(10) / BPS
    precision = [
        {'mean_assumption_bps': mu, 'sd_assumption_bps': D(10),
         'independent_units_normal_approx':
             int(((D('1.645') * 10 / mu)**2).to_integral_value(rounding=ROUND_CEILING))}
        for mu in (D('.5'), D('.2'))
    ]
    # Independent unit/sign identities rather than statistical validation.
    assert profit(D(10000), D(1), D(0)) == 1  # one bp on 10k = one USDC
    assert profit(D(200000), D('.5'), cost) == 7
    assert breakeven_volume(D(0), cost) is None
    assert profit(breakeven_volume(D('.5'), cost), D('.5'), cost) == 0
    assert frequency[-1]['posts'] == 10000
    assert frequency[-1]['cancels'] == 8000
    assert loss == 21
    return {
        'evidence': 'HYPOTHETICAL_SENSITIVITY_NOT_FORECAST',
        'cost_per_day_assumption': cost, 'edges_bps_assumption': edges,
        'profit_matrix': matrix, 'hurdles': hurdle, 'frequency': frequency,
        'capital': capital, 'fees': fees,
        'fee_drag_if_taker_share_5_to_20_percent_bps': (D('.20')-D('.05'))*D(4),
        'fee_drag_usdc_at_200k': D(200000)*(D('.20')-D('.05'))*D(4)/BPS,
        'local_latency_decay_example_bps': [D(2)*ms/1000 for ms in (D(50), D(250), D(1000))],
        'blind_two_sided_10hz_cancel_post_requests_12h': 40*12*3600,
        'inventory_stress_loss': loss, 'days_of_7_profit_erased': loss/7,
        'round_trip_edges_erased_before_operating_cost': loss/(D(200)*D('.5')/BPS),
        'normal_approx_precision_not_power_calculation': precision,
    }


if __name__ == '__main__':
    print(json.dumps(scenarios(), ensure_ascii=False, indent=2, default=str))
