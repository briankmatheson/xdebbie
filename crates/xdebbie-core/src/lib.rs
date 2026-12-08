// SPDX-License-Identifier: GPL-3.0-or-later
//! Core data model and placement engine for XDebbie8s.
//!
//! This crate is deliberately free of I/O: everything here is pure data and
//! pure functions, so the scheduler can be tested exhaustively.

pub mod mac;
pub mod model;
pub mod scheduler;

pub use model::*;
pub use scheduler::{
    DEFAULT_MAX_VMS_PER_HOST, PlacementError, PlacementPolicy, Scored, abe_pending, abe_request,
    abe_roles, place, place_capped,
};
