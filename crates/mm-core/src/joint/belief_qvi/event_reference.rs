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

/// Old releases preserve their integer encoding on replay. Generated
/// releases route a notification using the state in which its physical
/// event occurred, even after the branch moves to another state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PhysicalEventReference {
    Ordinal(usize),
    Address(Arc<PhysicalEventAddress>),
}

/// Each materialized source and address is shared by all posterior paths.
/// Legacy laws allocate no address cells.
#[derive(Debug, Default)]
pub(super) struct AddressCache {
    modes: Vec<OnceLock<Arc<CatalogState>>>,
    events: Vec<OnceLock<Arc<PhysicalEventAddress>>>,
}

impl AddressCache {
    pub(super) fn new(law: &JointLaw) -> Self {
        let mut cache = Self::default();
        if law.structural_event_references {
            cache.modes.resize_with(law.catalog.len(), OnceLock::new);
            cache.events.resize_with(law.events.len(), OnceLock::new);
        }
        cache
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
        if !self.structural_event_references {
            return Ok(PhysicalEventReference::Ordinal(index));
        }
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
        Ok(PhysicalEventReference::Address(address))
    }

    pub(crate) fn resolve_event(
        &self,
        reference: &PhysicalEventReference,
    ) -> Result<(usize, &PhysicalEventBinding)> {
        match reference {
            PhysicalEventReference::Ordinal(index) if !self.structural_event_references => {
                let row = self.events.get(*index).ok_or("physical event row absent")?;
                Ok((*index, row))
            }
            PhysicalEventReference::Address(address) if self.structural_event_references => {
                let mut modes = self.transport_destinations(&address.source);
                let mode = modes.next().ok_or("pending physical event source absent")?;
                if modes.next().is_some() {
                    return Err("pending physical event source is ambiguous".into());
                }
                self.physical_event(mode, &address.flow, &address.label)
                    .ok_or_else(|| "pending physical event address absent".into())
            }
            _ => Err("pending physical event reference differs from the release format".into()),
        }
    }
}
