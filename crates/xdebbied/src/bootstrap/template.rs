// SPDX-License-Identifier: GPL-3.0-or-later
//! The shape of a generated `xdebbied.toml`: blocks of commented key lines,
//! rendered as text, and the carry-over that lays an older file's values
//! into it.
//!
//! The template is data, not text, so that carrying a setting over from an
//! older file can put it in its own section, next to that section's
//! comments, instead of appending it somewhere (older bootstraps put
//! kept keys above the file's header and kept tables after a bare banner,
//! without their comments).

use anyhow::{Context, Result};

/// Whether a key line is set, or shows what happens when it is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Set: `key = value`.
    Live,
    /// Commented out, and `value` is the daemon's default.
    Default,
    /// Commented out, and unset by default: `value` is only an example.
    Example,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Key {
    pub key: String,
    /// A TOML value, as written.
    pub value: String,
    pub state: State,
    /// A short comment after the value, or empty.
    pub note: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    /// One comment line, without its `# `.
    Comment(String),
    Key(Key),
}

/// `[table]`, `[[table]]` or the top-level keys (`table` empty).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Block {
    /// Dotted path: `network`, `mesh.wireguard`, `hosts`; `""` = top level.
    pub table: String,
    /// `[[table]]`.
    pub array: bool,
    /// The header and every line commented out.
    pub commented: bool,
    /// Comment lines before the header.
    pub intro: Vec<Line>,
    /// Comment lines after `intro`, shown only while `commented` (why it
    /// is commented out).
    pub when_commented: Vec<Line>,
    pub lines: Vec<Line>,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Template {
    pub blocks: Vec<Block>,
}

/// A set key: `key = value  # note`.
pub fn live(key: &str, value: impl Into<String>, note: &str) -> Line {
    key_line(key, value, State::Live, note)
}
/// A commented-out key showing the daemon's default.
pub fn default(key: &str, value: impl Into<String>, note: &str) -> Line {
    key_line(key, value, State::Default, note)
}
/// A commented-out key that is unset by default; `value` is an example.
pub fn example(key: &str, value: impl Into<String>, note: &str) -> Line {
    key_line(key, value, State::Example, note)
}
fn key_line(key: &str, value: impl Into<String>, state: State, note: &str) -> Line {
    Line::Key(Key {
        key: key.into(),
        value: value.into(),
        state,
        note: note.into(),
    })
}
/// Comment lines, one per line of `text`.
pub fn comments(text: &str) -> Vec<Line> {
    text.lines().map(|l| Line::Comment(l.into())).collect()
}
/// A TOML string literal.
pub fn s(v: &str) -> String {
    toml::Value::String(v.into()).to_string()
}

/// Notes line up at this column when the key line is short enough.
const NOTE_COL: usize = 36;
/// Arrays longer than this are wrapped, one line per few items.
const WIDTH: usize = 78;

impl Template {
    pub fn render(&self) -> String {
        let mut out: Vec<String> = vec![];
        for (i, b) in self.blocks.iter().enumerate() {
            if i > 0 {
                out.push(String::new());
            }
            b.render_into(&mut out);
        }
        // never two blank lines in a row, never a blank first or last line
        let mut text = String::new();
        let mut last_blank = true;
        for l in out {
            let blank = l.is_empty();
            if blank && last_blank {
                continue;
            }
            text.push_str(&l);
            text.push('\n');
            last_blank = blank;
        }
        while text.ends_with("\n\n") {
            text.pop();
        }
        text
    }

    fn find(&self, table: &str, array: bool) -> Option<usize> {
        self.blocks
            .iter()
            .position(|b| b.table == table && b.array == array)
    }

    fn has_block(&self, table: &str) -> bool {
        self.blocks.iter().any(|b| b.table == table)
    }

    /// Where a new block for `table` goes: after the last block of its
    /// parent's family, else at the end.
    fn insert_point(&self, table: &str) -> usize {
        let parent = table.rsplit_once('.').map(|(p, _)| p).unwrap_or("");
        if parent.is_empty() {
            return self.blocks.len();
        }
        self.blocks
            .iter()
            .rposition(|b| b.table == parent || b.table.starts_with(&format!("{parent}.")))
            .map(|i| i + 1)
            .unwrap_or(self.blocks.len())
    }
}

impl Block {
    fn render_into(&self, out: &mut Vec<String>) {
        for l in &self.intro {
            render_line(l, false, out);
        }
        if self.commented {
            for l in &self.when_commented {
                render_line(l, false, out);
            }
        }
        if !self.table.is_empty() {
            let h = if self.array {
                format!("[[{}]]", self.table)
            } else {
                format!("[{}]", self.table)
            };
            out.push(if self.commented { format!("# {h}") } else { h });
        }
        for l in &self.lines {
            render_line(l, self.commented, out);
        }
    }

    /// The template's line for `key`, if any.
    pub fn key(&self, key: &str) -> Option<&Key> {
        self.lines.iter().find_map(|l| match l {
            Line::Key(k) if k.key == key => Some(k),
            _ => None,
        })
    }
}

fn render_line(l: &Line, commented: bool, out: &mut Vec<String>) {
    match l {
        Line::Comment(c) if c.is_empty() => out.push("#".into()),
        Line::Comment(c) => out.push(format!("# {c}")),
        Line::Key(k) => {
            let p = if commented || k.state != State::Live {
                "# "
            } else {
                ""
            };
            let lines = wrap(&k.key, &k.value);
            let n = lines.len();
            for (i, l) in lines.into_iter().enumerate() {
                let mut l = format!("{p}{l}");
                if i + 1 == n && !k.note.is_empty() {
                    let pad = NOTE_COL.saturating_sub(l.len()).max(2);
                    l.push_str(&" ".repeat(pad));
                    l.push_str("# ");
                    l.push_str(&k.note);
                }
                out.push(l);
            }
        }
    }
}

/// `key = value` on one line, or an array wrapped over several.
fn wrap(key: &str, value: &str) -> Vec<String> {
    let one = format!("{key} = {value}");
    if one.len() <= WIDTH {
        return vec![one];
    }
    let Some(toml::Value::Array(items)) = parse_value(value) else {
        return vec![one];
    };
    let mut out = vec![format!("{key} = [")];
    let mut cur = String::from("   ");
    for it in items {
        let piece = format!(" {it},");
        if cur.len() + piece.len() > WIDTH && !cur.trim().is_empty() {
            out.push(cur);
            cur = String::from("   ");
        }
        cur.push_str(&piece);
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out.push("]".into());
    out
}

/// A TOML value as written in a template line; `None` for a placeholder.
pub fn parse_value(v: &str) -> Option<toml::Value> {
    let t: toml::Table = toml::from_str(&format!("v = {v}")).ok()?;
    t.get("v").cloned()
}

/// Same value, counting `1` and `1.0` as one.
fn same(a: &toml::Value, b: &toml::Value) -> bool {
    use toml::Value::{Float, Integer};
    match (a, b) {
        (Integer(i), Float(f)) | (Float(f), Integer(i)) => (*i as f64) == *f,
        (toml::Value::Array(x), toml::Value::Array(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(a, b)| same(a, b))
        }
        _ => a == b,
    }
}

/// `v` written like the template's `like`: an integer where the template
/// has a float is written as a float (`cpu_overcommit = 1` -> `1.0`).
fn write_like(v: &toml::Value, like: Option<&toml::Value>) -> String {
    match (v, like) {
        (toml::Value::Integer(i), Some(toml::Value::Float(_))) => {
            toml::Value::Float(*i as f64).to_string()
        }
        _ => v.to_string(),
    }
}

/// What carrying an old file over did besides setting values: keys that
/// were not carried, for the log.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CarryReport {
    pub not_carried: Vec<String>,
}

/// Lay `old`'s values into `tpl`.
///
/// - Top-level keys in `keep_scalars` (and not in `fresh`) replace the
///   template's line for that key, set, in its own section.
/// - Tables in `keep_tables` replace the template's values for the same
///   table key by key: the template's comments stay; a template key the
///   old table did not set is commented out; keys only the old table has
///   are added at the end of the section. `[[array]]` entries become one
///   block each, the first with the template's comments.
/// - `fresh` names keys (`ca_url`, `mesh.box`) whose generated value wins.
/// - `annotate`: a value that differs from the template's gets one comment
///   line above it, `kept from the previous file (default: X)`.
pub fn carry(
    old: &toml::Table,
    tpl: &Template,
    keep_scalars: &[&str],
    keep_tables: &[&str],
    fresh: &[&str],
    annotate: bool,
) -> (Template, CarryReport) {
    let mut t = tpl.clone();
    let mut report = CarryReport::default();
    for (k, v) in old {
        if t.has_block(k) || keep_tables.contains(&k.as_str()) {
            continue;
        }
        // the top-level block holding this key, else the last top-level one
        let home = t
            .blocks
            .iter()
            .position(|b| b.table.is_empty() && b.key(k).is_some());
        let tk = home.and_then(|i| t.blocks[i].key(k).cloned());
        let carried = keep_scalars.contains(&k.as_str()) && !fresh.contains(&k.as_str());
        let last_top = t.blocks.iter().rposition(|b| b.table.is_empty());
        match (carried, home, last_top) {
            (true, Some(i), _) => set_in_block(&mut t.blocks[i], k, v, annotate),
            (true, None, Some(i)) => {
                let mut before = vec![];
                let line = kept_line(k, v, None, annotate, &mut before);
                t.blocks[i].lines.append(&mut before);
                t.blocks[i].lines.push(line);
            }
            _ => {
                let differs = tk
                    .as_ref()
                    .is_none_or(|x| parse_value(&x.value).is_none_or(|tv| !same(&tv, v)));
                if differs {
                    report.not_carried.push(match &tk {
                        Some(x) if x.state == State::Live => {
                            format!("{k} = {v} (the new file says {})", x.value)
                        }
                        Some(_) => format!("{k} = {v} (the new file leaves it at its default)"),
                        None => format!("{k} = {v} (no longer a setting)"),
                    });
                }
            }
        }
    }
    for name in keep_tables {
        if let Some(v) = old.get(*name) {
            apply(&mut t, name, v, fresh, annotate);
        }
    }
    (t, report)
}

/// The kept line for `key`, and (when `annotate` and the value differs
/// from the template's `was`) the comment that goes above it, pushed onto
/// `before`.
fn kept_line(
    key: &str,
    v: &toml::Value,
    was: Option<&Key>,
    annotate: bool,
    before: &mut Vec<Line>,
) -> Line {
    let tv = was
        .filter(|w| w.state != State::Example)
        .and_then(|w| parse_value(&w.value));
    let value = write_like(v, tv.as_ref());
    let unchanged = tv.as_ref().is_some_and(|tv| same(tv, v));
    if annotate && !unchanged {
        let d = match (was, &tv) {
            (Some(_), Some(_)) => was.unwrap().value.clone(),
            _ => "unset".to_string(),
        };
        before.push(Line::Comment(format!(
            "kept from the previous file (default: {d})"
        )));
    }
    Line::Key(Key {
        key: key.into(),
        value,
        state: State::Live,
        note: was.map(|w| w.note.clone()).unwrap_or_default(),
    })
}

/// Set `key` in `block` to `v`, replacing its line.
fn set_in_block(block: &mut Block, key: &str, v: &toml::Value, annotate: bool) {
    let mut lines = Vec::with_capacity(block.lines.len() + 1);
    for l in std::mem::take(&mut block.lines) {
        match l {
            Line::Key(k) if k.key == key => {
                let mut before = vec![];
                let new = kept_line(key, v, Some(&k), annotate, &mut before);
                lines.append(&mut before);
                lines.push(new);
            }
            other => lines.push(other),
        }
    }
    block.lines = lines;
}

fn apply(t: &mut Template, path: &str, v: &toml::Value, fresh: &[&str], annotate: bool) {
    match v {
        toml::Value::Table(tab) => apply_table(t, path, tab, fresh, annotate),
        toml::Value::Array(a) if !a.is_empty() && a.iter().all(|x| x.is_table()) => {
            let entries: Vec<&toml::Table> = a.iter().filter_map(|x| x.as_table()).collect();
            apply_array(t, path, &entries, fresh, annotate);
        }
        // `hosts = []` and the like: nothing to lay in
        _ => {}
    }
}

fn apply_table(t: &mut Template, path: &str, tab: &toml::Table, fresh: &[&str], annotate: bool) {
    let i = match t.find(path, false) {
        Some(i) => i,
        None => {
            let at = t.insert_point(path);
            t.blocks.insert(
                at,
                Block {
                    table: path.into(),
                    ..Block::default()
                },
            );
            at
        }
    };
    let subs: Vec<(&String, &toml::Value)> = tab
        .iter()
        .filter(|(k, _)| t.has_block(&format!("{path}.{k}")))
        .collect();
    let block = &mut t.blocks[i];
    fill(block, path, tab, fresh, annotate, |k| {
        subs.iter().any(|(s, _)| s.as_str() == k)
    });
    for (k, v) in subs {
        apply(t, &format!("{path}.{k}"), v, fresh, annotate);
    }
}

/// Lay `tab`'s keys into `block`'s lines (see [`carry`]).
fn fill(
    block: &mut Block,
    path: &str,
    tab: &toml::Table,
    fresh: &[&str],
    annotate: bool,
    is_sub: impl Fn(&str) -> bool,
) {
    block.commented = false;
    let mut lines = Vec::with_capacity(block.lines.len() + tab.len());
    let mut seen = vec![];
    for l in std::mem::take(&mut block.lines) {
        let Line::Key(mut k) = l else {
            lines.push(l);
            continue;
        };
        seen.push(k.key.clone());
        let full = format!("{path}.{}", k.key);
        if fresh.contains(&full.as_str()) {
            lines.push(Line::Key(k));
            continue;
        }
        match tab.get(&k.key) {
            Some(v) if !is_sub(&k.key) => {
                let mut before = vec![];
                let new = kept_line(&k.key, v, Some(&k), annotate, &mut before);
                lines.append(&mut before);
                lines.push(new);
            }
            _ => {
                // the old table left it unset: so does the new one
                if k.state == State::Live {
                    k.state = State::Example;
                }
                lines.push(Line::Key(k));
            }
        }
    }
    for (k, v) in tab {
        if seen.contains(k) || is_sub(k) {
            continue;
        }
        let mut before = vec![];
        let new = kept_line(k, v, None, annotate, &mut before);
        lines.append(&mut before);
        lines.push(new);
    }
    block.lines = lines;
}

fn apply_array(
    t: &mut Template,
    path: &str,
    entries: &[&toml::Table],
    fresh: &[&str],
    annotate: bool,
) {
    let (at, proto, replace) = match t.find(path, true) {
        // a live prototype ([[hosts]]) is replaced by the entries; a
        // commented-out example ([[mesh.peers]]) stays, entries after it
        Some(i) if !t.blocks[i].commented => (i, t.blocks[i].clone(), true),
        Some(i) => (i + 1, t.blocks[i].clone(), false),
        None => (
            t.insert_point(path),
            Block {
                table: path.into(),
                array: true,
                ..Block::default()
            },
            false,
        ),
    };
    let mut new = vec![];
    for (n, e) in entries.iter().enumerate() {
        let mut b = if replace {
            let mut b = proto.clone();
            if n > 0 {
                b.intro.clear();
            }
            b
        } else {
            // only the key lines, in the example's order
            Block {
                table: path.into(),
                array: true,
                lines: proto
                    .lines
                    .iter()
                    .filter(|l| matches!(l, Line::Key(_)))
                    .cloned()
                    .collect(),
                ..Block::default()
            }
        };
        b.when_commented.clear();
        fill(&mut b, path, e, fresh, annotate && replace, |_| false);
        if !replace {
            // unset keys of an example entry are noise: drop them
            b.lines
                .retain(|l| !matches!(l, Line::Key(k) if k.state != State::Live));
        }
        new.push(b);
    }
    if replace {
        t.blocks.splice(at..at + 1, new);
    } else {
        t.blocks.splice(at..at, new);
    }
}

/// `old` (a whole xdebbied.toml) parsed, or why not.
pub fn parse_old(old: &str) -> Result<toml::Table> {
    toml::from_str(old).context("previous config")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tpl() -> Template {
        let top = Block {
            intro: comments("header"),
            lines: vec![
                Line::Comment("the policy".into()),
                live("policy", s("spread"), ""),
                default("host_stale_secs", "60", "seconds"),
            ],
            ..Block::default()
        };
        let net = Block {
            table: "network".into(),
            intro: comments("the network"),
            lines: vec![
                live("cidr", s("10.23.0.0/16"), ""),
                live("gateway", s("10.23.1.1"), "this box"),
                default("lease_secs", "86400", ""),
            ],
            ..Block::default()
        };
        let hosts = Block {
            table: "hosts".into(),
            array: true,
            intro: comments("the hosts"),
            lines: vec![
                live("name", s("a"), ""),
                live("cpu_overcommit", "2.0", ""),
                example("abe", s("https://10.22.0.1:443"), ""),
            ],
            ..Block::default()
        };
        let peers = Block {
            table: "mesh.peers".into(),
            array: true,
            commented: true,
            lines: vec![live("box", "1", ""), example("endpoint", s("x:1"), "")],
            ..Block::default()
        };
        let mesh = Block {
            table: "mesh".into(),
            lines: vec![live("box", "0", "id")],
            ..Block::default()
        };
        Template {
            blocks: vec![top, net, mesh, peers, hosts],
        }
    }

    #[test]
    fn renders_comments_keys_and_notes() {
        let r = tpl().render();
        assert!(r.starts_with("# header\n# the policy\npolicy = \"spread\"\n"));
        assert!(r.contains("\n# host_stale_secs = 60"), "{r}");
        assert!(r.contains("\n# [[mesh.peers]]\n# box = 1\n"), "{r}");
        let _: toml::Table = toml::from_str(&r).unwrap();
    }

    #[test]
    fn long_arrays_wrap_and_still_parse() {
        let v = format!(
            "[{}]",
            (0..30)
                .map(|i| format!("\"10.23.0.{i}\""))
                .collect::<Vec<_>>()
                .join(", ")
        );
        let t = Template {
            blocks: vec![Block {
                lines: vec![live("reserved", v.clone(), "")],
                ..Block::default()
            }],
        };
        let r = t.render();
        assert!(r.lines().all(|l| l.len() <= WIDTH), "{r}");
        let p: toml::Table = toml::from_str(&r).unwrap();
        assert_eq!(p["reserved"].as_array().unwrap().len(), 30);
    }

    #[test]
    fn carry_puts_values_in_their_section() {
        let old: toml::Table = toml::from_str(
            r#"
policy = "pack"
host_stale_secs = 60
unknown = 1
[network]
cidr = "10.23.0.0/16"
lease_secs = 600
extra = true
[mesh]
box = 4
[[mesh.peers]]
box = 2
[[hosts]]
name = "a"
cpu_overcommit = 1
abe = "https://10.22.0.1:443"
[[hosts]]
name = "b"
"#,
        )
        .unwrap();
        let (t, report) = carry(
            &old,
            &tpl(),
            &["policy", "host_stale_secs"],
            &["network", "mesh", "hosts"],
            &["mesh.box"],
            true,
        );
        let r = t.render();
        let p: toml::Table = toml::from_str(&r).unwrap_or_else(|e| panic!("{e}\n{r}"));
        assert!(
            r.contains("# the policy\n# kept from the previous file (default: \"spread\")\npolicy = \"pack\"\n"),
            "{r}"
        );
        // the same value as the default: set, no comment
        assert!(r.contains("\nhost_stale_secs = 60   "), "{r}");
        assert!(!r.contains("default: 60"), "{r}");
        assert_eq!(report.not_carried, ["unknown = 1 (no longer a setting)"]);
        // [network]: the template's comments stay, gateway was not set
        assert!(r.contains("# the network\n[network]\ncidr = "), "{r}");
        assert!(r.contains("\n# gateway = \"10.23.1.1\""), "{r}");
        assert_eq!(p["network"]["lease_secs"].as_integer(), Some(600));
        assert_eq!(p["network"]["extra"].as_bool(), Some(true));
        // the box id is the generated one
        assert_eq!(p["mesh"]["box"].as_integer(), Some(0));
        // peers after the commented example
        assert_eq!(p["mesh"]["peers"][0]["box"].as_integer(), Some(2));
        assert!(r.contains("# [[mesh.peers]]"), "{r}");
        // hosts: two entries, the comments once; 1 is written as 1.0
        assert_eq!(r.matches("# the hosts").count(), 1, "{r}");
        assert_eq!(p["hosts"].as_array().unwrap().len(), 2);
        assert!(r.contains("cpu_overcommit = 1.0"), "{r}");
        assert!(
            r.contains("# kept from the previous file (default: unset)\nabe = "),
            "{r}"
        );
        assert!(!r.contains("Kept from") && !r.contains("# was"), "{r}");
    }
}
