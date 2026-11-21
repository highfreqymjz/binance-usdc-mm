//! Diagnostic coverage of a frozen decision horizon. Dispatch denominators are
//! commands. Maturity, partial execution and first intervention count proposals.
use super::*;
use mm_core::joint::market::OrderKey;

pub(super) const LEGACY: &str = "mm-action-evidence-v8";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Key {
    pub contract_sha256: String,
    pub source_artifact_sha256: String,
    pub mode: usize,
    pub action_id: String,
    pub template_sha256: String,
    pub support_sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Intervention {
    pub order: OrderKey,
    pub post_command_id: u64,
    pub command_id: u64,
    pub wal_sequence: u64,
    pub attempt_ns: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionScope {
    pub key: Key,
    pub proposal_sha256: String,
    pub command_ids: Vec<u64>,
    pub first_active_censor: Option<Intervention>,
}

impl DecisionScope {
    pub(super) fn from_episode(e: &Episode) -> Self {
        Self {
            key: Key {
                contract_sha256: e.contract_sha256.clone(),
                source_artifact_sha256: e.source_artifact_sha256.clone(),
                mode: e.mode,
                action_id: e.action_id.clone(),
                template_sha256: e.template_sha256.clone(),
                support_sha256: e.support_sha256.clone(),
            },
            proposal_sha256: e.frozen_proposal_sha256.clone(),
            command_ids: e.command_ids.clone(),
            first_active_censor: None,
        }
    }
    fn from_mature(e: &Observation) -> Self {
        Self {
            key: Key {
                contract_sha256: e.contract_sha256.clone(),
                source_artifact_sha256: e.source_artifact_sha256.clone(),
                mode: e.mode,
                action_id: e.action_id.clone(),
                template_sha256: e.template_sha256.clone(),
                support_sha256: e.support_sha256.clone(),
            },
            proposal_sha256: e.frozen_proposal_sha256.clone(),
            command_ids: e.command_ids.clone(),
            first_active_censor: None,
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    pub decisions: u64,
    pub attempted_commands: u64,
    pub confirmed_unsent_commands: u64,
    pub dispatch_censored_commands: u64,
    pub mature_decisions: u64,
    pub mature_fill_decisions: u64,
    /// At least one private notification booked on the original known exposure.
    pub direct_mature_fill_decisions: u64,
    /// A private booked Fill left its order partially filled at the time of
    /// booking. A later completion does not erase this fact.
    pub mature_partial_fill_decisions: u64,
    pub booked_fill_quantity_atoms_at_maturity: i64,
    /// None for v8 which did not record the intervening command boundary.
    pub actively_censored_decisions: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FillSupport {
    OwnSample,
    ExtrapolationRequired,
    Unidentified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    pub key: Key,
    pub counts: Counts,
    pub mature_fill_support: FillSupport,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    pub format: String,
    pub wal_sha256: String,
    pub last_wal_sequence: u64,
    pub maturity_ns: u64,
    pub unscoped_dispatch_commands: u64,
    pub groups: Vec<Group>,
}

impl Key {
    fn family(&self) -> (&str, &str, usize, &str, &str) {
        (
            &self.contract_sha256,
            &self.source_artifact_sha256,
            self.mode,
            &self.action_id,
            &self.template_sha256,
        )
    }
}
impl Report {
    /// Only compare like horizons and the same contract, model and action.
    /// ExtrapolationRequired supplies no counterfactual label or estimate.
    pub fn mature_fill_support(&self, key: &Key, maturity_ns: u64) -> FillSupport {
        if maturity_ns != self.maturity_ns {
            return FillSupport::Unidentified;
        }
        if let Ok(i) = self.groups.binary_search_by(|g| g.key.cmp(key)) {
            return self.groups[i].mature_fill_support;
        }
        if self
            .groups
            .iter()
            .any(|g| g.key.family() == key.family() && g.counts.direct_mature_fill_decisions > 0)
        {
            FillSupport::ExtrapolationRequired
        } else {
            FillSupport::Unidentified
        }
    }
}

/// Verify the serialized summary against the command and maturity records.
pub fn from_frozen(dataset: &Dataset) -> Result<Report> {
    validated_groups(dataset)?;
    checked(dataset)
}

pub(super) fn checked(dataset: &Dataset) -> Result<Report> {
    let report = derive(dataset)?;
    if dataset.format == FORMAT && dataset.p2_evidence.as_ref() != Some(&report) {
        return Err("frozen P2 summary differs from its evidence rows".into());
    }
    Ok(report)
}

pub(super) fn derive(dataset: &Dataset) -> Result<Report> {
    let legacy = dataset.format == LEGACY;
    if legacy == dataset.decision_scopes.is_some() || legacy && dataset.p2_evidence.is_some() {
        return Err("incompatible P2 evidence schema".into());
    }
    let mature: BTreeMap<_, _> = dataset
        .observations
        .iter()
        .map(|row| (row.proposal_wal_sequence, row))
        .collect();
    if mature.len() != dataset.observations.len() {
        return Err("duplicate P2 maturity boundary".into());
    }
    let fallback;
    let scopes = if let Some(scopes) = &dataset.decision_scopes {
        scopes
    } else {
        fallback = mature
            .iter()
            .map(|(&seq, row)| (seq, DecisionScope::from_mature(row)))
            .collect();
        &fallback
    };
    let dispatch: BTreeMap<_, _> = dataset
        .dispatch
        .iter()
        .map(|d| ((d.decision.wal_sequence, d.command.id), d))
        .collect();
    let mut groups = BTreeMap::<Key, Counts>::new();
    let mut scoped = 0;
    for (&seq, scope) in scopes {
        let counts = groups.entry(scope.key.clone()).or_default();
        counts.decisions += 1;
        if scope.command_ids.is_empty()
            || scope.command_ids.iter().collect::<BTreeSet<_>>().len() != scope.command_ids.len()
            || scope.key.action_id.is_empty()
            || [
                &scope.key.contract_sha256,
                &scope.key.source_artifact_sha256,
                &scope.key.template_sha256,
                &scope.key.support_sha256,
            ]
            .iter()
            .any(|s| mm_core::journal::parse_hex(s).is_none())
        {
            return Err("invalid P2 action identity".into());
        }
        for id in &scope.command_ids {
            let d = dispatch
                .get(&(seq, *id))
                .ok_or("P2 command lacks dispatch endpoint")?;
            if d.proposal_sha256 != scope.proposal_sha256
                || d.artifact_sha256 != scope.key.source_artifact_sha256
            {
                return Err("P2 command belongs to another proposal".into());
            }
            scoped += 1;
            use dispatch::Outcome::*;
            match d.outcome {
                DurableAttempt => counts.attempted_commands += 1,
                ExpiredUnsent | WithdrawnUnsent | AbandonedUnsent => {
                    counts.confirmed_unsent_commands += 1
                }
                CensoredAtClockBoundary | CensoredAtWalCut | CensoredIntentRemoved => {
                    counts.dispatch_censored_commands += 1
                }
            }
        }
        if !legacy {
            counts.actively_censored_decisions.get_or_insert(0);
        }
        if let Some(c) = &scope.first_active_censor {
            let post = dispatch
                .get(&(seq, c.post_command_id))
                .ok_or("active censor lacks original Post")?;
            if !scope.command_ids.contains(&c.post_command_id)
                || post.outcome != dispatch::Outcome::DurableAttempt
                || !matches!(&post.command.action,Action::Post {key,..} if key == &c.order)
                || scope.command_ids.contains(&c.command_id)
                || c.wal_sequence <= post.endpoint.wal_sequence
                || c.wal_sequence > dataset.last_wal_sequence
                || c.attempt_ns < post.endpoint.clock_ns
            {
                return Err("invalid active censor boundary".into());
            }
            *counts.actively_censored_decisions.get_or_insert(0) += 1;
        }
        if let Some(row) = mature.get(&seq) {
            let d = DecisionScope::from_mature(row);
            if d.key != scope.key
                || d.proposal_sha256 != scope.proposal_sha256
                || d.command_ids != scope.command_ids
                || scope
                    .first_active_censor
                    .as_ref()
                    .is_some_and(|c| c.attempt_ns > row.mature_ns)
                || row.partial_fill && row.fills.is_empty()
            {
                return Err("P2 maturity differs from frozen decision".into());
            }
            let mut direct = false;
            for fill in &row.fills {
                let notified = fill.source.as_deref().and_then(private_fill_source)
                    == Some(PrivateFillSource::Notification);
                let known = match (&fill.booking, legacy) {
                    (None, true) => !row.unknown_interval,
                    (Some(b), false) => {
                        let post = dispatch
                            .get(&(seq, b.post_command_id))
                            .ok_or("booked Fill lacks original Post")?;
                        if !matches!(&post.command.action, Action::Post {key,..} if key.id == b.order_id)
                            || !row
                                .attempts
                                .iter()
                                .any(|a| a.command_id == b.post_command_id)
                            || b.wal_sequence <= post.endpoint.wal_sequence
                            || b.wal_sequence > dataset.last_wal_sequence
                            || fill.receive_ns.is_none_or(|ns| ns < post.endpoint.clock_ns)
                            || b.original_exposure_known
                                && scope
                                    .first_active_censor
                                    .as_ref()
                                    .is_some_and(|c| b.wal_sequence >= c.wal_sequence)
                        {
                            return Err("invalid Fill booking boundary".into());
                        }
                        b.original_exposure_known
                    }
                    _ => return Err("incompatible Fill booking schema".into()),
                };
                direct |= notified && known;
            }
            counts.direct_mature_fill_decisions += u64::from(direct);
            counts.mature_decisions += 1;
            counts.mature_fill_decisions += u64::from(!row.fills.is_empty());
            counts.mature_partial_fill_decisions += u64::from(row.partial_fill);
            counts.booked_fill_quantity_atoms_at_maturity = counts
                .booked_fill_quantity_atoms_at_maturity
                .checked_add(row.filled_quantity)
                .ok_or("P2 quantity total overflow")?;
        }
    }
    if mature.keys().any(|seq| !scopes.contains_key(seq))
        || dataset.dispatch.iter().any(|d| {
            scopes
                .get(&d.decision.wal_sequence)
                .is_some_and(|s| !s.command_ids.contains(&d.command.id))
        })
    {
        return Err("incomplete P2 proposal join".into());
    }
    let families: BTreeSet<_> = groups
        .iter()
        .filter(|(_, c)| c.direct_mature_fill_decisions > 0)
        .map(|(k, _)| k.family())
        .collect();
    let groups = groups
        .iter()
        .map(|(key, counts)| Group {
            key: key.clone(),
            counts: counts.clone(),
            mature_fill_support: if counts.direct_mature_fill_decisions > 0 {
                FillSupport::OwnSample
            } else if families.contains(&key.family()) {
                FillSupport::ExtrapolationRequired
            } else {
                FillSupport::Unidentified
            },
        })
        .collect();
    Ok(Report {
        format: "p2-own-evidence-v1".into(),
        wal_sha256: dataset.wal_sha256.clone(),
        last_wal_sequence: dataset.last_wal_sequence,
        maturity_ns: dataset.maturity_ns,
        unscoped_dispatch_commands: dataset.dispatch.len() as u64 - scoped,
        groups,
    })
}

#[cfg(test)]
mod tests;

mod forecast;
pub use forecast::{ForecastCoverage, ForecastHistory, for_order_forecast};
