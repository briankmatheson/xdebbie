// SPDX-License-Identifier: GPL-3.0-or-later
//! Where xdebbied's answers come from: a folder of JSON files (for tests
//! and comparisons), or xdebbied itself at `GET /v1/dns`, with the DNS
//! token (`dns_token_file` in xdebbied.toml), trusting only the cluster CA.
//! Several boxes may be given, comma-separated: the first that answers is
//! used (any box answers for the mesh: the route is leader-forwarded).
//!
//! - `ZONELEADER_XDEBBIE_TOKEN_FILE`: the file holding the DNS token.
//! - `ZONELEADER_XDEBBIE_CA`: the cluster CA, PEM.

use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::xdebbie::Said;

const ASK_FOR: Duration = Duration::from_secs(5);

pub enum Source {
    Folder(PathBuf),
    Xdebbied {
        urls: Vec<String>,
        token: String,
        client: reqwest::Client,
    },
}

fn env_file(key: &str) -> Result<Vec<u8>> {
    let path = std::env::var(key).with_context(|| format!("{key} is not set"))?;
    std::fs::read(&path).with_context(|| format!("{key}: {path}"))
}

impl Source {
    /// `https://` addresses are xdebbied; anything else, a folder.
    pub fn from_arg(arg: &str) -> Result<Source> {
        if !arg.starts_with("https://") {
            return Ok(Source::Folder(arg.into()));
        }
        let token = String::from_utf8(env_file("ZONELEADER_XDEBBIE_TOKEN_FILE")?)?
            .trim()
            .to_string();
        let ca = reqwest::Certificate::from_pem(&env_file("ZONELEADER_XDEBBIE_CA")?)?;
        let client = reqwest::Client::builder()
            .tls_certs_only([ca])
            .timeout(ASK_FOR)
            .build()?;
        let urls = arg
            .split(',')
            .map(|u| u.trim().trim_end_matches('/').to_string());
        Ok(Source::Xdebbied {
            urls: urls.collect(),
            token,
            client,
        })
    }

    pub async fn read(&self) -> Result<Said> {
        match self {
            Source::Folder(dir) => crate::said(dir),
            Source::Xdebbied {
                urls,
                token,
                client,
            } => ask_any(client, urls, token).await,
        }
    }
}

/// Asks each box in turn; the first answer wins.
async fn ask_any(client: &reqwest::Client, urls: &[String], token: &str) -> Result<Said> {
    let mut failed = Vec::new();
    for url in urls {
        match ask(client, url, token).await {
            Ok(said) => return Ok(said),
            Err(e) => failed.push(format!("{url}: {e:#}")),
        }
    }
    anyhow::bail!("no box answered: {}", failed.join("; "))
}

async fn ask(client: &reqwest::Client, url: &str, token: &str) -> Result<Said> {
    let answer = client
        .get(format!("{url}/v1/dns"))
        .bearer_auth(token)
        .send()
        .await?;
    let mut all: Value = answer.error_for_status()?.json().await?;
    let mut take = |key: &str| all.get_mut(key).map(Value::take).unwrap_or(Value::Null);
    Ok(Said {
        vms: take("vms"),
        hosts: take("hosts"),
        mesh: take("mesh"),
        network: take("network"),
    })
}
