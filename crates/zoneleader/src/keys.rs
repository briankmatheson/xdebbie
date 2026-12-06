// SPDX-License-Identifier: GPL-3.0-or-later
//! The TSIG keys that may sign updates (RFC 8945). They live in a folder,
//! as a mounted Kubernetes Secret does: one file per key, named after the
//! key, holding its secret in base64. HMAC-SHA256 only, and at least 32
//! bytes of secret. A secret is never printed.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use hickory_proto::rr::Name;
use hickory_proto::rr::TSigner;
use hickory_proto::rr::rdata::tsig::TsigAlgorithm;

/// How far a signature's time may be from ours, in seconds (RFC 8945
/// suggests 300).
pub const FUDGE: u16 = 300;

/// The shortest secret accepted: as long as the HMAC-SHA256 output.
const SHORTEST: usize = 32;

#[derive(Default)]
pub struct Keys {
    signers: BTreeMap<String, TSigner>,
}

/// A key's name as the map holds it: lower case, no trailing dot.
fn key_of(name: &str) -> String {
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn signer(name: &str, secret_b64: &str) -> Result<TSigner> {
    let secret = STANDARD
        .decode(secret_b64.trim())
        .with_context(|| format!("the key {name}: not base64"))?;
    if secret.len() < SHORTEST {
        bail!("the key {name}: shorter than {SHORTEST} bytes");
    }
    let dns_name = Name::from_ascii(format!("{}.", key_of(name)))
        .with_context(|| format!("the key name {name:?}"))?;
    TSigner::new(secret, TsigAlgorithm::HmacSha256, dns_name, FUDGE)
        .map_err(|e| anyhow::anyhow!("the key {name}: {e}"))
}

impl Keys {
    /// Reads every key in `dir`, skipping the dot-files a Secret mount adds.
    pub fn from_dir(dir: &Path) -> Result<Keys> {
        let mut keys = Keys::default();
        for entry in std::fs::read_dir(dir).with_context(|| dir.display().to_string())? {
            let path = entry?.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name.starts_with('.') || path.is_dir() {
                continue;
            }
            let text = std::fs::read_to_string(&path).with_context(|| name.to_string())?;
            keys.signers.insert(key_of(name), signer(name, &text)?);
        }
        Ok(keys)
    }

    /// The key a request names, if it is one of ours.
    pub fn get(&self, name: &Name) -> Option<&TSigner> {
        self.signers.get(&key_of(&name.to_ascii()))
    }

    /// The keys' names (never their secrets), for the log.
    pub fn names(&self) -> Vec<&str> {
        self.signers.keys().map(String::as_str).collect()
    }

    #[cfg(test)]
    pub fn one(name: &str, secret_b64: &str) -> Keys {
        let mut keys = Keys::default();
        keys.signers
            .insert(key_of(name), signer(name, secret_b64).unwrap());
        keys
    }
}
