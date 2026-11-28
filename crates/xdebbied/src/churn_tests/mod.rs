// SPDX-License-Identifier: GPL-3.0-or-later
//! Boxes falling off the mesh and coming back, regressed in detail
//! (docs/compute/leader.md, "Testing churn").
//!
//! - cluster.rs: N simulated boxes, each the real daemon's parts (engine,
//!   API, reconciler, dispatcher, agent, mirror, registrar, fence) on the
//!   simulated LAN, all links in process;
//! - world.rs: the fake libvirt under them, and what really runs where;
//! - churn.rs: events (cuts, splits, flaps, slow links, OOM-thrash,
//!   restarts, reboots, leader deaths, workload) and the driver;
//! - invariants.rs: the named invariants;
//! - scenarios.rs: the real cases, by name; sweep.rs: seeded random runs.

mod churn;
mod cluster;
mod invariants;
mod regress;
mod scenarios;
mod sweep;
mod world;
