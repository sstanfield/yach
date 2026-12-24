//! yach, a terminal interface for coding agents.
//!
//! The design is in `docs/DESIGN.md`. Which module may use which is checked by
//! `tests/architecture.rs`.

pub mod app;
pub mod backend;
pub mod base64;
pub mod cli;
pub mod clock;
pub mod config;
pub mod log;
pub mod model;
pub mod process;
pub mod rpc;
pub mod serve;
pub mod sys;
pub mod ui;
