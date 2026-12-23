//! yach, a terminal interface for coding agents.
//!
//! The design is in `docs/DESIGN.md`. Which module may use which is checked by
//! `tests/architecture.rs`.

pub mod backend;
pub mod cli;
pub mod model;
pub mod process;
pub mod rpc;
pub mod sys;
