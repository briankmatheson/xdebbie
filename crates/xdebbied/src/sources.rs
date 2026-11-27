// SPDX-License-Identifier: GPL-3.0-or-later
//! Where a setting comes from: `xdebbied.toml`, or a file the API saved.
//!
//! Three API calls save what they set beside `state_file`, and with
//! `api_overrides_configfile = true` (the default) that file beats
//! `xdebbied.toml` at every start:
//!
//! | API | saves | stands in for |
//! |---|---|---|
//! | `PUT /v1/settings` | `settings.json` | `enable_discovery`, `[network] mesh_routed` |
//! | `PUT /v1/mesh` | `mesh.json` | `[mesh]` |
//! | `PUT /v1/client-config` | `client-config.json` | `[clients]` |
//!
//! With `api_overrides_configfile = false` the config file wins at start and
//! an API change lasts until the next start. Either way the start logs every
//! value the two disagree on, naming both and the one in use, and
//! `GET /v1/config/sources` (`xdctl config sources`) says the same. This
//! module works that out; each owner (settings.rs, mesh, client_config.rs)
//! still decides what it runs with. docs/reference/settings-sources.md.
//!
//! Why (2026-11-25, 2026-11-27): timesink ran with discovery off for days
//! while its file said `enable_discovery = true`, and both boxes ran the
//! mesh with `fdb = "learn"` while their files said `"derived"`, with not a
//! word in the log either time.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tracing::{info, warn};

use crate::config::Config;

/// The longest a value is shown in a log line; longer is cut with "...".
const SHOW_MAX: usize = 80;

/// The three files the API saves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Saved {
    Settings,
    Mesh,
    Clients,
}

impl Saved {
    pub const ALL: [Saved; 3] = [Saved::Settings, Saved::Mesh, Saved::Clients];

    /// Its file name, beside `state_file`.
    pub fn file(self) -> &'static str {
        match self {
            Saved::Settings => "settings.json",
            Saved::Mesh => "mesh.json",
            Saved::Clients => "client-config.json",
        }
    }

    /// The prefix of its keys in log lines: `mesh.fdb`.
    pub fn prefix(self) -> &'static str {
        match self {
            Saved::Settings => "settings",
            Saved::Mesh => "mesh",
            Saved::Clients => "clients",
        }
    }

    /// What it stands in for in `xdebbied.toml`.
    pub fn section(self) -> &'static str {
        match self {
            Saved::Settings => "enable_discovery, [network] mesh_routed",
            Saved::Mesh => "[mesh]",
            Saved::Clients => "[clients]",
        }
    }

    /// The call that writes it.
    pub fn api(self) -> &'static str {
        match self {
            Saved::Settings => "PUT /v1/settings",
            Saved::Mesh => "PUT /v1/mesh",
            Saved::Clients => "PUT /v1/client-config",
        }
    }
}

/// One value the config file and a saved file disagree on, each shown as
/// JSON (`"(not set)"` when one side has no such key).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Diff {
    pub key: String,
    pub toml: String,
    pub saved: String,
}

/// One saved file, as the start found it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub which: Saved,
    pub path: String,
    pub present: bool,
    /// It beats the config file: present, readable, and
    /// `api_overrides_configfile = true`.
    pub in_effect: bool,
    pub section: String,
    pub api: String,
    /// Why it could not be used, if it is present and unreadable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
    pub differs: Vec<Diff>,
}

/// All three, and the setting that decides between file and API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sources {
    pub api_overrides_configfile: bool,
    pub files: Vec<Source>,
}

/// Every value that differs between two documents, by dotted key. Objects
/// are walked; anything else (lists too) is one value.
pub fn differences(toml: &Value, saved: &Value) -> Vec<Diff> {
    let (mut a, mut b) = (BTreeMap::new(), BTreeMap::new());
    flatten("", toml, &mut a);
    flatten("", saved, &mut b);
    let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
    keys.into_iter()
        .filter(|k| a.get(*k) != b.get(*k))
        .map(|k| Diff {
            key: k.clone(),
            toml: show(a.get(k)),
            saved: show(b.get(k)),
        })
        .collect()
}

fn flatten(prefix: &str, v: &Value, out: &mut BTreeMap<String, Value>) {
    match v {
        Value::Object(m) if !m.is_empty() => {
            for (k, v) in m {
                let key = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                flatten(&key, v, out);
            }
        }
        // a missing section and an empty one say the same
        Value::Null | Value::Object(_) => {}
        _ => {
            out.insert(prefix.to_string(), v.clone());
        }
    }
}

/// A value as a log line shows it: JSON, a long list as its length, cut at
/// SHOW_MAX characters.
fn show(v: Option<&Value>) -> String {
    let s = match v {
        None => return "(not set)".into(),
        Some(Value::Array(a)) if a.len() > 3 => format!("[{} entries]", a.len()),
        Some(v) => v.to_string(),
    };
    if s.chars().count() > SHOW_MAX {
        format!("{}...", s.chars().take(SHOW_MAX - 3).collect::<String>())
    } else {
        s
    }
}

/// The start's line for one disagreement:
/// `mesh.fdb: xdebbied.toml says "derived", mesh.json (API) says "learn";
/// using "learn" (api_overrides_configfile = true)`.
pub fn warn_line(which: Saved, d: &Diff, overrides: bool) -> String {
    let used = if overrides { &d.saved } else { &d.toml };
    format!(
        "{}.{}: xdebbied.toml says {}, {} (API) says {}; using {used} (api_overrides_configfile = {overrides})",
        which.prefix(),
        d.key,
        d.toml,
        which.file(),
        d.saved,
    )
}

/// The start's one summary line, or None when the API saved nothing.
pub fn summary_line(s: &Sources) -> Option<String> {
    let present: Vec<&str> = s
        .files
        .iter()
        .filter(|f| f.present)
        .map(|f| f.which.file())
        .collect();
    if present.is_empty() {
        return None;
    }
    let list = present.join(", ");
    Some(if s.api_overrides_configfile {
        format!(
            "config sources: {list} (saved by the API) override xdebbied.toml (api_overrides_configfile = true)"
        )
    } else {
        format!(
            "config sources: xdebbied.toml wins; {list} (saved by the API) not used at start (api_overrides_configfile = false)"
        )
    })
}

/// Every line the start logs about where settings come from, in order:
/// the summary (info), then one per disagreement or unreadable file (warn).
pub fn lines(s: &Sources) -> (Option<String>, Vec<String>) {
    let mut warns = Vec::new();
    for f in &s.files {
        if let Some(p) = &f.problem {
            warns.push(format!(
                "{}: {} is present but not used: {p}",
                f.which.prefix(),
                f.which.file()
            ));
            continue;
        }
        for d in &f.differs {
            warns.push(warn_line(f.which, d, s.api_overrides_configfile));
        }
    }
    (summary_line(s), warns)
}

/// Log them (once per config load).
pub fn log(s: &Sources) {
    let (summary, warns) = lines(s);
    if let Some(l) = summary {
        info!("{l}");
    }
    for l in warns {
        warn!("{l}");
    }
}

/// What the logs say when an API call saves a file that will not be used
/// at the next start, or None when it will.
pub fn put_note(which: Saved, overrides: bool) -> Option<String> {
    (!overrides).then(|| {
        format!(
            "{}: saved to {} and in use now, until the next start: then xdebbied.toml's {} wins again (api_overrides_configfile = false)",
            which.api(),
            which.file(),
            which.section()
        )
    })
}

/// Read one saved file: Ok(None) when there is none.
fn read_json(path: &Path) -> Result<Option<Value>, String> {
    match std::fs::read_to_string(path) {
        Ok(t) => serde_json::from_str(&t)
            .map(Some)
            .map_err(|e| format!("not JSON: {e}")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read it: {e}")),
    }
}

/// One file against its part of the config. `toml` is the config's side,
/// `tidy` turns the saved document into what its owner would run with (or
/// says why it can't).
fn one(
    which: Saved,
    path: &Path,
    toml: Value,
    overrides: bool,
    tidy: impl Fn(Value) -> Result<Value, String>,
) -> Source {
    let (present, problem, saved) = match read_json(path).and_then(|v| v.map(&tidy).transpose()) {
        Ok(Some(v)) => (true, None, Some(v)),
        Ok(None) => (false, None, None),
        Err(e) => (path.exists(), Some(e), None),
    };
    Source {
        which,
        path: path.display().to_string(),
        present,
        in_effect: present && problem.is_none() && overrides,
        section: which.section().into(),
        api: which.api().into(),
        differs: saved.map(|s| differences(&toml, &s)).unwrap_or_default(),
        problem,
    }
}

/// Where each setting comes from, for `cfg` as read from `xdebbied.toml`
/// (before anything saved is laid over it).
pub fn gather(cfg: &Config) -> Sources {
    let overrides = cfg.api_overrides_configfile;
    let to_value = |v: Result<Value, serde_json::Error>| v.map_err(|e| e.to_string());
    let settings = one(
        Saved::Settings,
        &crate::settings::path_for(cfg),
        serde_json::to_value(crate::settings::current(cfg)).unwrap_or_default(),
        overrides,
        |v| {
            to_value(
                serde_json::from_value::<crate::settings::Settings>(v)
                    .and_then(serde_json::to_value),
            )
        },
    );
    let mesh_cfg = cfg.mesh_config().to_spec();
    let mesh = one(
        Saved::Mesh,
        &cfg.state_dir().join(crate::mesh::STATE_FILE),
        serde_json::to_value(&mesh_cfg).unwrap_or_default(),
        overrides,
        |v| {
            let spec: crate::mesh::model::MeshSpec =
                serde_json::from_value(v).map_err(|e| e.to_string())?;
            to_value(serde_json::to_value(
                crate::mesh::merge_defaults(spec, &mesh_cfg).normalize(),
            ))
        },
    );
    let clients_cfg = cfg
        .clients
        .clone()
        .and_then(|c| c.validated().ok())
        .unwrap_or_default();
    let clients = one(
        Saved::Clients,
        &crate::client_config::path_for(cfg),
        serde_json::to_value(&clients_cfg).unwrap_or_default(),
        overrides,
        |v| {
            let c: crate::client_config::ClientConfig =
                serde_json::from_value(v).map_err(|e| e.to_string())?;
            let c = c.validated().map_err(|e| format!("{e:#}"))?;
            to_value(serde_json::to_value(c))
        },
    );
    Sources {
        api_overrides_configfile: overrides,
        files: vec![settings, mesh, clients],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn cfg(dir: &Path, overrides: bool, extra: &str) -> Config {
        let state = dir.join("state.json");
        let text = format!(
            "state_file = {:?}\napi_overrides_configfile = {overrides}\nenable_discovery = true\n{extra}",
            state.display().to_string()
        );
        toml::from_str(&text).unwrap()
    }

    fn write(dir: &Path, which: Saved, v: Value) {
        std::fs::write(dir.join(which.file()), v.to_string()).unwrap();
    }

    fn file(s: &Sources, which: Saved) -> &Source {
        s.files.iter().find(|f| f.which == which).unwrap()
    }

    /// The line the user asked for, word for word.
    #[test]
    fn a_warn_line_names_both_sides_and_the_one_in_use() {
        let d = Diff {
            key: "fdb".into(),
            toml: "\"derived\"".into(),
            saved: "\"learn\"".into(),
        };
        assert_eq!(
            warn_line(Saved::Mesh, &d, true),
            "mesh.fdb: xdebbied.toml says \"derived\", mesh.json (API) says \"learn\"; using \"learn\" (api_overrides_configfile = true)"
        );
        assert_eq!(
            warn_line(Saved::Mesh, &d, false),
            "mesh.fdb: xdebbied.toml says \"derived\", mesh.json (API) says \"learn\"; using \"derived\" (api_overrides_configfile = false)"
        );
    }

    #[test]
    fn differences_walk_objects_and_skip_equal_values() {
        let a = json!({"fdb": "derived", "probe": {"interval_ms": 1000, "timeout_ms": 500}, "peers": []});
        let b = json!({"fdb": "learn", "probe": {"interval_ms": 1000, "timeout_ms": 900}, "peers": [1, 2, 3, 4]});
        let d = differences(&a, &b);
        let keys: Vec<&str> = d.iter().map(|d| d.key.as_str()).collect();
        assert_eq!(keys, ["fdb", "peers", "probe.timeout_ms"]);
        assert_eq!(d[1].saved, "[4 entries]");
        assert!(differences(&a, &a).is_empty());
        // a key only one side has
        let d = differences(&json!({}), &json!({"welcome": "hi"}));
        assert_eq!(
            (d[0].toml.as_str(), d[0].saved.as_str()),
            ("(not set)", "\"hi\"")
        );
    }

    #[test]
    fn long_values_are_cut() {
        let long = "x".repeat(200);
        let d = differences(&json!({"welcome": ""}), &json!({ "welcome": long }));
        assert!(d[0].saved.ends_with("...") && d[0].saved.chars().count() == SHOW_MAX);
    }

    /// settings.json, both ways.
    #[test]
    fn settings_json_in_effect_only_when_it_overrides() {
        for overrides in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            write(
                dir.path(),
                Saved::Settings,
                json!({"mesh_routed": false, "discovery": false}),
            );
            let s = gather(&cfg(dir.path(), overrides, ""));
            let f = file(&s, Saved::Settings);
            assert!(f.present);
            assert_eq!(f.in_effect, overrides);
            assert_eq!(f.differs.len(), 1);
            assert_eq!(f.differs[0].key, "discovery");
            let (summary, warns) = lines(&s);
            assert!(
                summary
                    .unwrap()
                    .contains(&format!("api_overrides_configfile = {overrides}"))
            );
            let used = if overrides { "false" } else { "true" };
            assert_eq!(
                warns,
                [format!(
                    "settings.discovery: xdebbied.toml says true, settings.json (API) says false; using {used} (api_overrides_configfile = {overrides})"
                )]
            );
        }
    }

    /// mesh.json, both ways: the fdb case from 2026-11-27.
    #[test]
    fn mesh_json_in_effect_only_when_it_overrides() {
        for overrides in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let c = cfg(
                dir.path(),
                overrides,
                "[mesh]\nbox = 5\nfdb = \"derived\"\n",
            );
            let mut spec = serde_json::to_value(c.mesh_config().to_spec()).unwrap();
            spec["fdb"] = json!("learn");
            write(dir.path(), Saved::Mesh, spec);
            let s = gather(&c);
            let f = file(&s, Saved::Mesh);
            assert!(f.present && f.problem.is_none(), "{f:?}");
            assert_eq!(f.in_effect, overrides);
            let (_, warns) = lines(&s);
            let fdb: Vec<&String> = warns
                .iter()
                .filter(|l| l.starts_with("mesh.fdb:"))
                .collect();
            assert_eq!(fdb.len(), 1, "{warns:?}");
            assert!(fdb[0].contains(if overrides {
                "using \"learn\""
            } else {
                "using \"derived\""
            }));
        }
    }

    /// client-config.json, both ways.
    #[test]
    fn client_config_json_in_effect_only_when_it_overrides() {
        for overrides in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let c = cfg(
                dir.path(),
                overrides,
                "[clients]\nsearch = [\"a.example\"]\n",
            );
            write(
                dir.path(),
                Saved::Clients,
                json!({"search": ["b.example"], "welcome": "hi"}),
            );
            let s = gather(&c);
            let f = file(&s, Saved::Clients);
            assert_eq!(f.in_effect, overrides);
            let keys: Vec<&str> = f.differs.iter().map(|d| d.key.as_str()).collect();
            assert_eq!(keys, ["search", "welcome"]);
        }
    }

    #[test]
    fn nothing_saved_nothing_said() {
        let dir = tempfile::tempdir().unwrap();
        let s = gather(&cfg(dir.path(), true, ""));
        assert!(
            s.files
                .iter()
                .all(|f| !f.present && !f.in_effect && f.differs.is_empty())
        );
        assert_eq!(lines(&s), (None, vec![]));
    }

    #[test]
    fn the_same_values_say_no_more_than_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            Saved::Settings,
            json!({"mesh_routed": false, "discovery": true}),
        );
        let (summary, warns) = lines(&gather(&cfg(dir.path(), true, "")));
        assert!(
            summary
                .unwrap()
                .starts_with("config sources: settings.json (saved by the API) override")
        );
        assert!(warns.is_empty());
    }

    #[test]
    fn an_unreadable_file_is_said_and_not_used() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("mesh.json"), "{ not json").unwrap();
        let s = gather(&cfg(dir.path(), true, ""));
        let f = file(&s, Saved::Mesh);
        assert!(f.present && !f.in_effect && f.problem.is_some());
        assert!(lines(&s).1[0].starts_with("mesh: mesh.json is present but not used: not JSON"));
    }

    #[test]
    fn a_put_while_the_file_wins_says_it_lasts_until_the_next_start() {
        assert_eq!(put_note(Saved::Mesh, true), None);
        assert_eq!(
            put_note(Saved::Mesh, false).unwrap(),
            "PUT /v1/mesh: saved to mesh.json and in use now, until the next start: then xdebbied.toml's [mesh] wins again (api_overrides_configfile = false)"
        );
    }
}
