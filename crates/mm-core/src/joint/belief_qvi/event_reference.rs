//! Persist the source of an in-flight delivery independently of row order.
use super::{CommandCompletionBinding, JointLaw, PhysicalEventBinding, SweepQuantity};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventAddress {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Arc<str>>,
    pub flow: String,
    pub label: String,
    delivery: DeliveryMark,
    execution: ExecutionFacts,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct DeliveryMark {
    sweep: Option<SweepQuantity>,
    completion: Option<CommandCompletionBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExecutionFacts {
    pub legs: Vec<FillFact>,
    pub completion: Option<(i8, i64, i64)>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FillFact {
    pub side: i8,
    pub quantity_atoms: i64,
    pub price_offset_atoms: i64,
}

impl ExecutionFacts {
    fn from_row(law: &JointLaw, row: &PhysicalEventBinding) -> Result<Self> {
        let source = law.catalog.get(row.mode).ok_or("execution source absent")?;
        let side = |slot| {
            source
                .sides
                .get(slot)
                .map(|s: &(i8, _)| s.0)
                .ok_or("execution side absent")
        };
        let legs = row
            .fill_legs
            .iter()
            .map(|leg| {
                Ok(FillFact {
                    side: side(leg.slot)?,
                    quantity_atoms: leg.quantity_atoms,
                    price_offset_atoms: leg.price_offset_atoms,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let completion = if let Some(contract) = &row.completion {
            let source_side = side(contract.source_slot)?;
            let (total, filled) = super::completion_quantities(law, row)?;
            Some((source_side, total, filled))
        } else {
            None
        };
        Ok(Self { legs, completion })
    }
}

pub(super) struct DeliveryView<'a> {
    pub sweep: Option<SweepQuantity>,
    pub completion: Option<&'a CommandCompletionBinding>,
}

/// Route a notification using the state in which its physical event occurred,
/// even after the branch moves to another state.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventReference(Arc<PhysicalEventAddress>);

/// Each materialized source and address is shared by all posterior paths.
#[derive(Debug, Default)]
pub(super) struct AddressCache {
    signatures: Vec<Arc<str>>,
    by_signature: HashMap<Arc<str>, usize>,
    events: Vec<OnceLock<Arc<PhysicalEventAddress>>>,
}

impl AddressCache {
    pub(super) fn new(law: &JointLaw) -> Self {
        let signatures: Vec<Arc<str>> = law
            .catalog
            .iter()
            .map(|mode| mode.signature.as_str().into())
            .collect();
        let by_signature = signatures
            .iter()
            .cloned()
            .enumerate()
            .map(|(mode, key)| (key, mode))
            .collect();
        Self {
            signatures,
            by_signature,
            events: (0..law.events.len()).map(|_| OnceLock::new()).collect(),
        }
    }
}

impl PhysicalEventAddress {
    fn new(
        source: Option<Arc<str>>,
        row: &PhysicalEventBinding,
        sweep: Option<SweepQuantity>,
        execution: ExecutionFacts,
    ) -> Self {
        Self {
            source,
            execution,
            flow: row.flow.clone(),
            label: row.label.clone(),
            delivery: DeliveryMark {
                sweep,
                completion: row.completion.clone(),
            },
        }
    }
}

impl PhysicalEventReference {
    pub(super) fn delivery_mark(&self) -> DeliveryView<'_> {
        DeliveryView {
            sweep: self.0.delivery.sweep,
            completion: self.0.delivery.completion.as_ref(),
        }
    }

    pub(super) fn execution_facts(&self) -> &ExecutionFacts {
        &self.0.execution
    }
}

impl JointLaw {
    pub(super) fn sweep_reference(
        &self,
        row: &PhysicalEventBinding,
        sweep: SweepQuantity,
    ) -> Result<PhysicalEventReference> {
        let legs = row.fill_legs.iter().map(|leg| FillFact {
            side: -sweep.side,
            quantity_atoms: leg.quantity_atoms,
            price_offset_atoms: leg.price_offset_atoms,
        }).collect();
        Ok(PhysicalEventReference(Arc::new(PhysicalEventAddress::new(
            None, row, Some(sweep), ExecutionFacts { legs, completion: None },
        ))))
    }

    pub(crate) fn event_reference(&self, index: usize) -> Result<PhysicalEventReference> {
        let row = self.events.get(index).ok_or("physical event row absent")?;
        let mode = self
            .catalog
            .get(row.mode)
            .ok_or("physical event source absent")?;
        let cache = self.row_index().map(|cache| &cache.event_addresses);
        let cell = cache.and_then(|cache| cache.events.get(index));
        if let Some(address) = cell.and_then(OnceLock::get) {
            return Ok(PhysicalEventReference(address.clone()));
        }
        let source = cache
            .and_then(|cache| cache.signatures.get(row.mode))
            .cloned()
            .unwrap_or_else(|| mode.signature.as_str().into());
        let address = Arc::new(PhysicalEventAddress::new(
            Some(source),
            row,
            None,
            ExecutionFacts::from_row(self, row)?,
        ));
        Ok(PhysicalEventReference(match cell {
            Some(cell) => cell.get_or_init(|| address).clone(),
            None => address,
        }))
    }

    pub(crate) fn mode_for_signature(&self, signature: &str) -> Option<usize> {
        match self.row_index() {
            Some(cache) => cache.event_addresses.by_signature.get(signature).copied(),
            None => self
                .catalog
                .iter()
                .position(|mode| mode.signature == signature),
        }
    }
}
