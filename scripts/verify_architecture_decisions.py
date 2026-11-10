"""Synthetic counterexamples only; no fitted market parameters or PnL forecast."""
import json
import math

joint = sum(p * fill * move for p, fill, move in [(0.5, 1, -2), (0.5, 0, 2)])
independent = 0.5 * 0.0
queue = sum(0.5 * min(5, max(12 - ahead, 0)) for ahead in (0, 20))
mean_queue = min(5, max(12 - 10, 0))
assert joint == -1 and independent == 0
assert queue == 2.5 and mean_queue == 2
assert all(100 + add - cancel - 10 == 90 for add, cancel in [(0, 0), (30, 30)])
assert max({'A': 1-3, 'B': 0}.items(), key=lambda x: x[1])[0] == 'B'
# A two-coordinate local maximum: neither unilateral edit can reach joint optimum.
values = {(0, 0): 0, (1, 0): -1, (0, 1): -1, (1, 1): 3}
assert all(values[x] < values[0, 0] for x in [(1, 0), (0, 1)])
assert max(values, key=values.get) == (1, 1)
result = {
    'data_kind': 'synthetic', 'joint_reward': joint, 'independent_reward': independent,
    'expected_fill': queue, 'fill_at_mean_queue': mean_queue,
    'joint_queue_states': 20**6, 'marginal_entries_not_equivalent': 6*20,
    'policy_product': 5**20, 'single_coordinate_neighbors': 20*(5-1),
    'continuation_aware_action': 'B', 'latency_memory_fraction': math.exp(-50/10),
    'conditional_policy_error_bound': 2*(0.01+5*0.002)+0.005,
    'local_search_counterexample_regret': 3,
}
assert math.isclose(result['conditional_policy_error_bound'], 0.045)
print(json.dumps(result, indent=2))
