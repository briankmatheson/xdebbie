// SPDX-License-Identifier: GPL-3.0-or-later
//! The leader's state, and what it does with one request: a question
//! (answer.rs) or a signed update (update.rs, tsig.rs).
//!
//! The zones served are the last build from xdebbied and the declared list,
//! plus the challenges; their serials come from the store (store.rs), which
//! replicas share.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, RwLock};

use anyhow::Result;
use hickory_proto::op::{Message, OpCode, ResponseCode};

use crate::answer::{Ask, answer, reply};
use crate::declared::Declared;
use crate::held::Held;
use crate::keys::Keys;
use crate::nets::Net;
use crate::store::Store;
use crate::tsig::{self, Signed};
use crate::update;
use crate::zones::Zone;

pub struct Leader {
    pub declared: Declared,
    /// Who may transfer a zone, besides the boxes.
    pub secondaries: Vec<Net>,
    /// Where NOTIFY goes when a zone changes, besides the boxes.
    pub targets: Vec<SocketAddr>,
    /// The boxes xdebbied last listed: each may transfer the zones and is
    /// told when one changes, with nothing to set per site.
    pub boxes: RwLock<Vec<IpAddr>>,
    pub keys: Keys,
    pub store: Store,
    pub built: Mutex<Vec<Zone>>,
    pub held: RwLock<Held>,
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
        secondaries: Vec<Net>,
        targets: Vec<SocketAddr>,
        keys: Keys,
        store: Store,
    ) -> Leader {
        Leader {
            declared,
            secondaries,
            targets,
            keys,
            store,
            boxes: RwLock::default(),
            built: Mutex::default(),
            held: RwLock::default(),
        }
    }

    /// The boxes xdebbied lists now.
    pub fn set_boxes(&self, boxes: Vec<IpAddr>) {
        *self.boxes.write().unwrap_or_else(|e| e.into_inner()) = boxes;
    }

    /// Who may transfer a zone: the secondaries set, and every box.
    fn copiers(&self) -> Vec<Net> {
        let boxes = self.boxes.read().unwrap_or_else(|e| e.into_inner());
        let mut all = self.secondaries.clone();
        all.extend(boxes.iter().copied().map(Net::from));
        all
    }

    /// Where NOTIFY goes: the targets set, and every box on port 53.
    pub fn notify_targets(&self) -> Vec<SocketAddr> {
        let boxes = self.boxes.read().unwrap_or_else(|e| e.into_inner());
        let mut all = self.targets.clone();
        for ip in boxes.iter() {
            let to = SocketAddr::new(*ip, 53);
            if !all.contains(&to) {
                all.push(to);
            }
        }
        all
    }

    /// Serves a fresh build; returns the zones whose serial moved.
    pub async fn rebuilt(&self, zones: Vec<Zone>, now: u32) -> Result<Vec<String>> {
        *self.built.lock().unwrap_or_else(|e| e.into_inner()) = zones;
        self.refresh(now).await
    }

    /// Puts the last build and the challenges together and serves them.
    async fn refresh(&self, now: u32) -> Result<Vec<String>> {
        let mut zones = self.built.lock().unwrap_or_else(|e| e.into_inner()).clone();
        self.store.challenges(now).await?.put_in(&mut zones);
        let mut changed = Vec::new();
        for zone in zones {
            let serial = self
                .store
                .serial(&zone.origin, &zone.content(), now)
                .await?;
            let origin = zone.origin.clone();
            if self
                .held
                .write()
                .unwrap_or_else(|e| e.into_inner())
                .put(zone, serial)
            {
                changed.push(origin);
            }
        }
        Ok(changed)
    }

    /// Answers one request, from `from`, over TCP or not.
    pub async fn handle(&self, from: IpAddr, tcp: bool, bytes: &[u8], now: u32) -> Handled {
        let Ok(request) = Message::from_vec(bytes) else {
            return Handled::default();
        };
        if request.metadata.op_code == OpCode::Update {
            return self.update(&request, bytes, now).await;
        }
        let copiers = self.copiers();
        let held = self.held.read().unwrap_or_else(|e| e.into_inner());
        let ask = Ask {
            declared: &self.declared,
            held: &held,
            from,
            tcp,
            secondaries: &copiers,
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
    async fn update(&self, request: &Message, bytes: &[u8], now: u32) -> Handled {
        let signed = tsig::check(&self.keys, request, bytes, u64::from(now));
        let (code, changed) = match &signed {
            Signed::Good { mac, .. } => self.apply(request, mac, now).await.unwrap_or_else(|e| {
                eprintln!("update: {e:#}");
                (ResponseCode::ServFail, Vec::new())
            }),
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
    async fn apply(
        &self,
        request: &Message,
        mac: &[u8],
        now: u32,
    ) -> Result<(ResponseCode, Vec<String>)> {
        let asked = update::changes(
            &self.held.read().unwrap_or_else(|e| e.into_inner()),
            request,
        );
        let changes = match asked {
            Ok(changes) => changes,
            Err(code) => return Ok((code, Vec::new())),
        };
        if !self.store.first(mac, now).await? {
            return Ok((ResponseCode::NoError, Vec::new()));
        }
        if !self.store.apply(&changes, now).await? {
            return Ok((ResponseCode::Refused, Vec::new()));
        }
        Ok((ResponseCode::NoError, self.refresh(now).await?))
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
