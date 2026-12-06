// SPDX-License-Identifier: GPL-3.0-or-later
use serde_json::json;

use crate::declared::Declared;
use crate::names::{BadName, check};
use crate::xdebbie::Said;
use crate::{zonefile, zones};

mod serving;
mod updates;

pub(super) fn declared() -> Declared {
    Declared::from_json(
        r#"{"domain": "example.org", "mesh": "mesh.example.org", "lan": "lan.example.org",
            "reverse": "23.10.in-addr.arpa", "ns": "ns.mesh.example.org", "ns_address": "10.23.0.1",
            "services": {"ca": "10.23.0.13", "registry": "10.23.0.12"},
            "apex": {"ca": "10.23.0.13"},
            "reserved_names": {"10.23.0.9": "cluster-api"},
            "lan_hosts": {"box1": "192.0.2.11"}}"#,
    )
    .unwrap()
}

pub(super) fn said() -> Said {
    Said {
        vms: json!([{"spec": {"name": "web-1.mesh.example.org"}, "ip": "10.23.0.50"},
                    {"spec": {"name": "db-1"}, "addresses": [{"type": "InternalIP", "address": "10.23.0.51"}]},
                    {"spec": {"name": "registry"}, "ip": "10.23.0.60"},
                    {"spec": {"name": "*"}, "ip": "10.23.0.61"}]),
        hosts: json!([{"name": "box1.example.org", "uri": "qemu:///system"},
                      {"name": "box2", "uri": "qemu+tls://10.23.2.1/system"}]),
        mesh: json!({"spec": {"peers": [{"box": 2, "endpoint": "192.0.2.12:51820"}]}}),
        network: json!({"reserved": ["10.23.0.9", "10.23.0.13", "10.23.0.247"]}),
    }
}

fn records(zone: &zones::Zone) -> Vec<String> {
    zone.records
        .iter()
        .map(|(o, k, v)| format!("{o} {k} {v}"))
        .collect()
}

#[test]
fn names_are_plain_labels_and_never_wildcards() {
    assert_eq!(check("*"), Err(BadName::Wildcard("*".into())));
    assert_eq!(check("*.apps"), Err(BadName::Wildcard("*.apps".into())));
    for bad in ["", "-a", "a-", "a.b", "a b", &"x".repeat(64)] {
        assert!(matches!(check(bad), Err(BadName::NotALabel(_))), "{bad:?}");
    }
    assert_eq!(check("eyrie-5"), Ok(()));
}

#[test]
fn a_wildcard_in_the_declared_list_refuses_it() {
    let bad = r#"{"domain": "d", "mesh": "m", "reverse": "r", "ns": "n", "ns_address": "10.0.0.1",
                  "services": {"*": "10.0.0.2"}}"#;
    assert!(Declared::from_json(bad).is_err());
}

#[test]
fn the_mesh_zone_layers_names_and_a_vm_wins() {
    let all = zones::build(&declared(), &said());
    assert_eq!(
        records(&all[0]),
        [
            "box1 A 10.23.0.1",
            "box2 A 10.23.2.1",
            "ca A 10.23.0.13",
            "cluster-api A 10.23.0.9",
            "db-1 A 10.23.0.51",
            "ns A 10.23.0.1",
            "registry A 10.23.0.60",
            "reserved-0-247 A 10.23.0.247",
            "web-1 A 10.23.0.50",
        ]
    );
}

#[test]
fn the_lan_zone_comes_from_the_peer_endpoints() {
    let all = zones::build(&declared(), &said());
    assert_eq!(all[1].origin, "lan.example.org");
    assert_eq!(records(&all[1]), ["box1 A 192.0.2.11", "box2 A 192.0.2.12"]);
}

#[test]
fn every_ptr_comes_from_a_name_and_the_order_decides() {
    let all = zones::build(&declared(), &said());
    let m = |n: &str| format!("{n}.mesh.example.org.");
    let want: Vec<String> = [
        ("1.0", m("box1")),
        ("9.0", m("cluster-api")),
        ("12.0", m("registry")),
        ("13.0", "ca.example.org.".to_string()),
        ("50.0", m("web-1")),
        ("51.0", m("db-1")),
        ("60.0", m("registry")),
        ("247.0", m("reserved-0-247")),
        ("1.2", m("box2")),
    ]
    .iter()
    .map(|(o, v)| format!("{o} PTR {v}"))
    .collect();
    assert_eq!(records(&all[2]), want);
}

#[test]
fn an_address_outside_the_reverse_zone_gets_no_ptr() {
    let mut d = declared();
    d.services
        .insert("outside".into(), "192.0.2.5".parse().unwrap());
    let all = zones::build(&d, &said());
    assert!(
        all[2]
            .records
            .iter()
            .all(|(_, _, v)| !v.starts_with("outside."))
    );
}

#[test]
fn zone_text_has_the_old_layout() {
    let d = declared();
    let zone = zones::Zone {
        origin: d.mesh.clone(),
        records: vec![("ca".into(), "A", "10.23.0.13".into())],
    };
    let text = zonefile::text(&d, &zone, 42);
    assert_eq!(
        text,
        "$ORIGIN mesh.example.org.\n$TTL 60\n\
         @\tIN SOA\tns.mesh.example.org. hostmaster.example.org. (42 3600 900 1209600 60)\n\
         @\tIN NS\tns.mesh.example.org.\nca\tIN A\t10.23.0.13\n"
    );
    assert_eq!(zonefile::without_soa(&text).len(), 4);
}

#[test]
fn a_declared_zone_has_its_names_and_no_wildcard() {
    let mut d = declared();
    let gateway = "10.23.0.240".parse().unwrap();
    let names = [("@".to_string(), gateway), ("ssh.git".to_string(), gateway)];
    d.zones.insert("apps.example.org".into(), names.into());
    let all = zones::build(&d, &said());
    assert_eq!(all[2].origin, "apps.example.org");
    assert_eq!(
        records(&all[2]),
        ["@ A 10.23.0.240", "ssh.git A 10.23.0.240"]
    );
    assert_eq!(all[3].origin, "23.10.in-addr.arpa");
    let wild = r#"{"domain": "d", "mesh": "m", "reverse": "r", "ns": "n", "ns_address": "10.0.0.1",
                   "zones": {"apps.d": {"*.x": "10.0.0.2"}}}"#;
    assert!(Declared::from_json(wild).is_err());
}
