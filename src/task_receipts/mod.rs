//! Standalone task receipts and manual close-eligibility domain (#503).
//!
//! This module stays decoupled from the app entry points, CLI/MCP wiring,
//! the Tab Inspector (#501), and the mailbox storage implementation (#502).

#![allow(dead_code)]

pub mod commands;
pub mod evaluator;
pub mod git_verify;
pub mod model;
pub mod service;
pub mod store;
