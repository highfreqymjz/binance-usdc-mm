from unittest import TestCase
import numpy as np

if __package__:
    from .study_pressure import auc, compare, forecasts
else:
    from study_pressure import auc, compare, forecasts


class Pressure(TestCase):
    def test_ties_and_missing_class(self):
        a=np.array([1.,2.,2.,3.])
        self.assertEqual(auc(a,np.array([False,False,True,True])),.875)
        self.assertIsNone(auc(a,a>0))
        self.assertIsNone(compare(a,dict(mean=a,model=a))['skill']['model'])

    def test_frozen_and_current_counts_do_not_read_future(self):
        from unittest.mock import patch
        events=[(i*100000000,np.eye(8)[k],float(k>=6)) for i,k in enumerate([0,*range(8)])]
        t=events[-1][0]
        future=(t+1,np.eye(8)[4],0.)
        mu=np.arange(1.,9.)
        with patch(forecasts.__module__+'._fit',return_value=(mu,np.zeros((8,16)))):
            for data in (events,events+[future]):
                pair=forecasts(data,[(t,t+250000000,(1.,3.))],details=True,flow=True)[0]
                for y in pair:np.testing.assert_allclose(y,.25*mu)
