//! The production control path (final design §1–§6): Core facts → one
//! conditional event law → one sparse projected generator → one finite-
//! horizon value release → joint direct enumeration on the hot path.
//!
//! Model output is never send authorization: the Core revalidates hard
//! protection, the authorization and venue legality before any send.
//!
//! # Frozen shared interface (#485 A0, final design §1)
//!
//! Every work package programs against these Rust items; a change to one
//! is an A0 change. Owners write the bodies, A0 owns the wiring
//! (`engine::State::release_from_facts`, `engine::State::decide`).
//!
//! | §1 signature | Rust item | Owner |
//! |---|---|---|
//! | `CoreCut → (MarketCondition, QueueBelief, Obligations, LegalDomain)` | `select::ControlInputs` (the committed cut) → `pipeline::StageCut` (`obligations`: `kernel::joint_fill::State` from `pipeline::core_cut_state`, whose `market` is the condition leaf of `condition::ConditionLeaves` via `pipeline::cut_condition`; `belief`: the weighted joint support, over `Order::ahead` and `ModelState::phase`, of the Core's FIFO `execution::QueueBelief` of each working order and the answer-phase posterior of each command in flight given no answer by its age (`kernel::phases::PhaseLaw::unanswered_posterior`), shared by every plan) and `reference::Domain` (legal domain: quote sides, gross inventory, covered depth) | A0 / A6 / A3 |
//! | `predict(condition, event) → rate + joint_mark_law + successor_rule` | `kernel::generator::EventLaw::predict` → `PredictedEvent { rate, marks }`; production law `kernel::market_events::ProductionLaw::from_model` | A1 (A6 primitives) |
//! | `stage(cut, legal_plan) → (post_decision_belief, immediate_model_reward)` | `pipeline::StageCut::stage` → `pipeline::Staged { states, immediate, error }` | A0 |
//! | `project(post_decision_belief, release) → sparse weights + applicability` | `kernel::generator::Representatives::project` → `Projection`; read by `publication::ReleasedReader::read` | A1 / A2 |
//! | `build_rows(exposure_weighted_leaves, policy, model) → sparse L, reward b` | `kernel::generator::build_rows` → `JointRows` (CSR) | A1 |
//! | `evaluate(L, b, calendar, terminal) → centered V + span_error + time-strip` | `value::evaluate(&Segment)` → `CenteredValues`; terminal `terminal::covered_closeout`, calendar `value::CalendarJump`; publication `publication::refine` → `ReleasedTable` | A2 / A5 |
//! | `enumerate(legal_domain, coverage) → joint plans` | `reference::for_each_candidate`; every legal lots valued (canonical rows: no leaf-box quantity proof) | A3 |
//! | `score(plan, cut, release) → advantage + numerical error + coverage` | `decide::decide` → `Selection` of `Valued { advantage, error }` (B = A − ε_num); funded rewards evaluated in log wealth units | A3 / A5 |
//! | `freeze_prediction(exposure, release) → labels; mature(real_facts) → update` | `forecast::step_forecast` (through `engine::State::decision_fill_forecasts`); labels opened and matured by the Learner's `DecisionLabels::decision` (`exchange-connectors` `model_lifecycle/learner/private_calibration.rs`, fed each committed `DecisionRecord` with its decision cut) | A6 |
//!
//! # Units
//!
//! - Money: USDC in model cash changes and integer atoms in the ledger.
//!   Funded rewards and value differences use dimensionless log wealth.
//!   Inventory-risk and resource counts remain diagnostics.
//! - Quantity: signed lots (`u` base asset per lot, `Contract::units`).
//! - Price: order prices in ticks; BBO and Official Mark in native price
//!   atoms. The economic price X is the BBO mid kept at half-atom
//!   resolution (`reward::EconomicPrice`); M is the Official Mark, used
//!   only for accounting, margin and Funding, never to fill a missing X.
//! - Time: absolute times are nanoseconds of the Core's monotone committed
//!   clock (`now_ns`); value segments run in seconds of remaining horizon;
//!   event rates are per second.
//!
//! # Errors
//!
//! Probability errors and value errors are kept apart. A probability error
//! (a compressed or truncated belief, a phase posterior's tail) is a
//! total-variation distance, ½ of the L1 distance between the law used and
//! the conditional law it stands for, in probability units; it becomes an
//! economic error only when multiplied by the span of the values it weights
//! (USDC): ½‖p̃ − p‖₁ · span(V), which enters ε_num (`decide`). A value error
//! (`span_error` of the release) is already in USDC. The number of
//! probability atoms is never fixed: the conversion is what bounds it.
//!
//! # Epochs (§6.2)
//!
//! Core (a committed WAL record and the state formed after it), Model (the
//! WAL record that installed it, `State::model_install`, and
//! `Model::sha256`) and Value (`ControlSnapshot` digest, its evidence
//! watermark and the authorization, checked equal to the Core's at the
//! decision) are traced, self-contained, by `snapshot::EpochTrace` on every
//! `engine::DecisionRecord`, and by its `DecisionCertificate::core_cut` on
//! every command the decision prepares. A decision reads one compatible
//! Model+Value release (`engine::State::compatible_release`) of one
//! immutable state, once.
pub mod condition;
pub mod economic_value;
pub(crate) mod decide;
pub(crate) mod forecast;
pub mod execution;
pub mod interval;
pub mod inventory;
pub mod kernel;
pub mod mark_risk;
pub(crate) mod pipeline;
pub(crate) mod publication;
/// The release readings the run log and status read (A4).
pub use publication::{EnclosureSource, EnclosureTerm, ProposalWeights, ReductionSummary, ReleasedRowValue};
pub(crate) mod reference;
pub(crate) mod release;
pub mod market;
pub mod model;
pub mod reward;
pub mod select;
pub mod snapshot;
pub mod terminal;
// The centered log-value solver and its fast–slow (Schur) reduction no
// longer carry production values: releases publish physical cumulative
// cash moments (`value::reward_moments`) read at each decision's wealth.
// Kept for their owner (AGENTS: deletion by the file's owner) and tests.
#[allow(dead_code, reason = "centered log-value solver superseded by physical reward moments")]
pub mod value;
