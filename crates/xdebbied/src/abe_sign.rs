// SPDX-License-Identifier: GPL-3.0-or-later
//! Signing abe requests as the leader (abe >= 0.14, `ABE_LEADER`;
//! docs/storage/abe.md, "Leader-signed requests").
//!
//! An abe set to `log` or `require` answers only requests signed by the
//! leader it follows, in that leader's term. So every request to an abe is
//! signed: by this box's key when it leads; through the leader
//! (`POST /v1/abe/sign`) when it follows. A deposed leader's signatures
//! carry an old term and abe refuses them; mid-election nobody signs, and
//! nothing moves a fence until a leader does.
//!
//! The leader also names itself to every abe (`POST /leader`, signed with
//! the certificate it sends), on taking office and whenever an abe does not
//! know its term yet ([`register_loop`]). An abe with `ABE_LEADER=none`, or
//! older than 0.14, answers 404 there and ignores the signature headers.

use std::{
    collections::HashMap,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
use base64::Engine;
use serde::{Deserialize, Serialize};
use xdebbie_core::Term;

use crate::{leader::Leadership, store::Store, token::Tokens};

/// What a follower asks the leader to sign; the leader signs the lines abe
/// checks (see [`input`]).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SignReq {
    pub method: String,
    /// Path and query, as abe sees them.
    pub path: String,
    /// SHA-256 of the body, hex.
    pub body_sha256: String,
}

/// A signature, with what it was made for.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sig {
    pub term: Term,
    pub time: i64,
    /// Base64 (DER).
    pub signature: String,
}

impl Sig {
    pub fn headers(&self) -> [(&'static str, String); 3] {
        [
            ("x-abe-term", self.term.to_string()),
            ("x-abe-time", self.time.to_string()),
            ("x-abe-signature", self.signature.clone()),
        ]
    }
}

pub fn sha256_hex(b: &[u8]) -> String {
    use sha2::Digest;
    sha2::Sha256::digest(b)
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect()
}

/// What abe verifies (abe's `leader::signing_input`).
pub fn input(method: &str, path: &str, body_sha256: &str, time: i64, term: &Term) -> Vec<u8> {
    format!("ABE1\n{method}\n{path}\n{body_sha256}\n{time}\n{term}").into_bytes()
}

/// This box's signer: set once at startup when it has a key.
pub static SIGNER: OnceLock<Signer> = OnceLock::new();

pub struct Signer {
    key: EcdsaKeyPair,
    /// This box's certificate, PEM (what the leader registers).
    pub cert_pem: String,
    leadership: Leadership,
    /// To the leader (the cluster CA as roots).
    http: reqwest::Client,
    tokens: Option<Arc<Tokens>>,
    /// `abe_sign_timeout_secs`: how long to wait for the leader to sign.
    timeout: Duration,
}

impl Signer {
    /// The key and certificate this box serves its API with (`tls_cert`,
    /// `tls_key`): P-256, as `xdebbied bootstrap` makes them.
    pub fn load(
        cert: &std::path::Path,
        key: &std::path::Path,
        leadership: Leadership,
        http: reqwest::Client,
        tokens: Option<Arc<Tokens>>,
        timeout: Duration,
    ) -> Result<Self> {
        let cert_pem = std::fs::read_to_string(cert).with_context(|| cert.display().to_string())?;
        let pem = std::fs::read(key).with_context(|| key.display().to_string())?;
        let der = rustls_pemfile::private_key(&mut pem.as_slice())
            .with_context(|| key.display().to_string())?
            .with_context(|| format!("{}: no private key", key.display()))?;
        let key =
            EcdsaKeyPair::from_private_key_der(&ECDSA_P256_SHA256_ASN1_SIGNING, der.secret_der())
                .map_err(|e| anyhow::anyhow!("{}: not a P-256 key: {e}", key.display()))?;
        Ok(Self {
            key,
            cert_pem,
            leadership,
            http,
            tokens,
            timeout,
        })
    }

    /// For tests.
    #[cfg(test)]
    pub fn from_parts(key: EcdsaKeyPair, cert_pem: String, leadership: Leadership) -> Self {
        Self {
            key,
            cert_pem,
            leadership,
            http: reqwest::Client::new(),
            tokens: None,
            timeout: Duration::from_secs(3),
        }
    }

    fn sign_in(&self, term: Term, req: &SignReq) -> Result<Sig> {
        let time = chrono::Utc::now().timestamp();
        let sig = self
            .key
            .sign(
                &aws_lc_rs::rand::SystemRandom::new(),
                &input(&req.method, &req.path, &req.body_sha256, time, &term),
            )
            .map_err(|e| anyhow::anyhow!("signing: {e}"))?;
        Ok(Sig {
            term,
            time,
            signature: base64::engine::general_purpose::STANDARD.encode(sig.as_ref()),
        })
    }

    /// Sign as the leader. Refused when this box does not lead (a deposed
    /// leader signs nothing more).
    pub async fn sign_as_leader(&self, req: &SignReq) -> Result<Sig> {
        if !self.leadership.is_leader().await {
            bail!("not the leader");
        }
        let term = self
            .leadership
            .term()
            .await
            .context("leading without a term")?;
        self.sign_in(term, req)
    }

    /// Sign a request to abe: here when this box leads, else through the
    /// leader. `None` mid-election (no leader to sign).
    pub async fn sign(&self, method: &str, path: &str, body: &[u8]) -> Result<Option<Sig>> {
        let req = SignReq {
            method: method.into(),
            path: path.into(),
            body_sha256: sha256_hex(body),
        };
        if self.leadership.is_leader().await {
            return self.sign_as_leader(&req).await.map(Some);
        }
        let Some(leader) = self.leadership.leader().await else {
            return Ok(None);
        };
        let url = format!("{}/v1/abe/sign", leader.api_url.trim_end_matches('/'));
        let mut r = self.http.post(&url).json(&req);
        if let Some(t) = &self.tokens {
            r = r.bearer_auth(t.get().await.current);
        }
        let resp = r
            // Every abe call waits on this: a leader that does not answer
            // soon costs an unsigned request, not a stall.
            .timeout(self.timeout)
            .send()
            .await
            .with_context(|| format!("POST {url}"))?;
        let st = resp.status();
        if !st.is_success() {
            bail!(
                "the leader would not sign ({st}): {}",
                resp.text().await.unwrap_or_default()
            );
        }
        Ok(Some(
            resp.json().await.with_context(|| format!("POST {url}"))?,
        ))
    }
}

/// The headers for one request to abe: none when this box has no signer
/// (no key), nobody leads right now, or the leader could not be asked.
/// Unsigned is safe: abe decides. With `ABE_LEADER=none` it answers as
/// before; with `require` it refuses (401), as it should when no leader
/// signs. Failing here instead would make an abe on its own depend on
/// reaching the leader.
pub async fn headers(method: &str, url: &str, body: &[u8]) -> Vec<(&'static str, String)> {
    headers_with(SIGNER.get(), method, url, body).await
}

async fn headers_with(
    s: Option<&Signer>,
    method: &str,
    url: &str,
    body: &[u8],
) -> Vec<(&'static str, String)> {
    let Some(s) = s else {
        return vec![];
    };
    let path = path_of(url);
    match s.sign(method, &path, body).await {
        Ok(Some(sig)) => sig.headers().to_vec(),
        Ok(None) => vec![],
        Err(e) => {
            tracing::warn!("sending {method} {path} to abe unsigned: {e:#}");
            vec![]
        }
    }
}

/// The path and query of `url`, as abe's router sees them.
fn path_of(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => match u.query() {
            Some(q) => format!("{}?{q}", u.path()),
            None => u.path().to_string(),
        },
        Err(_) => url.to_string(),
    }
}

/// While this box leads, name it to every abe its store knows of that does
/// not follow its term yet. Every 10 s; an abe that answered 404
/// (`ABE_LEADER=none`, or older than 0.14) is asked again every 5 minutes.
pub async fn register_loop(store: Store, leadership: Leadership, http: reqwest::Client) {
    let mut done: HashMap<String, (Option<Term>, std::time::Instant)> = HashMap::new();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        let (Some(signer), true) = (SIGNER.get(), leadership.is_leader().await) else {
            done.clear();
            continue;
        };
        let Some(term) = leadership.term().await else {
            continue;
        };
        let abes: Vec<String> = store
            .read()
            .await
            .hosts
            .values()
            .filter_map(|h| h.abe.clone())
            .collect();
        for base in abes {
            match done.get(&base) {
                Some((Some(t), _)) if *t == term => continue,
                Some((None, at)) if at.elapsed() < Duration::from_secs(300) => continue,
                _ => {}
            }
            match register(&http, signer, &base, &term).await {
                Ok(true) => {
                    tracing::info!(abe = %base, %term, "abe follows term {term}");
                    done.insert(base, (Some(term.clone()), std::time::Instant::now()));
                }
                Ok(false) => {
                    done.insert(base, (None, std::time::Instant::now()));
                }
                Err(e) => tracing::warn!(abe = %base, "naming the leader to abe: {e:#}"),
            }
        }
    }
}

/// `POST /leader` to one abe. `Ok(false)`: it has no leader mode.
pub async fn register(http: &reqwest::Client, s: &Signer, base: &str, term: &Term) -> Result<bool> {
    let body = serde_json::to_vec(&serde_json::json!({"term": term, "cert": s.cert_pem}))?;
    let req = SignReq {
        method: "POST".into(),
        path: "/leader".into(),
        body_sha256: sha256_hex(&body),
    };
    let sig = s.sign_in(term.clone(), &req)?;
    let url = format!("{}/leader", base.trim_end_matches('/'));
    let mut r = http
        .post(&url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body);
    for (k, v) in sig.headers() {
        r = r.header(k, v);
    }
    let resp = r.send().await.with_context(|| format!("POST {url}"))?;
    let st = resp.status();
    if st == reqwest::StatusCode::NOT_FOUND {
        return Ok(false);
    }
    if !st.is_success() {
        bail!(
            "{st}: {}{}",
            resp.text().await.unwrap_or_default(),
            if st == reqwest::StatusCode::CONFLICT {
                " (abe follows a newer term: another box led after this one)"
            } else {
                ""
            }
        );
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};

    /// A P-256 key, as bootstrap makes them; its public half (raw point).
    fn key() -> (EcdsaKeyPair, Vec<u8>) {
        let kp = rcgen::KeyPair::generate().unwrap();
        let k =
            EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &kp.serialize_der()).unwrap();
        (k, kp.public_key_raw().to_vec())
    }

    fn verifies(public: &[u8], req: &SignReq, sig: &Sig) -> bool {
        let raw = base64::engine::general_purpose::STANDARD
            .decode(&sig.signature)
            .unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, public)
            .verify(
                &input(
                    &req.method,
                    &req.path,
                    &req.body_sha256,
                    sig.time,
                    &sig.term,
                ),
                &raw,
            )
            .is_ok()
    }

    fn term(n: u64) -> Term {
        Term {
            number: n,
            id: uuid::Uuid::new_v4(),
        }
    }

    /// The leader signs here, in its term; a box that does not lead
    /// refuses to sign as the leader, and asks the leader instead, whose
    /// signature (and term) it gets back.
    #[tokio::test]
    async fn the_leader_signs_and_followers_get_its_signature() {
        let (k, public) = key();
        let t = term(7);
        let leader = Arc::new(Signer::from_parts(
            k,
            String::new(),
            Leadership::standalone("lead", "http://lead:23443").with_term(t.clone()),
        ));
        let body = br#"{"holder":"box-a","expect_epoch":3}"#;
        let sig = leader
            .sign("POST", "/claim/x", body)
            .await
            .unwrap()
            .unwrap();
        let req = SignReq {
            method: "POST".into(),
            path: "/claim/x".into(),
            body_sha256: sha256_hex(body),
        };
        assert_eq!(sig.term, t);
        assert!(verifies(&public, &req, &sig));
        let other = SignReq {
            path: "/claim/y".into(),
            ..req.clone()
        };
        assert!(!verifies(&public, &other, &sig), "covers the path");

        // the leader's /v1/abe/sign, as the API answers it
        let l2 = leader.clone();
        let app = axum::Router::new().route(
            "/v1/abe/sign",
            axum::routing::post(move |axum::Json(r): axum::Json<SignReq>| {
                let l = l2.clone();
                async move { axum::Json(l.sign_as_leader(&r).await.unwrap()) }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        // a follower whose leader is that box
        use crate::discovery::peer::{PeerInfo, PeerTable};
        let (me, lead) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let election = Arc::new(tokio::sync::RwLock::new(
            crate::election::state::ElectionStateMachine::new(
                me,
                Duration::from_secs(10),
                Duration::from_secs(5),
            ),
        ));
        let peers = Arc::new(tokio::sync::RwLock::new(PeerTable::new()));
        election.write().await.activate();
        peers
            .write()
            .await
            .insert(PeerInfo::new(lead, "lead".into(), url, 10.0));
        peers
            .write()
            .await
            .get_mut(&lead)
            .unwrap()
            .update_heartbeat(10.0, true, 1);
        election
            .write()
            .await
            .received_leader_heartbeat_in(lead, 1e9, Some(t.clone()));
        let (fk, _) = key();
        let follower = Signer::from_parts(
            fk,
            String::new(),
            Leadership::for_test(
                xdebbie_core::LeaderRef {
                    node_id: Some(me),
                    hostname: "me".into(),
                    api_url: "http://me:23443".into(),
                },
                election,
                peers,
            ),
        );
        assert!(
            follower.sign_as_leader(&req).await.is_err(),
            "it does not lead"
        );
        let sig = follower
            .sign("POST", "/claim/x", body)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(sig.term, t);
        assert!(verifies(&public, &req, &sig), "signed by the leader's key");
    }

    /// A follower whose leader does not answer sends unsigned (abe
    /// decides), instead of failing the request.
    #[tokio::test]
    async fn no_leader_to_sign_means_unsigned_not_failed() {
        use crate::discovery::peer::{PeerInfo, PeerTable};
        let (me, lead) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let election = Arc::new(tokio::sync::RwLock::new(
            crate::election::state::ElectionStateMachine::new(
                me,
                Duration::from_secs(10),
                Duration::from_secs(5),
            ),
        ));
        let peers = Arc::new(tokio::sync::RwLock::new(PeerTable::new()));
        election.write().await.activate();
        // a leader at an address nothing listens on
        peers.write().await.insert(PeerInfo::new(
            lead,
            "lead".into(),
            "http://127.0.0.1:9".into(),
            10.0,
        ));
        peers
            .write()
            .await
            .get_mut(&lead)
            .unwrap()
            .update_heartbeat(10.0, true, 1);
        election
            .write()
            .await
            .received_leader_heartbeat_in(lead, 1e9, Some(term(3)));
        let (k, _) = key();
        let s = Signer::from_parts(
            k,
            String::new(),
            Leadership::for_test(
                xdebbie_core::LeaderRef {
                    node_id: Some(me),
                    hostname: "me".into(),
                    api_url: "http://me:23443".into(),
                },
                election,
                peers,
            ),
        );
        assert!(s.sign("GET", "/volumes", b"").await.is_err());
        assert!(
            headers_with(Some(&s), "GET", "https://10.22.0.1:2/volumes", b"")
                .await
                .is_empty()
        );
        assert!(
            headers_with(None, "GET", "https://10.22.0.1:2/volumes", b"")
                .await
                .is_empty()
        );
    }

    #[test]
    fn paths_as_abe_sees_them() {
        assert_eq!(path_of("https://10.22.0.1:2/claim/abc"), "/claim/abc");
        assert_eq!(
            path_of("https://10.22.0.1:2/configure?bytes=1&raw=true&name=x"),
            "/configure?bytes=1&raw=true&name=x"
        );
    }

    #[test]
    fn the_input_matches_abes() {
        let t = Term {
            number: 42,
            id: uuid::Uuid::from_u128(7),
        };
        assert_eq!(
            String::from_utf8(input("POST", "/claim/x", &sha256_hex(b""), 1700000000, &t)).unwrap(),
            "ABE1\nPOST\n/claim/x\ne3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855\n1700000000\n42/00000000-0000-0000-0000-000000000007"
        );
    }
}
