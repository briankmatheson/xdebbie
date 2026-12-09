// SPDX-License-Identifier: GPL-3.0-or-later
//! The cluster CA key kept in OpenBao's Transit engine instead of on a
//! box's disk (docs/security/ca-openbao.md).
//!
//! xdebbied still builds every certificate itself (`api_tls.rs`): subject,
//! SANs, usages and lifetime are decided here exactly as with a key file.
//! Only the signature over the certificate's bytes comes from OpenBao, from
//! a key that is imported once as non-exportable and never leaves it. Each
//! signature is checked against the CA certificate's public key before it
//! is used, so a wrong key name or a swapped key fails loudly instead of
//! handing out certificates nothing trusts.
//!
//! | step | request |
//! |---|---|
//! | log in | `POST /v1/auth/<approle_mount>/login` with the role and secret ids from their files |
//! | sign | `POST /v1/<mount>/sign/<key>/sha2-256`, `marshaling_algorithm = asn1` |
//!
//! The token is kept in memory and replaced when OpenBao refuses it.
//! rcgen asks for signatures synchronously, so each one runs on a short-lived
//! thread with its own runtime and HTTP client: that works from inside the
//! daemon's runtime and from plain tests alike, and signing is rare (joins
//! and renewals).

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1, UnparsedPublicKey};
use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde::{Deserialize, Serialize};

/// id-ecPublicKey and the P-256 curve: the only CA key shape bootstrap makes.
const OID_EC_PUBLIC_KEY: &str = "1.2.840.10045.2.1";
const OID_P256: &str = "1.2.840.10045.3.1.7";
/// How long one OpenBao request may take.
const TIMEOUT: Duration = Duration::from_secs(10);

/// `[ca_openbao]` in xdebbied.toml. Present means "sign with OpenBao".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenBaoCa {
    /// OpenBao's address, `https://HOST:8200`. Plain `http` is refused
    /// except to the loopback address.
    pub url: String,
    /// The Transit mount.
    #[serde(default = "d_mount")]
    pub mount: String,
    /// The Transit key holding the cluster CA's private key.
    #[serde(default = "d_key")]
    pub key: String,
    /// The AppRole auth mount.
    #[serde(default = "d_approle_mount")]
    pub approle_mount: String,
    #[serde(default = "d_role_id_file")]
    pub role_id_file: PathBuf,
    /// Mode 600, owned by the daemon's user.
    #[serde(default = "d_secret_id_file")]
    pub secret_id_file: PathBuf,
    /// CA certificate OpenBao's TLS certificate chains to, when it is not
    /// in the system roots.
    #[serde(default)]
    pub tls_ca_file: Option<PathBuf>,
}

fn d_mount() -> String {
    "transit".into()
}
fn d_key() -> String {
    "xdebbie-ca".into()
}
fn d_approle_mount() -> String {
    "approle".into()
}
fn d_role_id_file() -> PathBuf {
    "/etc/xdebbie/openbao-role-id".into()
}
fn d_secret_id_file() -> PathBuf {
    "/etc/xdebbie/openbao-secret-id".into()
}

impl OpenBaoCa {
    /// Refuse a configuration that would send credentials in the clear.
    pub fn validate(&self) -> Result<()> {
        let u = reqwest::Url::parse(&self.url).context("[ca_openbao] url")?;
        let loopback = matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"));
        match u.scheme() {
            "https" => Ok(()),
            "http" if loopback => Ok(()),
            s => bail!("[ca_openbao] url must be https (got {s}://)"),
        }
    }
}

/// The CA's signing key, held by OpenBao.
pub struct TransitKey {
    cfg: OpenBaoCa,
    /// The CA certificate's EC point, as rcgen wants it.
    public: Vec<u8>,
    token: Mutex<Option<String>>,
}

impl std::fmt::Debug for TransitKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransitKey")
            .field("url", &self.cfg.url)
            .field("key", &self.cfg.key)
            .finish_non_exhaustive()
    }
}

impl TransitKey {
    /// The key behind `ca_cert_pem`, which must be an ECDSA P-256 CA.
    pub fn new(cfg: OpenBaoCa, ca_cert_pem: &str) -> Result<Self> {
        cfg.validate()?;
        Ok(Self {
            public: p256_point(ca_cert_pem)?,
            cfg,
            token: Mutex::new(None),
        })
    }

    /// Sign `msg` (rcgen's to-be-signed bytes) and check the result.
    fn sign_checked(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let sig = std::thread::scope(|s| {
            s.spawn(|| {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .context("starting a runtime for OpenBao")?
                    .block_on(self.sign_remote(msg))
            })
            .join()
            .map_err(|_| anyhow!("the OpenBao signing thread panicked"))?
        })?;
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &self.public)
            .verify(msg, &sig)
            .map_err(|_| {
                anyhow!(
                    "OpenBao key {:?} does not match the cluster CA certificate",
                    self.cfg.key
                )
            })?;
        Ok(sig)
    }

    async fn sign_remote(&self, msg: &[u8]) -> Result<Vec<u8>> {
        let http = self.client()?;
        let token = match self.cached_token() {
            Some(t) => t,
            None => self.login(&http).await?,
        };
        match self.transit_sign(&http, &token, msg).await? {
            Signed::Sig(s) => Ok(s),
            Signed::Refused => {
                // expired or revoked token: log in again, once
                let token = self.login(&http).await?;
                match self.transit_sign(&http, &token, msg).await? {
                    Signed::Sig(s) => Ok(s),
                    Signed::Refused => bail!(
                        "OpenBao refused to sign with {:?}: check the AppRole's policy",
                        self.cfg.key
                    ),
                }
            }
        }
    }

    fn client(&self) -> Result<reqwest::Client> {
        let mut b = reqwest::Client::builder().timeout(TIMEOUT);
        if let Some(f) = &self.cfg.tls_ca_file {
            let pem = std::fs::read(f).with_context(|| format!("reading {}", f.display()))?;
            b = b.add_root_certificate(
                reqwest::Certificate::from_pem(&pem)
                    .with_context(|| format!("parsing {}", f.display()))?,
            );
        }
        b.build().context("building the OpenBao client")
    }

    fn cached_token(&self) -> Option<String> {
        self.token.lock().ok()?.clone()
    }

    async fn login(&self, http: &reqwest::Client) -> Result<String> {
        let body = serde_json::json!({
            "role_id": read_secret(&self.cfg.role_id_file)?,
            "secret_id": read_secret(&self.cfg.secret_id_file)?,
        });
        let url = format!(
            "{}/v1/auth/{}/login",
            self.cfg.url.trim_end_matches('/'),
            self.cfg.approle_mount
        );
        let resp = http.post(&url).json(&body).send().await;
        let resp = resp.with_context(|| format!("OpenBao login at {}", self.cfg.url))?;
        if !resp.status().is_success() {
            bail!("OpenBao login refused: HTTP {}", resp.status());
        }
        let v: serde_json::Value = resp.json().await.context("OpenBao login reply")?;
        let token = v["auth"]["client_token"]
            .as_str()
            .ok_or_else(|| anyhow!("OpenBao login reply has no client_token"))?
            .to_owned();
        if let Ok(mut t) = self.token.lock() {
            *t = Some(token.clone());
        }
        Ok(token)
    }

    async fn transit_sign(
        &self,
        http: &reqwest::Client,
        token: &str,
        msg: &[u8],
    ) -> Result<Signed> {
        let url = format!(
            "{}/v1/{}/sign/{}/sha2-256",
            self.cfg.url.trim_end_matches('/'),
            self.cfg.mount,
            self.cfg.key
        );
        let body = serde_json::json!({ "input": B64.encode(msg), "marshaling_algorithm": "asn1" });
        let resp = http
            .post(&url)
            .header("X-Vault-Token", token)
            .json(&body)
            .send()
            .await
            .with_context(|| format!("OpenBao sign at {}", self.cfg.url))?;
        if resp.status() == reqwest::StatusCode::FORBIDDEN {
            return Ok(Signed::Refused);
        }
        if !resp.status().is_success() {
            bail!("OpenBao sign failed: HTTP {}", resp.status());
        }
        let v: serde_json::Value = resp.json().await.context("OpenBao sign reply")?;
        let s = v["data"]["signature"]
            .as_str()
            .ok_or_else(|| anyhow!("OpenBao sign reply has no signature"))?;
        Ok(Signed::Sig(parse_signature(s)?))
    }
}

enum Signed {
    Sig(Vec<u8>),
    /// HTTP 403: the token is no good (or the policy forbids it).
    Refused,
}

impl rcgen::PublicKeyData for TransitKey {
    fn der_bytes(&self) -> &[u8] {
        &self.public
    }
    fn algorithm(&self) -> &'static rcgen::SignatureAlgorithm {
        &rcgen::PKCS_ECDSA_P256_SHA256
    }
}

impl rcgen::SigningKey for TransitKey {
    fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
        self.sign_checked(msg).map_err(|e| {
            tracing::warn!(error = %format!("{e:#}"), "cluster CA signature from OpenBao failed");
            rcgen::Error::RemoteKeyError
        })
    }
}

/// `vault:v1:BASE64` (any key version) to the DER signature.
fn parse_signature(s: &str) -> Result<Vec<u8>> {
    let mut parts = s.splitn(3, ':');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("vault"), Some(v), Some(b)) if v.starts_with('v') => {
            B64.decode(b).context("decoding the OpenBao signature")
        }
        _ => bail!("unexpected OpenBao signature format"),
    }
}

/// The EC point of a P-256 CA certificate; anything else is refused.
fn p256_point(ca_cert_pem: &str) -> Result<Vec<u8>> {
    let (_, pem) =
        x509_parser::pem::parse_x509_pem(ca_cert_pem.as_bytes()).context("parsing the CA PEM")?;
    let cert = pem.parse_x509().context("parsing the CA certificate")?;
    let spki = &cert.tbs_certificate.subject_pki;
    let curve = spki
        .algorithm
        .parameters
        .as_ref()
        .and_then(|p| p.as_oid().ok())
        .map(|o| o.to_id_string());
    if spki.algorithm.algorithm.to_id_string() != OID_EC_PUBLIC_KEY
        || curve.as_deref() != Some(OID_P256)
    {
        bail!("the cluster CA key is not ECDSA P-256; OpenBao signing supports only that");
    }
    Ok(spki.subject_public_key.data.to_vec())
}

/// A credential file's content, trimmed. Never logged.
fn read_secret(path: &Path) -> Result<String> {
    let s = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let s = s.trim();
    if s.is_empty() {
        bail!("{} is empty", path.display());
    }
    Ok(s.to_owned())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use aws_lc_rs::rand::SystemRandom;
    use aws_lc_rs::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair};
    use axum::{Json, Router, extract::State, http::HeaderMap, http::StatusCode, routing::post};

    /// A stand-in for OpenBao: AppRole login and Transit sign with `key_pem`.
    pub(crate) struct FakeBao {
        pub url: String,
        pub signs: Arc<AtomicUsize>,
        _rt: tokio::runtime::Runtime,
    }

    #[derive(Clone)]
    struct Fake {
        key: Arc<EcdsaKeyPair>,
        /// Tokens issued so far; only the latest is accepted.
        logins: Arc<AtomicUsize>,
        signs: Arc<AtomicUsize>,
    }

    async fn login(
        State(f): State<Fake>,
        Json(b): Json<serde_json::Value>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        if b["role_id"] != "role" || b["secret_id"] != "secret" {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"errors": ["invalid"]})),
            );
        }
        let n = f.logins.fetch_add(1, Ordering::SeqCst) + 1;
        (
            StatusCode::OK,
            Json(serde_json::json!({"auth": {"client_token": format!("t{n}")}})),
        )
    }

    async fn sign(
        State(f): State<Fake>,
        h: HeaderMap,
        Json(b): Json<serde_json::Value>,
    ) -> (StatusCode, Json<serde_json::Value>) {
        let want = format!("t{}", f.logins.load(Ordering::SeqCst));
        if h.get("X-Vault-Token").and_then(|v| v.to_str().ok()) != Some(want.as_str()) {
            return (
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({"errors": ["permission denied"]})),
            );
        }
        let msg = B64.decode(b["input"].as_str().unwrap()).unwrap();
        let sig = f.key.sign(&SystemRandom::new(), &msg).unwrap();
        f.signs.fetch_add(1, Ordering::SeqCst);
        let s = format!("vault:v1:{}", B64.encode(sig.as_ref()));
        (
            StatusCode::OK,
            Json(serde_json::json!({"data": {"signature": s}})),
        )
    }

    impl FakeBao {
        pub(crate) fn start(key_pem: &str) -> Self {
            let der = rcgen::KeyPair::from_pem(key_pem).unwrap().serialize_der();
            let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &der).unwrap();
            let signs = Arc::new(AtomicUsize::new(0));
            let fake = Fake {
                key: Arc::new(key),
                logins: Arc::new(AtomicUsize::new(0)),
                signs: signs.clone(),
            };
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap();
            let listener = rt
                .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
                .unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let app = Router::new()
                .route("/v1/auth/approle/login", post(login))
                .route("/v1/transit/sign/xdebbie-ca/sha2-256", post(sign))
                .with_state(fake);
            rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
            Self {
                url,
                signs,
                _rt: rt,
            }
        }

        /// A `[ca_openbao]` for this fake, with credential files in `dir`.
        pub(crate) fn config(&self, dir: &Path) -> OpenBaoCa {
            std::fs::write(dir.join("role"), "role\n").unwrap();
            std::fs::write(dir.join("secret"), "secret\n").unwrap();
            OpenBaoCa {
                url: self.url.clone(),
                mount: d_mount(),
                key: d_key(),
                approle_mount: d_approle_mount(),
                role_id_file: dir.join("role"),
                secret_id_file: dir.join("secret"),
                tls_ca_file: None,
            }
        }
    }

    fn ca() -> (rcgen::KeyPair, String) {
        let key = rcgen::KeyPair::generate().unwrap();
        let mut p = rcgen::CertificateParams::default();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let pem = p.self_signed(&key).unwrap().pem();
        (key, pem)
    }

    #[test]
    fn signs_through_openbao_and_checks_the_signature() {
        let (key, pem) = ca();
        let bao = FakeBao::start(&key.serialize_pem());
        let dir = tempfile::tempdir().unwrap();
        let t = TransitKey::new(bao.config(dir.path()), &pem).unwrap();
        let sig = rcgen::SigningKey::sign(&t, b"to be signed").unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, key.public_key_raw())
            .verify(b"to be signed", &sig)
            .unwrap();
        // the token is reused
        rcgen::SigningKey::sign(&t, b"again").unwrap();
        assert_eq!(bao.signs.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_key_that_is_not_the_cas_is_refused() {
        let (_, pem) = ca();
        let (other, _) = ca();
        let bao = FakeBao::start(&other.serialize_pem());
        let dir = tempfile::tempdir().unwrap();
        let t = TransitKey::new(bao.config(dir.path()), &pem).unwrap();
        let e = t.sign_checked(b"x").unwrap_err();
        assert!(format!("{e:#}").contains("does not match"), "{e:#}");
    }

    #[test]
    fn a_refused_token_is_replaced_once() {
        let (key, pem) = ca();
        let bao = FakeBao::start(&key.serialize_pem());
        let dir = tempfile::tempdir().unwrap();
        let t = TransitKey::new(bao.config(dir.path()), &pem).unwrap();
        *t.token.lock().unwrap() = Some("stale".into());
        rcgen::SigningKey::sign(&t, b"x").unwrap();
        assert_eq!(t.cached_token().as_deref(), Some("t1"));
    }

    #[test]
    fn bad_credentials_fail_without_signing() {
        let (key, pem) = ca();
        let bao = FakeBao::start(&key.serialize_pem());
        let dir = tempfile::tempdir().unwrap();
        let cfg = bao.config(dir.path());
        std::fs::write(&cfg.secret_id_file, "wrong").unwrap();
        let t = TransitKey::new(cfg, &pem).unwrap();
        let e = t.sign_checked(b"x").unwrap_err();
        assert!(format!("{e:#}").contains("login refused"), "{e:#}");
        assert_eq!(bao.signs.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn plain_http_only_to_loopback() {
        let mut c = OpenBaoCa {
            url: "http://bao.example.org:8200".into(),
            mount: d_mount(),
            key: d_key(),
            approle_mount: d_approle_mount(),
            role_id_file: d_role_id_file(),
            secret_id_file: d_secret_id_file(),
            tls_ca_file: None,
        };
        assert!(c.validate().is_err());
        c.url = "https://bao.example.org:8200".into();
        c.validate().unwrap();
        c.url = "http://127.0.0.1:8200".into();
        c.validate().unwrap();
    }

    #[test]
    fn a_non_p256_ca_is_refused() {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ED25519).unwrap();
        let mut p = rcgen::CertificateParams::default();
        p.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let pem = p.self_signed(&key).unwrap().pem();
        assert!(p256_point(&pem).is_err());
    }

    #[test]
    fn signature_format() {
        assert_eq!(parse_signature("vault:v3:AQID").unwrap(), vec![1, 2, 3]);
        assert!(parse_signature("AQID").is_err());
    }
}
