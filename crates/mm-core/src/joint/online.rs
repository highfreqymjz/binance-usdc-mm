//! Online likelihood statistics and projected Hawkes parameter estimation.
//!
//! For a law with a declared exponential decay basis the memory h is a
//! finite state, so the point-process likelihood of the stream accumulates
//! exactly as it arrives: each event adds the log of its channel's
//! intensity, each covered interval adds each channel's compensator
//! ∫λ dt. The projected estimator updates baseline and excitation
//! parameters from the same predictable memory and updates mark probabilities
//! on fixed support. Changes in decay, mark support, covariates or model
//! structure require a new calibration,
//! and statistics accumulated under another law are not carried over
//! (`parameters_sha256`).
//!
//! Consumers: the service reports them per model (`model_lifecycle.json`),
//! where event counts and compensators describe the installed law on the
//! covered exposure. Inter-event compensator moments are tracked separately
//! for the superposed process.
use super::hawkes::{Channel, Mark, MarkLaw, Memory, MemoryBasis, Parameters};
use super::numeric::StabilityWorkspace;
use crate::Result;
use serde::{Deserialize, Serialize};

pub const ONLINE_STATS_VERSION: u32 = 17;

/// κ is learned only from frozen forward conditional mark scores.
/// Differentiating inverse arrival information across changing rank and
/// active sets is not justified. Arrival likelihood remains an independent score.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Forgetting {
    /// κ in 1/s.
    pub rate: f64,
    /// Discounted Fisher information of the forward likelihood along κ (s²).
    pub rate_information: f64,
    /// ∂m/∂κ for the corresponding masses.
    pub mark_category_sensitivity: Vec<Vec<f64>>,
    /// Frozen packet log density up to κ-independent constants, including
    /// conditional marks and the integrated compensator, and Σ_t s_t.
    pub forward_log_likelihood: f64,
    pub forward_rate_score: f64,
}

impl Forgetting {
    /// κ and all sensitivities start at zero at the training cut.
    fn fresh(estimator: &ProjectedNaturalGradient) -> Self {
        let zeros = |values: &[f64]| vec![0.0; values.len()];
        Self {
            rate: 0.0,
            rate_information: 0.0,
            mark_category_sensitivity: estimator.mark_category_mass.iter().map(|mass| zeros(mass)).collect(),
            forward_log_likelihood: 0.0,
            forward_rate_score: 0.0,
        }
    }

    /// Copy `source` into this state's storage.
    fn assign(&mut self, source: &Self) {
        let Self {
            rate,
            rate_information,
            mark_category_sensitivity,
            forward_log_likelihood,
            forward_rate_score,
        } = source;
        self.rate = *rate;
        self.rate_information = *rate_information;
        self.mark_category_sensitivity.clone_from(mark_category_sensitivity);
        self.forward_log_likelihood = *forward_log_likelihood;
        self.forward_rate_score = *forward_rate_score;
    }

    fn valid_for(&self, estimator: &ProjectedNaturalGradient) -> bool {
        let finite = |values: &[f64]| values.iter().all(|value| value.is_finite());
        let channels = estimator.mark_category_mass.len();
        self.rate.is_finite()
            && self.rate >= 0.0
            && self.rate_information.is_finite()
            && self.rate_information >= 0.0
            && self.forward_log_likelihood.is_finite()
            && self.forward_rate_score.is_finite()
            && self.mark_category_sensitivity.len() == channels
            && (0..channels).all(|channel| {
                let mass = &estimator.mark_category_mass[channel];
                self.mark_category_sensitivity[channel].len()==mass.len()
                    && finite(&self.mark_category_sensitivity[channel])
            })
    }

    /// The initial training observations age exactly like subsequent ones.
    fn discount(mass:&mut f64,sensitivity:&mut f64,observed:f64,rho:f64,dt:f64){
        *sensitivity=rho*(*sensitivity-dt* *mass);
        *mass=rho* *mass+observed;
    }

    fn categorical_forward(mass: &[f64], sensitivity: &[f64], counts: &[u64]) -> f64 {
        let total = mass.iter().sum::<f64>();
        let total_sensitivity = sensitivity.iter().sum::<f64>();
        let observed = mass.iter().zip(counts)
            .filter(|(mass, _)| **mass > 0.0)
            .map(|(_, count)| *count as f64)
            .sum::<f64>();
        if total <= 0.0 || observed == 0.0 {
            return 0.0;
        }
        let mut score = -observed * total_sensitivity / total;
        for ((m, q), count) in mass.iter().zip(sensitivity).zip(counts) {
            if *m <= 0.0 {
                continue;
            }
            if *count > 0 {
                score += *count as f64 * q / m;
            }
        }
        score
    }


}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectedNaturalGradient {
    frozen: bool,
    pub updates: u64,
    feature_scale: Vec<f64>,
    /// Time actually used in accepted parameter updates.
    accepted_exposure: f64,
    /// Covered time since the last accepted update. Rejection rolls back
    /// the proposal but must not stop the information decay clock.
    deferred_decay: f64,
    // Even a declined gradient consumes one completed packet. Keep its
    // size in the evidence, separate from the last certified law.
    observed_sizes: Vec<(u64, u64)>,
    /// Fixed for the life of this estimator, within one session.
    stability_weights: Vec<f64>,
    /// Per target, upper triangular R with RᵀR = I_t, the time-discounted
    /// information of `Forgetting`. With κ = 0 this contains only
    /// accumulated scores, with no numerical prior.
    pub information_factors: Vec<Vec<f64>>,
    /// Sandwich middle matrix, J′=ρ²J+ffᵀ. Block (i,j), i≥j, row major at i(i+1)/2+j.
    pub online_cross: Vec<Vec<f64>>,
    /// Discounted observed masses for the mark categories, including the
    /// open class as the final category for each channel.
    pub mark_category_mass: Vec<Vec<f64>>,
    // Per-channel integrated hazard and elapsed seconds since the last mark.
    // A common survival factor cancels exactly from conditional probabilities.
    mark_clocks: Vec<[f64; 2]>,
    pub forgetting: Forgetting,
}
impl ProjectedNaturalGradient {
    fn dimensions(parameters: &Parameters) -> impl Iterator<Item = usize> + '_ {
        parameters
            .channels
            .iter()
            .zip(&parameters.excitation)
            .map(|(channel, row)| channel.weights.len() + row.iter().map(Vec::len).sum::<usize>())
    }
    /// Initial mark counts are the training observations. The
    /// fit reads the window up to its cut, and its estimator starts on a
    /// filter built at that cut (`OnlineFilter::from_observed_state` with
    /// the cut memory). Adoption interrupts the filter before live scoring.
    fn new(parameters: &Parameters, stability_weights: Vec<f64>) -> Self {
        let dims: Vec<_> = Self::dimensions(parameters).collect();
        let information_factors = dims.iter().map(|&n| vec![0.; n*n]).collect();
        let online_cross = dims.iter().enumerate().flat_map(|(i,&n)|
            dims[..=i].iter().map(move |&m| vec![0.; n*m])).collect();
        let channels = parameters.channels.len();
        let mut mark_category_mass = Vec::with_capacity(channels);
        for channel in &parameters.channels {
            let marks = &channel.marks;
            mark_category_mass.push(marks.bins.iter().map(|bin| marks.fit_events * bin.probability)
                .chain(std::iter::once(marks.fit_events * marks.tail_probability)).collect());
        }
        let mut estimator = Self {
            frozen: false,
            updates: 0,
            feature_scale: vec![0.; parameters.channels[0].weights.len()],
            accepted_exposure: 0.0,
            deferred_decay: 0.0,
            observed_sizes: parameters.packet_sizes.clone(),
            stability_weights,
            information_factors,
            online_cross,
            mark_category_mass,
            mark_clocks: vec![[0.; 2]; channels],
            forgetting: Forgetting::default(),
        };
        estimator.forgetting = Forgetting::fresh(&estimator);
        estimator
    }
    fn valid_for(&self, parameters: &Parameters) -> bool {
        self.accepted_exposure.is_finite() && self.accepted_exposure >= 0.0
            && (self.updates == 0) == (self.accepted_exposure == 0.0)
            && self.deferred_decay.is_finite() && self.deferred_decay >= 0.0
            && Parameters::histogram_totals(&self.observed_sizes).is_ok()
            && self.stability_weights.len() == parameters.channels.len()
            && self.stability_weights.iter().all(|x| x.is_finite() && *x > 0.)
            && parameters.excitation.len() == parameters.channels.len()
            && parameters.excitation.iter().all(|row| row.len() == parameters.channels.len()
                && row.iter().all(|basis| basis.len() == parameters.beta.len()))
            && self.information_factors.len() == parameters.channels.len()
            && self.mark_clocks.len() == parameters.channels.len()
            && self.mark_clocks.iter().flatten().all(|x| x.is_finite() && *x >= 0.)
            && self.mark_category_mass.len() == parameters.channels.len()
            && self.mark_category_mass.iter().zip(&parameters.channels).all(|(mass, channel)| {
                mass.len() == channel.marks.bins.len() + 1
                    && mass.iter().all(|value| value.is_finite() && *value >= 0.0)
                    && {
                        let total = mass.iter().sum::<f64>();
                        total.is_finite() && total > 0.0
                    }
            })
            && self
                .information_factors
                .iter()
                .zip(Self::dimensions(parameters))
                .all(|(r, n)| {
                    n > 0
                        && n.checked_mul(n) == Some(r.len())
                        && r.iter().all(|v| v.is_finite())
                        && (0..n).all(|i| {
                            r[i * n + i] >= 0.0 && r[i * n..i * n + i].iter().all(|v| *v == 0.0)
                        })
                })
            && self.online_cross.len() == parameters.channels.len()*(parameters.channels.len()+1)/2
            && Self::dimensions(parameters).enumerate().all(|(i,n)|
                Self::dimensions(parameters).take(i+1).enumerate().all(|(j,m)| {
                    let block = &self.online_cross[i*(i+1)/2+j];
                    block.len()==n*m && block.iter().all(|v| v.is_finite())
                }))
            && self.forgetting.valid_for(self)
    }
    /// Copy the proposal state. Score blocks move once at step entry.
    fn assign(&mut self, source: &Self) {
        let Self {
            frozen,
            updates,
            feature_scale,
            accepted_exposure,
            deferred_decay,
            observed_sizes,
            stability_weights,
            information_factors,
            online_cross: _,
            mark_category_mass,
            mark_clocks,
            forgetting,
        } = source;
        self.frozen=*frozen;
        self.updates = *updates;
        self.feature_scale.clone_from(feature_scale);
        self.accepted_exposure = *accepted_exposure;
        self.deferred_decay = *deferred_decay;
        self.observed_sizes.clone_from(observed_sizes);
        self.stability_weights.clone_from(stability_weights);
        self.information_factors.clone_from(information_factors);
        self.mark_clocks.clone_from(mark_clocks);
        self.mark_category_mass.clone_from(mark_category_mass);
        self.forgetting.assign(forgetting);
    }
    fn discount_information(r: &mut [f64], rho: f64) {
        if rho < 1. {
            let scale = rho.sqrt();
            r.iter_mut().for_each(|v| *v *= scale);
        }
    }
    /// Stack a row below R and restore the triangle by plane rotations:
    /// RᵀR gains rowᵀrow.
    pub(super) fn rank_one(r: &mut [f64], row: &mut [f64]) {
        Self::rank_one_from(r, row, 0);
    }
    fn rank_one_from(r: &mut [f64], row: &mut [f64], first: usize) {
        let n = row.len();
        for i in first..n {
            if row[i] == 0.0 {
                continue;
            }
            let pivot = r[i * n + i].hypot(row[i]);
            let cosine = r[i * n + i] / pivot;
            let sine = row[i] / pivot;
            r[i * n + i] = pivot;
            for (entry, tail) in r[i*n+i+1..(i+1)*n].iter_mut().zip(&mut row[i+1..]) {
                let old = *entry;
                *entry = cosine * old + sine * *tail;
                *tail = cosine * *tail - sine * old;
            }
        }
    }
    // Constrained Fisher step in physical coordinates. Every target owns its
    // baseline, cap and excitation row. Decays and mark scales are shared.
    // Apply the joint metric as R' (R p), never assemble a free-face Gram.
    pub(super) fn bounded(r:&[f64], score:&[f64], lower:&[f64], groups:&[Vec<usize>])->Result<Vec<f64>> {
        let n=score.len();
        if n==0 || n.checked_mul(n)!=Some(r.len()) || lower.len()!=n ||
            r.iter().chain(score).any(|x|!x.is_finite()) || lower.iter().any(|x|x.is_nan()||*x>0.) {
            return Err("invalid bounded Fisher problem".into());
        }
        // Exact support graph of the square-root rows. Sharing a row,
        // including a silent compensator, forbids independent minimization.
        let mut parent:Vec<_>=(0..n).collect();
        fn root(p:&mut [usize],mut i:usize)->usize {
            while p[i]!=i {p[i]=p[p[i]]; i=p[i];}
            i
        }
        let mut owner=vec![None;n];
        for (k,group) in groups.iter().enumerate(){
            for &j in group {
                if j>=n || owner[j].replace(k).is_some(){return Err("overlapping Fisher coordinates".into());}
            }
        }
        if owner.contains(&None){return Err("missing Fisher coordinate".into());}
        let mut scale=vec![0_f64;n];
        let mut rows=Vec::new();
        for (i,row) in r.chunks_exact(n).enumerate(){
            let Some(first)=row[i..].iter().position(|&v|v!=0.).map(|j|j+i) else {continue};
            let last=row.iter().rposition(|&v|v!=0.).unwrap();
            let a=root(&mut parent,first);
            for j in first..=last {
                if row[j]==0. {continue;}
                scale[j]=scale[j].hypot(row[j]);
                let b=root(&mut parent,j);
                parent[b]=a;
            }
            rows.push((first,&row[first..=last]));
        }
        let mut blocks=std::collections::BTreeMap::<usize,Vec<usize>>::new();
        for j in 0..n {
            if !scale[j].is_finite() || (scale[j]==0. && score[j]!=0.) {return Err("unsupported Fisher score".into());}
            if scale[j]!=0. {blocks.entry(root(&mut parent,j)).or_default().push(j);}
        }
        let mut result=vec![0.;n];
        let mut local=vec![0;n];
        let mut component_rows=vec![Vec::new();n];
        for (first,row) in rows {
            component_rows[root(&mut parent,first)].push((first,row));
        }
        for (&component,cols) in &blocks {
            let indices=|v:&[f64]|cols.iter().map(|&j|v[j]).collect::<Vec<_>>();
            let mut partition=vec![Vec::new();groups.len()];
            for (k,&j) in cols.iter().enumerate() {
                local[j]=k;
                partition[owner[j].unwrap()].push(k);
            }
            let mut spans:Vec<(usize,std::borrow::Cow<'_,[f64]>)>=Vec::new();
            for &(first,row) in &component_rows[component] {
                let start=local[first];
                let end=local[first+row.len()-1];
                let values=if end-start+1==row.len() {
                    std::borrow::Cow::Borrowed(row)
                } else {
                    std::borrow::Cow::Owned(cols[start..=end].iter().map(|&j|row[j-first]).collect())
                };
                spans.push((start,values));
            }
            let rows:Vec<_>=spans.iter().map(|(j,row)|(*j,row.as_ref())).collect();
            let x=Self::solve_component(&rows,&indices(score),&indices(lower),&indices(&scale),&partition)?;
            for (&j,v) in cols.iter().zip(x){result[j]=v;}
        }
        Ok(result)
    }

    fn solve_component(rows:&[(usize,&[f64])],score:&[f64],lower:&[f64],scale:&[f64],groups:&[Vec<usize>])->Result<Vec<f64>>{
        let n=score.len();
        // Store contiguous nonzero runs once. All runs of a row share
        // one inner product, including disjoint target and shared columns.
        let mut runs = Vec::new();
        fn row_dot(row:&[(usize,&[f64])],x:&[f64])->f64 {
            row.iter().flat_map(|&(i,r)|r.iter().zip(&x[i..]).map(|(a,b)|a*b)).sum::<f64>()
        }
        let mut ends = Vec::with_capacity(rows.len());
        for &(base,row) in rows {
            let mut j=0;
            while j<row.len() {
                if row[j]==0. { j+=1; continue; }
                let start=j;
                while j<row.len() && row[j]!=0. { j+=1; }
                runs.push((base+start,&row[start..j]));
            }
            ends.push(runs.len());
        }
        let mut x=vec![0.;n];
        let mut p=vec![0.;n];
        let mut residual=vec![0.;n];
        let mut tmp=vec![0.;n];
        let mut face=vec![false;n];
        let mut prev=0.;
        let mut initial=0.;
        let mut age=0;
        let mut transitions=0;
        // Propagate R*x using the R*p already evaluated for curvature.
        // Re-anchor at every bound and before accepting any solution.
        let mut image=vec![0.;ends.len()];
        let mut ray=vec![0.;ends.len()];
        let mut exact=true;
        let mut rebuild=false;
        let dot=|a:&[f64],b:&[f64]|a.iter().zip(b).map(|(u,v)|u*v).sum::<f64>();
        loop {
            let _span=super::timing::SWEEP.start();
            residual.copy_from_slice(score);
            // x starts at zero, so the first residual is exactly score.
            if initial != 0. {
                let mut start=0;
                for (slot,&end) in image.iter_mut().zip(&ends) {
                    let row=&runs[start..end];
                    if rebuild {*slot=row_dot(row,&x);}
                    let v=*slot;
                    if v!=0. {
                        for &(i,r) in row {
                            for (a,&b) in residual[i..].iter_mut().zip(r) { *a-=b*v; }
                        }
                    }
                    start=end;
                }
            }
            if rebuild {exact=true; rebuild=false;}
            if residual.iter().any(|g|!g.is_finite()) {return Err("nonfinite Fisher gradient".into());}
            let mut changed=false;
            let mut norm2=0.;
            for group in groups {
                let mut local=0.;
                for &j in group {
                    let active=x[j]<=lower[j] && (residual[j]<=0. || face[j]);
                    changed|=face[j]!=active;
                    face[j]=active;
                    tmp[j]=if active||scale[j]==0. {0.} else {residual[j]/scale[j]};
                    local+=tmp[j]*tmp[j];
                }
                norm2+=local;
            }
            if !norm2.is_finite(){return Err("nonfinite Fisher residual".into());}
            if initial==0. { initial=norm2; }
            if norm2<=initial*f64::EPSILON*f64::EPSILON.sqrt(){
                if !exact {rebuild=true;prev=0.;continue;}
                let mut released=false;
                for j in 0..n {
                    if face[j] && residual[j]>(initial*f64::EPSILON*f64::EPSILON.sqrt()).sqrt()*scale[j] {
                        face[j]=false;
                        released=true;
                    }
                }
                if !released {return Ok(x);}
                // Released coordinates enlarge the Krylov space. The old
                // face's steps cannot count against this face's dimension.
                age=0;
                prev=0.;
                continue;
            }
            // Inexact Newton direction. A fixed face has at most n independent
            // conjugate directions. Never restart indefinitely on a weak mode.
            if changed {
                transitions+=1;
                age=0;
            }
            if age==n || transitions>n {
                if !exact {rebuild=true;prev=0.;continue;}
                let predicted_twice=dot(score,&x)+dot(&residual,&x);
                if predicted_twice.is_finite() && predicted_twice>0. {return Ok(x);}
                return Err("unresolved projected Fisher residual".into());
            }
            let beta=if changed||age==0||prev==0. {0.} else {norm2/prev};
            for j in 0..n {
                p[j]=if scale[j]==0. {0.} else {tmp[j]/scale[j]+beta*p[j]};
            }
            let mut gain=dot(&residual,&p);
            if gain<=0. || (0..n).any(|j|x[j]<=lower[j]&&p[j]<0.) {
                for j in 0..n { p[j]=if scale[j]==0. {0.} else {tmp[j]/scale[j]}; }
                gain=dot(&residual,&p);
            }
            let mut start=0;
            let mut curvature=0.;
            for (slot,&end) in ray.iter_mut().zip(&ends) {
                let v=row_dot(&runs[start..end],&p);
                *slot=v;
                curvature+=v*v;
                start=end;
            }
            let mut step=gain/curvature;
            let mut hit=None;
            for j in 0..n {
                if p[j]<0. {
                    let bound=(lower[j]-x[j])/p[j];
                    if bound<=step {step=bound;hit=Some(j);}
                }
            }
            if !step.is_finite()||step<=0. {return Err("invalid Fisher ray".into());}
            for j in 0..n {
                let v=x[j]+step*p[j];
                if !v.is_finite(){return Err("nonfinite Fisher coordinate".into());}
                if v<lower[j] {rebuild=true;}
                x[j]=if hit==Some(j){lower[j]}else{v.max(lower[j])};
            }
            exact=false;
            rebuild|=hit.is_some();
            if !rebuild {
                for (v,d) in image.iter_mut().zip(&ray) {*v+=step*d;}
            }
            prev=if rebuild {0.}else{norm2};
            age+=1;
        }
    }

    #[cfg(test)]
    fn project(r:&[f64], free:usize,y:&[f64])->Result<Vec<f64>> {
        let n=y.len();
        let unit=r.iter().fold(f64::MIN_POSITIVE,|a,x|a.max(x.abs()));
        let r:Vec<_>=r.iter().map(|x|x/unit).collect();
        let mut x=y.to_vec();
        for a in &mut x[free..] {*a=a.max(0.);}
        let mut g=vec![0.;n];
        for row in r.chunks_exact(n) {
            let v=(0..n).map(|i|row[i]*(y[i]-x[i])).sum::<f64>();
            for i in 0..n {g[i]+=v*row[i];}
        }
        let mut lower:Vec<_>=x.iter().map(|a|-a).collect();
        lower[..free].fill(f64::NEG_INFINITY);
        let d=Self::bounded(&r,&g,&lower,&[(0..n).collect()])?;
        for (v,step) in x.iter_mut().zip(d) {*v+=step;}
        Ok(x)
    }
    /// Solve RᵀR x = b in place by triangular substitution.
    /// The returned squared whitened norm equals the original bᵀ(RᵀR)⁻¹b.
    #[inline]
    pub(crate) fn solve_identified(r: &[f64], b: &mut [f64]) -> Result<(f64,f64)> {
        let n = b.len();
        if n==0 || n.checked_mul(n) != Some(r.len()) || r.iter().chain(b.iter()).any(|v| !v.is_finite())
            || (0..n).any(|i| r[i*n+i] < 0.) {
            return Err("online estimator: invalid information factor".into());
        }
        if Self::full_rank(r, n) {
            return Ok((Self::solve_validated(r,b)?, 0.));
        }
        let basis = Identified::new(r,n);
        basis.solve(b)
    }
    pub(crate) fn full_rank(r:&[f64], n:usize) -> bool {
        let tol = f64::EPSILON * n as f64 * r.iter().fold(0f64, |a,b|a.max(b.abs()));
        (0..n).all(|i| r[i*n+i] > tol)
    }
    pub(super) fn solve_validated(r: &[f64], b: &mut [f64]) -> Result<f64> {
        let n = b.len();
        for i in 0..n {
            let cross = (0..i).map(|j| r[j * n + i] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        let metric = b.iter().map(|x| x*x).sum::<f64>();
        for i in (0..n).rev() {
            let cross = (i + 1..n).map(|j| r[i * n + j] * b[j]).sum::<f64>();
            b[i] = (b[i] - cross) / r[i * n + i];
        }
        if !metric.is_finite() || b.iter().any(|v| !v.is_finite()) {
            return Err("online estimator: nonfinite information solve".into());
        }
        Ok(metric)
    }
    // Every closed packet updates the same sandwich matrix, including
    // declined parameter steps. Defer mutation until no fallible work remains
    // so the caller can transfer ownership instead of copying O(N²D²).
    fn commit_scores(&mut self, scores: &[Vec<f64>], rho: f64) {
        let _cost = super::timing::CROSS.start();
        let weight = rho * rho;
        for (i, score) in scores.iter().enumerate() {
            for (j, previous) in scores[..=i].iter().enumerate() {
                let block = &mut self.online_cross[i*(i+1)/2+j];
                for (row,&f) in block.chunks_exact_mut(previous.len()).zip(score) {
                    if weight == 1. && f == 0. { continue; }
                    for (v,&g) in row.iter_mut().zip(previous) { *v = weight * *v + f*g; }
                }
            }
        }
    }

    /// Apply to a staged estimator. Publish the parameters only after validation.
    ///
    /// Each proposal must improve or preserve the frozen packet score
    /// and contract in the fixed norm. False discards the staged update
    /// without invalidating an already certified predictor.
    #[allow(clippy::too_many_arguments)]
    fn step(
        &mut self,
        parameters: &mut Parameters,
        memory: &Memory,
        features: &[f64],
        dt: f64,
        counts: &[u64],
        mark_counts: &[Vec<u64>],
        quantities: &[Vec<i64>],
        workspace: &mut StepWorkspace,
    ) -> Result<bool> {
        if !dt.is_finite() || dt <= 0.0 || !self.valid_for(parameters) {
            return Err("online estimator: invalid interval or information factor".into());
        }
        let mut forgetting = std::mem::take(&mut self.forgetting);
        let kappa = forgetting.rate;
        // Only the current interval contributes a compensator. Earlier
        // declined intervals have already been scored under their own law.
        let elapsed = self.deferred_decay + dt;
        if !elapsed.is_finite() {
            return Err("online estimator: decay clock overflow".into());
        }
        let exponent = -kappa * dt;
        let rho = exponent.exp();


        if !(0.0..=1.0).contains(&rho) {
            return Err("online estimator: invalid forgetting factor".into());
        }
        let StepWorkspace {
            candidate,
            proposed,
            stability,
            integrals,
            decay,
            endpoint,
            endpoint_h,
            fisher_row,
            integrated_h,
            scores,
        } = workspace;
        let _cost = super::timing::UPDATE.start();
        let candidate = match candidate {
            Some(candidate) => {
                copy_law(candidate, parameters);
                candidate
            }
            None => candidate.insert(parameters.clone()),
        };
        memory.validate(candidate)?;
        candidate.check_baseline_features(features)?;
        let channels = candidate.channels.len();
        if counts.len() != channels
            || mark_counts.len() != channels
            || quantities.len() != channels
        {
            return Err("online estimator: invalid channel counts".into());
        }
        // Differentiate the frozen packet score along κ. The scalar value
        // is evaluated once below by the same function as the line search.
        let mut score = 0.0;
        for (channel_index, channel) in candidate.channels.iter_mut().enumerate() {
            if self.frozen {break;}
            let observed = &mark_counts[channel_index];
            if observed.len() != channel.marks.bins.len() + 1 {
                return Err("online estimator: invalid mark category counts".into());
            }
            let s = Forgetting::categorical_forward(
                &self.mark_category_mass[channel_index],
                &forgetting.mark_category_sensitivity[channel_index],
                observed,
            );
            score+=s;
            let clock = &mut self.mark_clocks[channel_index];
            clock[0] += kappa * elapsed;
            clock[1] += elapsed;
            if !clock.iter().all(|x| x.is_finite()) {
                return Err("invalid integrated mark decay".into());
            }
            if quantities[channel_index].is_empty() {
                if observed.iter().any(|&n| n != 0) {
                    return Err("mark histogram without observed quantities".into());
                }
                continue;
            }
            let [hazard, seconds] = std::mem::take(clock);
            let survival = (-hazard).exp();
            for (mass, (sensitivity, count)) in self.mark_category_mass[channel_index]
                .iter_mut()
                .zip(forgetting.mark_category_sensitivity[channel_index].iter_mut().zip(observed))
            {
                Forgetting::discount(mass, sensitivity, *count as f64, survival, seconds);
            }
            let total = self.mark_category_mass[channel_index].iter().sum::<f64>();
            if !total.is_finite() || total <= 0.0 {
                return Err("online estimator: invalid mark category mass".into());
            }
            for (bin, mass) in channel.marks.bins.iter_mut().zip(&self.mark_category_mass[channel_index]) {
                bin.probability = *mass / total;
            }
            channel.marks.tail_probability = *self.mark_category_mass[channel_index]
                .last()
                .ok_or("online estimator: missing mark tail category")? / total;
            let m=&mut channel.marks;
            let prior=m.fit_events*survival;
            for v in m.quantities.values_mut(){*v*=prior;}
            for &q in &quantities[channel_index]{*m.quantities.entry(q).or_insert(0.)+=1.;}
            m.quantities.retain(|_,v|{*v/=total;*v>0.});
            m.fit_events=total;
            m.validate()?;
        }
        integrals.clear();
        decay.clear();
        for &beta in &candidate.beta {
            let (factor, area) = Memory::decay_pair(beta, dt);
            decay.push(factor);
            integrals.push(area);
        }
        // Memory and beta are fixed across all target channels and backtracks.
        // Flatten in source/basis order, preserving the per-row addition order.
        endpoint_h.clear();
        integrated_h.clear();
        for h in &memory.h {
            endpoint_h.extend(h.iter().zip(&*decay).map(|(x, d)| x * d));
            integrated_h.extend(h.iter().zip(&*integrals).map(|(x, d)| x * d));
        }
        let intensity = |row: &[Vec<f64>], h: &[f64], base: f64| {
            row.iter().flatten().zip(h).fold(base, |sum, (a, x)| sum + a * x)
        };
        // Freeze every channel  before updating any block.
        // Given packet size K>0, L = Σ n_i log λ_i - (K-1) log Σ λ_i
        // up to the unordered mark mass. Empty exposure contributes only -Σμ.
        let size = counts.iter().try_fold(0u64, |a,&b| a.checked_add(b)).ok_or("packet size overflow")?;
        let extra = size.saturating_sub(1) as f64;
        if !self.frozen && size != 0 {
            match self.observed_sizes.binary_search_by_key(&size, |x| x.0) {
                Ok(i) => self.observed_sizes[i].1 = self.observed_sizes[i].1.checked_add(1).ok_or("packet count overflow")?,
                Err(i) => self.observed_sizes.insert(i, (size, 1)),
            }
        }
        candidate.packet_sizes.clone_from(&self.observed_sizes);
        candidate.packet_totals()?;
        endpoint.clear();
        let mut total = 0.;
        for (i, channel) in parameters.channels.iter().enumerate() {
            let (fraction, complement) = channel.baseline_fractions(features)?;
            let b = channel.cap * fraction;
            let rate = intensity(&parameters.excitation[i], endpoint_h, b);
            let slope = b * complement;
            if !rate.is_finite() || rate < 0. || (counts[i] > 0 && rate == 0.) {
                let eta = channel.weights.iter().zip(features).map(|(w,x)|w*x).sum::<f64>();
                return Err(format!("invalid packet endpoint intensity channel={i} eta={eta} base={b} rate={rate} count={}", counts[i]));
            }
            total += rate;
            endpoint.push(FrozenEndpoint {
                rate, baseline: b, slope,
            });
        }
        if !total.is_finite() || (extra > 0. && total <= 0.) { return Err("invalid packet rate".into()); }
        let same = if size > 1 { counts.iter().position(|&n| n == size) } else { None };
        let (_, _, independent) = super::hawkes::packet::mixture(candidate.shared_direction, size,
            same.map(|i| endpoint[i].rate), total);
        // d log mixture is the posterior mean of the two scores.
        let common = extra * independent;
        if self.feature_scale.len()!=features.len(){return Err("feature scale dimension mismatch".into());}
        for (m,x) in self.feature_scale.iter_mut().zip(features){*m=m.max(x.abs());}
        scores.resize_with(channels, Vec::new);
        for (target, &observed) in counts.iter().enumerate() {
            let channel = &mut candidate.channels[target];
            let weights = channel.weights.len();
            let n = weights + endpoint_h.len();
            if features.len() != weights {
                return Err("online estimator: information dimension mismatch".into());
            }
            let FrozenEndpoint { rate, slope, .. } = endpoint[target];
            let effective = if same == Some(target) { 1. + extra * independent } else { observed as f64 };
            fisher_row.clear();
            for i in 0..n {
                let (derivative, integrated) = if i < weights {
                    let derivative = slope * features[i];
                    (derivative, derivative * dt)
                } else {
                    let j = i - weights;
                    (endpoint_h[j], integrated_h[j])
                };
                // Divide before multiplying. A small rate can still have a finite log score.
                let own = if observed > 0 { effective * (derivative/rate) } else { 0. };
                let shared = if common > 0. { common * (derivative/total) } else { 0. };
                let g = own - shared - integrated;
                if !(g*g).is_finite() {return Err(format!("nonrepresentable information channel={target} coordinate={i} rate={rate}"));}
                fisher_row.push(g);
            }
            let r = &mut self.information_factors[target];
            Self::discount_information(r, rho);
            scores[target].clone_from(fisher_row);
            if fisher_row.iter().all(|&x|x==0.){continue;}
            Self::rank_one(r, fisher_row);
            if self.frozen { continue; }
            // D = empirical feature envelope, unit coordinates for dimensionless
            // excitation. In u=Dθ coordinates G <= tr(G) Id for G=D^-1 R'R D^-1.
            // Maximize the resulting separable quadratic minorant. A step in
            // baseline log odds is additionally bounded by the score's L1 norm
            // in this metric so a nearly silent first packet cannot saturate it.
            let scale = |j:usize| if j<weights { self.feature_scale[j] } else {1.};
            let mut trace=0.;
            let mut norm=0.;
            for (j,&g) in scores[target].iter().enumerate(){
                let d=scale(j);
                if d==0. {continue;}
                norm+=(g/d).abs();
                for k in 0..=j { trace+=(r[k*n+j]/d).powi(2); }
            }
            let curvature=trace.max(norm);
            if !(curvature.is_finite() && curvature>0.){return Err(format!("invalid scaled information channel={target} trace={trace} norm={norm}"));}
            for (j,x) in channel.weights.iter_mut().chain(candidate.excitation[target].iter_mut().flatten()).enumerate(){
                let d=scale(j);
                if d==0. {continue;}
                *x+=((scores[target][j]/d)/curvature)/d;
                if j>=weights {*x=x.max(0.);}
            }
        }
        if self.frozen {
            // Information about a fixed law accumulates without fitting new
            // coefficients, marks, packet distribution or forgetting rate.
            self.accepted_exposure+=dt;
            self.forgetting=forgetting;
            self.updates=self.updates.saturating_add(1);
            self.commit_scores(scores,rho);
            return Ok(true);
        }
        if candidate
            .channels
            .iter()
            .flat_map(|channel| &channel.weights)
            .any(|value| !value.is_finite())
            || candidate
                .excitation
                .iter()
                .flatten()
                .flatten()
                .any(|value| !value.is_finite())
        {
            return Err("online estimator: nonfinite parameter update".into());
        }
        // Compare on the identical frozen exposure, including the probability
        // of observed marks. Packet multiplicities cancel.
        let likelihood = |law: &Parameters, frozen: Option<&[FrozenEndpoint]>| -> Result<f64> {
            let (mut log, mut sum) = (0., 0.);
            let mut mono_rate = None;
            for (i, channel) in law.channels.iter().enumerate() {
                let b = match frozen {
                    Some(points) => points[i].baseline,
                    None => channel.baseline(features)?,
                };
                let mean = intensity(&law.excitation[i], integrated_h, b * dt);
                if !mean.is_finite() || mean < 0. { return Err("invalid integrated intensity".into()); }
                log -= mean;
                // A silent interval has only a compensator. A singleton
                // needs only its own rate. Only multi-mark packets depend
                // on the sum of all endpoint intensities.
                if extra == 0. && counts[i] == 0 { continue; }
                let rate = match frozen {
                    Some(points) => points[i].rate,
                    None => intensity(&law.excitation[i], endpoint_h, b),
                };
                sum += rate;
                if counts[i] == 0 { continue; }
                if same == Some(i) { mono_rate = Some(rate); }
                else { log += counts[i] as f64 * rate.ln(); }
                let m = &channel.marks;
                for (bin, &count) in m.bins.iter().zip(&mark_counts[i]) {
                    if count > 0 { log += count as f64 * bin.probability.ln(); }
                }
                let tails = mark_counts[i][m.bins.len()];
                if tails > 0 {
                    log += tails as f64 * m.tail_probability.ln();
                }
            }
            if let Some(rate) = mono_rate {
                if !sum.is_finite() || rate <= 0. { return Err("invalid packet rate".into()); }
                log += super::hawkes::packet::mono_likelihood(law.shared_direction, size, rate, sum).0;
            } else if extra > 0. {
                log += (-law.shared_direction).ln_1p() - extra * sum.ln();
            }
            if !log.is_finite() { return Err("invalid forward packet score".into()); }
            Ok(log)
        };
        let initial = likelihood(parameters, Some(endpoint.as_slice()))?;
        forgetting.forward_log_likelihood += initial;
        forgetting.forward_rate_score += score;
        // Score evidence advances on every completed forecast, so it
        // discounts by dt alone even if the parameter step was declined.
        forgetting.rate_information = rho * forgetting.rate_information + score * score;
        if !forgetting.forward_log_likelihood.is_finite()
            || !forgetting.forward_rate_score.is_finite()
            || !forgetting.rate_information.is_finite()
        {
            return Err("online estimator: nonfinite frozen score".into());
        }
        fn coefficients(law: &Parameters) -> impl Iterator<Item = &f64> {
            law.channels.iter().flat_map(|c| &c.weights).chain(law.excitation.iter().flatten().flatten())
        }
        // K is the empirical packet multiplier in the integrated kernel.
        // The previous A need not be feasible under a newly observed K.
        // Transport the search origin in K*A coordinates. Forward scoring
        // above always uses the actual frozen law, never the transported one.
        let old_k = parameters.packet_upper()?;
        let new_k = candidate.packet_upper()?;
        let mut anchor = None;
        if new_k > old_k {
            let mut base = parameters.clone();
            base.packet_sizes.clone_from(&candidate.packet_sizes);
            if base.validate_online(&self.stability_weights, stability).is_err() {
                let scale = (old_k / new_k).next_down();
                for a in base.excitation.iter_mut().flatten().flatten() {
                    *a = (*a * scale).next_down().max(0.);
                }
                base.validate_online(&self.stability_weights, stability)?;
                anchor = Some(base);
            }
        }
        let origin = anchor.as_ref().unwrap_or(parameters);
        let objective = if anchor.is_some() { likelihood(origin, None)? } else { initial };
        let mut admissible = |law: &Parameters| likelihood(law, None).is_ok_and(|l| l >= objective)
            && law.validate_online(&self.stability_weights, stability).is_ok();
        if !admissible(candidate) {
            // Only coefficients move during backtracking. Keep the proposed
            // marks, packet counts and basis in candidate, including at zero.
            proposed.clear();
            proposed.extend(coefficients(candidate).copied());
            let mut fraction = 0.5;
            loop {
                let stepped = fraction >= f64::EPSILON / 2.0;
                let trial = candidate.channels.iter_mut().flat_map(|c| &mut c.weights)
                    .chain(candidate.excitation.iter_mut().flatten().flatten());
                for ((value, &base), &target) in trial.zip(coefficients(origin)).zip(&*proposed) {
                    *value = if stepped { (1.0 - fraction) * base + fraction * target } else { base };
                }
                if admissible(candidate) {
                    break;
                }
                if !stepped {
                    // At zero intensity step the proposed marks still
                    // changed. Forgetting can make that proposal worse.
                    // A genuinely invalid incumbent must still fail.
                    parameters.validate_online(&self.stability_weights, stability)?;
                    self.deferred_decay = elapsed;
                    self.forgetting = forgetting;
                    self.commit_scores(scores,rho);
                    return Ok(false);
                }
                fraction *= 0.5;
            }
        }
        let mut age = 0.0_f64;

        for channel in 0..channels {
            let mass = self.mark_category_mass[channel].iter().sum::<f64>();
            let moment = -forgetting.mark_category_sensitivity[channel].iter().sum::<f64>();
            if mass > 0. {
                age = age.max(moment / mass + self.mark_clocks[channel][1]);
            }
        }
        if age > 0.0 && age.is_finite() && forgetting.rate_information > 0.0 {
            // A burst of short packets must not move the rate by one
            // inverse lifetime per receipt. Integrate the trust region in time.
            let horizon = age.max(parameters.book_exposure_seconds).max(dt);
            let bound = (dt / horizon) / horizon;

            let change = (score / forgetting.rate_information).clamp(-bound, bound);
            if change.is_finite() {
                forgetting.rate = (kappa + change).max(0.0);
            }
        }
        self.accepted_exposure += dt;
        self.deferred_decay = 0.0;
        if !self.accepted_exposure.is_finite()
            || !forgetting.rate.is_finite()
        {
            return Err("online estimator: nonfinite forgetting update".into());
        }
        self.forgetting = forgetting;
        self.updates = self.updates.saturating_add(1);
        // Update only after scoring this packet under the frozen law.
        // A singleton-only initial fit can learn dependence on the first batch.
        if size > 1 {
            let independent = endpoint.iter().map(|e| {
                let p = e.rate / total;
                p * (1. - p)
            }).sum::<f64>();
            if independent > 0. {
                let discordant = counts.iter().map(|&n| n as f64 * (size - n) as f64)
                    .sum::<f64>() / (size as f64 * extra);
                let packets = candidate.packet_sizes.iter().filter(|&&(k, _)| k > 1)
                    .map(|&(_, n)| n as f64).sum::<f64>();
                let innovation = 1. - discordant / independent - candidate.shared_direction;
                candidate.shared_direction = (candidate.shared_direction + innovation / packets)
                    .clamp(0., 1_f64.next_down());
            }
        }
        self.commit_scores(scores,rho);
        // The accepted candidate becomes the law; its storage is reused.
        std::mem::swap(parameters, candidate);
        Ok(true)
    }
}

/// Copy the mark law `source` into the storage of `target`.
/// Between two steps only the channels which received marks differ. An
/// ordered comparison allocates nothing, a map copy allocates every node.
fn copy_marks(target: &mut MarkLaw, source: &MarkLaw) {
    let MarkLaw { bins, tail_start, tail_probability, tail_offset, fit_events, quantities } = source;
    target.bins.clone_from(bins);
    target.tail_start = *tail_start;
    target.tail_probability = *tail_probability;
    target.tail_offset = *tail_offset;
    target.fit_events = *fit_events;
    if target.quantities != *quantities {
        target.quantities.clone_from(quantities);
    }
}

/// Copy the law `source` into the storage of `target`.
fn copy_law(target: &mut Parameters, source: &Parameters) {
    let Parameters { beta, excitation, channels, packet_sizes, shared_direction, book_exposure_seconds, imbalance_memory, mean_baseline } = source;
    target.imbalance_memory = *imbalance_memory;
    target.book_exposure_seconds = *book_exposure_seconds;
    target.mean_baseline.clone_from(mean_baseline);
    target.shared_direction = *shared_direction;
    target.packet_sizes.clone_from(packet_sizes);
    target.beta.clone_from(beta);
    target.excitation.clone_from(excitation);
    if target.channels.len() != channels.len() {
        target.channels.clone_from(channels);
        return;
    }
    for (target, channel) in target.channels.iter_mut().zip(channels) {
        let Channel { kind, cap, weights, mark_scale, marks } = channel;
        target.kind = *kind;
        target.cap = *cap;
        target.weights.clone_from(weights);
        target.mark_scale = *mark_scale;
        copy_marks(&mut target.marks, marks);
    }
}

/// Copy the memory `source` into the storage of `target`.
fn copy_memory(target: &mut Memory, source: &Memory) {
    let Memory { time, h, basis } = source;
    let MemoryBasis { beta, channels } = basis;
    target.time = *time;
    target.h.clone_from(h);
    target.basis.beta.clone_from(beta);
    target.basis.channels.clone_from(channels);
}

/// The conditional class law of the aggregate trades of one channel given
/// the visible state (final design §5: one event-conditional law p(m|i,X)),
/// over the classes of the response (`joint::response::ClassKey`):
///
/// ```text
///   p_j(z) = w_j exp(θ_jᵀ z) / Σ_{l: w_l > 0} w_l exp(θ_lᵀ z),   w_j > 0,
///   p_j(z) = 0,                                                 w_j = 0,
/// ```
///
/// with z the baseline covariates of the installed market law
/// (`control::market::MarketState::features`), w_j the discounted weight of
/// class j's trades (the existing probability mass of the class, design
/// §5: reuse the real mass first) and θ_j its tilt. A class never observed
/// has no support and no mass. With θ = 0 the law is the class frequency;
/// θ learns how the visible state moves the mass between the observed
/// classes.
///
/// θ is learned by the online natural gradient of `ProjectedNaturalGradient`
/// on the categorical log-likelihood, at the state before each trade:
///
/// ```text
///   g  = (e_y − p) ⊗ z,                  J = (diag p − p pᵀ) ⊗ z zᵀ,
///   I' = ρ I + J,           θ' = θ + I'⁺ g,
/// ```
///
/// ρ = exp(−κ Δt) with κ the forgetting rate of the public Hawkes estimator
/// over the receipt time since the last step. J is stacked
/// on the triangular factor as the rows √p_j (e_j − p) ⊗ z, one per
/// supported class. θ is unconstrained (no projection is active); a class
/// without support has zero score and zero information, so its tilt moves
/// only once it is observed. A trade of a class without prior weight is
/// not scored and takes no step: its own weight then founds the class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalClassLaw {
    /// Dimension d of z and number of class categories K; θ is K × d, row
    /// major by category.
    pub features: usize,
    pub categories: usize,
    pub coefficients: Vec<f64>,
    /// Upper triangular R with RᵀR the discounted information, (K·d)².
    pub information_factor: Vec<f64>,
    /// The discount ρ accumulated since the factor was last stepped.
    pub pending_discount: f64,
}

impl ConditionalClassLaw {
    pub fn new(categories: usize, features: usize) -> Result<Self> {
        let n = categories.checked_mul(features).filter(|n| *n > 0)
            .ok_or("conditional class law: invalid dimensions")?;
        let information_factor = vec![0.0; n.checked_mul(n).ok_or("conditional class law: dimension overflow")?];
        Ok(Self { features, categories, coefficients: vec![0.0; n], information_factor, pending_discount: 1.0 })
    }

    pub fn valid(&self) -> bool {
        let Some(n) = self.categories.checked_mul(self.features) else { return false };
        n > 0 && self.coefficients.len() == n
            && n.checked_mul(n) == Some(self.information_factor.len())
            && self.coefficients.iter().chain(&self.information_factor).all(|value| value.is_finite())
            && (0..n).all(|i| self.information_factor[i * n + i] >= 0.0
                && self.information_factor[i * n..i * n + i].iter().all(|value| *value == 0.0))
            && self.pending_discount.is_finite() && (0.0..=1.0).contains(&self.pending_discount)
    }

    /// Discount the information by `rho` (applied at the next step).
    pub fn discount(&mut self, rho: f64) {
        if rho.is_finite() && (0.0..1.0).contains(&rho) {
            self.pending_discount *= rho;
        }
    }

    /// θ_j of category j.
    pub fn tilt(&self, category: usize) -> &[f64] {
        &self.coefficients[category * self.features..(category + 1) * self.features]
    }

    /// One trade of category `observed` at covariates `z`, `weights` the
    /// class weights before it, by category. Returns ln p_observed(z) of the
    /// law before the step; None when the class had no weight (no forecast,
    /// no step).
    pub fn observe(&mut self, weights: &[f64], z: &[f64], observed: usize) -> Result<Option<f64>> {
        let (k, d) = (self.categories, self.features);
        if weights.len() != k || z.len() != d || observed >= k || !self.valid()
            || weights.iter().chain(z).any(|value| !value.is_finite()) || weights.iter().any(|w| *w < 0.0)
        {
            return Err("conditional class law: invalid observation".into());
        }
        if !(weights[observed] > 0.0) {
            return Ok(None);
        }
        let n = k * d;
        // The linear predictors, Fisher rows and solve never coexist.
        let mut row = Vec::with_capacity(n);
        row.extend((0..k).map(|j| self.tilt(j).iter().zip(z).map(|(a, b)| a * b).sum::<f64>()));
        let mut p = Vec::with_capacity(k);
        let (top, total) = normalize_tilted(weights, &row, &mut p)
            .ok_or("conditional class law: invalid class distribution")?;
        // A supported rare event can underflow in probability space while
        // its log score is finite. Score before mutating the information factor.
        let log_probability = (weights[observed].ln() + row[observed] - top) - total.ln();
        if !log_probability.is_finite() {
            return Err("conditional class law: nonfinite log probability".into());
        }
        row.clear();
        ProjectedNaturalGradient::discount_information(&mut self.information_factor, self.pending_discount);
        self.pending_discount = 1.0;
        // Form each Kronecker row in category order. Compute the
        // categorical coefficient once, retaining the original product order.
        row.resize(n, 0.);
        let fill_row = |row: &mut [f64], j: usize, root: f64| {
            for (category, block) in row.chunks_exact_mut(d).enumerate() {
                let scale = root * (f64::from(u8::from(category == j)) - p[category]);
                for (out, feature) in block.iter_mut().zip(z) {
                    *out = scale * *feature;
                }
            }
        };
        for (j, &probability) in p.iter().enumerate().filter(|(_, probability)| **probability > 0.) {
            fill_row(&mut row, j, probability.sqrt());
            ProjectedNaturalGradient::rank_one(&mut self.information_factor, &mut row);
        }
        fill_row(&mut row, observed, 1.);
        ProjectedNaturalGradient::solve_identified(&self.information_factor, &mut row)?;
        for (coefficient, delta) in self.coefficients.iter_mut().zip(&row) {
            *coefficient += delta;
        }
        if !self.valid() {
            return Err("conditional class law: nonfinite step".into());
        }
        Ok(Some(log_probability))
    }
}

/// p_j ∝ w_j exp(η_j) over the j with w_j > 0, 0 elsewhere, into `out`;
/// None when no weight is positive or a value is not finite. Computed from
/// the largest ln w_j + η_j so no term overflows.
pub fn tilted_probabilities(weights: &[f64], linear: &[f64], out: &mut Vec<f64>) -> Option<()> {
    normalize_tilted(weights, linear, out).map(|_| ())
}

fn normalize_tilted(weights: &[f64], linear: &[f64], out: &mut Vec<f64>) -> Option<(f64, f64)> {
    if weights.len() != linear.len() {
        return None;
    }
    out.clear();
    let mut top = f64::NEG_INFINITY;
    for (&weight, &shift) in weights.iter().zip(linear) {
        if !weight.is_finite() || weight < 0.0 || !shift.is_finite() {
            return None;
        }
        let log_mass = if weight > 0.0 { weight.ln() + shift } else { f64::NEG_INFINITY };
        top = top.max(log_mass);
        out.push(log_mass);
    }
    if !top.is_finite() {
        return None;
    }
    let mut total = 0.0;
    for value in out.iter_mut() {
        *value = (*value - top).exp();
        total += *value;
    }
    if !(total.is_finite() && total >= 1.0) {
        return None;
    }
    out.iter_mut().for_each(|value| *value /= total);
    Some((top, total))
}


/// Local to one packet, never carried across laws or serialized.
#[derive(Debug, Clone, Copy)]
struct FrozenEndpoint {
    rate: f64,
    baseline: f64,
    slope: f64,
}

#[derive(Debug, Default)]
struct StepWorkspace {
    candidate: Option<Parameters>,
    proposed: Vec<f64>,
    stability: StabilityWorkspace,
    integrals: Vec<f64>,
    decay: Vec<f64>,
    endpoint: Vec<FrozenEndpoint>,
    endpoint_h: Vec<f64>,
    fisher_row: Vec<f64>,
    integrated_h: Vec<f64>,
    scores: Vec<Vec<f64>>,
}

/// Storage the learning intervals of one filter reuse. It holds no
/// statistics: a copy of the filter starts with it empty.
#[derive(Debug, Default)]
struct LearningWorkspace {
    staged: Option<ProjectedNaturalGradient>,
    interval: Option<LearningInterval>,
    step: StepWorkspace,
}

impl Clone for LearningWorkspace {
    fn clone(&self) -> Self {
        Self::default()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelStats {
    pub events: u64,
    /// Σ ln λ_c at this channel's events (left limits).
    pub log_intensity: f64,
    /// Σ ln f_c(mark | pre-event state) for supported events.
    pub log_mark_probability: f64,
    /// ∫ λ_c dt over the covered intervals.
    pub compensator: f64,
}

/// Statistics and the live coordinates reported with them. A stream
/// interruption clears the live coordinates before a new interval begins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OnlineStats {
    pub version: u32,
    /// Fingerprint of the law the sums and the memory are under.
    pub parameters_sha256: String,
    /// Whose clock `time` is: the event stream's own, never mixed.
    pub clock: String,
    /// Model time of the last observation taken, and the journal record it
    /// came from (0: none yet).
    pub time: Option<f64>,
    pub watermark: u64,
    /// Covered time the compensators integrate over, and the number of
    /// covered intervals it is made of (each starts from rest).
    pub exposure_seconds: f64,
    pub covered_intervals: u64,
    pub channels: Vec<ChannelStats>,
    /// Events with no positive finite intensity or no supported mark mass:
    /// counted, not scored.
    pub unsupported_events: u64,
    /// Clock regressions that interrupted the covered segment.
    pub reordered: u64,
    /// Live Hawkes state required to continue the covered interval after restart.
    #[serde(deserialize_with = "Option::deserialize")]
    pub memory: Option<Memory>,
    /// Baseline features in force, including the intercept.
    pub features: Vec<f64>,
    /// Endpoint intensities frozen before any same-time mark.
    pub left_rates: Vec<f64>,
    /// Events at the initial boundary seed memory without contributing a score.
    pub at_initial_boundary: bool,
    pub estimator: ProjectedNaturalGradient,
    /// Log multiplicity correction for unordered marks sharing one observed
    /// endpoint. The correction is accumulated incrementally so separately
    /// delivered records at the same endpoint have the same batch law.
    pub unordered_batch_log_factorial: f64,
    /// Direction likelihood and unordered packet normalization.
    pub directions: super::hawkes::packet::DirectionScore,
    pub packet_log_factorial: f64,
    pub packet_log_normalizer: f64,
    /// Completed intervals scored but left out of the recursive fit.
    pub declined_updates: u64,
    pub current_packet_size: u64,
    /// Endpoint and per-channel mark multiplicities for the open batch.
    #[serde(deserialize_with = "Option::deserialize")]
    pub batch_time: Option<f64>,
    pub batch_marks: Vec<Vec<(i64, u64)>>,
}
impl OnlineStats {
    /// Log-likelihood of the covered marked stream under the law.
    pub fn log_likelihood(&self) -> f64 {
        self.channels
            .iter()
            .map(|c| c.log_intensity + c.log_mark_probability - c.compensator)
            .sum::<f64>()
            + self.directions.log + self.packet_log_factorial - self.packet_log_normalizer - self.unordered_batch_log_factorial
    }
}

#[derive(Debug, Clone, Default)]
struct BaselineCache {
    features: Vec<f64>,
    channels: Vec<CachedBaseline>,
}

#[derive(Debug, Clone)]
struct CachedBaseline {
    cap: f64,
    weights: Vec<f64>,
    value: f64,
}

impl BaselineCache {
    fn evaluate(&mut self, law: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        // The first evaluation (or a schema change) uses the full validator.
        if self.channels.len() != law.channels.len() || self.features.len() != features.len() {
            let baseline = law.baseline(features)?;
            self.channels = law.channels.iter().zip(&baseline).map(|(channel, &value)| {
                CachedBaseline { cap: channel.cap, weights: channel.weights.clone(), value }
            }).collect();
            self.features = features.to_vec();
            return Ok(baseline);
        }
        if features.iter().any(|value| !value.is_finite())
            || law.channels.first().is_none_or(|channel| channel.weights.len() != features.len())
        {
            return Err("feature schema mismatch".into());
        }

        let changed = self.features != features;
        for (cache, channel) in self.channels.iter_mut().zip(&law.channels) {
            let new_parameters = cache.cap != channel.cap || cache.weights != channel.weights;
            let new_predictor = changed && channel.weights.iter()
                .zip(self.features.iter().zip(features))
                .any(|(&weight, (previous, next))| weight != 0.0 && previous != next);
            if new_parameters || new_predictor {
                let value = match channel.baseline(features) {
                    Ok(value) => value,
                    Err(reason) => {
                        self.channels.clear();
                        return Err(reason);
                    }
                };
                cache.value = value;
                cache.cap = channel.cap;
                cache.weights.clone_from(&channel.weights);
            }
        }
        if changed {
            self.features.copy_from_slice(features);
        }
        Ok(self.channels.iter().map(|channel| channel.value).collect())
    }
}

/// Incremental statistics, with an unfinished learning interval and a derived baseline cache.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnlineFilter {
    pub stats: OnlineStats,
    pending_learning: Option<LearningInterval>,
    #[serde(skip)]
    baseline: BaselineCache,
    #[serde(skip)]
    workspace: LearningWorkspace,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LearningInterval {
    end: f64,
    start_memory: Memory,
    features: Vec<f64>,
    counts: Vec<u64>,
    mark_counts: Vec<Vec<u64>>,
    quantities: Vec<Vec<i64>>,
}
impl OnlineFilter {
    /// Accumulate paired score information at the fixed batch parameters.
    pub fn freeze_parameters(&mut self) {
        self.stats.estimator.frozen=true;
    }

    /// Start a new prospective interval from sufficient state computed at
    /// the end of the observed warmup window.
    pub fn from_observed_state(
        parameters: &Parameters,
        clock: &str,
        memory: Memory,
        covariates: &[f64],
    ) -> Result<Self> {
        memory.validate(parameters)?;
        let mut features = Vec::with_capacity(covariates.len() + 1);
        features.push(1.0);
        features.extend_from_slice(covariates);
        parameters.baseline(&features)?;
        let mut filter = Self::new(parameters, clock)?;
        filter.stats.time = Some(memory.time);
        filter.stats.covered_intervals = 1;
        filter.stats.memory = Some(memory);
        filter.stats.features = features;
        filter.stats.at_initial_boundary = true;
        Ok(filter)
    }
    pub fn new(parameters: &Parameters, clock: &str) -> Result<Self> {
        let stability_weights = parameters.certified_weights(0.0, 10000)?;
        Ok(Self {
            stats: OnlineStats {
                version: ONLINE_STATS_VERSION,
                parameters_sha256: super::controller::fingerprint(parameters)?,
                clock: clock.into(),
                time: None,
                watermark: 0,
                exposure_seconds: 0.0,
                covered_intervals: 0,
                channels: vec![ChannelStats::default(); parameters.channels.len()],
                unsupported_events: 0,
                reordered: 0,
                memory: None,
                features: Vec::new(),
                left_rates: Vec::new(),
                at_initial_boundary: false,
                estimator: ProjectedNaturalGradient::new(parameters, stability_weights),
                unordered_batch_log_factorial: 0.0,
                directions: super::hawkes::packet::DirectionScore::new(parameters),
                packet_log_factorial: 0.,
                packet_log_normalizer: 0.,
                declined_updates: 0,
                current_packet_size: 0,
                batch_time: None,
                batch_marks: Vec::new(),
            },
            pending_learning: None,
            baseline: BaselineCache::default(),
            workspace: LearningWorkspace::default(),
        })
    }

    /// Covered exposure of the intervals already applied to the estimator.
    /// The latest reception time can still accumulate more observations.
    pub fn completed_learning_exposure(&self) -> Option<f64> {
        let estimator = &self.stats.estimator;
        if estimator.updates == 0 || self.stats.unsupported_events != 0 {
            return None;
        }
        let exposure = estimator.accepted_exposure;
        (exposure.is_finite() && exposure > 0.0).then_some(exposure)
    }
    /// Apply the completed interval to the estimator and `parameters`. The
    /// step runs on a staged copy of the estimator in reused storage; a
    /// declined proposal consumes its scored interval once. Invalid inputs
    /// leave the interval pending and return an error.
    pub fn finish_learning_interval(&mut self, parameters: &mut Parameters) -> Result<()> {
        if let Some(group) = &self.pending_learning {
            let estimator = &self.stats.estimator;
            let mut staged = match self.workspace.staged.take() {
                Some(mut staged) => {
                    staged.assign(estimator);
                    staged
                }
                None => estimator.clone(),
            };
            let dt = group.end - group.start_memory.time;
            // One observation per completed interval. The final feature
            // at this timestamp includes every same-time book update.
            let decay = (-estimator.forgetting.rate * dt).exp();
            let retained_seconds = parameters.book_exposure_seconds * decay;
            let seconds = retained_seconds + dt;
            if !(seconds.is_finite() && seconds > 0.) {
                return Err("invalid covered book exposure".into());
            }
            parameters.check_baseline_features(&group.features)?;
            staged.online_cross = std::mem::take(&mut self.stats.estimator.online_cross);
            let stepped = staged.step(
                parameters,
                &group.start_memory,
                &group.features,
                dt,
                &group.counts,
                &group.mark_counts,
                &group.quantities,
                &mut self.workspace.step,
            );
            match stepped {
                Ok(true) => self.workspace.staged = Some(std::mem::replace(&mut self.stats.estimator, staged)),
                Ok(false) => {
                    let retained = &mut self.stats.estimator;
                    // Observations remain valid even if the likelihood
                    // rejects the proposed coefficients or mark law.
                    std::mem::swap(&mut retained.information_factors,&mut staged.information_factors);
                    std::mem::swap(&mut retained.online_cross,&mut staged.online_cross);
                    retained.feature_scale.clone_from(&staged.feature_scale);
                    retained.observed_sizes.clone_from(&staged.observed_sizes);
                    retained.deferred_decay = staged.deferred_decay;
                    retained.forgetting.forward_log_likelihood = staged.forgetting.forward_log_likelihood;
                    retained.forgetting.forward_rate_score = staged.forgetting.forward_rate_score;
                    retained.forgetting.rate_information = staged.forgetting.rate_information;
                    self.workspace.staged = Some(staged);
                    self.stats.declined_updates = self.stats.declined_updates.saturating_add(1);
                }
                Err(reason) => {
                    self.stats.estimator.online_cross = std::mem::take(&mut staged.online_cross);
                    self.workspace.staged = Some(staged);
                    return Err(reason);
                }
            }
            if self.stats.estimator.frozen {
                self.workspace.interval = self.pending_learning.take();
                return Ok(());
            }
            if let (Some(&x), Some(&y)) = (group.features.last(),self.stats.features.last()) {
                parameters.imbalance_memory.observe(x,y,dt,retained_seconds,decay);
            }
            parameters.book_exposure_seconds = seconds;
            // The step freezes every left-limit baseline before either
            // acceptance or rejection. Do not evaluate the sigmoid twice.
            for (mean, point) in parameters.mean_baseline.iter_mut().zip(&self.workspace.step.endpoint) {
                *mean += (point.baseline - *mean) * (dt / seconds);
            }
            self.workspace.interval = self.pending_learning.take();
        }
        Ok(())
    }
    pub fn collect_learning_events(
        &mut self,
        parameters: &mut Parameters,
        time: f64,
        events: &[(usize, i64)],
    ) -> Result<()> {
        if !time.is_finite()
            || events
                .iter()
                .any(|&(i, lots)| lots <= 0 || parameters.channels.get(i).is_none_or(|channel|
                    !channel.marks.log_category_probability(&Mark { quantity: lots, offset: 0 }).is_finite()))
        {
            return Err("invalid online learning observation".into());
        }
        // The event's actual order is unknown after an observation-clock
        // regression. Finish the preceding valid interval and start a new
        // coverage segment instead of assigning the event a fabricated time.
        if self.stats.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.finish_learning_interval(parameters)?;
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
        }
        if self
            .pending_learning
            .as_ref()
            .is_some_and(|group| group.end < time)
        {
            self.finish_learning_interval(parameters)?;
        }
        if let Some(memory) = &self.stats.memory
            && time > memory.time
        {
            let channels = parameters.channels.len();
            self.pending_learning = Some(match self.workspace.interval.take() {
                Some(mut group) => {
                    group.end = time;
                    copy_memory(&mut group.start_memory, memory);
                    group.features.clone_from(&self.stats.features);
                    group.counts.clear();
                    group.counts.resize(channels, 0);
                    group.mark_counts.resize_with(channels, Vec::new);
                    for (counts, channel) in group.mark_counts.iter_mut().zip(&parameters.channels) {
                        counts.clear();
                        counts.resize(channel.marks.bins.len() + 1, 0);
                    }
                    group.quantities.clear();
                    group.quantities.resize_with(channels, Vec::new);
                    group
                }
                None => LearningInterval {
                    end: time,
                    start_memory: memory.clone(),
                    features: self.stats.features.clone(),
                    counts: vec![0; channels],
                    mark_counts: parameters.channels.iter()
                        .map(|channel| vec![0; channel.marks.bins.len() + 1])
                        .collect(),
                    quantities: vec![Vec::new(); channels],
                },
            });
        }
        if let Some(group) = &mut self.pending_learning {
            for &(channel, lots) in events {
                let count = group
                    .counts
                    .get_mut(channel)
                    .ok_or("learning channel mismatch")?;
                *count = count.checked_add(1).ok_or("learning count overflow")?;
                let marks = &parameters.channels[channel].marks;
                group.quantities[channel].push(lots);
                let category = marks.bin_index(0, lots);
                if let Some(category) = category {
                    let count = group.mark_counts[channel]
                        .get_mut(category)
                        .ok_or("learning mark category mismatch")?;
                    *count = count.checked_add(1).ok_or("learning mark count overflow")?;
                } else if lots >= marks.tail_start && marks.tail_offset == 0 {
                    let count = group.mark_counts[channel]
                        .last_mut()
                        .ok_or("learning mark tail category missing")?;
                    *count = count.checked_add(1).ok_or("learning mark count overflow")?;
                }
            }
        }
        Ok(())
    }
    /// Ends the covered interval: what follows a stream interruption is not
    /// silence, and the excitation before it is not known to still hold.
    pub fn interrupt(&mut self) {
        // Normal stream breaks finish the preceding interval first.
        // An externally interrupted, unfinished packet cannot cross a gap.
        if let Some(group) = self.pending_learning.take() {
            self.workspace.interval = Some(group);
            self.stats.declined_updates = self.stats.declined_updates.saturating_add(1);
        }
        self.stats.memory = None;
        self.stats.at_initial_boundary = false;
        self.stats.features.clear();
        self.stats.left_rates.clear();
        self.stats.current_packet_size = 0;
        self.stats.batch_time = None;
        for marks in &mut self.stats.batch_marks { marks.clear(); }
    }
    /// One observation of the stream at model time `time`: the events at
    /// that instant as (channel, quantity in lots), and the baseline
    /// covariates if this observation carries them (they hold from after
    /// its events until the next ones). `watermark` is the journal record
    /// the observation came from.
    pub fn observe(
        &mut self,
        parameters: &Parameters,
        time: f64,
        events: &[(usize, i64)],
        covariates: Option<&[f64]>,
        watermark: u64,
    ) -> Result<()> {
        if !time.is_finite() {
            return Err("online statistics: observation time is not finite".into());
        }
        if events
            .iter()
            .any(|&(channel, lots)| channel >= self.stats.channels.len() || lots <= 0)
        {
            return Err("online statistics: invalid event channel or quantity".into());
        }
        if let Some(values) = covariates
            && (values.len() + 1
                != parameters
                    .channels
                    .first()
                    .ok_or("online statistics: missing channels")?
                    .weights
                    .len()
                || values.iter().any(|v| !v.is_finite()))
        {
            return Err("online statistics: invalid baseline covariates".into());
        }
        if self.stats.memory.as_ref().is_some_and(|memory| time < memory.time) {
            self.interrupt();
            self.stats.reordered = self.stats.reordered.saturating_add(1);
        }
        self.stats.watermark = self.stats.watermark.max(watermark);
        if self.stats.features.is_empty() {
            // Not covered yet: the baseline needs its covariates.
            if let Some(values) = covariates {
                let mut features = Vec::with_capacity(1 + values.len());
                features.push(1.0);
                features.extend_from_slice(values);
                // The law decides whether these are its covariates.
                self.baseline.evaluate(parameters, &features)?;
                let mut memory = Memory::empty(parameters, time)?;
                for &(channel, quantity) in events {
                    memory.excite(
                        parameters,
                        channel,
                        &Mark {
                            quantity,
                            offset: 0,
                        },
                    )?;
                }
                self.stats.features = features;
                self.stats.memory = Some(memory);
                self.stats.at_initial_boundary = true;
                self.stats.covered_intervals += 1;
                self.stats.time = Some(time);
            }
            return Ok(());
        }
        let memory = self.stats
            .memory
            .as_mut()
            .ok_or("online statistics: covered interval without memory")?;
        if time > memory.time {
            let mut compensators = self.baseline.evaluate(parameters, &self.stats.features)?;
            let elapsed = time - memory.time;
            self.stats.left_rates.clone_from(&compensators);
            memory.compensate_and_advance(parameters, time, &mut compensators)?;
            for (rate, row) in self.stats.left_rates.iter_mut().zip(&parameters.excitation) {
                *rate = memory.integrate_excitation(row, |_| 1., *rate);
            }
            for (channel, increment) in self.stats.channels.iter_mut().zip(compensators) {
                channel.compensator += increment;
            }
            self.stats.exposure_seconds += elapsed;
            self.stats.at_initial_boundary = false;
            self.stats.time = Some(time);
            self.stats.current_packet_size = 0;
            self.stats.batch_time = None;
            for marks in &mut self.stats.batch_marks { marks.clear(); }
        }
        if !events.is_empty() {
            for (channel, quantity) in events {
                if self.stats.at_initial_boundary {
                    break;
                }
                match self.stats.left_rates.get(*channel) {
                    Some(rate) if rate.is_finite() && *rate > 0.0 => {
                        let mark_log_probability = parameters.channels[*channel]
                            .marks
                            .log_category_probability(&Mark { quantity: *quantity, offset: 0 });
                        if mark_log_probability.is_finite() {
                            self.stats.current_packet_size = self.stats.current_packet_size.checked_add(1)
                                .ok_or("packet size overflow")?;
                            if self.stats.current_packet_size > 1 {
                                let total = self.stats.left_rates.iter().sum::<f64>();
                                if !total.is_finite() || total <= 0. { return Err("invalid packet intensity".into()); }
                                self.stats.directions.extend(self.stats.current_packet_size, *channel,
                                    &self.stats.batch_marks, &self.stats.left_rates, total)?;
                                self.stats.packet_log_normalizer += total.ln();
                                self.stats.packet_log_factorial += (self.stats.current_packet_size as f64).ln();
                            }
                            self.stats.channels[*channel].events = self.stats.channels[*channel].events.checked_add(1)
                                .ok_or("channel event count overflow")?;
                            self.stats.channels[*channel].log_intensity += rate.ln();
                            self.stats.channels[*channel].log_mark_probability += mark_log_probability;
                            if self.stats.batch_time != Some(time) {
                                self.stats.batch_time = Some(time);
                                self.stats.batch_marks.resize_with(self.stats.channels.len(), Vec::new);
                            }
                            let marks = self.stats.batch_marks
                                .get_mut(*channel)
                                .ok_or("online statistics: batch channel mismatch")?;
                            let count = if let Some((_, count)) = marks.iter_mut()
                                .find(|(observed, _)| *observed == *quantity)
                            {
                                *count = count.checked_add(1)
                                    .ok_or("online statistics: batch multiplicity overflow")?;
                                *count
                            } else {
                                marks.push((*quantity, 1));
                                1
                            };
                            if count > 1 {
                                self.stats.unordered_batch_log_factorial += (count as f64).ln();
                            }
                        } else {
                            self.stats.unsupported_events = self.stats.unsupported_events.saturating_add(1);
                        }
                    }
                    Some(_) => self.stats.unsupported_events += 1,
                    None => return Err("online statistics: unknown event channel".into()),
                }
            }
            for (channel, quantity) in events {
                memory.excite(
                    parameters,
                    *channel,
                    &Mark {
                        quantity: *quantity,
                        offset: 0,
                    },
                )?;
            }
        }
        if let Some(values) = covariates {
            self.stats.features[1..].copy_from_slice(values);
        }
        Ok(())
    }
}

#[test]
fn covered_silence_supplies_information_and_raw_forward_score() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let dt = 1_000.;
    assert!(fit.step(&mut p, &memory, &[1.,0.], dt, &[0,0],
        &[vec![0,0],vec![0,0]], &[vec![],vec![]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(fit.forgetting.forward_log_likelihood, -4. * dt);
    assert_eq!(fit.online_cross[0][0],dt*dt);
    for ch in &p.channels {
        // A single measured score −dt has information dt².
        assert!((ch.weights[0] + 1. / dt).abs() < 1e-12);
    }
}

#[test]
fn saturated_endpoint_retains_slope_and_incumbent_score() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.channels[0].weights[0] = 40.;
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let mut workspace = StepWorkspace::default();
    fit.step(&mut p, &memory, &[1., 0.], 1., &[0, 0],
        &[vec![0, 0], vec![0, 0]], &[vec![],vec![]], &mut workspace).unwrap();
    let point = workspace.endpoint[0];
    assert_eq!(point.baseline, 4.);
    assert_eq!(point.slope, 4. * (-40_f64).exp());
    assert_eq!(fit.forgetting.forward_log_likelihood, -6.);
}

#[test]
fn silent_channel_retains_the_conditional_law_after_survival_underflows() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    let original = p.channels[0].marks.clone();
    fit.forgetting.rate = 1.;
    assert!(fit.step(&mut p, &memory, &[1.,0.], 1000., &[0,0],
        &[vec![0,0],vec![0,0]], &[vec![],vec![]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(p.channels[0].marks, original);
    assert_eq!(fit.mark_clocks[0], [1000.,1000.]);
}

#[test]
fn packet_growth_keeps_a_feasible_search_origin() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.excitation[0][0][0] = 0.45;
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0., 10000).unwrap());
    let memory = Memory::empty(&p, 0.).unwrap();
    assert!(fit.step(&mut p, &memory, &[1.,0.], 0.01, &[2,2],
        &[vec![1,1],vec![1,1]], &[vec![1,4],vec![1,4]], &mut StepWorkspace::default()).unwrap());
    assert_eq!(p.packet_sizes, vec![(2,1),(4,1)]);
    p.validate(0., 10000).unwrap();
}

// Rank revealing QR of Rᵀ by pivoted reorthogonalization. With Q spanning
// row(R), factor RQ directly, never form normal equations for the solve.
pub(crate) struct Identified {
    q: Vec<Vec<f64>>,
    triangle: Vec<f64>,
}
impl Identified {
    pub(crate) fn new(r:&[f64], n:usize)->Self {
        let width=n;
        if width==0 {return Self{q:vec![],triangle:vec![]};}
        let mut rows:Vec<_>=r.chunks_exact(width)
            .filter(|row|row.iter().any(|&x|x!=0.)).map(<[f64]>::to_vec).collect();
        // Scale before squaring so extreme finite columns retain their rank.
        let norm=|v:&[f64]| {
            let scale=v.iter().fold(0f64,|a,b|a.max(b.abs()));
            if scale==0. {0.} else {scale*v.iter().map(|x|(x/scale).powi(2)).sum::<f64>().sqrt()}
        };
        let tolerance = f64::EPSILON * n as f64 * rows.iter().map(|v|norm(v)).fold(0.,f64::max);
        let mut q = vec![];
        while let Some((i,len)) = rows.iter().enumerate().map(|(i,v)|(i,norm(v)))
            .max_by(|a,b|a.1.total_cmp(&b.1)) {
            if len <= tolerance { break; }
            let mut basis = rows.swap_remove(i);
            for x in &mut basis { *x /= len; }
            for v in &mut rows {
                for _ in 0..2 {
                    let alpha = Self::dot(v,&basis);
                    for (x,b) in v.iter_mut().zip(&basis) { *x -= alpha*b; }
                }
            }
            q.push(basis);
        }
        let mut triangle = vec![0.;q.len()*q.len()];
        let mut row = vec![0.;q.len()];
        for v in r.chunks_exact(width) {
            for (out,b) in row.iter_mut().zip(&q) { *out = Self::dot(b,v); }
            ProjectedNaturalGradient::rank_one(&mut triangle,&mut row);
        }
        Self {q,triangle}
    }
    pub(super) fn rank(&self) -> usize { self.q.len() }
    fn dot(x:&[f64],y:&[f64])->f64 { x.iter().zip(y).map(|(a,b)|a*b).sum() }
    pub(crate) fn reject(&self,b:&[f64])->Vec<f64>{
        let mut residual = b.to_vec();
        for q in &self.q {
            let alpha = Self::dot(q,b);
            for (v,x) in residual.iter_mut().zip(q) { *v -= alpha*x; }
        }
        residual
    }
    pub(crate) fn apply(&self,b:&mut[f64])->Result<f64>{
        let mut coords:Vec<_> = self.q.iter().map(|q|Self::dot(q,b)).collect();
        let metric = ProjectedNaturalGradient::solve_validated(&self.triangle,&mut coords)?;
        b.fill(0.);
        for (q,alpha) in self.q.iter().zip(coords) {
            for (v,x) in b.iter_mut().zip(q) { *v += alpha*x; }
        }
        Ok(metric)
    }
    fn solve(&self,b:&mut[f64])->Result<(f64,f64)> {
        let residual = self.reject(b);
        Ok((self.apply(b)?,Self::dot(&residual,&residual)))
    }
}

#[test]
fn singular_score_preserves_unobserved_coordinates() {
    let mut x = [4.,0.];
    let (metric,null) = ProjectedNaturalGradient::solve_identified(&[1.,1.,0.,0.],&mut x).unwrap();
    assert!((metric-4.).abs()<1e-12 && (null-8.).abs()<1e-12);
    assert!(x.iter().all(|a|(a-1.).abs()<1e-12));
    assert_eq!(ProjectedNaturalGradient::solve_identified(&[0.;4],&mut x).unwrap().0,0.);
    assert_eq!(x,[0.,0.]);
}

#[test]
fn sandwich_discounts_diagonal_and_cross_scores_twice() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0.,10000).unwrap());
    let memory = Memory::empty(&p,0.).unwrap();
    let mut work = StepWorkspace::default();
    let dt = 1000.;
    assert!(fit.step(&mut p,&memory,&[1.,1.],dt,&[0,0],&[vec![0,0],vec![0,0]],
        &[vec![],vec![]],&mut work).unwrap());
    assert_eq!(fit.online_cross.len(),3);
    fit.forgetting.rate = 2_f64.ln()/dt;
    assert!(fit.step(&mut p,&memory,&[1.,0.],dt,&[0,0],&[vec![0,0],vec![0,0]],
        &[vec![],vec![]],&mut work).unwrap());
    // Second covariate is absent at t2, so the t1 score product survives
    // with weight 1/4 in every block, while the metric retains weight 1/2.
    for b in &fit.online_cross {
        assert!((b[1]-dt*dt/4.).abs() < 1e-8);
    }
    for r in &fit.information_factors {
        assert!((r[0]*r[1]-dt*dt/2.).abs() < 1e-8);
    }
}

#[test]
fn constrained_singular_projection_moves_the_free_intercept() {
    assert_eq!(ProjectedNaturalGradient::project(&[1.,1.,0.,0.],1,&[1.,-2.]).unwrap(),[-1.,0.]);
}

#[test]
fn zero_score_rows_still_discount_paired_covariance() {
    let p = crate::joint::response::conditional_flow_tests::parameters();
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0.,10000).unwrap());
    let n = ProjectedNaturalGradient::dimensions(&p).next().unwrap();
    let mut scores = vec![vec![0.;n];2];
    scores[0][1] = 2.;
    scores[1][0] = -1.;
    fit.commit_scores(&scores, 1.);
    let zero = vec![vec![0.;n];2];
    fit.commit_scores(&zero,1.);
    assert_eq!(fit.online_cross[1][1], -2.);
    fit.commit_scores(&zero,0.5);
    assert_eq!(fit.online_cross[1][1], -0.5);
}

#[test]
fn weak_packet_step_is_equivariant_and_bounded() {
    // A tiny silent exposure has rank one and inverse-score magnitude ~1/dt.
    let predict = |unit:f64| {
        let mut p = crate::joint::response::conditional_flow_tests::parameters();
        let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0.,10000).unwrap());
        let memory = Memory::empty(&p,0.).unwrap();
        fit.step(&mut p,&memory,&[1.,unit],1e-12,&[0,0],&[vec![0,0],vec![0,0]],
            &[vec![],vec![]],&mut StepWorkspace::default()).unwrap();
        let w=&p.channels[0].weights;
        w[0]+unit*w[1]
    };
    let eta=predict(1.);
    assert!(eta<0. && eta>=-1.);
    for unit in [1e-6,1e6] {
        assert!((eta-predict(unit)).abs()<1e-12);
    }
}

#[test]
fn tiny_positive_rate_scores_before_inverting_it() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    p.channels[0].weights[0]=-720.;
    let mut fit = ProjectedNaturalGradient::new(&p, p.certified_weights(0.,10000).unwrap());
    let memory = Memory::empty(&p,0.).unwrap();
    fit.step(&mut p,&memory,&[1.,0.],0.1,&[1,0],&[vec![1,0],vec![0,0]],
        &[vec![1],vec![]],&mut StepWorkspace::default()).unwrap();
    assert!(fit.forgetting.forward_log_likelihood.is_finite());
    assert!(fit.online_cross[0][0].is_finite());
}

#[test]
fn frozen_packets_move_memory_and_information_without_reestimating_the_seed() {
    let mut p = crate::joint::response::conditional_flow_tests::parameters();
    let seed = super::controller::fingerprint(&p).unwrap();
    let mut filter = OnlineFilter::new(&p, "receipt").unwrap();
    filter.freeze_parameters();
    filter.observe(&p, 0., &[], Some(&[0.]), 1).unwrap();
    for i in 1..=3 {
        let now = i as f64;
        let events = [(0,1), (1,4)];
        filter.collect_learning_events(&mut p, now, &events).unwrap();
        filter.observe(&p, now, &events, Some(&[0.25]), i+1).unwrap();
        filter.finish_learning_interval(&mut p).unwrap();
        assert_eq!(super::controller::fingerprint(&p).unwrap(), seed);
        assert_eq!(filter.stats.estimator.updates, i);
        assert_eq!(filter.completed_learning_exposure(), Some(now));
        let memory = filter.stats.memory.as_ref().unwrap();
        assert_eq!(memory.time, now);
        assert!(memory.h.iter().flatten().any(|&h| h > 0.));
        assert!(filter.stats.estimator.information_factors.iter().flatten().any(|&x| x != 0.));
    }
}

#[test]
fn constrained_columns_handle_extreme_units_and_zero_information() {
    for v in [1e-250,1e250] {
        assert_eq!(ProjectedNaturalGradient::project(&[v,v,0.,0.],1,&[1.,-2.]).unwrap(),[-1.,0.]);
    }
    assert_eq!(ProjectedNaturalGradient::project(&[0.;4],0,&[-1.,2.]).unwrap(),[0.,2.]);
}

#[test]
fn correlated_held_block_needs_simultaneous_release() {
    // At the clipped origin the three multipliers are (3,-2,-2).
    // Solving either released coordinate alone leaves the peer violated.
    let r=[1.,-1.,-1., 0.,1.,0., 0.,0.,1.];
    let x=ProjectedNaturalGradient::project(&r,0,&[-5.,-1.,-1.]).unwrap();
    assert_eq!(x[0],0.);
    for a in &x[1..] { assert!((a-2./3.).abs() <= 8.*f64::EPSILON); }
}

#[test]
fn fisher_block_kkt_for_mixed_sign_couplings() {
    for a in -3..=3 {
        for b in -3..=3 {
            for c in -3..=3 {
                let r=[1.,a as f64,b as f64,0.,1.,c as f64,0.,0.,1.];
                for y in [[-3.,-2.,-1.],[1.,-2.,-3.],[-1.,2.,-1.],[-2.,-1.,1.]] {
                    let x=ProjectedNaturalGradient::project(&r,0,&y).unwrap();
                    let residual:Vec<f64>=r.chunks_exact(3).map(|row|
                        (0..3).map(|j| row[j]*(x[j]-y[j])).sum()).collect();
                    for j in 0..3 {
                        let g:f64=(0..3).map(|i| r[3*i+j]*residual[i]).sum();
                        assert!(x[j]>=0. && g>=-1e-10 && (x[j]*g).abs()<1e-10,
                            "R={r:?}, y={y:?}, x={x:?}, gradient[{j}]={g}");
                    }
                }
            }
        }
    }
}

#[test]
fn target_groups_keep_shared_pressure_and_zero_information_unknown() {
    // X'X = [[1,1],[1,2]], optimum (1,1); dropping the coupling gives (2,1.5).
    let solve=|groups:&[Vec<usize>]|ProjectedNaturalGradient::bounded(
        &[1.,1.,0.,1.],&[2.,3.],&[0.;2],groups).unwrap();
    let split=solve(&[vec![0],vec![1]]);
    let joined=solve(&[vec![0,1]]);
    for i in 0..2 {
        assert!((split[i]-1.).abs()<1e-12);
        assert_eq!(split[i],joined[i]);
    }
    assert!(ProjectedNaturalGradient::bounded(&[0.],&[1.],&[0.],&[vec![0]]).is_err());
}

#[test]
fn weak_shared_mode_returns_feasible_joint_ascent() {
    let e=f64::EPSILON.sqrt();
    let r=[1.,1.,1., 0.,e,0., 0.,0.,e];
    let score=[1.,1.+e,1.-e];
    let x=ProjectedNaturalGradient::bounded(&r,&score,&[0.,-1.,-1.],
        &[vec![0],vec![1],vec![2]]).unwrap();
    assert!(x[0]>=0. && x[1]>=-1. && x[2]>=-1.);
    let gain=score.iter().zip(&x).map(|(a,b)|a*b).sum::<f64>();
    let cost=r.chunks_exact(3).map(|row|row.iter().zip(&x).map(|(a,b)|a*b).sum::<f64>().powi(2)).sum::<f64>();
    assert!(2.*gain>cost);
}


#[test]
fn interleaved_independent_rows_preserve_joint_column_support() {
    let r=[1.,0.,1.,0., 0.,2.,0.,0., 0.,0.,1.,0., 0.,0.,0.,0.];
    let x=ProjectedNaturalGradient::bounded(&r,&[2.,-4.,3.,0.],&[0.,-0.5,0.,0.],
        &[vec![0,1],vec![2,3]]).unwrap();
    for (a,b) in x.iter().zip([1.,-0.5,1.,0.]) {assert!((a-b).abs()<1e-12);}
    assert!(ProjectedNaturalGradient::bounded(&r,&[0.;4],&[0.;4],&[vec![0,1,1,2,3]]).is_err());
}

#[test]
fn disjoint_runs_in_one_fisher_row_still_share_curvature() {
    // R x = (4,2,3). Splitting the two nonzero runs as independent
    // observations would incorrectly give x0=4 and x2=3.5.
    let x = ProjectedNaturalGradient::bounded(
        &[1.,0.,1., 0.,1.,0., 0.,0.,1.], &[4.,2.,7.], &[0.;3],
        &[vec![0],vec![1],vec![2]],
    ).unwrap();
    for (actual,want) in x.iter().zip([1.,2.,3.]) {
        assert!((actual-want).abs() < 1e-12);
    }
}

#[test]
fn coupled_fisher_known_solution() {
    // Observed three-level fit dimension. Synthetic triangular square root,
    // known unconstrained optimum; this is not a production fit timer.
    let n=722;
    let mut r=vec![0.;n*n];
    let mut score=vec![0.;n];
    let mut goal=vec![0.;n];
    for (i,x) in goal.iter_mut().enumerate(){*x=1.+(i%3) as f64;}
    for (i,row) in r.chunks_mut(n).enumerate(){
        row[i]=1.;
        for j in i+1..n {row[j]=1./(1+j-i) as f64;}
        let v:f64=row.iter().zip(&goal).map(|(a,b)|a*b).sum();
        for (a,b) in score.iter_mut().zip(row){*a+=v* *b;}
    }
    let now=std::time::Instant::now();
    let x=ProjectedNaturalGradient::bounded(&r,&score,&vec![0.;n],&[(0..n).collect()]).unwrap();
    eprintln!("coupled solve {:?}",now.elapsed());
    assert!(x.iter().zip(goal).all(|(a,b)|(a-b).abs()<1e-8));
}

#[test]
fn interleaved_independent_fisher_components_share_no_rows() {
    // Components {0,2} and {1,3}. Neither component occupies a single slice.
    let r=[1.,0.,1.,0., 0.,1.,0.,-1., 0.,0.,1.,0., 0.,0.,0.,1.];
    let x=ProjectedNaturalGradient::bounded(&r,&[4.,-2.,7.,6.],&[0.;4],
        &[vec![0,1],vec![2,3]]).unwrap();
    for (v,expected) in x.iter().zip([1.,2.,3.,4.]) {
        assert!((v-expected).abs()<1e-12);
    }
}
