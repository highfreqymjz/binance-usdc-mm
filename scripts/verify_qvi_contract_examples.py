#!/usr/bin/env python3
"""Finite mathematical examples only; no market calibration or production certificate."""
from fractions import Fraction as F
import json


def main():
    results = {}
    # Same queue mean, different distribution and expected fill.
    fill = lambda a: min(F(1), max(F(0), F(1) - a))
    assert F(1) == (F(0) + F(2)) / 2
    assert fill(F(1)) == 0 and (fill(F(0)) + fill(F(2))) / 2 == F(1, 2)
    results['queue_mean_is_not_sufficient'] = True

    # No notification has equal likelihood under both latent states.
    prior, likelihood_fill, likelihood_no_fill = F(1, 2), F(3, 4), F(3, 4)
    posterior = prior * likelihood_fill / (prior * likelihood_fill + (1-prior) * likelihood_no_fill)
    assert posterior == prior  # A simulator's hidden fill must not set this to 1.
    results['no_hidden_reward_leakage'] = True

    # Two candidate models agree on baseline observations, disagree on unobserved action.
    baseline_laws = [(F(1, 2), F(1, 2))] * 2
    deltas = [F(1, 5), -F(1, 10)]
    assert baseline_laws[0] == baseline_laws[1] and min(deltas) < 0 < max(deltas)
    results['action_is_unidentified'] = True

    c, q, book, mark, close = -200, 2, F(101), F(201, 2), F(201)
    wm, wb, wc = c+q*mark, c+q*book, c+close
    um = F(0)
    ub = um + q*(mark-book)
    assert wm+um == wb+ub and wc-wm == close-q*mark
    results['wealth_reference_invariance'] = True

    buffers = [F(1), -F(1), F(1)]
    assert buffers[0] > 0 and buffers[-1] > 0 and min(buffers) < 0
    results['endpoint_safety_is_insufficient'] = True

    # Finite MDP: enumerate both actions at every state/time with exact rationals.
    # Transition entries are probabilities to state 0 (state 1 gets the remainder).
    p = [[F(4,5), F(3,10)], [F(1,5), F(7,10)]]
    ph = [[F(3,4), F(7,20)], [F(1,4), F(13,20)]]
    r = [[F(1,5), F(2,5)], [F(-1,5), F(1,10)]]
    rh = [[row[0]+F(1,100), row[1]-F(3,20)] for row in r]
    terminal, terminal_h = [F(0), F(-1,2)], [F(1,100), F(-49,100)]
    v, vh, policy_value = terminal[:], terminal_h[:], terminal[:]
    delta = max(abs(a-b) for a,b in zip(terminal, terminal_h))
    epsilons = []
    for _ in range(3):
        # All approximate policy continuation values are bounded by terminal + k rewards.
        # The exact min/max envelope below covers every policy, not just the fitted optimum.
        k = len(epsilons)
        lo = min(terminal_h) + k * min(x for row in rh for x in row)
        hi = max(terminal_h) + k * max(x for row in rh for x in row)
        eps = max(abs(r[s][a]-rh[s][a]) + abs(p[s][a]-ph[s][a])*(hi-lo)
                  for s in range(2) for a in range(2))
        epsilons.append(eps)
        delta += eps
        def qa(probs, rewards, values, s, a):
            return rewards[s][a] + probs[s][a]*values[0] + (1-probs[s][a])*values[1]
        actions = [max(range(2), key=lambda a: qa(ph,rh,vh,s,a)) for s in range(2)]
        new_v = [max(qa(p,r,v,s,a) for a in range(2)) for s in range(2)]
        new_vh = [qa(ph,rh,vh,s,actions[s]) for s in range(2)]
        new_policy = [qa(p,r,policy_value,s,actions[s]) for s in range(2)]
        v, vh, policy_value = new_v, new_vh, new_policy
        assert max(abs(x-y) for x,y in zip(v,vh)) <= delta
        assert all(F(0) <= x-y <= 2*delta for x,y in zip(v,policy_value))
    results['finite_operator_bound'] = {
        'delta': str(delta), 'policy_loss_bound': str(2*delta),
        'actual_policy_losses': [str(x-y) for x,y in zip(v,policy_value)],
        'scope': 'two states, two actions, three decisions, shared feasible domain'}
    print(json.dumps(results, indent=2))


if __name__ == '__main__':
    main()
