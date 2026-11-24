//! Persist the source of an in-flight delivery independently of row order.
use super::{JointLaw, PhysicalEventBinding};
use crate::{
    Result,
    joint::parametric::{CatalogMode, CatalogState, catalog_mode_state},
};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, OnceLock};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventAddress {
    pub source: Arc<CatalogState>,
    pub flow: String,
    pub label: String,
}

/// Route a notification using the state in which its physical event occurred,
/// even after the branch moves to another state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PhysicalEventReference(Arc<PhysicalEventAddress>);

/// Each materialized source and address is shared by all posterior paths.
#[derive(Debug, Default)]
pub(super) struct AddressCache {
    modes: Vec<OnceLock<Arc<CatalogState>>>,
    events: Vec<OnceLock<Arc<PhysicalEventAddress>>>,
}

impl AddressCache {
    pub(super) fn new(law: &JointLaw) -> Self {
        Self {
            modes: (0..law.catalog.len()).map(|_| OnceLock::new()).collect(),
            events: (0..law.events.len()).map(|_| OnceLock::new()).collect(),
        }
    }

    fn address(
        &self,
        index: usize,
        row: &PhysicalEventBinding,
        mode: &CatalogMode,
    ) -> Option<Arc<PhysicalEventAddress>> {
        let source = self.modes.get(row.mode)?;
        Some(
            self.events
                .get(index)?
                .get_or_init(|| {
                    let state = source.get_or_init(|| Arc::new(catalog_mode_state(mode)));
                    Arc::new(PhysicalEventAddress::new(state.clone(), row))
                })
                .clone(),
        )
    }
}

impl PhysicalEventAddress {
    fn new(source: Arc<CatalogState>, row: &PhysicalEventBinding) -> Self {
        Self {
            source,
            flow: row.flow.clone(),
            label: row.label.clone(),
        }
    }
}

impl JointLaw {
    pub(crate) fn event_reference(&self, index: usize) -> Result<PhysicalEventReference> {
        let row = self.events.get(index).ok_or("physical event row absent")?;
        let mode = self
            .catalog
            .get(row.mode)
            .ok_or("physical event source absent")?;
        let address = self
            .cache
            .rows
            .get()
            .and_then(|cache| cache.event_addresses.address(index, row, mode))
            .unwrap_or_else(|| {
                Arc::new(PhysicalEventAddress::new(
                    Arc::new(catalog_mode_state(mode)),
                    row,
                ))
            });
        Ok(PhysicalEventReference(address))
    }

    pub(crate) fn resolve_event(
        &self,
        reference: &PhysicalEventReference,
    ) -> Result<(usize, &PhysicalEventBinding)> {
        let address = &reference.0;
        let mut modes = self.transport_destinations(&address.source);
        let mode = modes.next().ok_or("pending physical event source absent")?;
        if modes.next().is_some() {
            return Err("pending physical event source is ambiguous".into());
        }
        self.physical_event(mode, &address.flow, &address.label)
            .ok_or_else(|| "pending physical event address absent".into())
    }
}
