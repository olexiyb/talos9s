//! Talos upgrades: the plan and its checks (Phase 1 of `plans/upgrades.md`)
//!
//! Everything here decides from facts gathered elsewhere, so each decision
//! is a unit test from a recorded cluster state.

pub mod cel;
pub mod config;
pub mod image;
pub mod order;
pub mod path;
pub mod plan;
