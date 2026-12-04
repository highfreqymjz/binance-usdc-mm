# Strict remainder toy, the Horizon atom and segments (STRICT_REMAINDER.md 7.8). The step of strict.py with a
# review horizon H: with probability a = S(H) nothing happens by H and the lot is left where it is at H.
#   A(v,x) = ps Tail(x) F(min(v,H)) + int_0^{min(v,H)} f(t) R(v - t) dt + 1{v >= H} a A(v - H, x),
#   R = pl A(.,x) + ps sum_{k<x} pk A(.,x-k).
# A's derivatives jump at every multiple of H, so the collocation is by segment [iH, (i+1)H), each with its own
# s = ln(1 + (v - iH)/v0) and polynomial, continuous at the breaks. No removal here: this isolates what the atom
# and the breaks add to the certificate (the jump terms and the atom's read).
# Run: python -I strict_horizon.py [H] [orders...]
import math, os, sys, time
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))          # strict.py beside this file (python -I drops it)
import numpy as np
from numpy.polynomial import chebyshev as Ch
from strict import (MU, CE, BETA, PS, PL, PK, V0, V, GL_X, GL_W, tail, f_derivs, f_bound, cdf, stirling2, stirling1_signed)

X = 12


class Segments:
    def __init__(self, n, H):
        self.n, self.H = n, H
        self.breaks = [i * H for i in range(int(math.ceil(V / H)))] + [V]
        self.count = len(self.breaks) - 1
        self.span = [math.log1p((self.breaks[i + 1] - self.breaks[i]) / V0) for i in range(self.count)]
        self.z = -np.cos(np.pi * np.arange(n + 1) / n)
        self.atom = float(1 - cdf(H))
        self.coef = np.zeros((X + 1, self.count, n + 1))
        self._solve()

    def segment_of(self, u):
        return min(max(int(math.floor(u / self.H + 1e-15)), 0), self.count - 1) if u < V else self.count - 1

    def s_of(self, i, u):
        return np.log1p(np.maximum(np.asarray(u, dtype=float) - self.breaks[i], 0.0) / V0)

    def value(self, c, i, u):
        """The series c (one position or a combination) of segment i at times u of that segment."""
        return Ch.chebval(np.clip(2 * self.s_of(i, u) / self.span[i] - 1, -1.0, 1.0), c)

    def reads(self, x):
        """Per segment the Chebyshev coefficients of the known reads ps sum pk A(x - k), and whether the lot's
        own table is read (pl A(x) and the atom): combined by the caller."""
        out = np.zeros((self.count, self.n + 1))
        for k in (1, 2, 3):
            if x - k >= 1:
                out += PS * PK[k - 1] * self.coef[x - k]
        return out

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

    def _solve(self):
        n = self.n
        vand = Ch.chebvander(self.z, n)
        for x in range(1, X + 1):
            for i in range(self.count):
                known = self.reads(x)
                s_nodes = (self.z + 1) / 2 * self.span[i]
                v_nodes = self.breaks[i] + V0 * np.expm1(s_nodes)
                A = np.zeros((n + 1, n + 1)); rhs = np.zeros(n + 1)
                A[0] = vand[0]
                rhs[0] = 0.0 if i == 0 else float(Ch.chebval(1.0, self.coef[x][i - 1]))        # continuous at the break
                for g in range(1, n + 1):
                    v = v_nodes[g]
                    _, parts = self.nodes(v)
                    total = PS * tail(x) * float(cdf(min(v, self.H)))
                    row = vand[g].copy()
                    for u, w, seg in parts:
                        f0 = f_derivs(v - u, 0)[0]
                        total += float((w * f0 * self.value(known[seg], seg, u)).sum())
                        if seg == i:                                                             # the unknowns
                            zz = np.clip(2 * self.s_of(i, u) / self.span[i] - 1, -1.0, 1.0)
                            row -= PL * ((w * f0)[:, None] * Ch.chebvander(zz, n)).sum(axis=0)
                        else:
                            total += PL * float((w * f0 * self.value(self.coef[x][seg], seg, u)).sum())
                    if i >= 1:
                        total += self.atom * float(self.value(self.coef[x][i - 1], i - 1, v - self.H))
                    A[g], rhs[g] = row, total
                self.coef[x][i] = np.linalg.solve(A, rhs)

    def at(self, x, v):
        v = np.atleast_1d(np.asarray(v, dtype=float))
        out = np.zeros(len(v))
        for k, t in enumerate(v):
            i = self.segment_of(t)
            out[k] = self.value(self.coef[x][i], i, t)
        return out

    # ----- derivatives in the time u of a series of segment i: (v0 + u - c_i)^-m prod_{l<m} (d/ds - l) Q
    def u_derivs(self, c, i, u, m):
        u = np.asarray(u, dtype=float)
        zz, scale = 2 * self.s_of(i, u) / self.span[i] - 1, 2.0 / self.span[i]
        Q, d = [], c.copy()
        for k in range(m + 1):
            Q.append(Ch.chebval(zz, d) * scale ** k)
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        s1 = stirling1_signed(m)
        return [sum(s1[k][l] * Q[l] for l in range(k + 1)) / (V0 + u - self.breaks[i]) ** k for k in range(m + 1)]

    def s_derivs(self, c, i, s, m):
        out, d, zz, scale = [], c.copy(), 2 * s / self.span[i] - 1, 2.0 / self.span[i]
        for k in range(m + 1):
            out.append(float(Ch.chebval(zz, d)) * scale ** k)
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        return out

    def read_series(self, x):
        """R = pl A(x) + ps sum pk A(x - k), per segment."""
        return self.reads(x) + PL * self.coef[x]

    def residual_derivs(self, x, i, s, J):
        """D^(j)(s), j < J, of segment i: P_i - H(v(s)), H = S + G + a A(v - H)."""
        v, wv = self.breaks[i] + V0 * math.expm1(s), V0 * math.exp(s)
        R = self.read_series(x)
        P = self.s_derivs(self.coef[x][i], i, s, J)
        s2 = stirling2(J)
        c = self.breaks[i]
        fv = [float(a) for a in f_derivs(v - c, J)]                      # f^(k) at the time since the break
        # the jumps of R's derivatives in u at the break: from zero at u = 0, from the segment before otherwise
        right = [float(a) for a in self.u_derivs(R[i], i, c, J)]
        left = [0.0] * (J + 1) if i == 0 else [float(a) for a in self.u_derivs(R[i - 1], i - 1, c, J)]
        jump = [a - b for a, b in zip(right, left)]
        _, parts = self.nodes(v)
        H = []
        for l in range(J):
            if i == 0:
                S_l = PS * tail(x) * (float(cdf(v)) if l == 0 else fv[l - 1])
            else:
                S_l = PS * tail(x) * float(cdf(self.H)) if l == 0 else 0.0
            G_l = sum(jump[k] * fv[l - 1 - k] for k in range(l))
            for u, w, seg in parts:
                G_l += float((w * f_derivs(v - u, 0)[0] * self.u_derivs(R[seg], seg, u, J)[l]).sum())
            atom = self.atom * float(self.u_derivs(self.coef[x][i - 1], i - 1, v - self.H, J)[l]) if i >= 1 else 0.0
            H.append(S_l + G_l + atom)
        out = [P[0] - H[0]]
        for j in range(1, J):
            out.append(P[j] - sum(s2[j][l] * wv ** l * H[l] for l in range(1, j + 1)))
        return out

    # ----- the crude bound of |D^(J)| over a cell of segment i
    def poly_sup(self, c, i, m, lo, hi):
        """sup over s in [lo, hi] of |c^(m)(s)| of a series of segment i (finite Taylor sums on pieces)."""
        d = c.copy()
        for _ in range(m):
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        pieces = max(1, int(math.ceil((hi - lo) / 0.25)))
        scale, worst = 2.0 / self.span[i], 0.0
        for k in range(pieces):
            a, b = lo + (hi - lo) * k / pieces, lo + (hi - lo) * (k + 1) / pieces
            mid, h = (a + b) / 2, (b - a) / 2
            zz, e, total, q = 2 * mid / self.span[i] - 1, d.copy(), 0.0, 0
            while True:
                total += abs(float(Ch.chebval(zz, e))) * scale ** (m + q) * h ** q / math.factorial(q)
                if len(e) <= 1:
                    break
                e = Ch.chebder(e); q += 1
            worst = max(worst, total)
        return worst

    def u_sup(self, c, i, l, s_lo, s_hi):
        """sup over the times of s in [s_lo, s_hi] of segment i of |d^l/du^l| of the series."""
        s1 = stirling1_signed(l)
        return sum(abs(s1[l][k]) * self.poly_sup(c, i, k, s_lo, s_hi) for k in range(l + 1)) / (V0 * math.exp(s_lo)) ** l

    def top_bound(self, x, i, s_lo, s_hi, J):
        c = self.breaks[i]
        v_lo, v_hi = c + V0 * math.expm1(s_lo), c + V0 * math.expm1(s_hi)
        w_hi = V0 * math.exp(s_hi)
        R = self.read_series(x)
        s2 = stirling2(J)
        fb = f_bound(v_lo - c, J)                                        # |f^(k)| at the time since the break
        right = [float(a) for a in self.u_derivs(R[i], i, c, J)]
        left = [0.0] * (J + 1) if i == 0 else [float(a) for a in self.u_derivs(R[i - 1], i - 1, c, J)]
        jump = [abs(a - b) for a, b in zip(right, left)]
        # the reads' time u in pieces of s, by segment; the step's mass that can land in each
        pieces = []
        for seg in ([i] if i == 0 else [i - 1, i]):
            top = self.span[seg] if seg < i else s_hi
            count = max(1, int(math.ceil(top / 0.1)))
            for k in range(count):
                a, b = top * k / count, top * (k + 1) / count
                u_a, u_b = self.breaks[seg] + V0 * math.expm1(a), self.breaks[seg] + V0 * math.expm1(b)
                t_a, t_b = max(v_lo - u_b, 0.0), min(max(v_hi - u_a, 0.0), self.H)
                mass = max(float(cdf(t_b) - cdf(t_a)), 0.0)
                if mass > 0.0:
                    pieces.append((seg, a, b, mass))
        total = self.poly_sup(self.coef[x][i], i, J, s_lo, s_hi)
        for l in range(1, J + 1):
            S_l = PS * tail(x) * fb[l - 1] if i == 0 else 0.0
            G_l = sum(jump[k] * fb[l - 1 - k] for k in range(l)) + sum(mass * self.u_sup(R[seg], seg, l, a, b) for seg, a, b, mass in pieces)
            atom = 0.0
            if i >= 1:                                                   # v - H runs over a cell of the segment before
                a_lo, a_hi = math.log1p(max(v_lo - self.H - self.breaks[i - 1], 0.0) / V0), math.log1p((v_hi - self.H - self.breaks[i - 1]) / V0)
                atom = self.atom * self.u_sup(self.coef[x][i - 1], i - 1, l, a_lo, a_hi)
            total += s2[J][l] * w_hi ** l * (S_l + G_l + atom)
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

    def propagate(self, defects):
        """E_x <= (D_x + sum_k ps pk F(H) E_{x-k}) / (1 - pl F(H) - a): the step's masses, the atom reading
        the lot's own position."""
        reach = float(cdf(self.H))
        err = np.zeros(X + 1)
        for x in range(1, X + 1):
            err[x] = (defects[x] + sum(PS * PK[k - 1] * reach * err[x - k] for k in (1, 2, 3) if x - k >= 1)) / (1 - PL * reach - self.atom)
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
    H = float(args[0]) if args else 6.0
    orders = [int(word) for word in args[1:]] or [16, 24]
    J = 6
    grid = np.linspace(0, V, 1481)[1:]
    print('horizon %g s: the atom %.3e, %d segments to %g s' % (H, float(1 - cdf(H)), int(math.ceil(V / H)), V))
    # At a low order the residual is far above the rounding of its terms, so a difference of it resolves.
    base = Segments(6, H)
    if 'check' in sys.argv:
        print('derivative formulas against five-point differences inside the segments (order 6): largest relative gap %.1e' % check_derivatives(base))
        return
    print('derivative formulas against five-point differences inside the segments (order 6): largest relative gap %.1e' % check_derivatives(base))
    print('order  cells/node  J |  true error   empirical   certificate (worst cell: Taylor part + top-order part)  where | seconds')
    for n in orders:
        began = time.time()
        tab, truth = Segments(n, H), Segments(2 * n, H)
        true = np.array([0.0] + [np.abs(tab.at(x, grid) - truth.at(x, grid)).max() for x in range(1, X + 1)])
        emp = np.zeros(X + 1)
        for x in range(1, X + 1):
            for i in range(tab.count):
                fine = (-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)) + 1) / 2 * tab.span[i]
                dv = np.array([0.0 if j % 2 == 0 else tab.residual_derivs(x, i, fine[j], 1)[0] for j in range(2 * n + 1)])
                emp[x] = max(emp[x], np.abs(Ch.chebfit(-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)), dv, 2 * n)).sum())
        emp_err = tab.propagate(emp)
        for per in (4, 8):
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
