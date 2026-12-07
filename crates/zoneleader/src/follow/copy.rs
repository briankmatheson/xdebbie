// SPDX-License-Identifier: GPL-3.0-or-later
//! A follower's copy of one zone. It is kept as the zone transfer's own
//! messages, so the copy on disk is read back exactly the way it came off
//! the wire, and a copy is only ever a whole transfer: the zone's SOA first
//! and last, the same serial both times, every record inside the zone.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use hickory_proto::op::{Message, ResponseCode};
use hickory_proto::rr::{Name, RData, Record};

/// One zone as the leader last sent it.
#[derive(Clone, Debug)]
pub struct Copy {
    pub origin: Name,
    pub serial: u32,
    /// The zone, SOA first (the closing SOA is dropped).
    pub records: Vec<Record>,
    /// The transfer's messages, as they are saved.
    pub wire: Vec<Vec<u8>>,
}

/// The SOA's serial, if `record` is an SOA.
pub fn serial_of(record: Option<&Record>) -> Option<u32> {
    match &record?.data {
        RData::SOA(soa) => Some(soa.serial),
        _ => None,
    }
}

/// Every answer in the transfer's messages, in order.
fn answers(wire: &[Vec<u8>]) -> Result<Vec<Record>> {
    let mut records = Vec::new();
    for bytes in wire {
        let message = Message::from_vec(bytes).context("a transfer message")?;
        let code = message.metadata.response_code;
        if code != ResponseCode::NoError {
            bail!("the leader said {code}");
        }
        records.extend(message.answers);
    }
    Ok(records)
}

impl Copy {
    /// The copy a whole transfer of `origin` makes; an error for anything less.
    pub fn from_wire(origin: &Name, wire: Vec<Vec<u8>>) -> Result<Copy> {
        let mut records = answers(&wire)?;
        let first = serial_of(records.first()).context("no SOA first")?;
        let last = serial_of(records.last()).context("no SOA last")?;
        if records.len() < 2 || first != last || records[0].name != *origin {
            bail!("{origin}: not a whole transfer");
        }
        if let Some(r) = records.iter().find(|r| !origin.zone_of(&r.name)) {
            bail!("{origin}: {} is outside the zone", r.name);
        }
        records.pop();
        let origin = origin.clone();
        Ok(Copy {
            origin,
            serial: first,
            records,
            wire,
        })
    }
}

/// Where the copy of `origin` is kept in `dir`.
pub fn path(dir: &Path, origin: &Name) -> PathBuf {
    let name = origin.to_lowercase().to_ascii();
    dir.join(format!("{}.axfr", name.trim_end_matches('.')))
}

/// The messages one after another, each after its two-byte length (as
/// over TCP).
fn encode(wire: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    for message in wire {
        let len = u16::try_from(message.len()).unwrap_or(u16::MAX);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(message);
    }
    out
}

fn decode(mut bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
    let mut wire = Vec::new();
    while let [hi, lo, rest @ ..] = bytes {
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        let message = rest.get(..len).context("a cut-off message")?;
        wire.push(message.to_vec());
        bytes = &rest[len..];
    }
    if !bytes.is_empty() {
        bail!("a stray byte at the end");
    }
    Ok(wire)
}

/// Writes the copy next to its old one, then puts it in its place, so a
/// crash leaves the old copy or the new one, never half of one.
pub fn save(dir: &Path, copy: &Copy) -> Result<()> {
    let path = path(dir, &copy.origin);
    let fresh = path.with_extension("axfr.new");
    std::fs::write(&fresh, encode(&copy.wire)).with_context(|| fresh.display().to_string())?;
    std::fs::rename(&fresh, &path).with_context(|| path.display().to_string())
}

/// The copy of `origin` saved in `dir`, if there is one.
pub fn load(dir: &Path, origin: &Name) -> Result<Option<Copy>> {
    let path = path(dir, origin);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| path.display().to_string()),
    };
    let wire = decode(&bytes).with_context(|| path.display().to_string())?;
    Copy::from_wire(origin, wire).map(Some)
}
