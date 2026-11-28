// SPDX-License-Identifier: GPL-3.0-or-later
//! Storage addressing: abe's address on the storage network
//! (`[network] storage_cidr`, 10.24.0.0/16), its DNS name, and the gate
//! that keeps all of it off until the storage network's blackhole route is
//! in the kernel. Design: specs/abe-storage-addr.md.

pub mod addr;
pub mod dns;
pub mod gate;
