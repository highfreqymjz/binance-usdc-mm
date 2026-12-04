# Counterexample to "|d(q)-d(q')| <= S*(delta(P^k) + k*running(u/k))" for a closed class of quotes.
# Two states, next state iid (1/2,1/2) whatever the current one, so Dobrushin delta(P)=0.
# Cycle lengths: state a lasts 1 s, state b lasts 2 s (no cycle is longer than 2 s).
# Boundary quantity: f = 1 if the state that holds at the settlement (clock 0+) is b.  |f| <= 1, so S = 1.
from fractions import Fraction as Fr
from functools import lru_cache
@lru_cache(None)
def fresh(m):            # P(state covering clock 0+ is b | a new cycle starts at clock m)
    if m<=0: return None
    a = Fr(1,2) if m==1 else fresh(m-1)      # drew a (1 s): at m==1 a itself covers (0,1]
    a = Fr(0) if m==1 else a
    b = Fr(1) if m<=2 else fresh(m-2)        # drew b (2 s)
    return Fr(1,2)*a+Fr(1,2)*b
for t in (3,5,9,17):
    from_a=fresh(t-1); from_b=fresh(t-2)
    print('elapsed %2d s: start a %s, start b %s, true difference %.4f; published bound = S*(0 + P(one cycle > %d s)) = 0'%(t,from_a,from_b,abs(float(from_a-from_b)),t))
