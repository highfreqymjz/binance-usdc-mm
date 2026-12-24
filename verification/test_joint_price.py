from unittest import TestCase
import numpy as np

if __package__:
    from .joint_price import forecasts, _counts, _balanced, _fit, _interval
else:
    from joint_price import forecasts, _counts, _balanced, _fit, _interval


class JointPrice(TestCase):
    def test_integrated_intensity(self):
        mu, a, z, beta, h = 1.25, 0.6, 7., 2., 3.
        stationary = mu / (1-a)
        rate = beta * (1-a)
        expected = stationary*h + (mu+a*z-stationary) * (-np.expm1(-rate*h))/rate
        got = _counts(np.array([mu]), np.array([[a]]), np.array([z]), beta, h)
        self.assertAlmostEqual(got[0], expected, places=12)

    def test_nonnegative_projection_and_nonstationarity(self):
        g = np.array([[1.,.75],[.75,1.]])
        np.testing.assert_allclose(_balanced(g, np.array([1.,.25]),np.ones(2),1.), [1.,0.])
        self.assertIsNone(_fit(np.eye(2), np.array([[1.,3.]])))
        self.assertIsNone(_fit(np.ones((2,2)), np.array([[1.,.25]])))

    def test_balance_fits_inside_the_feasible_region(self):
        mu,a = _fit(np.eye(3),np.array([[1.,.7,.4]]))
        np.testing.assert_allclose(mu+a.sum(axis=1),[1.])
        self.assertTrue(mu[0]>0 and np.all(a>=0))

    def test_only_visible_events_and_left_limits(self):
        # Tied increments cannot excite one another.
        steps = np.random.default_rng(9).integers(8, size=201)
        events = [(i*100000000, np.eye(8)[k], .5 if k>=6 else 0.)
                  for i,k in enumerate(steps)]
        t = events[-1][0]
        origin = (t, t+200000000, (2., 4.))
        self.assertEqual(forecasts(events[:4], [origin]), [None])
        p = forecasts(events, [origin])[0]
        self.assertIsNotNone(p)
        self.assertEqual(forecasts(events+[(t+1,np.eye(8)[7],20.)], [origin]), [p])
        up = (t,np.eye(8)[6],1.)
        down = (t,np.eye(8)[7],2.)
        self.assertEqual(forecasts(events+[up,down], [origin]),
                         forecasts(events+[down,up], [origin]))
        with self.assertRaises(ValueError):
            forecasts(events, [origin, (t,t+1,(2.,3.))])

    def test_shared_origin_reuses_only_same_fit(self):
        from unittest.mock import patch
        steps = np.random.default_rng(9).integers(8, size=201)
        events = [(i*100000000, np.eye(8)[k], .5 if k>=6 else 0.)
                  for i,k in enumerate(steps)]
        t = events[-1][0]
        origins = [(t,t+h,(2.,4.)) for h in (10000000,20000000)]
        expected = [forecasts(events,[o])[0] for o in origins]
        with patch(forecasts.__module__+'._fit', wraps=_fit) as fit:
            self.assertEqual(forecasts(events,origins), expected)
            self.assertEqual(fit.call_count, 1)

    def test_joint_kernel_stability_and_integrated_dynamics(self):
        # Neither kernel alone is critical, but the joint operator is.
        self.assertIsNone(_fit(np.eye(3), np.array([[1.,2.,2.]])))
        # Acyclic flow -> price, known integrated mean of each kernel.
        mu = np.array([2., .5])
        a = np.array([[0.,0.,0.,0.],[.3,0.,.8,0.]])
        z = np.array([0.,1.,5.,3.])
        beta = np.array([.7,6.])
        h = .65
        expected = .5*h + np.dot([.3,.8], 2*h + (z[::2]-2)*(-np.expm1(-beta*h))/beta)
        np.testing.assert_allclose(_counts(mu,a,z,beta,h),[2*h,expected],rtol=1e-13)
        with self.assertRaises(ValueError):
            forecasts([],[(0,1,(1.,1.))])

    def test_cross_kernel_gram(self):
        beta = np.array([.5,2.])
        g = _interval(np.array([2.,7.]), beta, np.add.outer(beta,beta), 1.)
        self.assertAlmostEqual(g[1,2], -14*np.expm1(-2.5)/2.5, places=14)
        np.testing.assert_array_equal(g,g.T)

    def test_silent_frames_do_not_refactor_exposure(self):
        steps = np.random.default_rng(9).integers(8, size=201)
        events = [(i*100000000, np.eye(8)[k], .5 if k>=6 else 0.)
                  for i,k in enumerate(steps)]
        extended = [row for e in events for row in (e,(e[0]+100,np.zeros(8),0.))]
        t = extended[-1][0]
        origins = [(t,t+200000000,(2.,4.))]
        self.assertEqual(forecasts(events,origins), forecasts(extended,origins))

    def test_frozen_parameters_use_live_state_and_missing_refit_is_missing(self):
        from unittest.mock import patch
        events = [(i*100000000,np.eye(8)[k],float(k>=6))
                  for i,k in enumerate([0,*range(8),1])]
        origins = [(t,t+100000000,(3.,)) for t in (800000000,900000000)]
        a = np.zeros((8,8))
        a[6,1] = 1.
        with patch(forecasts.__module__+'._fit', side_effect=[(np.ones(8),a),None]):
            (fit, frozen), (missing, later) = forecasts(events,origins,details=True)
        self.assertEqual(fit,frozen)
        self.assertIsNone(missing)
        self.assertGreater(later['history'],frozen['history'])
        self.assertAlmostEqual(later['total'],sum(later[k] for k in ('history','baseline','offspring')))

    def test_unequal_stationary_rates_repeat_across_kernels(self):
        mu,a = _fit(np.eye(5),np.array([[1.,.2,.5,.4,.1],[3.,.4,.3,.2,.1]]))
        state = np.array([1.,3.,1.,3.])
        np.testing.assert_allclose(mu+a@state,[1.,3.])
        np.testing.assert_allclose(_counts(mu,a,state,np.array([.3,4.]),2.),[2.,6.])
