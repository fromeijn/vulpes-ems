//! ESS mode optimizer: slot physics shared with the replay simulator, and a
//! dynamic-programming planner over (slot × state of charge × mode).

pub mod dp;
pub mod physics;

pub use dp::{FullCharge, Plan, PlanSlot, Problem, SlotInput, absorbs, optimize, slot_cost, terminal_value};
pub use physics::{SlotOutcome, step};

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
