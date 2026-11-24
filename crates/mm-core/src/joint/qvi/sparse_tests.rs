use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct LazyModel {
    enclose_continuation: bool,
    continuation_outside_support: bool,
    refine_deadline: bool,
    complete_continuation: bool,
    missing_restricted_continuation: bool,
    events: RefCell<Vec<String>>,
    omitted: RefCell<Vec<String>>,
}

impl SparseInformationModel for LazyModel {
    type State = u8;

    fn version(&self) -> Result<String> {
        Ok("lazy-menu-fixture".into())
    }

    fn validate_state(&self, _time: f64, _state: &u8) -> Result<()> {
        Ok(())
    }

    fn terminal(&self, _time: f64, state: &u8) -> Result<SparseTerminal> {
        self.events.borrow_mut().push(format!("terminal {state}"));
        Ok(SparseTerminal {
            value: f64::from(*state),
            error: Some(0.0),
        })
    }

    fn actions(&self, _time: f64, _remaining: f64, _state: &u8) -> Result<Vec<SparseAction<u8>>> {
        Err("expected one-row expansion".into())
    }

    fn action_ids(&self, _time: f64, _remaining: f64, state: &u8) -> Result<Option<Vec<String>>> {
        let ids = match state {
            0 => &["keep", "post", "cancel"][..],
            1 => &["reduce", "retry"][..],
            5 => &["exit"][..],
            _ => return Err("unexpected continuation state".into()),
        };
        Ok(Some(ids.iter().map(ToString::to_string).collect()))
    }

    fn root_action_ids(
        &self,
        time: f64,
        remaining: f64,
        state: &u8,
    ) -> Result<Option<Vec<String>>> {
        self.action_ids(time, remaining, state)
    }

    fn expand_action(
        &self,
        _time: f64,
        remaining: f64,
        _state: &u8,
        id: &str,
    ) -> Result<SparseAction<u8>> {
        self.events.borrow_mut().push(id.into());
        let (state, duration) = match id {
            "keep" => (2, remaining),
            "post" => (1, 1.0),
            "cancel" => (3, remaining),
            "reduce" => (4, remaining),
            "retry" if self.missing_restricted_continuation => (5, 1.0),
            "retry" if self.complete_continuation => (4, remaining),
            "exit" => (4, remaining),
            "retry" => return Err(format!("{COMPUTE_DEADLINE}: continuation retry row")),
            _ => return Err("unexpected lazy action".into()),
        };
        Ok(SparseAction {
            id: id.into(),
            outcomes: vec![SparseOutcome {
                probability: 1.0,
                duration,
                state,
                reward: 0.0,
            }],
            local_error: Some(0.0),
            first_arrival_numerical_error: None,
        })
    }

    fn budget_leaf(&self, _time: f64, state: &u8) -> Result<Option<SparseTerminal>> {
        if self.continuation_outside_support && *state == 1 {
            return Err(OUTSIDE_SUPPORT.into());
        }
        Ok(
            (self.enclose_continuation && *state == 1).then_some(SparseTerminal {
                value: 4.0,
                error: Some(0.25),
            }),
        )
    }

    fn omit_root_action(&self, id: &str, reason: &str) -> bool {
        if !compute_deadline(reason) && !outside_value_support(reason) {
            return false;
        }
        self.omitted.borrow_mut().push(id.into());
        true
    }

    fn refine_root_order(
        &self,
        _valued: &[SparseActionValue],
        _remaining: &mut [String],
    ) -> Result<()> {
        if self.refine_deadline {
            return Err(format!("{COMPUTE_DEADLINE}: refinement budget"));
        }
        Ok(())
    }

    fn restricted_allows(&self, _time: f64, _state: &u8, action: &str) -> Result<Option<bool>> {
        Ok(Some(action != "exit"))
    }
}

fn solve(model: &LazyModel) -> SparseSolution<u8> {
    solve_sparse(
        model,
        0.0,
        &0,
        &SparseOptions {
            end: 3.0,
            maximum_states: 6,
            maximum_actions: 3,
            maximum_outcomes: 1,
            maximum_depth: 3,
        },
    )
    .unwrap()
}

#[test]
fn lazy_continuation_omission_keeps_completed_root_rows_and_frees_nodes() {
    let model = LazyModel::default();
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert_eq!(root.choice.as_deref(), Some("cancel"));
    assert!(root.error.is_none());
    assert!(root.restricted.as_ref().unwrap().error.is_none());
    assert_eq!(solution.nodes.len(), 3);
    assert_eq!(
        root.actions
            .iter()
            .map(|a| a.id.as_str())
            .collect::<Vec<_>>(),
        ["keep", "cancel"]
    );
    assert!(
        root.actions
            .iter()
            .all(|a| a.restricted.as_ref().unwrap().bounds().unwrap().is_some())
    );
    assert_eq!(*model.omitted.borrow(), ["post"]);
    let events = model.events.borrow();
    let reduce = events
        .iter()
        .position(|event| event == "terminal 4")
        .unwrap();
    let retry = events.iter().position(|event| event == "retry").unwrap();
    assert!(
        reduce < retry,
        "each continuation row must run before the next expansion"
    );
}

#[test]
fn a_certified_budget_cut_can_enclose_the_complete_lazy_continuation() {
    let model = LazyModel {
        enclose_continuation: true,
        ..Default::default()
    };
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert!(root.error.is_some());
    let row = root
        .actions
        .iter()
        .find(|action| action.id == "post")
        .unwrap();
    let child = &solution.nodes[row.successors[0]];
    assert_eq!(child.state, 1);
    assert!(child.choice.is_none());
    assert!(row.policy_error.is_none());
    let bound = row.restricted.as_ref().unwrap().bounds().unwrap().unwrap();
    assert!(bound.lower <= 3.75 && bound.upper >= 4.25);
    assert!(model.omitted.borrow().is_empty());
}

#[test]
fn root_refinement_deadline_keeps_the_incumbent_without_global_bounds() {
    let model = LazyModel {
        refine_deadline: true,
        ..Default::default()
    };
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert_eq!(root.choice.as_deref(), Some("keep"));
    assert_eq!(root.actions.len(), 1);
    assert!(root.actions[0].error.is_some());
    assert!(root.error.is_none());
    assert_eq!(*model.omitted.borrow(), ["root menu"]);
    assert_eq!(*model.events.borrow(), ["keep", "terminal 2"]);
}

#[test]
fn complete_lazy_menu_preserves_the_bounded_value() {
    let model = LazyModel {
        complete_continuation: true,
        ..Default::default()
    };
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert_eq!(root.choice.as_deref(), Some("post"));
    assert_eq!(root.value, 4.0);
    assert!(root.error.is_some());
    assert_eq!(root.actions.len(), 3);
    assert!(model.omitted.borrow().is_empty());
}

#[test]
fn missing_admitted_suffix_does_not_certify_the_restricted_optimum() {
    let model = LazyModel {
        missing_restricted_continuation: true,
        ..Default::default()
    };
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert!(root.error.is_some());
    assert!(root.restricted.as_ref().unwrap().error.is_none());
    let post = root
        .actions
        .iter()
        .find(|action| action.id == "post")
        .unwrap();
    assert!(post.restricted.as_ref().unwrap().error.is_none());
}

#[test]
fn continuation_support_refusal_leaves_independent_root_valuations_usable() {
    let model = LazyModel {
        continuation_outside_support: true,
        ..Default::default()
    };
    let solution = solve(&model);
    let root = &solution.nodes[solution.root];
    assert_eq!(root.choice.as_deref(), Some("cancel"));
    assert!(root.error.is_none());
    assert!(root.actions.iter().all(|a| a.error.is_some()));
    assert_eq!(*model.omitted.borrow(), ["post"]);
}
