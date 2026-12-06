// SPDX-License-Identifier: GPL-3.0-or-later
//! `GET /v1/dns`: what a DNS zone needs to know, and nothing more.
//!
//! The four answers a zone is built from (`/v1/vms`, `/v1/hosts`,
//! `/v1/mesh`, `/v1/network`), cut down to names and addresses, in the same
//! shapes. A VM's user data, a box's capacity, WireGuard keys: none of it
//! is here. The `dns_token_file` token opens this route and no other.

use axum::Json;
use axum::extract::State;
use serde_json::{Value, json};
use xdebbie_core::{Host, Vm};

use super::App;

/// A VM: its name and mesh addresses.
fn vm(v: &Vm) -> Value {
    let internal: Vec<Value> = v
        .addresses
        .iter()
        .filter(|a| a.kind == "InternalIP")
        .map(|a| json!({"type": a.kind, "address": a.address}))
        .collect();
    json!({"spec": {"name": v.spec.name}, "ip": v.ip, "addresses": internal})
}

/// A box: its name and its libvirt URI (which holds its mesh address).
fn host(h: &Host) -> Value {
    json!({"name": h.name, "uri": h.uri})
}

/// This box's peers: their number and WireGuard endpoint (LAN address).
async fn peers(a: &App) -> Value {
    let (spec, _) = a.mesh.get().await;
    let list: Vec<Value> = spec
        .peers
        .iter()
        .map(|p| json!({"box": p.box_id, "endpoint": p.endpoint}))
        .collect();
    json!({"spec": {"peers": list}})
}

/// Addresses DHCP never hands out (they get names of their own).
fn reserved(a: &App) -> Value {
    let list = a
        .dhcp
        .as_ref()
        .map(|d| d.status().reserved)
        .unwrap_or_default();
    json!({"reserved": list})
}

pub async fn names(State(a): State<App>) -> Json<Value> {
    let store = a.store.read().await;
    let vms: Vec<Value> = store.vms.values().map(vm).collect();
    let hosts: Vec<Value> = store.hosts.values().map(host).collect();
    let mesh = peers(&a).await;
    Json(json!({"vms": vms, "hosts": hosts, "mesh": mesh, "network": reserved(&a)}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a_vm() -> Vm {
        serde_json::from_value(json!({
            "id": "6f1c1d2e-0000-4000-8000-000000000001",
            "spec": {"name": "web-1", "vcpus": 1, "memoryMib": 512, "diskGib": 10, "image": "img",
                     "userData": "#cloud-config\njoin_token: SECRET", "labels": {"a": "b"}},
            "phase": "Running", "power": "On", "ip": "192.0.2.7",
            "addresses": [{"type": "InternalIP", "address": "192.0.2.7"},
                          {"type": "ExternalIP", "address": "198.51.100.7"}],
            "created": "2026-01-01T00:00:00Z", "updated": "2026-01-01T00:00:00Z"
        }))
        .unwrap()
    }

    #[test]
    fn a_vm_is_its_name_and_mesh_addresses_only() {
        let got = vm(&a_vm());
        assert_eq!(
            got,
            json!({"spec": {"name": "web-1"}, "ip": "192.0.2.7",
                   "addresses": [{"type": "InternalIP", "address": "192.0.2.7"}]})
        );
        assert!(!got.to_string().contains("SECRET"));
    }
}
