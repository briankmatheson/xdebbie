// SPDX-License-Identifier: GPL-3.0-or-later
//! Multicast peer discovery for XDebbie
//!
//! This module implements automatic peer discovery using multicast UDP.
//! Nodes announce themselves on 239.0.0.42:23442 with ANNOUNCE and HEARTBEAT messages,
//! and to each mesh peer directly (mesh.rs).

pub mod engine;
pub mod mesh;
pub mod messages;
pub mod multicast;
pub mod peer;
pub mod reach;
pub mod wire;

pub use engine::{DiscoveryConfig, DiscoveryEngine};

#[cfg(test)]
pub(crate) mod sim;
#[cfg(test)]
mod sim_tests;
