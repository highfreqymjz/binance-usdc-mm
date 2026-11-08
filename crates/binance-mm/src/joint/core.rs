//! Version-pinned algorithm cycle: joint queue prior -> available observations
//! -> independently confirmed filtering -> common-horizon MPC -> proposal.
//! Facts/account authorization and actual network execution stay in the writer.
use super::{
    adaptive::{self, AdaptiveProposal, Settings},
    artifact::Artifact,
    compute::Work,
    inference::{Belief, Observation},
    mpc::Request,
    queue_filter::{self, AdaptiveFilter, Prior, Update},
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::time::Duration;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Resume {
    pub artifact_hash: String,
    pub belief: Box<Belief>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cycle {
    pub artifact: Artifact,
    pub queue_prior: Vec<Prior>,
    #[serde(default)]
    pub resume: Option<Resume>,
    pub observations: Vec<Observation>,
    pub filter: AdaptiveFilter,
    pub control: Request,
    pub horizon: Settings,
    pub maximum_operations: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Output {
    pub artifact_hash: String,
    pub belief: Belief,
    pub updates: Vec<Update>,
    pub proposal: Option<AdaptiveProposal>,
    pub model_proposal_available: bool,
    pub reason: String,
}
impl Cycle {
    pub fn run(self) -> Result<Output> {
        let work = Work::new(
            Some(Duration::from_millis(self.control.deadline_millis)),
            self.maximum_operations,
        )?;
        work.run(||{
            self.artifact.verify()?;
            if self.artifact.version!=self.control.dependencies.model||self.artifact.evidence.rules_version!=self.control.dependencies.rules
                ||self.artifact.symbol!=self.control.domain.rules.symbol{return Err("core cycle artifact/rule/instrument version mismatch".into());}
            let model=&self.artifact.model;let budget=&self.artifact.budget;
            let mut belief=if let Some(resume)=self.resume {
                if !self.queue_prior.is_empty()||resume.artifact_hash!=self.artifact.content_sha256{return Err("resumed belief artifact differs or bootstrap prior is ambiguous".into());}
                resume.belief.validate(model,budget)?;*resume.belief
            }else{queue_filter::initialize(model,&self.queue_prior,budget)?};
            if self.artifact.evidence.validation_end>belief.available_at{return Err("artifact contains evidence unavailable at decision origin".into());}
            let mut updates=Vec::new();
            for observation in &self.observations {
                super::compute::checkpoint()?;
                let update=self.filter.update(&mut belief,model,observation,budget)?;let accepted=update.accepted;updates.push(update);
                if !accepted{return Ok(Output{artifact_hash:self.artifact.content_sha256.clone(),belief,updates,proposal:None,model_proposal_available:false,reason:"joint observation precision/support inadequate; no new-risk proposal".into()});}
            }
            belief.validate(model,budget)?;
            let order_cap=self.control.domain.slots.iter().map(|s|s.maximum_lots).max().unwrap_or(0);
            self.artifact.check_support(&belief,order_cap,self.control.simulation.initial_inventory)?;
            if self.control.simulation.initial_delivered.time>belief.available_at{return Err("control facts are from the future".into());}
            let mut control=self.control.clone();let s=&self.artifact.support;
            control.simulation.support=Some(super::control::ForecastSupport{minimum_spread_ticks:s.minimum_spread_ticks,maximum_spread_ticks:s.maximum_spread_ticks,maximum_order_lots:s.maximum_order_lots,maximum_inventory_lots:s.maximum_inventory_lots,minimum_reference:s.minimum_reference,maximum_reference:s.maximum_reference});
            let proposal=adaptive::solve(model,&belief,&control,&self.horizon,budget)?;
            proposal.proposal.check_versions(&self.control.dependencies,belief.available_at)?;
            Ok(Output{artifact_hash:self.artifact.content_sha256.clone(),belief,updates,proposal:Some(proposal),model_proposal_available:true,reason:"complete model proposal; independent execution safety recertification still required".into()})
        })
    }
}
