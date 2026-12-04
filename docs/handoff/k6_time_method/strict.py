# Strict remainder toy (see STRICT_REMAINDER.md): interval-Taylor certificate of the collocation residual.
# Kernel toy: P(lot at queue position x fills by time v before the order ends). One step ends at the first
# event of a Hawkes-like first-arrival law (hazard mu + c e^{-beta t}); the event serves S in {1,2,3} lots
# (ps), leaves the lot (pl) or ends the order (pe). Optionally the n(x) lots ahead leave at rate r each.
#   A(v,x) = ps Tail(x) F(v) + int_0^v f(t) E_K[ pl A(v-t, x-K) + ps sum_{k < x-K} pk A(v-t, x-K-k) ] dt.
# Run: python -I strict.py [quick|checks] [removal=R]   (numpy; the full table takes tens of minutes)
import math, sys
import numpy as np
from numpy.polynomial import chebyshev as Ch
from numpy.polynomial import legendre as Le

MU, CE, BETA = 2.4, 1.5, 1.5                      # hazard mu + c e^{-beta t}, 1/s
PS, PL, PE = 0.25, 0.70, 0.05
PK = np.array([0.5, 0.3, 0.2])
X = 12
V0, V = 0.29, 37.0
SMAX = math.log1p(V / V0)

def tail(x):
    return PK[x - 1:].sum() if x <= 3 else 0.0

# ---------- the time law and its derivatives
def lam_derivs(t, k):                              # lambda^(i)(t), i = 0..k
    e = CE * np.exp(-BETA * t)
    return [MU + e] + [e * (-BETA) ** i for i in range(1, k + 1)]

def f_derivs(t, k):
    """f^(i)(t), i = 0..k, for f = lambda e^{-Lambda}; g = e^{-Lambda}, g' = -lambda g (Leibniz)."""
    t = np.asarray(t, dtype=float)
    lam = lam_derivs(t, k)
    g = [np.exp(-(MU * t + CE * (-np.expm1(-BETA * t)) / BETA))]
    for j in range(k):
        g.append(-sum(math.comb(j, i) * lam[i] * g[j - i] for i in range(j + 1)))
    return [sum(math.comb(j, i) * lam[i] * g[j - i] for i in range(j + 1)) for j in range(k + 1)]

def f_bound(t_lo, k):
    """Upper bounds of |f^(i)| on [t_lo, inf), i = 0..k: the same recurrences on absolute values
    (|lambda^(i)| and e^{-Lambda} all decrease in t)."""
    e = CE * math.exp(-BETA * t_lo)
    lam = [MU + e] + [e * BETA ** i for i in range(1, k + 1)]
    g = [math.exp(-(MU * t_lo + CE * (-math.expm1(-BETA * t_lo)) / BETA))]
    for j in range(k):
        g.append(sum(math.comb(j, i) * lam[i] * g[j - i] for i in range(j + 1)))
    return [sum(math.comb(j, i) * lam[i] * g[j - i] for i in range(j + 1)) for j in range(k + 1)]

def cdf(v):                                        # F(v) = 1 - e^{-Lambda(v)}
    v = np.asarray(v, dtype=float)
    return -np.expm1(-(MU * v + CE * (-np.expm1(-BETA * v)) / BETA))

# ---------- Stirling numbers
def stirling2(n):
    s = [[0] * (n + 1) for _ in range(n + 1)]
    s[0][0] = 1
    for i in range(1, n + 1):
        for j in range(1, i + 1):
            s[i][j] = j * s[i - 1][j] + s[i - 1][j - 1]
    return s

def stirling1_signed(n):                           # prod_{i<m} (y - i) = sum_l s1[m][l] y^l
    s = [[0] * (n + 1) for _ in range(n + 1)]
    s[0][0] = 1
    for i in range(1, n + 1):
        for j in range(0, i + 1):
            s[i][j] = (s[i - 1][j - 1] if j else 0) - (i - 1) * s[i - 1][j]
    return s

# ---------- quadrature of int_0^v w(v - u) R(u) du, w smooth, R a polynomial in s(u)
GL_X, GL_W = Le.leggauss(24)

def panels(v):
    """Edges graded towards u = 0 (the logarithmic layer of R) and towards u = v (the time law's scales)."""
    edges = {0.0, v}
    e = V0 / 64
    while e < v:
        edges.add(e); e *= 1.6
    e = 1.0 / (8 * (MU + CE + BETA))
    while e < v:
        edges.add(v - e); e *= 1.6
    return sorted(edges)

def nodes_for(v):
    es = panels(v)
    u = np.concatenate([(a + b) / 2 + (b - a) / 2 * GL_X for a, b in zip(es[:-1], es[1:])])
    w = np.concatenate([(b - a) / 2 * GL_W for a, b in zip(es[:-1], es[1:])])
    return u, w

# ---------- collocation
class Tables:
    def __init__(self, n, removal=0.0, own=3):
        self.n, self.removal, self.own = n, removal, own
        z = -np.cos(np.pi * np.arange(n + 1) / n)                   # Lobatto in [-1, 1]
        self.z = z
        self.s_nodes = (z + 1) / 2 * SMAX
        self.v_nodes = V0 * np.expm1(self.s_nodes)
        self.coef = np.zeros((X + 1, n + 1))                        # Chebyshev coefficients in z, per position
        self.count = 0
        self._sups = {}
        self._solve()

    def basis_at(self, u):                                          # rows: points, columns: T_k(z(u))
        zz = np.clip(2 * np.log1p(np.maximum(u, 0.0) / V0) / SMAX - 1, -1.0, 1.0)
        return Ch.chebvander(zz, self.n)

    def mix(self, x, t):
        """Binomial(n(x), 1 - e^{-rt}) weights over K = 0..n(x): array (len(t), n+1)."""
        nn = max(x - self.own, 0)
        t = np.atleast_1d(t)
        if nn == 0 or self.removal == 0.0:
            return np.ones((len(t), 1))
        p = -np.expm1(-self.removal * t)
        k = np.arange(nn + 1)
        logc = np.array([math.lgamma(nn + 1) - math.lgamma(i + 1) - math.lgamma(nn - i + 1) for i in k])
        with np.errstate(divide='ignore', invalid='ignore'):
            lw = logc[None, :] + k[None, :] * np.log(p)[:, None] + (nn - k)[None, :] * np.log1p(-p)[:, None]
        w = np.exp(lw)
        w[np.isnan(w)] = 0.0
        w[p == 0.0, 0] = 1.0
        return w

    def read_coef(self, x):
        """Chebyshev coefficients of the known reads at lower positions, per removal count K:
        Q_{x,K} = pl A(x-K) [K >= 1] + ps sum_{k < x-K} pk A(x-K-k); and whether K = 0 reads A(x) itself."""
        nn = max(x - self.own, 0) if self.removal > 0 else 0
        out = np.zeros((nn + 1, self.n + 1))
        for K in range(nn + 1):
            y = x - K
            if K >= 1:
                out[K] += PL * self.coef[y]
            for k in (1, 2, 3):
                if y - k >= 1:
                    out[K] += PS * PK[k - 1] * self.coef[y - k]
        return out

    def direct(self, x, v, order=0):
        """ps int_0^v f(t) E_K[Tail(x - K)] dt (order 0), or its derivatives' integrand pieces."""
        nn = max(x - self.own, 0) if self.removal > 0 else 0
        if nn == 0:
            return PS * tail(x) * float(cdf(v))
        u, w = nodes_for(v)
        t = v - u
        f0 = f_derivs(t, 0)[0]
        b = self.mix(x, t)
        tl = np.array([tail(x - K) for K in range(nn + 1)])
        return PS * float((w * f0 * (b @ tl)).sum())

    def _solve(self):
        n = self.n
        vand = Ch.chebvander(self.z, n)
        for x in range(1, X + 1):
            q = self.read_coef(x)
            A = np.zeros((n + 1, n + 1)); rhs = np.zeros(n + 1)
            for g in range(1, n + 1):
                v = self.v_nodes[g]
                u, w = nodes_for(v); self.count += len(u)
                t = v - u
                f0 = f_derivs(t, 0)[0]
                b = self.mix(x, t)
                B = self.basis_at(u)
                rhs[g] = self.direct(x, v) + float((w * f0 * np.einsum('pk,kc,pc->p', b, q, B)).sum())
                A[g] = vand[g] - PL * ((w * f0 * b[:, 0])[:, None] * B).sum(axis=0)
            A[0] = vand[0]; rhs[0] = 0.0                                # A(0, x) = 0
            self.coef[x] = np.linalg.solve(A, rhs)

    def value(self, x, v):
        return self.basis_at(np.atleast_1d(v)) @ self.coef[x]

    # ----- the residual and its derivatives in s at one point
    def ahead(self, x):
        return max(x - self.own, 0) if self.removal > 0 else 0

    def _reads(self, x):
        """Per removal count K, the Chebyshev coefficients of what the step reads: R_0 = pl A(x) + ps sum pk
        A(x-k), R_K = pl A(x-K) + ps sum pk A(x-K-k)."""
        q = self.read_coef(x).copy()
        q[0] += PL * self.coef[x]
        return q

    def _poly_derivs(self, c, s, m):
        """c^(i)(s), i = 0..m, of the Chebyshev series c in z = 2 s / SMAX - 1."""
        out, d, zz, scale = [], c.copy(), 2 * s / SMAX - 1, 2.0 / SMAX
        for i in range(m + 1):
            out.append(Ch.chebval(zz, d) * scale ** i)
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        return out

    def _read_v_derivs(self, q, u, m):
        """R^(i)(u) in the time u, i = 0..m, for R = Q(s(u)): (v0 + u)^{-i} prod_{l<i} (d/ds - l) Q."""
        u = np.asarray(u, dtype=float)
        s = np.log1p(u / V0)
        zz, scale = 2 * s / SMAX - 1, 2.0 / SMAX
        Q, d = [], q.copy()
        for i in range(m + 1):
            Q.append(Ch.chebval(zz, d) * scale ** i)
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        s1 = stirling1_signed(m)
        return [sum(s1[i][l] * Q[l] for l in range(i + 1)) / (V0 + u) ** i for i in range(m + 1)]

    def _read_v_derivs_all(self, q, u, m):
        """`_read_v_derivs` for every row of q at once: per order i = 0..m an array (rows, points)."""
        u = np.asarray(u, dtype=float)
        zz, scale = 2 * np.log1p(u / V0) / SMAX - 1, 2.0 / SMAX
        Q, d = [], q.T.copy()                                           # chebval reads coefficients along axis 0
        for i in range(m + 1):
            Q.append(Ch.chebval(zz, d) * scale ** i)
            d = Ch.chebder(d, axis=0) if d.shape[0] > 1 else np.zeros((1, d.shape[1]))
        s1 = stirling1_signed(m)
        return [sum(s1[i][l] * Q[l] for l in range(i + 1)) / (V0 + u) ** i for i in range(m + 1)]

    def _reads_at_zero(self, q, J):
        """R_K^(i)(0+), i = 0..J, per row K of q: array (rows, J + 1)."""
        return np.stack([np.asarray(a).reshape(-1) for a in self._read_v_derivs_all(q, np.zeros(1), J)], axis=1)

    def residual_derivs(self, x, s, J, sizes=False):
        """D^(j)(s), j = 0..J-1, D(s) = P_x(s) - H(v(s)), H = S + G, by the formulas of STRICT_REMAINDER.md
        (3 and, with removal, 5). With `sizes`, also per j the sum of the absolute values of everything
        added up for it and the number of terms: what its rounding is a multiple of."""
        v = V0 * math.expm1(s); wv = V0 * math.exp(s)
        nn, r = self.ahead(x), self.removal
        q = self._reads(x)
        P = self._poly_derivs(self.coef[x], s, J)
        s2 = stirling2(J)
        fv = [float(a) for a in f_derivs(v, J)]
        # the boundary values R_K^(i)(0+), mixed over K at the step's time v, and that mixture's time derivatives
        R0 = self._reads_at_zero(q, J)
        md = [mixture_derivs(R0[:, i], nn, r, v, J) for i in range(J)]
        td = mixture_derivs([tail(x - K) for K in range(nn + 1)], nn, r, v, J)
        u, w = nodes_for(v); self.count += len(u) * J
        f0 = f_derivs(v - u, 0)[0]
        mix = self.mix(x, v - u)
        Ru = self._read_v_derivs_all(q, u, J)                            # per order l: (K, points)
        H, H_size = [], []
        for l in range(J):
            if l == 0:
                S_l = self.direct(x, v)
            else:                                                        # ps (f tau)^(l-1)(v)
                S_l = PS * sum(math.comb(l - 1, c) * fv[c] * td[l - 1 - c] for c in range(l))
            # G^(l)(v) = sum_{i<l} (f m_i)^(l-1-i)(v) + int_0^v f(v - u) sum_K b_K(v - u) R_K^(l)(u) du
            edge = sum(math.comb(l - 1 - i, c) * fv[c] * md[i][l - 1 - i - c] for i in range(l) for c in range(l - i))
            inner = np.einsum('pk,kp->p', mix, Ru[l])
            H.append(S_l + edge + float((w * f0 * inner).sum()))
            if sizes:
                edges = sum(abs(math.comb(l - 1 - i, c) * fv[c] * md[i][l - 1 - i - c]) for i in range(l) for c in range(l - i))
                H_size.append(abs(S_l) + edges + float((w * np.abs(f0) * np.einsum('pk,kp->p', mix, np.abs(Ru[l]))).sum()))
        out = [P[0] - H[0]]
        for j in range(1, J):
            out.append(P[j] - sum(s2[j][l] * wv ** l * H[l] for l in range(1, j + 1)))
        if sizes:
            d, P_size = self.coef[x].copy(), []
            for j in range(J):
                P_size.append(float(np.abs(d).sum()) * (2.0 / SMAX) ** j)   # |T_k| <= 1: the series' own terms
                d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
            size = [P_size[0] + H_size[0]] + [P_size[j] + sum(s2[j][l] * wv ** l * H_size[l] for l in range(1, j + 1)) for j in range(1, J)]
            terms = len(u) * (nn + 1) * (self.n + 1) + J * J * (self.n + 2)
            return out, size, terms
        return out

    def residual(self, x, s):
        return self.residual_derivs(x, s, 1)[0]

    # ----- the crude bound of |D^(J)| over a cell [s_lo, s_hi]
    def _poly_sup(self, c, m, lo, hi):
        """sup over [lo, hi] of |c^(m)(s)|: pieces no wider than 0.25, on each the polynomial's own Taylor
        series at the middle (a finite sum, so a bound)."""
        d = c.copy()
        for _ in range(m):
            d = Ch.chebder(d) if len(d) > 1 else np.zeros(1)
        pieces = max(1, int(math.ceil((hi - lo) / 0.25)))
        scale, worst = 2.0 / SMAX, 0.0
        for k in range(pieces):
            a, b = lo + (hi - lo) * k / pieces, lo + (hi - lo) * (k + 1) / pieces
            mid, h = (a + b) / 2, (b - a) / 2
            zz, e, total, i = 2 * mid / SMAX - 1, d.copy(), 0.0, 0
            while True:
                total += abs(Ch.chebval(zz, e)) * scale ** (m + i) * h ** i / math.factorial(i)
                if len(e) <= 1:
                    break
                e = Ch.chebder(e); i += 1
            worst = max(worst, total)
        return worst

    PIECE = 0.1                                                          # the reads' time in pieces of s

    def _read_sups(self, x, J):
        """sup over each piece of the reads' time of |R_K^(l)|, l = 1..J, the largest over K (the mixture's
        weights sum to one); once per position."""
        key = (x, J)
        if key not in self._sups:
            q = self._reads(x)
            s1 = stirling1_signed(J)
            pieces = int(math.ceil(SMAX / self.PIECE))
            grid = [SMAX * k / pieces for k in range(pieces + 1)]
            sup = np.zeros((pieces, J + 1))
            for k in range(pieces):
                Qs = [self._poly_sup_all(q, l, grid[k], grid[k + 1]) for l in range(J + 1)]     # each per row K
                u_a = V0 * math.expm1(grid[k])
                for l in range(1, J + 1):
                    sup[k][l] = float((sum(abs(s1[l][i]) * Qs[i] for i in range(l + 1)) / (V0 + u_a) ** l).max())
            self._sups[key] = (grid, sup)
        return self._sups[key]

    def _poly_sup_all(self, q, m, lo, hi):
        """`_poly_sup` for every row of q at once (the same finite Taylor sums): array (rows,)."""
        d = q.T.copy()
        for _ in range(m):
            d = Ch.chebder(d, axis=0) if d.shape[0] > 1 else np.zeros((1, d.shape[1]))
        pieces = max(1, int(math.ceil((hi - lo) / 0.25)))
        scale, worst = 2.0 / SMAX, np.zeros(q.shape[0])
        for k in range(pieces):
            a, b = lo + (hi - lo) * k / pieces, lo + (hi - lo) * (k + 1) / pieces
            mid, h = (a + b) / 2, (b - a) / 2
            zz, e, total, i = 2 * mid / SMAX - 1, d.copy(), np.zeros(q.shape[0]), 0
            while True:
                total += np.abs(Ch.chebval(zz, e)) * scale ** (m + i) * h ** i / math.factorial(i)
                if e.shape[0] <= 1:
                    break
                e = Ch.chebder(e, axis=0); i += 1
            worst = np.maximum(worst, total)
        return worst

    def top_bound(self, x, s_lo, s_hi, J):
        v_lo, v_hi = V0 * math.expm1(s_lo), V0 * math.expm1(s_hi)
        w_hi = V0 * math.exp(s_hi)
        nn, r = self.ahead(x), self.removal
        q = self._reads(x)
        s2 = stirling2(J)
        fb = f_bound(v_lo, J)                                            # |f^(i)(v)| on the cell
        R0 = self._reads_at_zero(q, J)
        mb = [mixture_bound(R0[:, i], nn, r, v_lo, J) for i in range(J)]
        tb = mixture_bound([tail(x - K) for K in range(nn + 1)], nn, r, v_lo, J)
        grid, sup = self._read_sups(x, J)
        mass = []
        for k in range(len(grid) - 1):
            u_a, u_b = V0 * math.expm1(grid[k]), V0 * math.expm1(grid[k + 1])
            t_a, t_b = max(v_lo - u_b, 0.0), max(v_hi - u_a, 0.0)
            mass.append(float(cdf(t_b) - cdf(t_a)))
        total = self._poly_sup(self.coef[x], J, s_lo, s_hi)
        for l in range(1, J + 1):
            S_l = PS * sum(math.comb(l - 1, c) * fb[c] * tb[l - 1 - c] for c in range(l))
            edge = sum(math.comb(l - 1 - i, c) * fb[c] * mb[i][l - 1 - i - c] for i in range(l) for c in range(l - i))
            inner = sum(mass[k] * sup[k][l] for k in range(len(mass)))
            total += s2[J][l] * w_hi ** l * (S_l + edge + inner)
        return total

    def row_masses(self, x):
        """pi_xy = int_0^inf f(t) (weight of a read of position y at step time t) dt, y = 1..x."""
        nn = self.ahead(x)
        t, w = nodes_for(V)
        f0 = f_derivs(t, 0)[0]
        mix = self.mix(x, t)
        out = np.zeros(X + 1)
        for K in range(nn + 1):
            m = float((w * f0 * mix[:, K]).sum())
            out[x - K] += PL * m
            for k in (1, 2, 3):
                if x - K - k >= 1:
                    out[x - K - k] += PS * PK[k - 1] * m
        return out

    def propagate(self, defects, quadrature=False):
        """E_x <= (D_x + sum_{y<x} pi_xy E_y) / (1 - pi_xx). With `quadrature`, every pi_xy is raised by
        what its own quadrature leaves (`mass_strip`: each K's mass by at most that, a position read by at
        most pl + ps of every K's)."""
        err = np.zeros(X + 1)
        self.mass_worst = 0.0
        for x in range(1, X + 1):
            pi = self.row_masses(x)
            if quadrature:
                left = self.mass_strip(x)
                self.mass_worst = max(self.mass_worst, left)
                pi = pi + (PL + PS) * (self.ahead(x) + 1) * left
            err[x] = (defects[x] + float(pi[:x] @ err[:x])) / (1 - pi[x])
        return err

    # ----- the quadrature's remainder: Gauss on a panel against an integrand analytic on a Bernstein ellipse
    def _read_strip(self, x, J):
        """Per derivative order i = 0..J, the absolute Chebyshev coefficients of Q_K^(i) (with the chain factor
        (2/SMAX)^i), rows K: |Q_K^(i)(s)| <= sum_k coef[K][k] rho_z^k at a complex s whose z = 2s/SMAX - 1 lies
        on the ellipse of parameter rho_z with foci -1, 1."""
        key = ('strip', x, J)
        if key not in self._sups:
            d, out = self._reads(x).T.copy(), []
            for i in range(J + 1):
                out.append(np.abs(d.T) * (2.0 / SMAX) ** i)
                d = Ch.chebder(d, axis=0) if d.shape[0] > 1 else np.zeros((1, d.shape[1]))
            self._sups[key] = out
        return self._sups[key]

    def strip_errors(self, x, v, J):
        """Upper bounds of |int - Gauss| of the integrals residual_derivs(x, s(v), J) takes by quadrature:
        E_l for int_0^v f(v - u) sum_K b_K(v - u) R_K^(l)(u) du, l = 0..J-1, with the direct term's
        ps int f E[Tail] added to E_0 (STRICT_REMAINDER.md 6). Per panel the least over a few ellipses."""
        nn, r = self.ahead(x), self.removal
        coef = self._read_strip(x, J)
        s1 = stirling1_signed(J)
        edges = panels(v)
        errors = np.zeros(J)
        for ua, ub in zip(edges[:-1], edges[1:]):
            c, h = (ua + ub) / 2, (ub - ua) / 2
            best = np.full(J, np.inf)
            for rho in STRIP_RHO:
                A, B = (rho + 1 / rho) / 2, (rho - 1 / rho) / 2
                u_lo, u_hi, y = c - h * A, c + h * A, h * B              # the ellipse's box in u; t = v - u
                w_lo = 1 + u_lo / V0                                    # least real part of 1 + u/v0
                if w_lo <= 0:
                    continue
                gauss = h * 64 / 15 * rho ** (-2 * len(GL_X)) / (1 - rho ** -2)
                front = f_strip(v - u_hi) * mix_strip(nn, r, v - u_hi, y)
                # z = 2 ln(1 + u/v0)/SMAX - 1 over the box: the ellipse parameter is largest at a corner
                re = (math.log(w_lo), 0.5 * math.log((1 + u_hi / V0) ** 2 + (y / V0) ** 2))
                im = math.atan2(y / V0, w_lo)
                rho_z = max(ellipse_parameter(complex(2 * a / SMAX - 1, 2 * b / SMAX)) for a in re for b in (0.0, im))
                powers = rho_z ** np.arange(self.n + 1)
                Q = [float((coef[i] @ powers[:coef[i].shape[1]]).max()) for i in range(J)]
                for l in range(J):
                    read = sum(abs(s1[l][i]) * Q[i] for i in range(l + 1)) / (V0 * w_lo) ** l
                    extra = PS if l == 0 and nn > 0 else 0.0            # the direct term's Tail <= 1
                    best[l] = min(best[l], gauss * front * (read + extra))
            errors += best
        return errors

    def layout_bound(self, x, v, halvings, degree=22):
        """What the same certificate gives on the production's panels in the step's time t, [0, v0] doubling
        to v and each halved `halvings` times, under a rule with positive weights exact to `degree` (the
        15-point Kronrod rule: 22): |int - rule| <= 2 (b - a) (best approximation of that degree)
        <= 8 h M rho^-degree / (rho - 1) per panel, for the integral of the node equation at v (l = 0). A
        panel far out in the time carries next to no mass while the binomial weights grow off the real
        axis, so there the bound is the plain one, twice the panel's mass times the largest read. Returns
        (the sum, the panels, how many took the plain bound)."""
        nn, r = self.ahead(x), self.removal
        coef = self._read_strip(x, 1)[0]
        largest = float(coef.sum(axis=1).max())                         # |Q_K| <= sum_k |c_k| on the real axis
        edges, e = [0.0], V0
        while e < v:
            edges.append(e); e *= 2
        edges.append(v)
        for _ in range(halvings):
            edges = sorted(set(edges) | {(a + b) / 2 for a, b in zip(edges[:-1], edges[1:])})
        total, plain = 0.0, 0
        for a, b in zip(edges[:-1], edges[1:]):
            c, h = (a + b) / 2, (b - a) / 2
            best = 2 * float(cdf(b) - cdf(a)) * (largest + PS)
            took_plain = True
            for rho in STRIP_RHO:
                A, B = (rho + 1 / rho) / 2, (rho - 1 / rho) / 2
                t_lo, t_hi, y = c - h * A, c + h * A, h * B
                w_lo = 1 + (v - t_hi) / V0
                if w_lo <= 0:
                    continue
                re = (math.log(w_lo), 0.5 * math.log((1 + (v - t_lo) / V0) ** 2 + (y / V0) ** 2))
                im = math.atan2(y / V0, w_lo)
                rho_z = max(ellipse_parameter(complex(2 * p / SMAX - 1, 2 * q / SMAX)) for p in re for q in (0.0, im))
                read = float((coef @ rho_z ** np.arange(coef.shape[1])).max()) + PS
                bound = 8 * h * rho ** -degree / (rho - 1) * f_strip(t_lo) * mix_strip(nn, r, t_lo, y) * read
                if bound < best:
                    best, took_plain = bound, False
            total += best
            plain += took_plain
        return total, len(edges) - 1, plain

    def mass_strip(self, x):
        """Upper bound of what row_masses(x) leaves of int_0^inf f(t) b_K(t) dt for any K: the Gauss
        remainder on its panels, and the mass past V."""
        nn, r = self.ahead(x), self.removal
        edges, total = panels(V), 0.0
        for a, b in zip(edges[:-1], edges[1:]):
            c, h = (a + b) / 2, (b - a) / 2
            best = math.inf
            for rho in STRIP_RHO:
                A, B = (rho + 1 / rho) / 2, (rho - 1 / rho) / 2
                gauss = h * 64 / 15 * rho ** (-2 * len(GL_X)) / (1 - rho ** -2)
                best = min(best, gauss * f_strip(c - h * A) * mix_strip(nn, r, c - h * A, h * B))
            total += best
        return total + float(1 - cdf(V))

    def certificate(self, x, cells, J, quadrature=False, rounding=False):
        """sup over [0, SMAX] of |D_x|: per cell, sum_{j<J} |D^(j)(mid)| h^j / j! + (top bound) h^J / J!.
        With `quadrature`, each midpoint derivative is widened by what its integrals' Gauss sums leave
        (`strip_errors`, through the chain rule's S2(j, l) w^l)."""
        worst, parts = 0.0, (0.0, 0.0)
        s2 = stirling2(J)
        self.strip_worst, self.rounding_worst = 0.0, 0.0
        for lo, hi in zip(cells[:-1], cells[1:]):
            m, h = (lo + hi) / 2, (hi - lo) / 2
            if rounding:
                # A sum of N floating-point terms errs by at most gamma_N = N eps / (1 - N eps) times the sum
                # of their absolute values (the standard model of the arithmetic, each operation within eps;
                # the elementary functions are taken as correctly rounded to a few ulps and counted as terms).
                d, size, terms = self.residual_derivs(x, m, J, sizes=True)
                gamma = terms * EPS / (1 - terms * EPS)
                d = [abs(d[j]) + gamma * size[j] for j in range(J)]
                self.rounding_worst = max(self.rounding_worst, sum(gamma * size[j] * h ** j / math.factorial(j) for j in range(J)))
            else:
                d = self.residual_derivs(x, m, J)
            if quadrature:
                E, wv = self.strip_errors(x, V0 * math.expm1(m), J), V0 * math.exp(m)
                widen = [E[0]] + [sum(s2[j][l] * wv ** l * E[l] for l in range(1, j + 1)) for j in range(1, J)]
                d = [abs(d[j]) + widen[j] for j in range(J)]
                self.strip_worst = max(self.strip_worst, sum(widen[j] * h ** j / math.factorial(j) for j in range(J)))
            taylor = sum(abs(d[j]) * h ** j / math.factorial(j) for j in range(J))
            top = self.top_bound(x, lo, hi, J) * h ** J / math.factorial(J)
            if taylor + top > worst:
                worst, parts = taylor + top, (taylor, top)
        return worst, parts


def check_derivatives(tab, J=6):
    """(a) Every derivative formula against numerical differentiation: the j-th against the five-point
    central difference of the (j-1)-th (itself checked one step before), so each formula is tested alone."""
    worst, delta = 0.0, 5e-4
    for x in (1, 5, 12):
        for s in (0.05, 0.3, 1.7, 3.9, 4.8):
            d = tab.residual_derivs(x, s, J)
            at = {k: tab.residual_derivs(x, s + k * delta, J) for k in (-2, -1, 1, 2)}
            for j in range(1, J):
                num = (at[-2][j - 1] - 8 * at[-1][j - 1] + 8 * at[1][j - 1] - at[2][j - 1]) / (12 * delta)
                rounding = max(abs(at[k][j - 1]) for k in at) * 1e-13 / delta
                worst = max(worst, max(abs(num - d[j]) - rounding, 0.0) / max(abs(d[j]), 1e-300))
    return worst


EPS = float(np.finfo(float).eps)
STRIP_RHO = (1.02, 1.05, 1.1, 1.2, 1.35, 1.6, 2.0, 3.0, 5.0)


def f_strip(x_lo):
    """sup of |f(t)| over Re t >= x_lo, any imaginary part: |lambda| <= mu + c e^{-beta x}, and
    Re Lambda = mu x + (c/beta)(1 - e^{-beta x} cos(beta y)) >= mu x + (c/beta)(1 - e^{-beta x}), increasing in x."""
    e = CE * math.exp(-BETA * x_lo)
    return (MU + e) * math.exp(-(MU * x_lo + (CE - e) / BETA))


def mix_strip(n, r, x_lo, y):
    """sup over Re t >= x_lo, |Im t| <= y of sum_K |b_K(t)| = (|1 - e^{-rt}| + |e^{-rt}|)^n: with e = e^{-r x},
    sqrt(1 - 2 e cos(r y) + e^2) + e increases in e and falls in cos, so it is largest at x_lo and y."""
    if n == 0 or r == 0.0:
        return 1.0
    e, c = math.exp(-r * x_lo), math.cos(min(r * y, math.pi))
    return (math.sqrt(max(1 - 2 * e * c + e * e, 0.0)) + e) ** n


def ellipse_parameter(z):
    """rho of the ellipse with foci -1, 1 through z: a + sqrt(a^2 - 1), a = (|z - 1| + |z + 1|)/2 (convex in z)."""
    a = (abs(z - 1) + abs(z + 1)) / 2
    return a + math.sqrt(max(a * a - 1, 0.0))


LOG_FACTORIAL = np.concatenate([[0.0], np.cumsum(np.log(np.arange(1, 4097)))])


def binomial_weights(trials, q):
    """P(Binomial(trials, 1 - q) = k), k = 0..trials."""
    k = np.arange(trials + 1)
    if q >= 1.0:
        return (k == 0).astype(float)
    logs = LOG_FACTORIAL[trials] - LOG_FACTORIAL[k] - LOG_FACTORIAL[trials - k] + k * math.log1p(-q) + (trials - k) * math.log(q)
    return np.exp(logs)


def mixture_derivs(g, n, r, t, B):
    """d^b/dt^b E[g(K_t)], K_t ~ Binomial(n, 1 - e^{-rt}), b = 0..B, by STRICT_REMAINDER.md 5:
    (-r)^b sum_l S2(b,l) (-1)^l q^l n^(l) E_{n-l}[Delta^l g]."""
    q = math.exp(-r * t)
    s2 = stirling2(B)
    diffs = [np.asarray(g, dtype=float)]
    for _ in range(B):
        diffs.append(np.diff(diffs[-1]))
    def expect(values, trials):                                         # E over Binomial(trials, 1 - q)
        return float(binomial_weights(trials, q) @ values[:trials + 1])
    out = [expect(diffs[0], n)]
    for b in range(1, B + 1):
        total = 0.0
        for l in range(1, min(b, n) + 1):
            falling = math.prod(range(n - l + 1, n + 1))
            total += s2[b][l] * (-1) ** l * q ** l * falling * expect(diffs[l], n - l)
        out.append((-r) ** b * total)
    return out


def mixture_bound(g, n, r, t_lo, B):
    """Upper bounds of |d^b/dt^b E[g(K_t)]| for t >= t_lo, b = 0..B: r^b sum_l S2(b,l) q^l n^(l) max |Delta^l g|,
    q = e^{-r t} <= e^{-r t_lo} (an expectation of |Delta^l g| is at most its largest value)."""
    q = math.exp(-r * t_lo)
    s2 = stirling2(B)
    diffs = [np.asarray(g, dtype=float)]
    for _ in range(min(B, n)):
        diffs.append(np.diff(diffs[-1]))
    out = [float(np.abs(diffs[0]).max())]
    for b in range(1, B + 1):
        out.append(r ** b * sum(s2[b][l] * q ** l * math.prod(range(n - l + 1, n + 1)) * float(np.abs(diffs[l]).max())
                                for l in range(1, min(b, n) + 1)))
    return out


def check_mixture(B=5):
    """(a) The mixture's time derivatives against five-point differences of the one below."""
    rng = np.random.default_rng(7)
    worst = 0.0
    for n, r in ((12, 0.4), (60, 0.05), (300, 0.02)):
        g = np.cumsum(rng.random(n + 1)) / n + np.sin(np.arange(n + 1) / 9.0)   # smooth in the position, as tables are
        for t in (0.05, 0.7, 4.0):
            delta = 1e-3 * min(t, 1.0)
            d = mixture_derivs(g, n, r, t, B)
            at = {k: mixture_derivs(g, n, r, t + k * delta, B) for k in (-2, -1, 1, 2)}
            for b in range(1, B + 1):
                num = (at[-2][b - 1] - 8 * at[-1][b - 1] + 8 * at[1][b - 1] - at[2][b - 1]) / (12 * delta)
                rounding = max(abs(at[k][b - 1]) for k in at) * 1e-13 / delta
                worst = max(worst, max(abs(num - d[b]) - rounding, 0.0) / max(abs(d[b]), 1e-300))
    return worst


def deep(removal, lots, orders):
    """Hundreds of lots ahead (STRICT_REMAINDER.md 7.5): positions 1..lots, cells = 8 x order, J = 6; the true
    error is taken against the solve of twice the order (its own error is far below)."""
    global X
    X = lots
    J = 6
    grid = V0 * np.expm1(np.linspace(0, SMAX, 401)[1:])
    print('removal %g/s per lot ahead, positions 1..%d (lots ahead of position x: x - 3, so lots x rate up to %.1f/s)' % (removal, lots, (lots - 3) * removal))
    print('order  cells  J |  true error   empirical   certificate (worst cell: Taylor part + top-order part)   worst position | seconds')
    import time
    for n in orders:
        began = time.time()
        tab, truth = Tables(n, removal), Tables(2 * n, removal)
        true = np.array([0.0] + [np.abs(tab.value(x, grid) - truth.value(x, grid)).max() for x in range(1, X + 1)])
        fine = (-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)) + 1) / 2 * SMAX
        emp = np.zeros(X + 1)
        for x in range(1, X + 1):
            dv = np.array([0.0 if j % 2 == 0 else tab.residual(x, fine[j]) for j in range(2 * n + 1)])
            emp[x] = np.abs(Ch.chebfit(-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)), dv, 2 * n)).sum()
        emp_err = tab.propagate(emp)
        cells = np.linspace(0, SMAX, 8 * n + 1)
        cert = np.zeros(X + 1); worst_parts, worst_x = (0.0, 0.0), 0
        strip, rounded = 0.0, 0.0
        for x in range(1, X + 1):
            cert[x], parts = tab.certificate(x, cells, J, quadrature=QUADRATURE, rounding=QUADRATURE)
            strip, rounded = max(strip, tab.strip_worst), max(rounded, tab.rounding_worst)
            if cert[x] >= cert.max():
                worst_parts, worst_x = parts, x
        cert_err = tab.propagate(cert, quadrature=QUADRATURE)
        ok = bool((cert_err[1:] >= true[1:]).all())
        print('%5d  %5d  %d |  %.2e    %.2e    %.2e  (%.1e + %.1e)  covers the true error: %s   x = %d | %.0f' % (
            n, 8 * n, J, true.max(), emp_err.max(), cert_err.max(), worst_parts[0], worst_parts[1], ok, worst_x, time.time() - began), flush=True)
        if QUADRATURE:
            print('       with the quadrature remainder and the rounding certified: the largest they add to a cell %.1e and %.1e, the quadrature to a limit mass %.1e' % (strip, rounded, tab.mass_worst), flush=True)
            if INPUT > 0.0:
                # The inputs' error: the true law's quantity masses lie within INPUT of the ones the tables
                # were solved on (here the true law is the one with INPUT moved from one lot to three). The
                # operator then differs on any table of size one by at most ps (|dTail| + sum_k |dp_k|)
                # <= 3 ps INPUT at every position: that much is added to every position's residual.
                global PK
                held = PK.copy()
                PK = PK + np.array([-INPUT, 0.0, INPUT])
                moved = Tables(2 * n, removal)
                PK = held
                apart = np.array([0.0] + [np.abs(tab.value(x, grid) - moved.value(x, grid)).max() for x in range(1, X + 1)])
                wide = tab.propagate(cert + 3 * PS * INPUT, quadrature=True)
                print('       inputs within %.0e: the error against the true law %.2e, the certificate with 3 ps %.0e on every residual %.2e, covers it: %s' % (
                    INPUT, apart.max(), INPUT, wide.max(), bool((wide[1:] >= apart[1:]).all())), flush=True)
            for halvings in (0, 1, 2, 3, 4):
                rows = ['v = %g s: %.1e (%d panels, %d plain)' % ((v,) + tab.layout_bound(X, v, halvings)) for v in (0.3, 3.0, V)]
                print('       the production panels halved %d times, degree-22 rule, node equation at x = %d: %s' % (halvings, X, '; '.join(rows)), flush=True)


QUADRATURE = False
INPUT = 0.0


def main():
    global QUADRATURE, INPUT
    args = sys.argv[1:]
    removal, lots = 0.0, None
    if 'strip' in args:
        QUADRATURE = True; args.remove('strip')
    for arg in list(args):
        if arg.startswith('removal='):
            removal = float(arg.split('=')[1]); args.remove(arg)
        if arg.startswith('input='):
            INPUT = float(arg.split('=')[1]); args.remove(arg)
        if arg.startswith('lots='):
            lots = int(arg.split('=')[1]); args.remove(arg)
    if lots is not None:
        return deep(removal, lots, [int(word) for word in args] or [16])
    quick = bool(args) and args[0] == 'quick'
    if args and args[0] == 'checks':
        base = Tables(24, removal)
        print('(a) residual derivatives D^(j), j < 6, against five-point differences of the one below (order 24 tables, removal %g/s per lot): largest relative gap %.1e' % (removal, check_derivatives(base)))
        print('(a) mixture time derivatives, b <= 5, against five-point differences of the one below: largest relative gap %.1e' % check_mixture())
        return
    truth = Tables(48 if quick else 72, removal)
    check = Tables(40 if quick else 56, removal)
    grid = V0 * np.expm1(np.linspace(0, SMAX, 801)[1:])
    self_err = max(np.abs(truth.value(x, grid) - check.value(x, grid)).max() for x in range(1, X + 1))
    print('removal %g/s per lot ahead (lots ahead of position x: x - 3); reference self-error %.1e;  P(fill by V) at x = 1, 4, 8, 12: %s' % (removal, self_err, np.round([truth.value(x, V)[0] for x in (1, 4, 8, 12)], 5)))
    print()
    print('order  cells  J |  true error   empirical   certificate (worst cell: Taylor part + top-order part) | integrand evaluations')
    settings = ((4, 6), (8, 6)) if removal > 0 else ((2, 4), (4, 4), (8, 4), (2, 6), (4, 6), (8, 6), (4, 8))
    for n in ((16, 24) if quick else (16, 24, 32)):
        tab = Tables(n, removal)
        true = np.array([0.0] + [np.abs(tab.value(x, grid) - truth.value(x, grid)).max() for x in range(1, X + 1)])
        # the empirical estimate of #680: the residual at the doubled-degree Lobatto points, coefficient sum
        fine = (-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)) + 1) / 2 * SMAX
        emp = np.zeros(X + 1)
        for x in range(1, X + 1):
            dv = np.array([0.0 if j % 2 == 0 else tab.residual(x, fine[j]) for j in range(2 * n + 1)])
            c = Ch.chebfit(-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)), dv, 2 * n)
            emp[x] = np.abs(c).sum()
        emp_err = tab.propagate(emp)
        for per, J in (settings if not quick else ((4, 6),)):
            cells = np.linspace(0, SMAX, per * n + 1)
            before = tab.count
            cert = np.zeros(X + 1); worst_parts = (0.0, 0.0)
            for x in range(1, X + 1):
                cert[x], parts = tab.certificate(x, cells, J)
                if cert[x] >= cert.max():
                    worst_parts = parts
            cert_err = tab.propagate(cert)
            ok = bool((cert_err[1:] >= true[1:]).all())
            print('%5d  %5d  %d |  %.2e    %.2e    %.2e  (%.1e + %.1e)  covers the true error: %s | %.1e' % (
                n, per * n, J, true.max(), emp_err.max(), cert_err.max(), worst_parts[0], worst_parts[1], ok, tab.count - before), flush=True)


if __name__ == '__main__':
    main()
