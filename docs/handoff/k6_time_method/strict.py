# Strict remainder toy (see STRICT_REMAINDER.md): interval-Taylor certificate of the collocation residual.
# Kernel toy: P(lot at queue position x fills by time v before the order ends). One step ends at the first
# event of a Hawkes-like first-arrival law (hazard mu + c e^{-beta t}); the event serves S in {1,2,3} lots
# (ps), leaves the lot (pl) or ends the order (pe). Optionally the n(x) lots ahead leave at rate r each.
#   A(v,x) = ps Tail(x) F(v) + int_0^v f(t) E_K[ pl A(v-t, x-K) + ps sum_{k < x-K} pk A(v-t, x-K-k) ] dt.
# Run: .venv/bin/python -I strict.py            (about a minute, tens of MB)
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

    # ----- the residual and its derivatives in s at one point (no removal)
    def _reads(self, x):
        return self.read_coef(x)[0] + PL * self.coef[x]                 # R = pl A(x) + ps sum pk A(x-k)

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

    def residual_derivs(self, x, s, J):
        """D^(j)(s), j = 0..J-1, D(s) = P_x(s) - H(v(s)), H = S + G, by the formulas of STRICT_REMAINDER.md."""
        v = V0 * math.expm1(s); wv = V0 * math.exp(s)
        q = self._reads(x)
        P = self._poly_derivs(self.coef[x], s, J)
        s2 = stirling2(J)
        R0 = [float(a) for a in self._read_v_derivs(q, 0.0, J)]          # R^(i)(0+)
        fv = [float(a) for a in f_derivs(v, J)]
        u, w = nodes_for(v); self.count += len(u) * J
        f0 = f_derivs(v - u, 0)[0]
        Ru = self._read_v_derivs(q, u, J)
        H = []
        for l in range(J):
            S_l = PS * tail(x) * (float(cdf(v)) if l == 0 else fv[l - 1])
            # G^(l)(v) = sum_{i<l} R^(i)(0) f^(l-1-i)(v) + int_0^v f(v - u) R^(l)(u) du
            G_l = sum(R0[i] * fv[l - 1 - i] for i in range(l)) + float((w * f0 * Ru[l]).sum())
            H.append(S_l + G_l)
        out = [P[0] - H[0]]
        for j in range(1, J):
            out.append(P[j] - sum(s2[j][l] * wv ** l * H[l] for l in range(1, j + 1)))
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

    def top_bound(self, x, s_lo, s_hi, J):
        v_lo, v_hi = V0 * math.expm1(s_lo), V0 * math.expm1(s_hi)
        w_hi = V0 * math.exp(s_hi)
        q = self._reads(x)
        s1, s2 = stirling1_signed(J), stirling2(J)
        R0 = [abs(float(a)) for a in self._read_v_derivs(q, 0.0, J)]
        fb_cell = f_bound(v_lo, J)                                       # |f^(i)(v)| on the cell
        # the reads' time u = v - t in pieces uniform in s; the step's mass that can land in each
        step = 0.1
        pieces = max(1, int(math.ceil(s_hi / step)))
        grid = [s_hi * k / pieces for k in range(pieces + 1)]
        mass, sup_r = [], [[0.0] * (J + 1) for _ in range(pieces)]
        for k in range(pieces):
            u_a, u_b = V0 * math.expm1(grid[k]), V0 * math.expm1(grid[k + 1])
            t_a, t_b = max(v_lo - u_b, 0.0), max(v_hi - u_a, 0.0)
            mass.append(float(cdf(t_b) - cdf(t_a)))
            Qs = [self._poly_sup(q, l, grid[k], grid[k + 1]) for l in range(J + 1)]
            for l in range(1, J + 1):
                sup_r[k][l] = sum(abs(s1[l][i]) * Qs[i] for i in range(l + 1)) / (V0 + u_a) ** l
        total = self._poly_sup(self.coef[x], J, s_lo, s_hi)
        for l in range(1, J + 1):
            S_l = PS * tail(x) * fb_cell[l - 1]
            G_l = sum(R0[i] * fb_cell[l - 1 - i] for i in range(l)) + sum(mass[k] * sup_r[k][l] for k in range(pieces))
            total += s2[J][l] * w_hi ** l * (S_l + G_l)
        return total

    def certificate(self, x, cells, J):
        """sup over [0, SMAX] of |D_x|: per cell, sum_{j<J} |D^(j)(mid)| h^j / j! + (top bound) h^J / J!."""
        worst, parts = 0.0, (0.0, 0.0)
        for lo, hi in zip(cells[:-1], cells[1:]):
            m, h = (lo + hi) / 2, (hi - lo) / 2
            d = self.residual_derivs(x, m, J)
            taylor = sum(abs(d[j]) * h ** j / math.factorial(j) for j in range(J))
            top = self.top_bound(x, lo, hi, J) * h ** J / math.factorial(J)
            if taylor + top > worst:
                worst, parts = taylor + top, (taylor, top)
        return worst, parts


def propagate(defects):
    """E_x <= (D_x + sum_{k} ps pk E_{x-k}) / (1 - pl): the exact row masses (no removal)."""
    err = np.zeros(X + 1)
    for x in range(1, X + 1):
        err[x] = (defects[x] + sum(PS * PK[k - 1] * err[x - k] for k in (1, 2, 3) if x - k >= 1)) / (1 - PL)
    return err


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


def mixture_derivs(g, n, r, t, B):
    """d^b/dt^b E[g(K_t)], K_t ~ Binomial(n, 1 - e^{-rt}), b = 0..B, by STRICT_REMAINDER.md 5:
    (-r)^b sum_l S2(b,l) (-1)^l q^l n^(l) E_{n-l}[Delta^l g]."""
    q = math.exp(-r * t)
    s2 = stirling2(B)
    diffs = [np.asarray(g, dtype=float)]
    for _ in range(B):
        diffs.append(np.diff(diffs[-1]))
    def expect(values, trials):                                         # E over Binomial(trials, 1 - q)
        k = np.arange(trials + 1)
        w = np.array([math.comb(trials, int(i)) for i in k]) * (1 - q) ** k * q ** (trials - k)
        return float(w @ values[:trials + 1])
    out = [expect(diffs[0], n)]
    for b in range(1, B + 1):
        total = 0.0
        for l in range(1, b + 1):
            falling = math.prod(range(n - l + 1, n + 1))
            total += s2[b][l] * (-1) ** l * q ** l * falling * expect(diffs[l], n - l)
        out.append((-r) ** b * total)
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


def main():
    quick = len(sys.argv) > 1 and sys.argv[1] == 'quick'
    if len(sys.argv) > 1 and sys.argv[1] == 'checks':
        base = Tables(24)
        print('(a) residual derivatives D^(j), j < 6, against five-point differences of the one below (order 24 tables): largest relative gap %.1e' % check_derivatives(base))
        print('(a) mixture time derivatives, b <= 5, against five-point differences of the one below: largest relative gap %.1e' % check_mixture())
        return
    truth = Tables(48 if quick else 72)
    check = Tables(40 if quick else 56)
    grid = V0 * np.expm1(np.linspace(0, SMAX, 801)[1:])
    self_err = max(np.abs(truth.value(x, grid) - check.value(x, grid)).max() for x in range(1, X + 1))
    print('reference self-error %.1e;  P(fill by V) at x = 1, 4, 8, 12: %s' % (self_err, np.round([truth.value(x, V)[0] for x in (1, 4, 8, 12)], 5)))
    base = Tables(24)
    print('(a) residual derivatives D^(j), j < 6, against five-point differences of the one below (order 24 tables): largest relative gap %.1e' % check_derivatives(base))
    print('(a) mixture time derivatives, b <= 5, against five-point differences of the one below: largest relative gap %.1e' % check_mixture())
    print()
    print('order  cells  J |  true error   empirical   certificate (worst cell: Taylor part + top-order part) | integrand evaluations')
    for n in ((16, 24) if quick else (16, 24, 32)):
        tab = Tables(n)
        true = np.array([0.0] + [np.abs(tab.value(x, grid) - truth.value(x, grid)).max() for x in range(1, X + 1)])
        # the empirical estimate of #680: the residual at the doubled-degree Lobatto points, coefficient sum
        fine = (-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)) + 1) / 2 * SMAX
        emp = np.zeros(X + 1)
        for x in range(1, X + 1):
            dv = np.array([0.0 if j % 2 == 0 else tab.residual(x, fine[j]) for j in range(2 * n + 1)])
            c = Ch.chebfit(-np.cos(np.pi * np.arange(2 * n + 1) / (2 * n)), dv, 2 * n)
            emp[x] = np.abs(c).sum()
        emp_err = propagate(emp)
        for per, J in (((2, 4), (4, 4), (8, 4), (2, 6), (4, 6), (8, 6), (4, 8)) if not quick else ((4, 4), (4, 6))):
            cells = np.linspace(0, SMAX, per * n + 1)
            before = tab.count
            cert = np.zeros(X + 1); worst_parts = (0.0, 0.0)
            for x in range(1, X + 1):
                cert[x], parts = tab.certificate(x, cells, J)
                if cert[x] >= cert.max():
                    worst_parts = parts
            cert_err = propagate(cert)
            ok = bool((cert_err[1:] >= true[1:]).all())
            print('%5d  %5d  %d |  %.2e    %.2e    %.2e  (%.1e + %.1e)  covers the true error: %s | %.1e' % (
                n, per * n, J, true.max(), emp_err.max(), cert_err.max(), worst_parts[0], worst_parts[1], ok, tab.count - before))


if __name__ == '__main__':
    main()
