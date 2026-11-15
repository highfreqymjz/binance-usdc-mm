//! The parametric execution catalog: a finite, complete mode set built and
//! checked on the release path. Synthetic program; not verified against any
//! venue.
mod support;
use mm_core::joint::{
    belief_qvi::Affine,
    parametric::{
        Catalog, OrderPending, Price, SideState, Slot, Template, TemplateAction, TemplateCommand,
        execution_label,
    },
    qvi_runtime::Feature,
};
use support::*;

#[test]
fn catalog_modes_are_finite_unique_and_named() {
    let modes = catalog().modes(1).unwrap();
    // 5 inventories x 17 bid states (6 empty/orphan states, one prepared
    // placement and 2 fill counts across 5 order states).
    assert_eq!(modes.len(), 85);
    let names: std::collections::BTreeSet<_> = modes.iter().map(|m| &m.name).collect();
    let signatures: std::collections::BTreeSet<_> = modes.iter().map(|m| &m.signature).collect();
    assert_eq!(names.len(), 85);
    assert_eq!(signatures.len(), 85);
    assert_eq!(modes, catalog().modes(1).unwrap(), "deterministic order");
    // Every FSM successor of every mode within the inventory range is a mode.
    for mode in &modes {
        for (inventory, state) in successors(mode) {
            if (0..=4).contains(&inventory) {
                assert!(find(&modes, inventory, state).is_some(), "{state:?}");
            }
        }
    }
    // Both sides: every command names its side, so every combination is
    // its own mode.
    let two = Catalog {
        sides: vec![1, -1],
        ..catalog()
    };
    assert_eq!(two.modes(1).unwrap().len(), 5 * 17 * 17);
    let huge = Catalog {
        order_lots: vec![1_000],
        minimum_inventory_lots: -1_000,
        maximum_inventory_lots: 1_000,
        ..catalog()
    };
    assert!(huge.modes(1).unwrap_err().contains("exceeds"));
    for invalid in [
        Catalog {
            sides: vec![],
            ..catalog()
        },
        Catalog {
            order_lots: vec![0],
            ..catalog()
        },
        Catalog {
            minimum_inventory_lots: 1,
            maximum_inventory_lots: 0,
            ..catalog()
        },
    ] {
        assert!(invalid.modes(1).is_err());
    }
}

#[test]
fn amend_states_are_opt_in_and_only_include_fill_counts_valid_for_both_totals() {
    let mut with_amend = catalog();
    with_amend.amend = true;
    let modes = with_amend.modes(1).unwrap();
    assert!(modes.iter().any(|mode| {
        mode.sides.iter().any(|(_, state)| {
            matches!(
                state,
                SideState::Order {
                    pending: OrderPending::Amend { .. },
                    ..
                }
            )
        })
    }));
    for mode in &modes {
        for (_, state) in &mode.sides {
            if let SideState::Order {
                total_lots,
                filled_lots,
                pending: OrderPending::Amend { new_total_lots, .. },
            } = state
            {
                assert!(filled_lots < total_lots.min(new_total_lots));
            }
        }
    }
}

fn refused(program: mm_core::joint::compile::Program) -> String {
    program.compile().unwrap_err()
}

#[test]
fn binding_and_modes_must_be_the_catalog() {
    let config = config();
    let mut p = program(&config);
    p.binding.mode_signatures.swap(0, 1);
    assert!(refused(p).contains("execution catalog"));
    let mut p = program(&config);
    p.binding.features.push(Feature::Inventory);
    p.dimension += 1;
    assert!(refused(p).contains("Inventory"));
    let mut p = program(&config);
    p.execution.as_mut().unwrap().maximum_slots = 2;
    assert!(refused(p).contains("one active order per side"));
}

#[test]
fn interventions_and_labels_must_match_the_execution_they_name() {
    let config = config();
    let modes = catalog().modes(1).unwrap();
    let empty = find(&modes, 0, SideState::Empty).unwrap();
    // A post must reset to the mode it prepares.
    let mut p = program(&config);
    let other = find(&modes, 1, SideState::Empty).unwrap();
    p.modes[empty].interventions[0].reset.mode = other;
    p.modes[other].resource_rank = 0;
    assert!(refused(p).contains("prepares"));
    // A plain label keeps the mode.
    let mut p = program(&config);
    p.modes[empty].flows[0].observations[0].reset.mode = other;
    assert!(refused(p).contains("label names"));
    // An execution label names a catalog mode, and resets to it.
    let mut p = program(&config);
    let resting = find(
        &modes,
        0,
        SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending: OrderPending::Resting,
        },
    )
    .unwrap();
    let observation = &mut p.modes[resting].flows[0].observations[2];
    observation.label = execution_label(PRIVATE, "inv9|bid:empty");
    assert!(refused(p).contains("outside the catalog"));
    let mut p = program(&config);
    p.modes[resting].flows[0].observations[2].reset.mode = empty;
    assert!(refused(p).contains("label names"));
    // An intervention needs its template.
    let mut p = program(&config);
    p.execution
        .as_mut()
        .unwrap()
        .templates
        .retain(|t| t.mode != empty);
    assert!(refused(p).contains("without an execution template"));
}

fn post(mode: usize) -> Template {
    Template {
        mode,
        action_id: "post".into(),
        commands: vec![TemplateCommand {
            action: TemplateAction::Post {
                side: 1,
                price: Price {
                    axis: BID,
                    offset_ticks: 0,
                },
                lots: 2,
            },
            wealth_links: vec![],
        }],
    }
}

#[test]
fn templates_outside_the_catalog_are_refused() {
    let config = config();
    let modes = catalog().modes(1).unwrap();
    let base = program(&config);
    let links = base
        .execution
        .as_ref()
        .unwrap()
        .templates
        .iter()
        .find(|t| t.action_id == "post")
        .unwrap()
        .commands[0]
        .wealth_links
        .clone();
    let with = |mode: usize, template: Template| {
        let mut p = base.clone();
        let mut template = template;
        if let TemplateAction::Post { .. } = template.commands[0].action {
            template.commands[0].wealth_links = links.clone();
        }
        let destination = 0;
        p.modes[mode]
            .interventions
            .push(mm_core::joint::belief_qvi::InterventionSpec {
                id: template.action_id.clone(),
                plan: Default::default(),
                reset: mm_core::joint::belief_qvi::Reset {
                    couplings: vec![],
                    mode: destination,
                    scale: vec![1.0; DIMENSION],
                    shift: vec![0.0; DIMENSION],
                },
                wealth: Affine {
                    intercept: 0.0,
                    coefficients: vec![0.0; DIMENSION],
                    nonlinear: vec![],
                },
            });
        p.modes[mode].resource_rank = 100;
        p.execution.as_mut().unwrap().templates.push(template);
        refused(p)
    };
    // One order per side.
    let resting = find(
        &modes,
        0,
        SideState::Order {
            total_lots: 2,
            filled_lots: 0,
            pending: OrderPending::Resting,
        },
    )
    .unwrap();
    assert!(!with(resting, post(resting)).is_empty());
    // A complete fill must stay inside the inventory range.
    let full = find(&modes, 4, SideState::Empty).unwrap();
    assert!(with(full, post(full)).contains("beyond"));
    // Lots outside the catalog.
    let low = find(&modes, 1, SideState::Empty).unwrap();
    let mut odd = post(low);
    if let TemplateAction::Post { lots, .. } = &mut odd.commands[0].action {
        *lots = 1;
    }
    let refusal = with(low, odd);
    assert!(
        refusal.contains("lots") || refusal.contains("disagree"),
        "{refusal}"
    );
    // Cancel needs a resting order on its slot.
    let cancel = Template {
        mode: low,
        action_id: "cancel".into(),
        commands: vec![TemplateCommand {
            action: TemplateAction::Cancel {
                slot: Slot { side: 1, index: 0 },
            },
            wealth_links: vec![],
        }],
    };
    assert!(!with(low, cancel).is_empty());
    // This catalog version does not include the in-flight amend state set.
    let amend = Template {
        mode: resting,
        action_id: "amend".into(),
        commands: vec![TemplateCommand {
            action: TemplateAction::Amend {
                slot: Slot { side: 1, index: 0 },
                price: Price {
                    axis: BID,
                    offset_ticks: 0,
                },
                total_lots: 2,
            },
            wealth_links: links.clone(),
        }],
    };
    assert!(with(resting, amend).contains("amend states"));
}

#[test]
fn the_catalog_release_builds_through_the_release_path() {
    let config = config();
    let release = build(program(&config)).unwrap();
    assert!(
        release
            .artifact
            .execution
            .as_ref()
            .unwrap()
            .catalog
            .is_some()
    );
    assert!(!release.artifact.has_unknown_value_error());
}
