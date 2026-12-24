"""Visible trade-through statistics, not execution or synthetic orders."""
from decimal import Decimal
import numpy as np


def passage(tape, start, end, side, price, ahead, mid, finish, inventory):
    """Times are visibility ns in (start,end]. Exact SOL, midpoint in ticks.
    No cancellation credit. A public print at a different price is not service.
    """
    if ahead <= 0 or inventory <= 0 or end <= start:
        raise ValueError('invalid queue or horizon')
    total = Decimal(0)
    first = cleared = None
    for now, trade, before in tape:
        if not start < now <= end:
            raise ValueError('outside visibility window')
        if trade is None or trade[:2] != (side, price):
            continue
        size = trade[2]
        if size is None:
            return dict.fromkeys(KEYS)
        if not size.is_finite() or size < 0:
            raise ValueError('invalid ordinary volume')
        total += size
        if first is None and total > ahead:
            first = now, before
        if cleared is None and total >= ahead + inventory:
            cleared = now
    sign = 2*side-1
    return dict(qty=float(total), depletion=float(min(total/ahead, 1)),
                touch=int(total>0), cross=int(first is not None), full=int(cleared is not None),
                wait_ms=((end if first is None else first[0])-start)/1e6,
                release_ms=((end if cleared is None else cleared)-start)/1e6,
                adverse=sign*(mid-finish) if first else None,
                post=sign*(first[1]-finish) if first else None)


KEYS = ('qty','depletion','touch','cross','full','wait_ms','release_ms','adverse','post')


def weights(distance2):
    """Inverse squared empirical rank distance, with the exact-match limit."""
    if not np.isfinite(distance2).all() or (distance2<0).any():
        raise ValueError('invalid distances')
    exact = distance2 == 0
    raw = exact.astype(float) if exact.any() else distance2.min()/distance2
    return raw/raw.sum()


def forecast(train, test, columns, keys=KEYS, *, distributions=(), joint_keys=()):
    """One empirical distribution for all labels, per side and horizon.
    Marginal ranks and paths come exclusively from previous sessions.
    """
    def matrix(rows, cols):
        return np.array([[float(r[k]) if r[k] is not None else np.nan for k in cols] for r in rows])
    x, z = matrix(train, columns), matrix(test, columns)
    if not len(train) or not np.isfinite(x).all() or not np.isfinite(z).all():
        raise ValueError('missing conditioning data')
    for j in range(x.shape[1]):
        ref = np.sort(x[:, j])
        for a in (x,z):
            a[:,j] = (ref.searchsorted(a[:,j])+ref.searchsorted(a[:,j],side='right'))/2
    outcomes = matrix(train, keys)
    supported = []
    for k, values in zip(keys, outcomes.T):
        mask=np.isfinite(values)
        if mask.all():
            mask=slice(None)
        supported.append((k,mask,values[mask]))
    if joint_keys:
        atoms=outcomes[:,[keys.index(k) for k in joint_keys]]
        complete=np.isfinite(atoms).all(axis=1)
        if np.any(complete != np.isfinite(atoms).any(axis=1)):
            raise ValueError("partially observed joint outcome")
        atoms=atoms[complete]
    ordering={}
    for key in distributions:
        data=outcomes[:,keys.index(key)]
        if not np.isfinite(data).all():
            raise ValueError('incomplete distribution')
        index=data.argsort()
        ordering[key]=(data[index],index)
    for point in z:
        diff = x-point
        w = weights(np.einsum('ij,ij->i',diff,diff))
        result = {}
        for name, mask, values in supported:
            local=w[mask]
            mass=local.sum() if not isinstance(mask,slice) else 1.
            result[name] = float(local@values/mass) if mass else None
        for name,(values,index) in ordering.items():
            result[name+'_law']=(values,w[index])
        if joint_keys:
            mass=w[complete]
            result['joint_atoms']=(atoms,mass)
        yield result


def crps(values, mass, observed):
    """Integral of squared CDF error on sorted empirical support, ties allowed."""
    if len(values)==0 or observed is None:
        return None
    # Integrate each empirical step on either side of y separately.
    # No subtraction of nearly equal expectations for rare tail events.
    cdf=np.cumsum(mass)[:-1]
    survival=np.cumsum(mass[::-1])[-2::-1]
    split=np.clip(observed,values[:-1],values[1:])
    outside=max(values[0]-observed,0)+max(observed-values[-1],0)
    return float(outside+(split-values[:-1])@(cdf*cdf)
                 +(values[1:]-split)@(survival*survival))
