// SPDX-License-Identifier: GPL-3.0-or-later
//! The leader's state, and what it does with one request: a question
//! (answer.rs) or a signed update (update.rs, tsig.rs).
//!
//! The zones served are the last build from xdebbied and the declared list,
//! plus the challenges. Locks are always taken in that order: built,
//! challenges, held.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, MutexGuard, RwLock};

use hickory_proto::op::{Message, OpCode, ResponseCode};

use crate::answer::{Ask, answer, reply};
use crate::challenges::Challenges;
use crate::declared::Declared;
use crate::held::Held;
use crate::keys::Keys;
use crate::tsig::{self, Seen, Signed};
use crate::update;
use crate::zones::Zone;

pub struct Leader {
    pub declared: Declared,
    pub secondaries: Vec<IpAddr>,
    /// Where NOTIFY goes when a zone changes.
    pub targets: Vec<SocketAddr>,
    pub keys: Keys,
    pub built: Mutex<Vec<Zone>>,
    pub challenges: Mutex<Challenges>,
    pub held: RwLock<Held>,
    pub seen: Mutex<Seen>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one request gets: the reply messages, and the zones it changed.
#[derive(Default)]
pub struct Handled {
    pub replies: Vec<Vec<u8>>,
    pub changed: Vec<String>,
}

impl Leader {
    pub fn new(
        declared: Declared,
        secondaries: Vec<IpAddr>,
        targets: Vec<SocketAddr>,
        keys: Keys,
    ) -> Leader {
        Leader {
            declared,
            secondaries,
            targets,
            keys,
            built: Mutex::default(),
            challenges: Mutex::default(),
            held: RwLock::default(),
            seen: Mutex::default(),
        }
    }

    /// Serves a fresh build; returns the zones that changed.
    pub fn rebuilt(&self, zones: Vec<Zone>, now: u32) -> Vec<String> {
        *lock(&self.built) = zones;
        self.refresh(now)
    }

    /// Puts the last build and the challenges together and serves them.
    fn refresh(&self, now: u32) -> Vec<String> {
        let mut zones = lock(&self.built).clone();
        let mut challenges = lock(&self.challenges);
        challenges.expire(now);
        challenges.put_in(&mut zones);
        let mut held = self.held.write().unwrap_or_else(|e| e.into_inner());
        held.update(zones, now)
    }

    /// Answers one request, from `from`, over TCP or not.
    pub fn handle(&self, from: IpAddr, tcp: bool, bytes: &[u8], now: u32) -> Handled {
        let Ok(request) = Message::from_vec(bytes) else {
            return Handled::default();
        };
        if request.metadata.op_code == OpCode::Update {
            return self.update(&request, bytes, now);
        }
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        let ask = Ask {
            declared: &self.declared,
            held: &held,
            from,
            tcp,
            secondaries: &self.secondaries,
        };
        let replies = answer(&ask, &request);
        Handled {
            replies,
            changed: Vec::new(),
        }
    }
}

impl Leader {
    /// An update: check the signature, then the changes, then make them.
    fn update(&self, request: &Message, bytes: &[u8], now: u32) -> Handled {
        let signed = tsig::check(&self.keys, request, bytes, u64::from(now));
        let (code, changed) = match &signed {
            Signed::Good { mac, .. } => self.apply(request, mac, now),
            Signed::Unsigned => (ResponseCode::Refused, Vec::new()),
            _ => (ResponseCode::NotAuth, Vec::new()),
        };
        log(request, &signed, code);
        let out = tsig::seal(reply(request, code), &signed, u64::from(now));
        Handled {
            replies: out.into_iter().collect(),
            changed,
        }
    }

    /// Makes a well-signed update's changes, unless it was seen before.
    fn apply(&self, request: &Message, mac: &[u8], now: u32) -> (ResponseCode, Vec<String>) {
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        let changes = match update::changes(&held, request) {
            Ok(changes) => changes,
            Err(code) => return (code, Vec::new()),
        };
        drop(held);
        if !lock(&self.seen).first(mac, u64::from(now)) {
            return (ResponseCode::NoError, Vec::new());
        }
        if !lock(&self.challenges).apply_all(&changes, now) {
            return (ResponseCode::Refused, Vec::new());
        }
        (ResponseCode::NoError, self.refresh(now))
    }
}

/// One line per update: whose key, which zone, how it went (no values).
fn log(request: &Message, signed: &Signed, code: ResponseCode) {
    let key = match signed {
        Signed::Good { signer, .. } | Signed::BadTime { signer, .. } | Signed::BadSig(signer) => {
            signer.signer_name().to_ascii()
        }
        Signed::UnknownKey(name) => format!("unknown key {name}"),
        Signed::Unsigned => "unsigned".into(),
    };
    let zone = request.queries.first().map(|q| q.name().to_ascii());
    println!("update {} by {key}: {code}", zone.unwrap_or_default());
}
