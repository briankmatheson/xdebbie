// SPDX-License-Identifier: GPL-3.0-or-later
//! Checking a signed request and signing the reply (RFC 8945). hickory
//! checks the MAC; the time is ours to check ("Time checking is not
//! performed in the TSIG implementation but by the caller").
//!
//! The replies follow RFC 8945 5.3.2 and 5.4: an unknown key gets an
//! unsigned BADKEY, a bad MAC an unsigned BADSIG, a time outside the
//! window a signed BADTIME, and everything else a signed reply.

use std::collections::BTreeMap;

use hickory_proto::op::Message;
use hickory_proto::rr::rdata::tsig::{TsigAlgorithm, TsigError};
use hickory_proto::rr::{Name, TSigResponseContext, TSigner};

use crate::keys::{FUDGE, Keys};

/// What a request's signature turned out to be.
pub enum Signed {
    Good { signer: TSigner, mac: Vec<u8> },
    Unsigned,
    UnknownKey(Name),
    BadSig(TSigner),
    BadTime { signer: TSigner, mac: Vec<u8> },
}

/// Checks the request's signature: key, MAC, then time.
pub fn check(keys: &Keys, request: &Message, bytes: &[u8], now: u64) -> Signed {
    let Some(sig) = request.signature() else {
        return Signed::Unsigned;
    };
    let known = keys.get(&sig.name);
    let Some(signer) = known.filter(|_| sig.data.algorithm == TsigAlgorithm::HmacSha256) else {
        return Signed::UnknownKey(sig.name.clone());
    };
    match signer.verify_message_byte(bytes, None, true) {
        Err(_) => Signed::BadSig(signer.clone()),
        Ok((mac, time, _)) if now.abs_diff(time) > u64::from(FUDGE) => Signed::BadTime {
            signer: signer.clone(),
            mac,
        },
        Ok((mac, _, _)) => Signed::Good {
            signer: signer.clone(),
            mac,
        },
    }
}

/// The reply as wire bytes, signed as the request's signature calls for.
pub fn seal(mut reply: Message, signed: &Signed, now: u64) -> Option<Vec<u8>> {
    let id = reply.metadata.id;
    let context = match signed {
        Signed::Unsigned => return reply.to_vec().ok(),
        Signed::Good { signer, mac } => {
            TSigResponseContext::new(id, now, signer.clone(), mac.clone(), None)
        }
        Signed::BadTime { signer, mac } => TSigResponseContext::new(
            id,
            now,
            signer.clone(),
            mac.clone(),
            Some(TsigError::BadTime),
        ),
        Signed::BadSig(signer) => TSigResponseContext::bad_signature(id, now, signer.clone()),
        Signed::UnknownKey(name) => TSigResponseContext::unknown_key(id, now, name.clone()),
    };
    let unsigned = reply.to_vec().ok()?;
    reply.set_signature(context.sign(&unsigned).ok()?);
    reply.to_vec().ok()
}

/// The MACs of the updates already done, so a copy of one sent again
/// (within the time window it could pass the check) changes nothing.
#[derive(Default)]
pub struct Seen {
    macs: BTreeMap<Vec<u8>, u64>,
}

impl Seen {
    /// True the first time a MAC is seen; forgets MACs too old to pass.
    pub fn first(&mut self, mac: &[u8], now: u64) -> bool {
        let window = 2 * u64::from(FUDGE);
        self.macs.retain(|_, at| now.saturating_sub(*at) <= window);
        self.macs.insert(mac.to_vec(), now).is_none()
    }
}
