// SPDX-License-Identifier: GPL-3.0-or-later
//! What the replicas share: each zone's serial, the challenges, and the
//! MACs of the updates already done. In memory for one replica (and the
//! tests), or in Postgres (pg.rs), so that several replicas give the same
//! zone the same serial and see each other's challenges.
//!
//! A serial changes only when its zone's records do: to the time in
//! seconds, or one more than before if that is later.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use anyhow::Result;

use crate::challenges::{Challenges, Change};
use crate::pg::Pg;
use crate::tsig::Seen;

pub enum Store {
    Memory(Mutex<Memory>),
    Postgres(Box<Pg>),
}

#[derive(Default)]
pub struct Memory {
    /// Origin to (content, serial).
    serials: BTreeMap<String, (String, u32)>,
    challenges: Challenges,
    seen: Seen,
}

/// The serial for a zone whose last content and serial were `old`.
pub fn next_serial(old: Option<&(String, u32)>, content: &str, now: u32) -> u32 {
    match old {
        Some((same, serial)) if same == content => *serial,
        Some((_, serial)) => now.max(serial.wrapping_add(1)),
        None => now,
    }
}

impl Memory {
    fn serial(&mut self, origin: &str, content: &str, now: u32) -> u32 {
        let serial = next_serial(self.serials.get(origin), content, now);
        self.serials
            .insert(origin.to_string(), (content.to_string(), serial));
        serial
    }
}

fn lock(m: &Mutex<Memory>) -> MutexGuard<'_, Memory> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Store {
    pub fn memory() -> Store {
        Store::Memory(Mutex::default())
    }

    /// The serial a zone with this content gets.
    pub async fn serial(&self, origin: &str, content: &str, now: u32) -> Result<u32> {
        match self {
            Store::Memory(m) => Ok(lock(m).serial(origin, content, now)),
            Store::Postgres(pg) => pg.serial(origin, content, now).await,
        }
    }

    /// The challenges, after dropping the ones too old to keep.
    pub async fn challenges(&self, now: u32) -> Result<Challenges> {
        match self {
            Store::Memory(m) => {
                let mut memory = lock(m);
                memory.challenges.expire(now);
                Ok(memory.challenges.clone())
            }
            Store::Postgres(pg) => pg.challenges(now).await,
        }
    }

    /// Makes every change or none; false if they break a rule.
    pub async fn apply(&self, changes: &[Change], now: u32) -> Result<bool> {
        match self {
            Store::Memory(m) => Ok(lock(m).challenges.apply_all(changes, now)),
            Store::Postgres(pg) => pg.apply(changes, now).await,
        }
    }

    /// True the first time an update's MAC is seen.
    pub async fn first(&self, mac: &[u8], now: u32) -> Result<bool> {
        match self {
            Store::Memory(m) => Ok(lock(m).seen.first(mac, u64::from(now))),
            Store::Postgres(pg) => pg.first(mac, now).await,
        }
    }
}
