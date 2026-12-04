# Strict remainder toy, the Horizon atom and segments (STRICT_REMAINDER.md 7.8). The step of strict.py with a
# review horizon H: with probability a = S(H) nothing happens by H and the lot is left where it is at H.
#   A(v,x) = ps Tail(x) F(min(v,H)) + int_0^{min(v,H)} f(t) R(v - t) dt + 1{v >= H} a A(v - H, x),
#   R = pl A(.,x) + ps sum_{k<x} pk A(.,x-k).
# A's derivatives jump at every multiple of H, so the collocation is by segment [iH, (i+1)H), each with its own
# s = ln(1 + (v - iH)/v0) and polynomial, continuous at the breaks. No removal here: this isolates what the atom
# and the breaks add to the certificate (the jump terms and the atom's read). With removal=R the n(x) = x - 3
# lots ahead leave at rate R each, at every point of the step's time and over the whole horizon at the atom.
# Run: python -I strict_horizon.py [H] [removal=R] [orders...]
import math, os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))          # strict.py beside this file (python -I drops it)
import numpy as np
from numpy.polynomial import chebyshev as Ch
from strict import (MU, CE, BETA, PS, PL, PK, V0, V, GL_X, GL_W, tail, f_derivs, f_bound, cdf, stirling2, stirling1_signed,
                    binomial_weights, mixture_derivs, mixture_bound)

X = 12
OWN = 3                                                                  # lots ahead of position x: x - OWN


def binomial_rows(n, r, t):
    """P(Binomial(n, 1 - e^{-rt}) = K), rows the times t, columns K = 0..n."""
    t = np.atleast_1d(np.asarray(t, dtype=float))
    if n == 0 or r == 0.0:
        return np.ones((len(t), 1))
    return np.stack([binomial_weights(n, math.exp(-r * float(time))) for time in t])


class Segments:
    def __init__(self, n, H, removal=0.0):
        self.n, self.H, self.removal = n, H, removal
        self.breaks = [i * H for i in range(int(math.ceil(V / H)))] + [V]
        self.count = len(self.breaks) - 1
        self.span = [math.log1p((self.breaks[i + 1] - self.breaks[i]) / V0) for i in range(self.count)]
        self.z = -np.cos(np.pi * np.arange(n + 1) / n)
        self.atom = float(1 - cdf(H))
        self.coef = np.zeros((X + 1, self.count, n + 1))
        self._held = {}
        self._solve()

    def ahead(self, x):
        return max(x - OWN, 0) if self.removal > 0 else 0

    def segment_of(self, u):
        return min(max(int(math.floor(u / self.H + 1e-15)), 0), self.count - 1) if u < V else self.count - 1

    def s_of(self, i, u):
        return np.log1p(np.maximum(np.asarray(u, dtype=float) - self.breaks[i], 0.0) / V0)

    def value(self, c, i, u):
        """The series c of segment i (or rows of series) at times u of that segment."""
        return Ch.chebval(np.clip(2 * self.s_of(i, u) / self.span[i] - 1, -1.0, 1.0), c.T if c.ndim == 2 else c)

    def reads(self, x):
        """R_K per removal count K = 0..n(x), by segment: pl A(x - K) + ps sum_k pk A(x - K - k) (the tables
        as they are held: a segment of the lot's own table not solved yet is zero). Array (K, segments, n + 1)."""
        nn = self.ahead(x)
        out = np.zeros((nn + 1, self.count, self.n + 1))
        for K in range(nn + 1):
            y = x - K
            out[K] += PL * self.coef[y]
            for k in (1, 2, 3):
                if y - k >= 1:
                    out[K] += PS * PK[k - 1] * self.coef[y - k]
        return out

    def tails(self, x):
        return np.array([tail(x - K) for K in range(self.ahead(x) + 1)])

    def panels(self, lo, hi, layer):
        """Edges of [lo, hi] graded towards lo (the logarithmic layer of a segment's start, if `layer`) and
        towards hi."""
        edges = {lo, hi}
        if layer:
            e = V0 / 64
            while e < hi - lo:
                edges.add(lo + e); e *= 1.6
        e = 1.0 / (8 * (MU + CE + BETA))
        while e < hi - lo:
            edges.add(hi - e); e *= 1.6
        return sorted(edges)

    def nodes(self, v):
        """Quadrature points (u, weight, segment) of int over u = v - t in [v - min(v,H), v], split at the
        break inside."""
        i = self.segment_of(v) if v < V else self.count - 1
        if v <= self.breaks[i]:
            i -= 1
        parts = [(self.breaks[i], v, i)]
        if i >= 1 and v - self.H < self.breaks[i]:
            parts.append((max(v - self.H, self.breaks[i - 1]), self.breaks[i], i - 1))
        out = []
        for lo, hi, seg in parts:
            if not hi > lo:
                continue
            es = self.panels(lo, hi, lo == self.breaks[seg])
            u = np.concatenate([(a + b) / 2 + (b - a) / 2 * GL_X for a, b in zip(es[:-1], es[1:])])
            w = np.concatenate([(b - a) / 2 * GL_W for a, b in zip(es[:-1], es[1:])])
            out.append((u, w, seg))
        return i, out

    def atom_weights(self, x):
        """The removals over the whole horizon: Binomial(n(x), 1 - e^{-rH}), K = 0..n(x)."""
        return binomial_rows(self.ahead(x), self.removal, [self.H])[0]

    def _solve(self):
        n = self.n
        vand = Ch.chebvander(self.z, n)
        for x in range(1, X + 1):
            nn, tails_x, at_horizon = self.ahead(x), self.tails(x), self.atom_weights(x)
            for i in range(self.count):
                R = self.reads(x)                                        # the lot's own segment i is still zero
                s_nodes = (self.z + 1) / 2 * self.span[i]
                v_nodes = self.breaks[i] + V0 * np.expm1(s_nodes)
                A = np.zeros((n + 1, n + 1)); rhs = np.zeros(n + 1)
                A[0] = vand[0]
                rhs[0] = 0.0 if i == 0 else float(Ch.chebval(1.0, self.coef[x][i - 1]))        # continuous at the break
                for g in range(1, n + 1):
                    v = v_nodes[g]
                    _, parts = self.nodes(v)
                    total = 0.0
                    row = vand[g].copy()
                    for u, w, seg in parts:
                        f0 = f_derivs(v - u, 0)[0]
                        b = binomial_rows(nn, self.removal, v - u)
                        basis = Ch.chebvander(np.clip(2 * self.s_of(seg, u) / self.span[seg] - 1, -1.0, 1.0), n)
                        total += float((w * f0 * (PS * (b @ tails_x) + np.einsum('pk,kc,pc->p', b, R[:, seg, :], basis))).sum())
                        if seg == i:                                                             # the unknowns
                            row -= PL * ((w * f0 * b[:, 0])[:, None] * basis).sum(axis=0)
                    if i >= 1:
                        total += self.atom * float(sum(at_horizon[K] * self.value(self.coef[x - K][i - 1], i - 1, v - self.H) for K in range(nn + 1)))
                    A[g], rhs[g] = row, total
                self.coef[x][i] = np.linalg.solve(A, rhs)

    def at(self, x, v):
        v = np.atleast_1d(np.asarray(v, dtype=float))
        out = np.zeros(len(v))
        for k, t in enumerate(v):
            i = self.segment_of(t)
            out[k] = self.value(self.coef[x][i], i, t)
        return out

    # ----- derivatives in the time u of series of segment i (rows): (v0 + u - c_i)^-m prod_{l<m} (d/ds - l) Q
    def u_derivs(self, c, i, u, m):
        """Per order k = 0..m an array (rows, points) (a single series is one row)."""
        c = np.atleast_2d(c)
        u = np.atleast_1d(np.asarray(u, dtype=float))
        zz, scale = 2 * self.s_of(i, u) / self.span[i] - 1, 2.0 / self.span[i]
        Q, d = [], c.T.copy()
        for k in range(m + 1):
            Q.append(Ch.chebval(zz, d) * scale ** k)
            d = Ch.chebder(d, axis=0) if d.shape[0] > 1 else np.zeros((1, d.shape[1]))
        s1 = stirling1_signed(m)
        return [sum(s1[k][l] * Q[l] for l in range(k + 1)) / (V0 + u - self.breaks[i]) ** k for k in range(m + 1)]

    def s_derivs(self, c, i, s, m):
        out, d, zz, scale = [], c.copy(), 2 * s / self.span[i] - 1, 2.0 / self.span[i]
        for k in range(m + 1):
            out.append(float(Ch.chebval(zz, d)) * scale ** k)
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        return out

    def jumps(self, x, i, J):
        """Per K, the jumps of R_K's derivatives in u at the break of segment i, orders 0..J: from zero at
        u = 0, from the segment before otherwise. Array (K, J + 1)."""
        R, c = self.reads(x), self.breaks[i]
        right = np.stack([a[:, 0] for a in self.u_derivs(R[:, i, :], i, c, J)], axis=1)
        if i == 0:
            return right
        return right - np.stack([a[:, 0] for a in self.u_derivs(R[:, i - 1, :], i - 1, c, J)], axis=1)

    def residual_derivs(self, x, i, s, J):
        """D^(j)(s), j < J, of segment i: P_i - H(v(s)), H = S + G + the atom's read."""
        v, wv = self.breaks[i] + V0 * math.expm1(s), V0 * math.exp(s)
        nn, r = self.ahead(x), self.removal
        R, tails_x = self.reads(x), self.tails(x)
        P = self.s_derivs(self.coef[x][i], i, s, J)
        s2 = stirling2(J)
        since = v - self.breaks[i]                                       # the step's time at the break's read
        fv = [float(a) for a in f_derivs(since, J)]
        jump = self.jumps(x, i, J)
        md = [mixture_derivs(jump[:, k], nn, r, since, J) for k in range(J)]
        td = mixture_derivs(tails_x, nn, r, since, J)
        _, parts = self.nodes(v)
        at_horizon = self.atom_weights(x)
        held = []
        for u, w, seg in parts:
            held.append((w * f_derivs(v - u, 0)[0], binomial_rows(nn, r, v - u), self.u_derivs(R[:, seg, :], seg, u, J)))
        H = []
        for l in range(J):
            if l == 0:
                S_l = PS * sum(float((wf * (b @ tails_x)).sum()) for wf, b, _ in held)
            else:                                                        # ps (f tau)^(l-1) at v in the first segment
                S_l = PS * sum(math.comb(l - 1, c) * fv[c] * td[l - 1 - c] for c in range(l)) if i == 0 else 0.0
            G_l = sum(math.comb(l - 1 - k, c) * fv[c] * md[k][l - 1 - k - c] for k in range(l) for c in range(l - k))
            G_l += sum(float((wf * np.einsum('pk,kp->p', b, Ru[l])).sum()) for wf, b, Ru in held)
            atom = 0.0
            if i >= 1:
                atom = self.atom * float(sum(at_horizon[K] * self.u_derivs(self.coef[x - K][i - 1], i - 1, v - self.H, J)[l][0, 0] for K in range(nn + 1)))
            H.append(S_l + G_l + atom)
        out = [P[0] - H[0]]
        for j in range(1, J):
            out.append(P[j] - sum(s2[j][l] * wv ** l * H[l] for l in range(1, j + 1)))
        return out

    # ----- the crude bound of |D^(J)| over a cell of segment i
    def poly_sup(self, c, i, m, lo, hi):
        """sup over s in [lo, hi] of |c^(m)(s)| of series of segment i (rows; finite Taylor sums on pieces):
        the largest over the rows."""
        d = np.atleast_2d(c).T.copy()
        for _ in range(m):
            d = Ch.chebder(d, axis=0) if d.shape[0] > 1 else np.zeros((1, d.shape[1]))
        pieces = max(1, int(math.ceil((hi - lo) / 0.25)))
        scale, worst = 2.0 / self.span[i], 0.0
        for k in range(pieces):
            a, b = lo + (hi - lo) * k / pieces, lo + (hi - lo) * (k + 1) / pieces
            mid, h = (a + b) / 2, (b - a) / 2
            zz, e, total, q = 2 * mid / self.span[i] - 1, d.copy(), np.zeros(d.shape[1]), 0
            while True:
                total += np.abs(Ch.chebval(zz, e)) * scale ** (m + q) * h ** q / math.factorial(q)
                if e.shape[0] <= 1:
                    break
                e = Ch.chebder(e, axis=0); q += 1
            worst = max(worst, float(total.max()))
        return worst

    PIECE = 0.1

    def piece_sups(self, key, c, i, J):
        """Per piece of segment i's s (uniform, `PIECE` wide) and order l = 0..J, sup of |d^l/du^l| of the
        series (rows) c, the largest over the rows: held under `key`."""
        if key not in self._held:
            count = max(1, int(math.ceil(self.span[i] / self.PIECE)))
            grid = [self.span[i] * k / count for k in range(count + 1)]
            sup = np.zeros((count, J + 1))
            for k in range(count):
                Qs = [self.poly_sup(c, i, m, grid[k], grid[k + 1]) for m in range(J + 1)]
                for l in range(J + 1):
                    s1 = stirling1_signed(l)
                    sup[k][l] = sum(abs(s1[l][m]) * Qs[m] for m in range(l + 1)) / (V0 * math.exp(grid[k])) ** l
            self._held[key] = (grid, sup)
        return self._held[key]

    def top_bound(self, x, i, s_lo, s_hi, J):
        c = self.breaks[i]
        v_lo, v_hi = c + V0 * math.expm1(s_lo), c + V0 * math.expm1(s_hi)
        w_hi = V0 * math.exp(s_hi)
        nn, r = self.ahead(x), self.removal
        R = self.reads(x)
        s2 = stirling2(J)
        fb = f_bound(v_lo - c, J)                                        # |f^(k)| at the time since the break
        jump = self.jumps(x, i, J)
        mb = [mixture_bound(jump[:, k], nn, r, v_lo - c, J) for k in range(J)]
        tb = mixture_bound(self.tails(x), nn, r, v_lo - c, J)
        # the reads' time u in pieces of s, by segment; the step's mass that can land in each
        pieces = []
        for seg in ([i] if i == 0 else [i - 1, i]):
            grid, sup = self.piece_sups(('reads', x, seg, J), R[:, seg, :], seg, J)
            for k in range(len(grid) - 1):
                u_a, u_b = self.breaks[seg] + V0 * math.expm1(grid[k]), self.breaks[seg] + V0 * math.expm1(grid[k + 1])
                t_a, t_b = max(v_lo - u_b, 0.0), min(max(v_hi - u_a, 0.0), self.H)
                mass = float(cdf(t_b) - cdf(t_a))
                if mass > 0.0:
                    pieces.append((mass, sup[k]))
        total = self.poly_sup(self.coef[x][i], i, J, s_lo, s_hi)
        atom_sup = np.zeros(J + 1)
        if i >= 1:                                                       # v - H runs over a stretch of the segment before
            below = np.stack([self.coef[x - K][i - 1] for K in range(nn + 1)])
            grid, sup = self.piece_sups(('atom', x, i - 1, J), below, i - 1, J)
            a_lo = math.log1p(max(v_lo - self.H - self.breaks[i - 1], 0.0) / V0)
            a_hi = math.log1p(max(v_hi - self.H - self.breaks[i - 1], 0.0) / V0)
            for k in range(len(grid) - 1):
                if grid[k] <= a_hi and grid[k + 1] >= a_lo:
                    atom_sup = np.maximum(atom_sup, sup[k])
        for l in range(1, J + 1):
            S_l = PS * sum(math.comb(l - 1, k) * fb[k] * tb[l - 1 - k] for k in range(l)) if i == 0 else 0.0
            G_l = sum(math.comb(l - 1 - k, q) * fb[q] * mb[k][l - 1 - k - q] for k in range(l) for q in range(l - k))
            G_l += sum(mass * sup[l] for mass, sup in pieces)
            total += s2[J][l] * w_hi ** l * (S_l + G_l + self.atom * atom_sup[l])
        return total

    def certificate(self, x, per, J):
        """sup over every segment of |D_x|, cells uniform in each segment's s, `per` a node."""
        worst, parts, where = 0.0, (0.0, 0.0), (0, 0.0)
        for i in range(self.count):
            cells = np.linspace(0, self.span[i], per * self.n + 1)
            for lo, hi in zip(cells[:-1], cells[1:]):
                m, h = (lo + hi) / 2, (hi - lo) / 2
                d = self.residual_derivs(x, i, m, J)
                taylor = sum(abs(d[j]) * h ** j / math.factorial(j) for j in range(J))
                top = self.top_bound(x, i, lo, hi, J) * h ** J / math.factorial(J)
                if taylor + top > worst:
                    worst, parts, where = taylor + top, (taylor, top), (i, m)
        return worst, parts, where

    def row_masses(self, x):
        """pi_xy, y = 1..x: the step's masses of a read of position y, the events before H and the atom."""
        nn = self.ahead(x)
        es = self.panels(0.0, self.H, True)
        t = np.concatenate([(a + b) / 2 + (b - a) / 2 * GL_X for a, b in zip(es[:-1], es[1:])])
        w = np.concatenate([(b - a) / 2 * GL_W for a, b in zip(es[:-1], es[1:])])
        mass = (w * f_derivs(t, 0)[0]) @ binomial_rows(nn, self.removal, t)
        at_horizon = self.atom_weights(x)
        out = np.zeros(X + 1)
        for K in range(nn + 1):
            out[x - K] += PL * mass[K] + self.atom * at_horizon[K]
            for k in (1, 2, 3):
                if x - K - k >= 1:
                    out[x - K - k] += PS * PK[k - 1] * mass[K]
        return out

    def propagate(self, defects):
        """E_x <= (D_x + sum_{y<x} pi_xy E_y) / (1 - pi_xx)."""
        err = np.zeros(X + 1)
        for x in range(1, X + 1):
            pi = self.row_masses(x)
            err[x] = (defects[x] + float(pi[:x] @ err[:x])) / (1 - pi[x])
        return err


def check_derivatives(tab, J=6):
    """Every derivative formula against five-point differences of the one below, inside the segments."""
    worst, delta = 0.0, 5e-4
    for x in (1, 12):
        for i in range(tab.count):
            for share in (0.1, 0.5, 0.9):
                s = share * tab.span[i]
                d = tab.residual_derivs(x, i, s, J)
                at = {k: tab.residual_derivs(x, i, s + k * delta, J) for k in (-2, -1, 1, 2)}
                for j in range(1, J):
                    num = (at[-2][j - 1] - 8 * at[-1][j - 1] + 8 * at[1][j - 1] - at[2][j - 1]) / (12 * delta)
                    # The difference cannot resolve below the rounding of the lower derivative: a sum of some
                    # thousands of terms of size one (4096 eps), far above a residual of 1e-15 in the late
                    # segments. The gap is measured against the derivative and that floor together.
                    floor = 4096 * np.finfo(float).eps * max(1.0, max(abs(at[k][j - 1]) for k in at)) / delta
                    worst = max(worst, abs(num - d[j]) / (abs(d[j]) + floor))
    return worst


def main():
    args = [word for word in sys.argv[1:] if word != 'check']
    removal = 0.0
    for arg in list(args):
        if arg.startswith('removal='):
            removal = float(arg.split('=')[1]); args.remove(arg)
    H = float(args[0]) if args else 6.0
    orders = [int(word) for word in args[1:]] or [16, 24]
    J = 6
    grid = np.linspace(0, V, 1481)[1:]
    print('horizon %g s: the atom %.3e, %d segments to %g s; removal %g/s per lot ahead' % (H, float(1 - cdf(H)), int(math.ceil(V / H)), V, removal))
    # At a low order the residual is far above the rounding of its terms, so a difference of it resolves.
    base = Segments(6, H, removal)
    if 'check' in sys.argv:
        print('derivative formulas against five-point differences inside the segments (order 6): largest relative gap %.1e' % check_derivatives(base))
        return
    print('derivative formulas against five-point differences inside the segments (order 6): largest relative gap %.1e' % check_derivatives(base))
    print('order  cells/node  J |  true error   empirical   certificate (worst cell: Taylor part + top-order part)  where | seconds')
    for n in orders:
        began = time.time()
        tab, truth = Segments(n, H, removal), Segments(2 * n, H, removal)
        true = np.array([0.0] + [np.abs(tab.at(x, grid) - truth.at(x, grid)).max() for x in range(1, X + 1)])
        emp = np.zeros(X + 1)
        for x in range(1, X + 1):
            for i in range(tab.count):
                fine = (-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)) + 1) / 2 * tab.span[i]
                dv = np.array([0.0 if j % 2 == 0 else tab.residual_derivs(x, i, fine[j], 1)[0] for j in range(2 * n + 1)])
                emp[x] = max(emp[x], np.abs(Ch.chebfit(-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)), dv, 2 * n)).sum())
        emp_err = tab.propagate(emp)
        for per in ((8,) if removal > 0 else (4, 8)):
            cert = np.zeros(X + 1); worst_parts, where = (0.0, 0.0), (0, 0.0)
            for x in range(1, X + 1):
                cert[x], parts, at = tab.certificate(x, per, J)
                if cert[x] >= cert.max():
                    worst_parts, where = parts, at
            cert_err = tab.propagate(cert)
            ok = bool((cert_err[1:] >= true[1:]).all())
            print('%5d  %9d  %d |  %.2e    %.2e    %.2e  (%.1e + %.1e)  covers the true error: %s  segment %d | %.0f' % (
                n, per, J, true.max(), emp_err.max(), cert_err.max(), worst_parts[0], worst_parts[1], ok, where[0], time.time() - began), flush=True)


if __name__ == '__main__':
    main()
