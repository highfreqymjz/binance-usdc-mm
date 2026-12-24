"""M3 prospective joint price and flow study, on one continuous receipt stream.

Columns 0..3 are L1 size increases/decreases on each side, 4..5 the two
aggressors, 6..7 upward and downward midpoint changes. Units: seconds, ticks.
Each origin uses only closed packets visible by that origin, including the
packet at the origin. The caller must supply an already known decay vector,
and start a new study on a source gap. No trading or production feedback.
"""
from itertools import groupby
from math import isfinite, log2, ceil
from operator import itemgetter

import numpy as np


_N = 8
_EPS = np.finfo(float).eps


def _balanced(gram, rhs, weights, target):
    """Minimize x'Gx/2-b'x on x>=0, weights'x=target in scaled coordinates."""
    n = len(rhs)
    x = np.zeros(n)
    x[0] = target / weights[0]
    free = x > 0
    seen = set()
    while True:
        state = free.tobytes()
        if state in seen:
            raise np.linalg.LinAlgError("active set cycle")
        seen.add(state)
        while True:
            w = weights[free]
            length = np.linalg.norm(w)
            system = np.zeros((w.size+1,w.size+1))
            system[:-1,:-1] = gram[np.ix_(free,free)]
            system[-1,:-1] = system[:-1,-1] = w/length
            b = np.r_[rhs[free],target/length]
            solution = np.linalg.solve(system,b)
            if abs(w @ solution[:-1]-target) > n*_EPS*target:
                solution += np.linalg.solve(system,b-system@solution)
            multiplier = solution[-1]/length
            trial = np.zeros(n)
            trial[free] = solution[:-1]
            wrong = np.flatnonzero(free & (trial <= 0))
            if not len(wrong):
                x = trial
                break
            # Step only as far as the first boundary, then re-solve there.
            if np.any(x[wrong] == 0):
                raise np.linalg.LinAlgError("unresolved entering direction")
            ratios = x[wrong] / (x[wrong] - trial[wrong])
            i = np.argmin(ratios)
            x += ratios[i] * (trial - x)
            x[wrong[i]] = 0.
            free[wrong[i]] = False
            free[x <= 0] = False
            x[~free] = 0.


        gain = rhs - gram @ x - multiplier*weights
        tol = n*_EPS*(np.abs(rhs) + np.abs(gram) @ x + abs(multiplier)*weights)
        if np.any(np.abs(gain[free]) > tol[free]) or abs(weights @ x-target) > n*_EPS*target:
            raise np.linalg.LinAlgError("unresolved balance")
        improve = (~free) & (gain > tol)
        if not improve.any():
            return x
        free[np.argmax(np.where(improve, gain, -np.inf))] = True


def _fit(gram, rhs, diagnostics=None):
    def missing(reason):
        if diagnostics is not None:
            diagnostics[reason] += 1
        return None

    scale = np.sqrt(np.diag(gram))
    if not np.all(scale > 0):
        return missing("empty_coordinate")
    g = gram / np.outer(scale, scale)
    roots = np.linalg.eigvalsh(g)
    if roots[0] <= len(g) * _EPS * roots[-1]:
        return missing("rank_deficient")
    # Empirical stationary moment: mu + sum_k A_k rate = rate.
    # Each row consumes only its measured rate. A closed critical class
    # with zero immigration still fails the strict spectral test below.
    rate = rhs[:,0]/gram[0,0]
    # State is [kernel, channel], flattened in C order. Each kernel
    # carries the full stationary vector, just like z.reshape(-1, _N).
    weights = np.r_[1., np.tile(rate,(len(scale)-1)//len(rate))]/scale
    coefficients = np.stack([_balanced(g,b/scale,weights,r)/scale
                             for b,r in zip(rhs,rate)])
    mu, a = coefficients[:, 0], coefficients[:, 1:]
    if not np.isfinite(coefficients).all():
        return missing("nonfinite")
    if max(abs(np.linalg.eigvals(a.reshape(len(mu), -1, len(mu)).sum(axis=1)))) >= 1 - len(mu)*_EPS:
        return missing("unstable")
    return mu, a


def _components(mu, a, z, beta, horizon):
    """Exact conditional first moment up to matrix-exponential roundoff.

    lambda = mu + sum_k A_k z_k, dz_k = beta_k (lambda - z_k) dt.
    Integrate all kernel states and counts on the same augmented system.
    """
    n = len(mu)
    d = len(z)
    m = np.zeros((d+n+1, d+n+1))
    drive = np.repeat(beta, n)[:, None] * np.tile(np.eye(n), (d//n, 1))
    m[:d, :d] = drive @ a - np.diag(np.repeat(beta, n))
    m[:d, -1] = drive @ mu
    m[d:-1, :d] = a
    m[d:-1, -1] = mu
    m *= horizon
    power = max(0, ceil(log2(np.linalg.norm(m, ord=np.inf))))
    m = np.ldexp(m, -power)
    result = term = np.eye(len(m))
    k = 0
    while True:
        k += 1
        term = term @ m / k
        updated = result + term
        if np.array_equal(updated, result):
            break
        result = updated
    for _ in range(power):
        result = result @ result
    return result[d:-1, :d] @ z, result[d:-1, -1]


def _counts(mu, a, z, beta, horizon):
    history, immigrants = _components(mu, a, z, beta, horizon)
    return history + immigrants


def _prediction(model, state, beta, horizon, flow=False):
    mu, a, amplitudes = model
    history, immigrants = _components(mu, a, state, beta, horizon)
    counts = history + immigrants
    if not np.all((counts >= 0) & np.isfinite(counts)):
        return None
    if flow:
        return counts
    def displacement(n):
        return float(n[-2]*amplitudes[0] - n[-1]*amplitudes[1])
    base = mu*horizon
    parts = dict(history=displacement(history), baseline=displacement(base),
                 offspring=displacement(immigrants-base), total=displacement(counts))
    return parts if all(map(isfinite,parts.values())) else None


def _interval(z, rates, pairs, seconds):
    # Exact within- and cross-kernel products on a silent interval.
    g = np.empty((len(z)+1, len(z)+1))
    g[0, 0] = seconds
    g[0, 1:] = g[1:, 0] = z * (-np.expm1(-rates*seconds) / rates)
    g[1:, 1:] = np.outer(z, z) * (-np.expm1(-pairs*seconds) / pairs)
    return g


def forecasts(events, origins, *, details=False, diagnostics=None, flow=False):
    """Return tick offsets or None per (start_ns, end_ns, fixed_beta_per_sec).

    events yields (visible_ns, eight event counts, absolute midpoint jump).
    Each row represents at most one price jump; tied rows share the left
    intensity. The initial packet initializes excitation, not exposure.
    """
    if flow and not details:
        raise ValueError("channel counts require detailed output")
    if not len(origins):
        return []
    beta = np.asarray(origins[0][2],dtype=float)
    output = []
    stream = states(events, (a for a,_,_ in origins), beta, diagnostics)
    for (start,end,decay),(fit,frozen,state) in zip(origins,stream,strict=True):
        if end<=start or not np.array_equal(decay,beta):
            raise ValueError("expected positive horizons and one frozen decay vector")
        def predict(model):
            if model is not None:
                try:
                    with np.errstate(over="raise", invalid="raise", divide="raise"):
                        return _prediction(model, state, beta, (end-start)*1e-9, flow)
                except FloatingPointError:
                    return None

        current = predict(fit)
        if diagnostics is not None and fit is not None and current is None:
            diagnostics["prediction_error"] += 1
        if details:
            fixed = current if fit is frozen else predict(frozen)
            output.append((current, fixed))
        else:
            output.append(None if current is None else current["total"])
    return output


def states(events, starts, beta, diagnostics=None):
    """Freeze coefficients and memory using only packets visible by each decision."""
    beta = np.asarray(beta, dtype=float)
    if (beta.ndim != 1 or not beta.size or not np.all(np.isfinite(beta) & (beta > 0))
            or np.unique(beta).size != beta.size):
        raise ValueError("expected distinct positive measured decays")
    rates = np.repeat(beta, _N)
    pairs = np.add.outer(rates, rates)
    gram = np.zeros((rates.size+1, rates.size+1))
    rhs = np.zeros((_N, rates.size+1))
    z = np.zeros(rates.size)
    moves = np.zeros(2)
    last = None
    packets = groupby(events, key=itemgetter(0))
    packet = next(packets, None)
    previous = None
    fit = frozen = None
    for start in starts:
        if previous is not None and start < previous:
            raise ValueError("expected chronological origins and one frozen decay vector")
        refit = previous != start
        previous = start
        while packet is not None and packet[0] <= start:
            stamp, rows = packet
            if last is not None and stamp <= last:
                raise ValueError("out-of-order receipt")
            counts = np.zeros(_N)
            for _, row, jump in rows:
                v = np.asarray(row, dtype=float)
                if (v.shape != (_N,) or not np.isfinite(v).all() or np.any(v < 0)
                        or np.any(v != np.floor(v)) or not isfinite(jump) or jump < 0
                        or v[-2:].sum() != int(jump > 0)):
                    raise ValueError("invalid public event")
                counts += v
                if last is not None:
                    moves += v[-2:] * jump
            if last is not None and not counts.any():
                # A silent packet cannot change the left limit. The next
                # arrival or forecast integrates the entire silent interval.
                packet = next(packets, None)
                continue
            if last is not None:
                dt = (stamp - last) * 1e-9
                gram += _interval(z, rates, pairs, dt)
                z *= np.exp(-rates * dt)
                rhs[:, 0] += counts
                rhs[:, 1:] += np.outer(counts, z)
            z.reshape(-1, _N)[:] += beta[:, None] * counts
            last = stamp
            packet = next(packets, None)
        if refit:
            fit = None
            if last is not None and np.all(rhs[:, 0] > 0):
                try:
                    with np.errstate(over="raise", invalid="raise", divide="raise"):
                        exposure = _interval(z, rates, pairs, (start-last)*1e-9)
                        params = _fit(gram + exposure, rhs, diagnostics) if diagnostics is not None else _fit(gram + exposure, rhs)
                        if params is not None:
                            fit = (*params, moves / rhs[-2:,0])
                            if frozen is None:
                                frozen = fit
                except (np.linalg.LinAlgError, FloatingPointError):
                    # This origin has no fit. Never substitute a preceding fit.
                    if diagnostics is not None:
                        diagnostics["solve_error"] += 1
            elif diagnostics is not None:
                diagnostics["missing_channel"] += 1
        state = z * np.exp(-rates*((start-last)*1e-9)) if last is not None else None
        yield fit,frozen,state
