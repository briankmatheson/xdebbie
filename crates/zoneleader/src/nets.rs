// SPDX-License-Identifier: GPL-3.0-or-later
//! Who may transfer a zone: addresses, or networks written `ADDR/BITS`
//! (a Kubernetes pod network, whose addresses change).

use std::net::IpAddr;
use std::str::FromStr;

/// One address, or one network.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Net {
    addr: IpAddr,
    bits: u8,
}

impl FromStr for Net {
    type Err = String;

    fn from_str(text: &str) -> Result<Net, String> {
        let (addr, bits) = text.split_once('/').unwrap_or((text, ""));
        let addr: IpAddr = addr
            .parse()
            .map_err(|_| format!("not an address: {text}"))?;
        let most = if addr.is_ipv4() { 32 } else { 128 };
        let bits = match bits {
            "" => most,
            b => b
                .parse()
                .ok()
                .filter(|b| *b <= most)
                .ok_or(format!("bad bits: {text}"))?,
        };
        Ok(Net { addr, bits })
    }
}

impl From<IpAddr> for Net {
    fn from(addr: IpAddr) -> Net {
        let bits = if addr.is_ipv4() { 32 } else { 128 };
        Net { addr, bits }
    }
}

impl Net {
    /// The address, if this is one address rather than a network.
    pub fn single(&self) -> Option<IpAddr> {
        let most = if self.addr.is_ipv4() { 32 } else { 128 };
        (self.bits == most).then_some(self.addr)
    }

    /// Whether `ip` is this address, or in this network.
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (ours, theirs) = match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(a.to_bits()), u128::from(b.to_bits())),
            (IpAddr::V6(a), IpAddr::V6(b)) => (a.to_bits(), b.to_bits()),
            _ => return false,
        };
        let width = if ip.is_ipv4() { 32 } else { 128 };
        let shift = width - u32::from(self.bits);
        shift == width || ours >> shift == theirs >> shift
    }
}

/// Whether any of the networks holds `ip`.
pub fn allowed(nets: &[Net], ip: IpAddr) -> bool {
    nets.iter().any(|n| n.contains(ip))
}
