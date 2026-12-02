//! ABE-backed VM disks: volumes exported over NVMe/TCP by the `abe` daemon
//! on each hypervisor (`[[hosts]].abe`), attached on the host that runs the
//! VM. Two halves:
//!
//! * [`Client`] — the ABE HTTP API: `/configure` (plain, `?name=` for
//!   idempotent creates, `?base=` for per-image base volumes), `/id/<id>`,
//!   `/seal/<id>`, `/clone/<id>`, `/utilization` and `/version` (which
//!   tells us whether the ABE predates 0.4.0 and has none of the extras).
//! * [`Nvme`]  — the host side: `nvme connect`/`disconnect`, waiting for the
//!   stable `/dev/disk/by-id/nvme-uuid.<id>` link, filling a root disk from
//!   the base image with `qemu-img`.
//!
//! Everything the reconciler needs to find a disk again later lives in the
//! VM record ([`xdebbie_core::Disk`]): server, traddr, port, id. The host
//! that attaches a volume need not be the host whose ABE owns it, which is
//! what makes these disks migratable.
//!
//! Exclusive claims (abe >= 0.10, feature `claim`): before this box
//! connects to a volume it takes the volume's claim (`GET /claim/<id>`,
//! then `POST /claim/<id>` with the epoch it saw). A claim held by another
//! box is never taken without a retry people approved (crate::fenced), so
//! a second copy of a VM cannot cut the first one off its disk.

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::process::Command;
use xdebbie_core::{AbeCapacity, Disk, DiskRole};

/// How long a `/version` answer is trusted before asking again.
const FEATURE_TTL: Duration = Duration::from_secs(60);

/// A non-2xx reply from ABE, kept in the error chain so callers can map
/// 404 / 409 / 503 / 507 to their own status codes. Status 0 means no
/// reply at all because the TLS handshake failed; `body` is then
/// `tls: <reason>` (see [`Client::send_error`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AbeHttpError {
    pub status: u16,
    pub body: String,
}

impl std::fmt::Display for AbeHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.status == 0 {
            return f.write_str(self.body.trim());
        }
        let msg = serde_json::from_str::<serde_json::Value>(&self.body)
            .ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(str::to_owned))
            .unwrap_or_else(|| self.body.clone());
        write!(f, "{} {}", self.status, msg.trim())
    }
}

impl std::error::Error for AbeHttpError {}

/// The HTTP status behind an error from [`Client`], if it was one. A TLS
/// failure (status 0) is not an HTTP status and reads as `None`.
pub fn http_status(e: &anyhow::Error) -> Option<u16> {
    e.chain()
        .find_map(|c| c.downcast_ref::<AbeHttpError>())
        .map(|h| h.status)
        .filter(|s| *s != 0)
}

/// Was the request refused by TLS? reqwest wraps the rustls error
/// several layers deep and the kinds (`connect`, `request`) overlap with
/// a plain refused connection, so the source chain is read for what the
/// handshake said: `certificate`, `handshake`, `rustls`, `tls`. Returns
/// the innermost message, which is the one naming the cause
/// (`invalid peer certificate: UnknownIssuer`, `received fatal alert:
/// CertificateRequired`, …).
fn tls_failure(e: &reqwest::Error) -> Option<String> {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = std::error::Error::source(e);
    let mut hit = None;
    while let Some(s) = cur {
        let m = s.to_string();
        let l = m.to_ascii_lowercase();
        if l.contains("certificate")
            || l.contains("handshake")
            || l.contains("rustls")
            || l.contains("tls")
        {
            hit = Some(m);
        }
        cur = s.source();
    }
    hit
}

/// Reply of `GET /configure` and `GET /id/<id>`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Export {
    pub id: String,
    pub port: String,
    #[serde(default)]
    pub traddr: String,
    #[serde(default)]
    pub nqn: String,
    /// Size ABE actually made (abe >= 0.3.2).
    #[serde(default)]
    pub bytes: Option<u64>,
    /// fio characterization, when ABE ran one (abe >= 0.3.1). Lenient:
    /// a `perf` from another abe version reads as `None`.
    #[serde(default, deserialize_with = "lenient_perf")]
    pub perf: Option<xdebbie_core::VolumePerf>,
    /// `?name=`/`?base=` matched a volume that already existed (abe >= 0.4.0).
    #[serde(default)]
    pub existing: bool,
}

/// A volume's claim as abe shows it (`GET /claim/<id>`, abe >= 0.10).
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, PartialEq)]
pub struct Claim {
    #[serde(default)]
    pub epoch: u64,
    #[serde(default)]
    pub holder: Option<String>,
    #[serde(default)]
    pub vm: Option<String>,
    #[serde(default)]
    pub since: Option<String>,
    /// The address the fence admits.
    #[serde(default)]
    pub client: Option<String>,
    #[serde(default)]
    pub hostnqn: Option<String>,
}

/// Body of `POST /claim/<id>`.
#[derive(Debug, Clone, serde::Serialize, PartialEq)]
pub struct ClaimReq {
    pub holder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vm: Option<String>,
    pub expect_epoch: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hostnqn: Option<String>,
}

/// What a `POST /claim/<id>` came to.
#[derive(Debug, Clone, PartialEq)]
pub enum ClaimOutcome {
    /// 200: ours, at the new epoch; the export tells where to connect.
    Won(Export, Claim),
    /// 409: someone else's epoch. The claim as it stands.
    Lost(Claim),
}

fn lenient_perf<'de, D>(d: D) -> Result<Option<xdebbie_core::VolumePerf>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<serde_json::Value>::deserialize(d)?;
    Ok(v.and_then(|v| serde_json::from_value(v).ok()))
}

/// Reply of `GET /grow/<id>?bytes=N` (abe >= 0.7.2, feature `grow`).
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Grown {
    pub id: String,
    /// The LV's size before and after.
    pub from: u64,
    pub bytes: u64,
    /// nvmet namespaces told to re-read the size.
    #[serde(default)]
    pub revalidated: u32,
}

/// Reply of `GET /configure?base=<image>`: the export plus what makes it a
/// base. A sealed base comes back with an empty `port`.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct BaseVol {
    #[serde(flatten)]
    pub export: Export,
    pub base: String,
    #[serde(default)]
    pub sealed: bool,
    /// Size of the base (`export.bytes` is filled from this too).
    #[serde(default)]
    pub bytes: u64,
}

impl BaseVol {
    #[cfg(test)]
    pub fn id(&self) -> &str {
        &self.export.id
    }
}

/// `GET /version`: what an ABE can do.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AbeFeatures {
    pub version: String,
    #[serde(default)]
    pub features: BTreeSet<String>,
    /// The API is served over mutual TLS (abe >= 0.5.0; older ones say
    /// nothing, which reads as `false`).
    #[serde(default)]
    pub tls: bool,
}

/// `GET /utilization`, the parts capacity accounting needs. Unknown fields
/// are ignored, so newer ABEs keep parsing.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct AbeUtilization {
    #[serde(default)]
    pub vg: String,
    #[serde(default)]
    pub thin_pool: Option<String>,
    pub bytes: u64,
    #[serde(default)]
    pub used_bytes: u64,
    #[serde(default)]
    pub free_bytes: u64,
    #[serde(default)]
    pub data_percent: f64,
    #[serde(default)]
    pub metadata_percent: Option<f64>,
    #[serde(default)]
    pub provisioned_bytes: u64,
    #[serde(default)]
    pub volumes: usize,
}

impl AbeUtilization {
    pub fn capacity(&self, seen: chrono::DateTime<chrono::Utc>) -> AbeCapacity {
        AbeCapacity {
            thin: self.thin_pool.is_some(),
            bytes: self.bytes,
            used_bytes: self.used_bytes,
            free_bytes: self.free_bytes,
            provisioned_bytes: self.provisioned_bytes,
            data_percent: self.data_percent,
            metadata_percent: self.metadata_percent,
            tls: false,
            seen,
        }
    }
}

/// Does `s` satisfy ABE's tag-value charset (`[A-Za-z0-9._+:-]{1,128}`)?
pub fn valid_abe_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._+:-".contains(&b))
}

/// The idempotency name sent to ABE for a standalone volume: `vol-<name>`
/// when that is a valid tag value, else `vol-<sha256(name)[..32]>`.
pub fn volume_abe_name(name: &str) -> String {
    let plain = format!("vol-{name}");
    if valid_abe_name(&plain) {
        return plain;
    }
    use sha2::Digest;
    let h = hex::encode(sha2::Sha256::digest(name.as_bytes()));
    format!("vol-{}", &h[..32])
}

/// The idempotency name for a VM disk: `vm-<uuid>-root` / `vm-<uuid>-data`.
pub fn vm_disk_abe_name(vm: uuid::Uuid, role: DiskRole) -> String {
    let r = match role {
        DiskRole::Root => "root",
        DiskRole::Data => "data",
        DiskRole::Volume => "volume",
    };
    format!("vm-{vm}-{r}")
}

/// `/version` per ABE url, with when it was asked. `None`: a pre-0.4.0
/// ABE (404).
type FeatureCache = HashMap<String, (Instant, Option<AbeFeatures>)>;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    features: Arc<Mutex<FeatureCache>>,
    /// ABEs we already warned about being old, so the log says it once.
    legacy_logged: Arc<Mutex<HashSet<String>>>,
}

/// How long one ABE call may take: a create waits for fio plus the trim.
pub const TIMEOUT: Duration = Duration::from_secs(120);

impl Client {
    /// The client the daemon uses: `http` comes from
    /// [`crate::config::Config::http_client`] (the cluster CA as roots,
    /// this box's cert as identity), so an ABE behind mutual TLS lets us
    /// in and a plain `http://` ABE works as before (reqwest only applies
    /// TLS to `https://` URLs).
    pub fn with_http(http: reqwest::Client) -> Self {
        Self {
            http,
            features: Arc::default(),
            legacy_logged: Arc::default(),
        }
    }

    /// A bare client (no roots beyond the system's, no identity) for
    /// tests against a plain-HTTP fake. The daemon never builds one;
    /// `tests/lint-abe-client.sh` keeps it that way.
    #[cfg(test)]
    pub fn new() -> Self {
        Self::with_http(
            reqwest::Client::builder()
                .timeout(TIMEOUT)
                .build()
                .expect("reqwest client"),
        )
    }

    fn url(base: &str, path: &str) -> String {
        format!("{}{}", base.trim_end_matches('/'), path)
    }

    /// A request to abe, signed as the leader when this box has a signer
    /// (abe >= 0.14 with `ABE_LEADER`; others ignore the headers). A JSON
    /// `body` is sent as is: the signature covers its exact bytes.
    async fn request(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Vec<u8>>,
    ) -> Result<reqwest::RequestBuilder> {
        let bytes = body.as_deref().unwrap_or_default();
        let sig = crate::abe_sign::headers(method.as_str(), url, bytes)
            .await
            .with_context(|| format!("signing {method} {url}"))?;
        let mut r = self.http.request(method, url);
        for (k, v) in sig {
            r = r.header(k, v);
        }
        if let Some(b) = body {
            r = r
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .body(b);
        }
        Ok(r)
    }

    /// A failed `send()`: a TLS failure (handshake refused, certificate
    /// not trusted, no client certificate accepted) becomes an
    /// [`AbeHttpError`] with status 0 and a `tls: …` message, so the
    /// host list and the log say so instead of looking like a timeout.
    /// Anything else is the reqwest error as it was.
    fn send_error(e: reqwest::Error) -> anyhow::Error {
        if let Some(msg) = tls_failure(&e) {
            anyhow::Error::new(AbeHttpError {
                status: 0,
                body: format!("tls: {msg}"),
            })
        } else {
            e.into()
        }
    }

    /// GET and parse a JSON reply; a non-2xx status becomes an
    /// [`AbeHttpError`] in the chain.
    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        base: &str,
        path: &str,
        what: &str,
    ) -> Result<T> {
        let url = Self::url(base, path);
        let r = self
            .request(reqwest::Method::GET, &url, None)
            .await?
            .send()
            .await
            .map_err(Self::send_error)
            .with_context(|| format!("GET {url}"))?;
        let st = r.status();
        let body = r.text().await.unwrap_or_default();
        if !st.is_success() {
            return Err(AbeHttpError {
                status: st.as_u16(),
                body,
            })
            .with_context(|| format!("abe {base}: {what}"));
        }
        serde_json::from_str(&body).with_context(|| format!("abe {base}: {what} reply: {body}"))
    }

    fn check_traddr(base: &str, e: &Export) -> Result<()> {
        if e.traddr.is_empty() || e.traddr == "0.0.0.0" {
            bail!(
                "abe {base} advertises traddr {:?}; set ABE_ADVERTISE in /etc/default/abe",
                e.traddr
            );
        }
        Ok(())
    }

    /// Create a blank volume of `bytes` and export it (any abe version).
    pub async fn create(&self, base: &str, bytes: u64) -> Result<Export> {
        let e: Export = self
            .get_json(
                base,
                &format!("/configure?bytes={bytes}&raw=true"),
                "configure",
            )
            .await?;
        Self::check_traddr(base, &e)?;
        Ok(e)
    }

    /// Idempotent create (abe >= 0.4.0): the same `name` returns the same
    /// volume with `existing: true` instead of making another.
    pub async fn create_named(&self, base: &str, bytes: u64, name: &str) -> Result<Export> {
        let e: Export = self
            .get_json(
                base,
                &format!("/configure?bytes={bytes}&raw=true&name={name}"),
                "configure",
            )
            .await?;
        Self::check_traddr(base, &e)?;
        Ok(e)
    }

    /// (Re-)export an existing volume: the port and address it is on now.
    pub async fn export(&self, base: &str, id: &str) -> Result<Export> {
        let e: Export = self.get_json(base, &format!("/id/{id}"), "export").await?;
        Self::check_traddr(base, &e)?;
        Ok(e)
    }

    /// The claim on `id` as it stands (abe >= 0.10).
    pub async fn claim_get(&self, base: &str, id: &str) -> Result<Claim> {
        self.get_json(base, &format!("/claim/{id}"), "claim").await
    }

    /// Take the claim on `id` (abe >= 0.10): a compare-and-set on
    /// `req.expect_epoch`. 409 is an answer ([`ClaimOutcome::Lost`]), not
    /// an error; 503 (the old holder's connections did not go in time)
    /// and everything else is an [`AbeHttpError`].
    pub async fn claim(&self, base: &str, id: &str, req: &ClaimReq) -> Result<ClaimOutcome> {
        let url = Self::url(base, &format!("/claim/{id}"));
        let r = self
            .request(reqwest::Method::POST, &url, Some(serde_json::to_vec(req)?))
            .await?
            .send()
            .await
            .map_err(Self::send_error)
            .with_context(|| format!("POST {url}"))?;
        let st = r.status();
        let body = r.text().await.unwrap_or_default();
        if st == reqwest::StatusCode::CONFLICT {
            // A sealed base is a 409 too, with no claim in it.
            return match serde_json::from_str::<Claim>(&body) {
                Ok(c) if body.contains("\"epoch\"") => Ok(ClaimOutcome::Lost(c)),
                _ => Err(AbeHttpError {
                    status: st.as_u16(),
                    body,
                })
                .with_context(|| format!("abe {base}: claim {id}")),
            };
        }
        if !st.is_success() {
            return Err(AbeHttpError {
                status: st.as_u16(),
                body,
            })
            .with_context(|| format!("abe {base}: claim {id}"));
        }
        let e: Export = serde_json::from_str(&body)
            .with_context(|| format!("abe {base}: claim reply: {body}"))?;
        let c: Claim = serde_json::from_str(&body)
            .with_context(|| format!("abe {base}: claim reply: {body}"))?;
        Self::check_traddr(base, &e)?;
        Ok(ClaimOutcome::Won(e, c))
    }

    /// Give back our claim on `id` (abe >= 0.13, feature `release`): only
    /// the holder, at `expect_epoch`. `Some(epoch)`: released, and `epoch`
    /// is the one the next claim must expect. 409 (someone else holds it,
    /// or the epoch moved) is an answer, `Ok(None)`, not an error.
    pub async fn release(
        &self,
        base: &str,
        id: &str,
        holder: &str,
        expect_epoch: u64,
    ) -> Result<Option<u64>> {
        let url = Self::url(base, &format!("/claim/{id}/release"));
        let body = serde_json::to_vec(
            &serde_json::json!({"holder": holder, "expect_epoch": expect_epoch}),
        )?;
        let r = self
            .request(reqwest::Method::POST, &url, Some(body))
            .await?
            .send()
            .await
            .map_err(Self::send_error)
            .with_context(|| format!("POST {url}"))?;
        let st = r.status();
        if st == reqwest::StatusCode::CONFLICT {
            return Ok(None);
        }
        let body = r.text().await.unwrap_or_default();
        if !st.is_success() {
            return Err(AbeHttpError {
                status: st.as_u16(),
                body,
            })
            .with_context(|| format!("abe {base}: release {id}"));
        }
        // The reply is the claim as it now stands; an abe that leaves the
        // epoch out released at expect_epoch + 1 (docs/reference.md).
        let epoch = serde_json::from_str::<Claim>(&body)
            .ok()
            .filter(|_| body.contains("\"epoch\""))
            .map_or(expect_epoch + 1, |c| c.epoch);
        Ok(Some(epoch))
    }

    /// The base volume for `image` (made raw, no fio, `bytes` big), the
    /// same one every time. Exported while unsealed; `port` empty once
    /// sealed.
    pub async fn base(&self, base: &str, image: &str, bytes: u64) -> Result<BaseVol> {
        let mut b: BaseVol = self
            .get_json(
                base,
                &format!("/configure?base={image}&bytes={bytes}"),
                "base",
            )
            .await?;
        if b.export.bytes.is_none() && b.bytes > 0 {
            b.export.bytes = Some(b.bytes);
        }
        if let Some(n) = b.export.bytes
            && b.bytes == 0
        {
            b.bytes = n;
        }
        if !b.sealed {
            Self::check_traddr(base, &b.export)?;
        }
        Ok(b)
    }

    /// Freeze a filled base: unexported, clone-only. Idempotent.
    pub async fn seal(&self, base: &str, id: &str) -> Result<()> {
        let _: serde_json::Value = self.get_json(base, &format!("/seal/{id}"), "seal").await?;
        Ok(())
    }

    /// A thin snapshot of `origin`, `bytes` big, idempotent on `name`.
    pub async fn clone(&self, base: &str, origin: &str, bytes: u64, name: &str) -> Result<Export> {
        let e: Export = self
            .get_json(
                base,
                &format!("/clone/{origin}?bytes={bytes}&name={name}"),
                "clone",
            )
            .await?;
        Self::check_traddr(base, &e)?;
        Ok(e)
    }

    /// `GET /qos` (abe >= 0.7.0): the IOPS arbiter's report, every export's
    /// ceiling and guarantee. Passed on as it comes.
    pub async fn qos(&self, base: &str) -> Result<serde_json::Value> {
        self.get_json(base, "/qos", "qos").await
    }

    /// Pool / VG usage.
    pub async fn utilization(&self, base: &str) -> Result<AbeUtilization> {
        self.get_json(base, "/utilization", "utilization").await
    }

    /// `GET /version`; `Ok(None)` for an ABE before 0.4.0 (404).
    pub async fn version(&self, base: &str) -> Result<Option<AbeFeatures>> {
        match self
            .get_json::<AbeFeatures>(base, "/version", "version")
            .await
        {
            Ok(f) => Ok(Some(f)),
            Err(e) if http_status(&e) == Some(404) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// `version()` through a 60 s cache. Logs once per ABE that predates
    /// 0.4.0.
    pub async fn features(&self, base: &str) -> Result<Option<AbeFeatures>> {
        if let Some((at, f)) = self
            .features
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(base)
            && at.elapsed() < FEATURE_TTL
        {
            return Ok(f.clone());
        }
        let f = self.version(base).await?;
        if f.is_none()
            && self
                .legacy_logged
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(base.to_string())
        {
            tracing::warn!(
                "abe at {base} predates 0.4.0: no thin root clones, no name idempotency"
            );
        }
        self.features
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(base.to_string(), (Instant::now(), f.clone()));
        Ok(f)
    }

    /// Does the ABE at `base` advertise `feature`? `false` for a pre-0.4.0
    /// ABE; an error only if it cannot be asked at all.
    pub async fn has(&self, base: &str, feature: &str) -> Result<bool> {
        Ok(self
            .features(base)
            .await?
            .is_some_and(|f| f.features.contains(feature)))
    }

    /// Grow volume `id` to `bytes` (ABE rounds up to a whole MiB, never
    /// shrinks, and has its NVMe namespaces re-read the size, so a
    /// connected host sees it without a reconnect). abe >= 0.7.2 (`grow`).
    pub async fn grow(&self, base: &str, id: &str, bytes: u64) -> Result<Grown> {
        self.get_json(base, &format!("/grow/{id}?bytes={bytes}"), "grow")
            .await
    }

    /// Unexport and remove. A volume that is already gone is not an error.
    pub async fn delete(&self, base: &str, id: &str) -> Result<()> {
        let url = Self::url(base, &format!("/id/{id}"));
        let r = self
            .request(reqwest::Method::DELETE, &url, None)
            .await?
            .send()
            .await
            .map_err(Self::send_error)
            .with_context(|| format!("DELETE {url}"))?;
        let st = r.status();
        if st.is_success() || st == reqwest::StatusCode::NOT_FOUND {
            return Ok(());
        }
        let body = r.text().await.unwrap_or_default();
        bail!("abe {base}: delete {id} returned {st}: {body}")
    }
}

/// I/O queues per NVMe/TCP connect (see `Nvme::connect`).
pub const NVME_IO_QUEUES: &str = "4";

/// How long the kernel keeps reconnecting a lost controller before it
/// gives the controller up (`nvme connect --ctrl-loss-tmo`), by default.
pub const CTRL_LOSS_TMO_SECS: i64 = 600;
/// Seconds between the kernel's reconnect attempts, by default.
pub const RECONNECT_DELAY_SECS: u64 = 10;

/// Host-side NVMe/TCP initiator operations. Paths are parameters so tests
/// can point at a tempdir instead of /sys and /dev.
#[derive(Clone)]
pub struct Nvme {
    pub nvme_bin: String,
    pub qemu_img_bin: String,
    /// `/sys/class/nvme`
    pub sys_class: String,
    /// `--ctrl-loss-tmo`: seconds the kernel keeps reconnecting a lost
    /// controller before deleting it; -1 is for ever (before 0.25).
    pub ctrl_loss_tmo: i64,
    /// `--reconnect-delay`: seconds between those attempts.
    pub reconnect_delay: u64,
    /// The file holding this host's NQN (`/etc/nvme/hostnqn`), sent with
    /// a claim so abe admits only this host. Missing: no NQN is sent.
    pub hostnqn_file: String,
    /// `/sys/block`, where a namespace's holders are.
    pub sys_block: String,
    /// `/proc`, scanned for open handles on a namespace.
    pub proc_dir: String,
}

impl Default for Nvme {
    fn default() -> Self {
        Self {
            nvme_bin: "nvme".into(),
            qemu_img_bin: "qemu-img".into(),
            sys_class: "/sys/class/nvme".into(),
            ctrl_loss_tmo: CTRL_LOSS_TMO_SECS,
            reconnect_delay: RECONNECT_DELAY_SECS,
            hostnqn_file: "/etc/nvme/hostnqn".into(),
            sys_block: "/sys/block".into(),
            proc_dir: "/proc".into(),
        }
    }
}

/// Why `nvme connect` failed, as far as its message tells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectFailure {
    /// The port reset the connection (`-111`, connection refused): abe's
    /// fence admits another address, or nothing listens there.
    Refused,
    /// Anything else (timeouts, a missing module, ...).
    Other,
}

/// Classify an `nvme connect` error message.
pub fn connect_failure(msg: &str) -> ConnectFailure {
    let l = msg.to_ascii_lowercase();
    if l.contains("-111") || l.contains("connection refused") || l.contains("econnrefused") {
        ConnectFailure::Refused
    } else {
        ConnectFailure::Other
    }
}

/// One NVMe controller on this host, from sysfs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ctrl {
    /// `nvme3`
    pub name: String,
    /// `tcp`, `pcie`, `rdma`, `loop`, ...
    pub transport: String,
    pub subsysnqn: String,
    /// `live`, `connecting`, `resetting`, `deleting`, ...
    pub state: String,
    pub traddr: String,
    /// The port (`trsvcid`), 0 when sysfs has none.
    pub port: u16,
    /// Block devices of its namespaces (`nvme3n1`; for a multipath path
    /// `nvme3c3n1`, its head `nvme3n1`).
    pub namespaces: Vec<String>,
}

impl Ctrl {
    /// An abe export: NVMe/TCP to a port in abe's range, with a volume id
    /// (32 hex characters) as the subsystem NQN. Never a local PCIe disk.
    pub fn is_abe(&self, ports: std::ops::RangeInclusive<u16>) -> bool {
        self.transport == "tcp"
            && ports.contains(&self.port)
            && self.subsysnqn.len() == 32
            && self.subsysnqn.bytes().all(|b| b.is_ascii_hexdigit())
    }
}

/// `traddr=10.22.0.1,trsvcid=23005,src_addr=...` → (traddr, port).
pub fn parse_ctrl_address(s: &str) -> (String, u16) {
    let mut a = String::new();
    let mut p = 0;
    for kv in s.trim().split(',') {
        match kv.split_once('=') {
            Some(("traddr", v)) => a = v.to_string(),
            Some(("trsvcid", v)) => p = v.parse().unwrap_or(0),
            _ => {}
        }
    }
    (a, p)
}

/// `nvme3c3n1` → `nvme3n1`; `nvme3n1` as it is; anything else `None`.
fn namespace_head(entry: &str) -> Option<String> {
    fn digits(s: &str) -> (&str, &str) {
        let n = s.bytes().take_while(u8::is_ascii_digit).count();
        s.split_at(n)
    }
    let (a, rest) = digits(entry.strip_prefix("nvme")?);
    let rest = match rest.strip_prefix('c') {
        Some(r) => {
            let (c, r) = digits(r);
            if c.is_empty() {
                return None;
            }
            r
        }
        None => rest,
    };
    let (ns, end) = digits(rest.strip_prefix('n')?);
    (!a.is_empty() && !ns.is_empty() && end.is_empty()).then(|| format!("nvme{a}n{ns}"))
}

impl Nvme {
    /// Is a controller for `nqn` present on this host?
    pub fn connected(&self, nqn: &str) -> bool {
        connected_in(Path::new(&self.sys_class), nqn)
    }

    /// This host's NQN, if `hostnqn_file` has one.
    pub fn hostnqn(&self) -> Option<String> {
        let s = std::fs::read_to_string(&self.hostnqn_file).ok()?;
        let s = s.trim();
        (s.starts_with("nqn.") && s.len() <= 223).then(|| s.to_string())
    }

    /// Every NVMe controller sysfs lists, sorted by name.
    pub fn controllers(&self) -> Vec<Ctrl> {
        let Ok(rd) = std::fs::read_dir(&self.sys_class) else {
            return vec![];
        };
        let read = |p: &Path| {
            std::fs::read_to_string(p)
                .map(|s| s.trim().to_string())
                .unwrap_or_default()
        };
        let mut out: Vec<Ctrl> = rd
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().to_string_lossy().to_string();
                let dir = e.path();
                let subsysnqn = read(&dir.join("subsysnqn"));
                if subsysnqn.is_empty() {
                    return None;
                }
                let (traddr, port) = parse_ctrl_address(&read(&dir.join("address")));
                let mut namespaces: Vec<String> = std::fs::read_dir(&dir)
                    .map(|rd| {
                        rd.flatten()
                            .filter_map(|n| namespace_head(&n.file_name().to_string_lossy()))
                            .collect()
                    })
                    .unwrap_or_default();
                namespaces.sort();
                namespaces.dedup();
                Some(Ctrl {
                    name,
                    transport: read(&dir.join("transport")),
                    subsysnqn,
                    state: read(&dir.join("state")),
                    traddr,
                    port,
                    namespaces,
                })
            })
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Every `/dev/nvme*` some process has open (one scan of `/proc`).
    pub fn open_devs(&self) -> std::collections::BTreeSet<String> {
        open_nvme_devs(Path::new(&self.proc_dir))
    }

    /// Is any namespace of `c` in use on this host: a holder in sysfs (a
    /// device-mapper or md on top), or a process with it open (QEMU,
    /// qemu-img, a mount; `open` is [`Nvme::open_devs`])? Errs on the side
    /// of "in use": a namespace whose holders cannot be read counts as held.
    pub fn in_use(&self, c: &Ctrl, open: &std::collections::BTreeSet<String>) -> bool {
        for ns in &c.namespaces {
            if open.contains(&format!("/dev/{ns}")) {
                return true;
            }
            let h = Path::new(&self.sys_block).join(ns).join("holders");
            match std::fs::read_dir(&h) {
                Ok(mut rd) => {
                    if rd.next().is_some() {
                        return true;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => return true,
            }
        }
        false
    }

    /// Attach the volume; a no-op if already attached. A lost exporter
    /// is retried by the kernel every `reconnect_delay` seconds for
    /// `ctrl_loss_tmo` seconds (finite by default since 0.25: a box no
    /// longer reconnects for ever to a port that is fenced to someone
    /// else). `NVME_IO_QUEUES` I/O queues (one TCP connection each): the
    /// default, one per host CPU, meant 17 connections per volume, which
    /// does not scale to hundreds of volumes.
    pub async fn connect(&self, d: &Disk) -> Result<()> {
        if self.connected(d.nqn()) {
            return Ok(());
        }
        let tmo = self.ctrl_loss_tmo.to_string();
        let delay = self.reconnect_delay.max(1).to_string();
        let out = Command::new(&self.nvme_bin)
            .args([
                "connect",
                "-t",
                "tcp",
                "-a",
                &d.traddr,
                "-s",
                &d.port,
                "-n",
                d.nqn(),
                "--ctrl-loss-tmo",
                &tmo,
                "--reconnect-delay",
                &delay,
                "--nr-io-queues",
                NVME_IO_QUEUES,
            ])
            .output()
            .await
            .with_context(|| format!("running {}", self.nvme_bin))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            // Raced with ourselves or a previous boot; the sysfs check wins.
            if !(err.contains("already connected") && self.connected(d.nqn())) {
                bail!(
                    "nvme connect {}:{} {}: {} {}",
                    d.traddr,
                    d.port,
                    d.nqn(),
                    out.status,
                    err
                );
            }
        }
        Ok(())
    }

    /// Drop one controller by device name (`nvme disconnect -d nvme3`).
    pub async fn disconnect_ctrl(&self, name: &str) -> Result<()> {
        let out = Command::new(&self.nvme_bin)
            .args(["disconnect", "-d", name])
            .output()
            .await
            .with_context(|| format!("running {}", self.nvme_bin))?;
        if !out.status.success() && Path::new(&self.sys_class).join(name).exists() {
            bail!(
                "nvme disconnect -d {name}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Detach; missing is fine.
    pub async fn disconnect(&self, nqn: &str) -> Result<()> {
        if !self.connected(nqn) {
            return Ok(());
        }
        let out = Command::new(&self.nvme_bin)
            .args(["disconnect", "-n", nqn])
            .output()
            .await
            .with_context(|| format!("running {}", self.nvme_bin))?;
        if !out.status.success() && self.connected(nqn) {
            bail!(
                "nvme disconnect {nqn}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// `nvme disconnect` whether or not sysfs shows a controller: drops
    /// one stuck reconnecting to a port the exporter no longer serves,
    /// which `ctrl-loss-tmo -1` would otherwise keep retrying for ever.
    pub async fn disconnect_force(&self, nqn: &str) -> Result<()> {
        let out = Command::new(&self.nvme_bin)
            .args(["disconnect", "-n", nqn])
            .output()
            .await
            .with_context(|| format!("running {}", self.nvme_bin))?;
        if !out.status.success() && self.connected(nqn) {
            bail!(
                "nvme disconnect {nqn}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    /// Wait for udev to create the by-id link after a connect.
    pub async fn wait_dev(&self, d: &Disk, timeout: Duration) -> Result<String> {
        let path = d.dev_path();
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            if Path::new(&path).exists() {
                return Ok(path);
            }
            if tokio::time::Instant::now() >= deadline {
                bail!(
                    "{path} did not appear within {:?} (is abe >= 0.2.0 setting device_uuid?)",
                    timeout
                );
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    /// Fill `dev` from `src` (qcow2 or raw). `-n` writes into the existing
    /// block device instead of trying to create it.
    pub async fn populate(&self, src: &str, src_format: &str, dev: &str) -> Result<()> {
        let out = Command::new(&self.qemu_img_bin)
            .args([
                "convert", "-n", "-f", src_format, "-O", "raw", "-t", "none", "-T", "none", src,
                dev,
            ])
            .output()
            .await
            .with_context(|| format!("running {}", self.qemu_img_bin))?;
        if !out.status.success() {
            bail!(
                "qemu-img convert {src} -> {dev}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }
}

impl Nvme {
    /// The guest-visible size of an image (`qemu-img info --output=json`
    /// `virtual-size`), rounded up to a whole MiB.
    pub async fn virtual_size(&self, src: &str, src_format: &str) -> Result<u64> {
        let out = Command::new(&self.qemu_img_bin)
            .args(["info", "-f", src_format, "--output=json", src])
            .output()
            .await
            .with_context(|| format!("running {}", self.qemu_img_bin))?;
        if !out.status.success() {
            bail!(
                "qemu-img info {src}: {} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        let v: serde_json::Value = serde_json::from_slice(&out.stdout)
            .with_context(|| format!("qemu-img info {src}: not JSON"))?;
        let n = v
            .get("virtual-size")
            .and_then(|n| n.as_u64())
            .ok_or_else(|| anyhow!("qemu-img info {src}: no virtual-size"))?;
        Ok(round_up_mib(n))
    }

    /// Push everything written to `dev` out of the page cache
    /// (`blockdev --flushbufs`) before the exporter stops serving it.
    /// Best effort: `populate` already writes with `-t none`.
    pub async fn flush(&self, dev: &str) {
        match Command::new("blockdev")
            .args(["--flushbufs", dev])
            .output()
            .await
        {
            Ok(o) if o.status.success() => {}
            Ok(o) => tracing::warn!(
                "blockdev --flushbufs {dev}: {} {}",
                o.status,
                String::from_utf8_lossy(&o.stderr).trim()
            ),
            Err(e) => tracing::warn!("blockdev --flushbufs {dev}: {e}"),
        }
    }
}

/// Round up to a whole MiB (what ABE does with sizes too).
pub fn round_up_mib(n: u64) -> u64 {
    const MIB: u64 = 1 << 20;
    n.div_ceil(MIB) * MIB
}

/// Every `/dev/nvme*` a process under `proc` holds open, from
/// `/proc/<pid>/fd/*` links; processes it may not look into are skipped
/// (xdebbied runs as root, so that is none in practice).
fn open_nvme_devs(proc: &Path) -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    let Ok(rd) = std::fs::read_dir(proc) else {
        return out;
    };
    for p in rd.flatten() {
        if !p
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|b| b.is_ascii_digit())
        {
            continue;
        }
        let Ok(fds) = std::fs::read_dir(p.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            if let Ok(t) = std::fs::read_link(fd.path()) {
                let t = t.to_string_lossy();
                if t.starts_with("/dev/nvme") {
                    out.insert(t.into_owned());
                }
            }
        }
    }
    out
}

/// Scan `<sys_class>/nvme*/subsysnqn` for `nqn`.
fn connected_in(sys_class: &Path, nqn: &str) -> bool {
    let Ok(rd) = std::fs::read_dir(sys_class) else {
        return false;
    };
    rd.flatten().any(|e| {
        std::fs::read_to_string(e.path().join("subsysnqn"))
            .map(|s| s.trim() == nqn)
            .unwrap_or(false)
    })
}

/// Sum of a VM's requested disk sizes in bytes, for capacity accounting.
pub fn gib(n: u64) -> u64 {
    n << 30
}

#[allow(dead_code)]
fn _assert_send() {
    fn f<T: Send + Sync>() {}
    f::<Client>();
    f::<Nvme>();
    let _ = anyhow!("");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(id: &str) -> Disk {
        Disk {
            role: DiskRole::Root,
            server: "http://127.0.0.1:1".into(),
            traddr: "127.0.0.1".into(),
            port: "44001".into(),
            id: id.into(),
            bytes: 1,
            populated: false,
            origin: None,
        }
    }

    #[test]
    fn connected_scans_sysfs_for_the_nqn() {
        let t = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(t.path().join("nvme0")).unwrap();
        std::fs::write(t.path().join("nvme0/subsysnqn"), "aaaa\n").unwrap();
        std::fs::create_dir_all(t.path().join("nvme3")).unwrap();
        std::fs::write(
            t.path().join("nvme3/subsysnqn"),
            "0123456789abcdef0123456789abcdef\n",
        )
        .unwrap();
        let n = Nvme {
            sys_class: t.path().to_string_lossy().into(),
            ..Default::default()
        };
        assert!(n.connected("0123456789abcdef0123456789abcdef"));
        assert!(n.connected("aaaa"));
        assert!(!n.connected("bbbb"));
        let empty = Nvme {
            sys_class: "/nonexistent".into(),
            ..Default::default()
        };
        assert!(!empty.connected("aaaa"));
    }

    #[tokio::test]
    async fn connect_is_a_noop_when_already_attached_and_runs_nvme_otherwise() {
        let t = tempfile::tempdir().unwrap();
        let sys = t.path().join("sys");
        std::fs::create_dir_all(sys.join("nvme1")).unwrap();
        std::fs::write(sys.join("nvme1/subsysnqn"), "present\n").unwrap();
        // stub nvme: record argv, succeed
        let log = t.path().join("argv");
        let stub = t.path().join("nvme");
        std::fs::write(
            &stub,
            format!("#!/bin/sh\necho \"$@\" >> {}\nexit 0\n", log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let n = Nvme {
            nvme_bin: stub.to_string_lossy().into(),
            sys_class: sys.to_string_lossy().into(),
            ..Default::default()
        };
        n.connect(&disk("present")).await.unwrap();
        assert!(!log.exists(), "no nvme call for an attached volume");
        n.connect(&disk("absent")).await.unwrap();
        let argv = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            argv.trim(),
            "connect -t tcp -a 127.0.0.1 -s 44001 -n absent --ctrl-loss-tmo 600 --reconnect-delay 10 --nr-io-queues 4"
        );
        n.disconnect("absent").await.unwrap(); // not in sysfs → no call
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 1);
        n.disconnect("present").await.unwrap();
        assert!(
            std::fs::read_to_string(&log)
                .unwrap()
                .contains("disconnect -n present")
        );
    }

    #[tokio::test]
    async fn wait_dev_times_out_with_a_hint() {
        let n = Nvme::default();
        let e = n
            .wait_dev(
                &disk("0123456789abcdef0123456789abcdef"),
                Duration::from_millis(50),
            )
            .await
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("nvme-uuid.01234567-89ab-cdef-0123-456789abcdef")
        );
        assert!(e.to_string().contains("device_uuid"));
    }

    #[test]
    fn export_parses_abe_reply() {
        let e: Export = serde_json::from_str(
            r#"{"message":"sudo nvme ...","id":"abc","port":"44001","traddr":"10.22.0.1","nqn":"abc"}"#,
        )
        .unwrap();
        assert_eq!(e.port, "44001");
        assert_eq!(e.traddr, "10.22.0.1");
        // pre-0.2.0 abe without traddr still parses (create() rejects it later)
        let old: Export =
            serde_json::from_str(r#"{"message":"","id":"abc","port":"44001"}"#).unwrap();
        assert_eq!(old.traddr, "");
    }

    #[test]
    fn export_reply_carries_existing_and_tolerates_a_foreign_perf() {
        let e: Export = serde_json::from_str(
            r#"{"id":"abc","port":"44001","traddr":"10.22.1.1","nqn":"abc","bytes":4194304,"existing":true,"perf":{"bs":"4M","seconds":5.0}}"#,
        )
        .unwrap();
        assert!(e.existing);
        assert_eq!(e.perf, None);
        let b: BaseVol = serde_json::from_str(
            r#"{"message":"","id":"b1","port":"","traddr":"10.22.1.1","nqn":"b1","bytes":1073741824,"existing":true,"base":"debian-13","sealed":true}"#,
        )
        .unwrap();
        assert_eq!(
            (b.id(), b.base.as_str(), b.sealed, b.bytes),
            ("b1", "debian-13", true, 1 << 30)
        );
    }

    #[test]
    fn abe_names_follow_the_tag_charset() {
        assert_eq!(volume_abe_name("pvc-1b2c"), "vol-pvc-1b2c");
        let odd = volume_abe_name("has space/and#hash");
        assert!(
            odd.starts_with("vol-") && odd.len() == 4 + 32 && valid_abe_name(&odd),
            "{odd}"
        );
        assert_eq!(volume_abe_name("has space/and#hash"), odd, "deterministic");
        let long = "x".repeat(200);
        assert!(valid_abe_name(&volume_abe_name(&long)));
        let id = uuid::Uuid::nil();
        assert_eq!(
            vm_disk_abe_name(id, DiskRole::Root),
            "vm-00000000-0000-0000-0000-000000000000-root"
        );
        assert!(valid_abe_name(&vm_disk_abe_name(id, DiskRole::Data)));
        assert!(!valid_abe_name(""));
        assert!(!valid_abe_name("a b"));
        assert_eq!(round_up_mib(1), 1 << 20);
        assert_eq!(round_up_mib(2 << 20), 2 << 20);
        assert_eq!(round_up_mib((2 << 20) + 1), 3 << 20);
    }

    /// A few routes of abe 0.4.0 and of a pre-0.4.0 abe, served by axum.
    async fn fake_abe(legacy: bool) -> String {
        use axum::{Router, extract::Path, extract::Query, routing::get};
        use std::collections::HashMap;
        let calls = Arc::new(Mutex::new(Vec::<String>::new()));
        let c = calls.clone();
        let configure = move |Query(q): Query<HashMap<String, String>>| {
            let c = c.clone();
            async move {
                c.lock().unwrap().push(format!("configure {q:?}"));
                let existing = q.get("name").is_some_and(|n| n == "vol-again");
                if let Some(img) = q.get("base") {
                    return axum::Json(serde_json::json!({
                        "message": "", "id": "b1", "port": if img == "sealed" { "" } else { "44009" },
                        "traddr": "10.22.1.1", "nqn": "b1", "bytes": 1073741824u64,
                        "existing": true, "base": img, "sealed": img == "sealed"
                    }));
                }
                axum::Json(serde_json::json!({
                    "message": "", "id": "v1", "port": "44001", "traddr": "10.22.1.1", "nqn": "v1",
                    "bytes": q.get("bytes").and_then(|b| b.parse::<u64>().ok()).unwrap_or(0), "existing": existing
                }))
            }
        };
        let mut r = Router::new()
            .route("/configure", get(configure))
            .route(
                "/id/{id}",
                get(|Path(id): Path<String>| async move {
                    if id == "gone" {
                        return (axum::http::StatusCode::NOT_FOUND, axum::Json(serde_json::json!({"error": "no volume gone"})));
                    }
                    if id == "sealed" {
                        return (axum::http::StatusCode::CONFLICT, axum::Json(serde_json::json!({"error": "sealed is a sealed base; clone it"})));
                    }
                    (axum::http::StatusCode::OK, axum::Json(serde_json::json!({"message": "", "id": id, "port": "44002", "traddr": "10.22.1.1", "nqn": "x"})))
                }),
            )
            .route(
                "/utilization",
                get(|| async {
                    axum::Json(serde_json::json!({
                        "vg": "vg", "thin_pool": "pool", "bytes": 1000u64, "used_bytes": 100u64, "free_bytes": 900u64,
                        "data_percent": 10.0, "metadata_percent": 2.5, "metadata_bytes": 1u64, "provisioned_bytes": 600u64,
                        "vg_bytes": 2000u64, "vg_free_bytes": 1000u64, "volumes": 3, "max_layers": 1, "warnings": [],
                        "reexport": {"exported": 1, "already": 0, "failed": [], "moved": 0, "at": "x"}
                    }))
                }),
            );
        if !legacy {
            r = r
                .route(
                    "/version",
                    get(|| async {
                        axum::Json(serde_json::json!({"version": "0.4.0", "features": ["reexport", "ports", "name", "trim", "base", "clone"]}))
                    }),
                )
                .route("/seal/{id}", get(|| async { axum::Json(serde_json::json!({"id": "b1", "base": "img", "sealed": true, "bytes": 1})) }))
                .route(
                    "/clone/{id}",
                    get(|Path(id): Path<String>, Query(q): Query<HashMap<String, String>>| async move {
                        if id == "unsealed" {
                            return (axum::http::StatusCode::CONFLICT, axum::Json(serde_json::json!({"error": "base unsealed is not sealed yet"})));
                        }
                        (axum::http::StatusCode::OK, axum::Json(serde_json::json!({
                            "message": "", "id": "c1", "port": "44003", "traddr": "10.22.1.1", "nqn": "c1",
                            "bytes": q.get("bytes").and_then(|b| b.parse::<u64>().ok()).unwrap_or(0),
                            "origin": id, "layers": 1, "existing": q.get("name").is_some_and(|n| n.ends_with("again"))
                        })))
                    }),
                );
        }
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
        url
    }

    #[tokio::test]
    async fn client_speaks_abe_0_4_and_maps_statuses() {
        let url = fake_abe(false).await;
        let c = Client::new();
        let f = c.version(&url).await.unwrap().unwrap();
        assert_eq!(f.version, "0.4.0");
        assert!(c.has(&url, "clone").await.unwrap());
        assert!(!c.has(&url, "teleport").await.unwrap());
        let e = c.create_named(&url, 5 << 20, "vol-new").await.unwrap();
        assert_eq!(
            (e.id.as_str(), e.existing, e.bytes),
            ("v1", false, Some(5 << 20))
        );
        assert!(c.create_named(&url, 1, "vol-again").await.unwrap().existing);
        assert_eq!(c.export(&url, "v1").await.unwrap().port, "44002");
        let e = c.export(&url, "gone").await.unwrap_err();
        assert_eq!(http_status(&e), Some(404));
        assert!(e.to_string().contains("export"), "{e:#}");
        assert_eq!(
            http_status(&c.export(&url, "sealed").await.unwrap_err()),
            Some(409)
        );
        let b = c.base(&url, "img", 1 << 30).await.unwrap();
        assert_eq!(
            (b.id(), b.sealed, b.export.port.as_str(), b.bytes),
            ("b1", false, "44009", 1 << 30)
        );
        let b = c.base(&url, "sealed", 1 << 30).await.unwrap();
        assert!(b.sealed && b.export.port.is_empty());
        c.seal(&url, "b1").await.unwrap();
        let cl = c.clone(&url, "b1", 10 << 30, "vm-x-root").await.unwrap();
        assert_eq!(
            (cl.id.as_str(), cl.port.as_str(), cl.bytes),
            ("c1", "44003", Some(10 << 30))
        );
        assert_eq!(
            http_status(&c.clone(&url, "unsealed", 1, "n").await.unwrap_err()),
            Some(409)
        );
        let u = c.utilization(&url).await.unwrap();
        assert_eq!(
            (
                u.thin_pool.as_deref(),
                u.provisioned_bytes,
                u.metadata_percent
            ),
            (Some("pool"), 600, Some(2.5))
        );
        let cap = u.capacity(chrono::Utc::now());
        assert!(cap.thin && cap.bytes == 1000 && cap.free_bytes == 900);
    }

    /// An abe 0.5.0: `/version` over mutual TLS with the test CA, client
    /// certificates required. Returns the URL and the cert paths.
    async fn mtls_abe(dir: &std::path::Path) -> (String, crate::bootstrap::api_tls::ApiTlsPaths) {
        use axum::{Router, routing::get};
        use rustls::pki_types::pem::PemObject;
        let paths = crate::bootstrap::api_tls::generate_localhost(dir);
        let roots = crate::tls::client_roots(&paths.ca_cert, std::path::Path::new("/nonexistent"));
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let certs: Vec<rustls::pki_types::CertificateDer<'static>> =
            rustls::pki_types::CertificateDer::pem_file_iter(&paths.server_cert)
                .unwrap()
                .collect::<std::result::Result<_, _>>()
                .unwrap();
        let key = rustls::pki_types::PrivateKeyDer::from_pem_file(&paths.server_key).unwrap();
        let verifier = rustls::server::WebPkiClientVerifier::builder(Arc::new(roots))
            .build()
            .unwrap();
        let sc = rustls::ServerConfig::builder()
            .with_client_cert_verifier(verifier)
            .with_single_cert(certs, key)
            .unwrap();
        let r = Router::new().route(
            "/version",
            get(|| async {
                axum::Json(serde_json::json!({
                    "version": "0.5.0",
                    "features": ["reexport", "ports", "name", "trim", "tls", "fence", "base", "clone"],
                    "tls": true
                }))
            }),
        );
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.set_nonblocking(true).unwrap();
        let url = format!("https://{}", l.local_addr().unwrap());
        let cfg = axum_server::tls_rustls::RustlsConfig::from_config(Arc::new(sc));
        tokio::spawn(async move {
            axum_server::from_tcp_rustls(l, cfg)
                .unwrap()
                .serve(r.into_make_service())
                .await
                .unwrap()
        });
        (url, paths)
    }

    /// The daemon's client (`Config::http_client`: cluster CA as root,
    /// box cert as identity) gets through an abe behind mutual TLS and
    /// reads `tls: true`; a bare client is refused with a `tls: …` error
    /// that carries no HTTP status.
    #[tokio::test]
    async fn mtls_abe_admits_the_identity_client_and_names_a_refusal() {
        let dir = tempfile::tempdir().unwrap();
        let (url, paths) = mtls_abe(dir.path()).await;
        let e = Client::new().version(&url).await.unwrap_err();
        assert_eq!(http_status(&e), None);
        let tls = e
            .chain()
            .find_map(|c| c.downcast_ref::<AbeHttpError>())
            .unwrap_or_else(|| panic!("no AbeHttpError in {e:#}"));
        assert!(tls.body.starts_with("tls: "), "{e:#}");
        assert!(format!("{e:#}").contains("tls: "), "{e:#}");

        let cfg: crate::config::Config = toml::from_str(&format!(
            "state_file = 'x'
tls_cert = {:?}
tls_key = {:?}
ca_file = {:?}
peer_ca_dir = {:?}",
            paths.server_cert,
            paths.server_key,
            paths.ca_cert,
            dir.path().join("peers")
        ))
        .unwrap();
        let c = Client::with_http(cfg.http_client(TIMEOUT));
        let f = c.version(&url).await.unwrap().unwrap();
        assert!(f.tls && f.features.contains("fence"), "{f:?}");
        // the same client still speaks plain http to an old abe
        let plain = fake_abe(false).await;
        let f = c.version(&plain).await.unwrap().unwrap();
        assert!(!f.tls);
    }

    #[tokio::test]
    async fn a_pre_0_4_abe_has_no_features_and_is_cached() {
        let url = fake_abe(true).await;
        let c = Client::new();
        assert_eq!(c.version(&url).await.unwrap(), None);
        assert!(!c.has(&url, "name").await.unwrap());
        assert!(!c.has(&url, "base").await.unwrap());
        assert_eq!(c.features.lock().unwrap().len(), 1);
        assert_eq!(c.legacy_logged.lock().unwrap().len(), 1);
        // an unreachable abe is an error, not "legacy"
        let e = c.has("http://127.0.0.1:1", "name").await.unwrap_err();
        assert_eq!(http_status(&e), None);
        // old create still works
        let e = c.create(&url, 7).await.unwrap();
        assert_eq!(e.id, "v1");
        assert!(!e.existing);
    }
}
