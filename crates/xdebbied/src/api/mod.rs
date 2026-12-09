// SPDX-License-Identifier: GPL-3.0-or-later
//! REST API. Handlers only mutate desired state; all hypervisor I/O happens
//! in the reconciler. Every write is idempotent so controllers can retry.
//! (One exception: creating/deleting a standalone volume talks to ABE
//! inline, because the caller needs the id ABE assigns.)
//!
//! Only the elected leader answers cluster routes (hosts, VMs, volumes,
//! scheduling); a follower forwards them to the leader verbatim and relays
//! the reply (`forward_to_leader`). `/v1/leader`, `/v1/network`, `/v1/token`
//! and `/v1/mesh*` describe the box you asked, so they are served locally.
//! `/v1/enroll*` belongs to the box holding the cluster CA key and is
//! forwarded there (`forward_to_ca`).
//!
//! Authentication (`authenticate`): a valid bearer token, or a client
//! certificate signed by the cluster CA (another xdebbied). Submitting and
//! polling an enrolment needs neither, that is how a box gets its cert.

use std::{collections::BTreeMap, sync::Arc};

use axum::{
    Json, Router,
    body::Body,
    extract::{OriginalUri, Path, Query, Request, State},
    http::{HeaderName, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use xdebbie_core::*;

use crate::{
    abe,
    bootstrap::api_tls::CertInfo,
    config::Config,
    enroll::{Decision, Enrollments},
    keyed_lock::KeyedLock,
    leader::Leadership,
    mesh::MeshManager,
    reconcile::{AbeLedger, hosts_for_placement, ledger_totals},
    store::Store,
    tls::ClientCert,
    token::Tokens,
};

mod dns;
pub mod mesh;

/// Set on requests a follower forwards; a second hop means leadership moved
/// mid-request, so the receiver answers 503 instead of bouncing it on.
const FORWARDED_BY: HeaderName = HeaderName::from_static("x-xdebbie-forwarded-by");
/// Fingerprint of the cluster CA, sent with `GET /v1/ca`.
const CA_FINGERPRINT: HeaderName = HeaderName::from_static("x-xdebbie-ca-fingerprint");
/// Largest request body a follower will relay.
const FORWARD_BODY_LIMIT: usize = 16 << 20;

#[derive(Clone)]
pub struct App {
    pub store: Store,
    pub cfg: Arc<Config>,
    /// `None`: unauthenticated (no `token_file`).
    pub token: Option<Arc<Tokens>>,
    pub mesh: Arc<MeshManager>,
    /// Present when `[network]` is configured (even with `dhcp = false`).
    pub dhcp: Option<Arc<crate::dhcp::DhcpServer>>,
    /// For standalone volumes (`/v1/volumes`).
    pub abe: abe::Client,
    /// Who decides; followers forward cluster routes to the leader.
    pub leadership: Leadership,
    /// Client used to forward requests to the leader.
    pub http: reqwest::Client,
    /// Enrolment queue; signs only on the CA box.
    pub enroll: Arc<Enrollments>,
    /// One volume create per name at a time.
    pub volume_names: Arc<KeyedLock<String>>,
    /// Bytes promised to creates in flight, per host; the scheduler counts
    /// them (shared with the reconciler).
    pub abe_ledger: AbeLedger,
    /// Serves `/v1/agent/*` for the leader; `None` in tests.
    pub agent: Option<crate::agent::AgentApi>,
    /// `/v1/settings`; `None` in tests that do not need it.
    pub settings: Option<Arc<crate::settings::SettingsCtl>>,
    /// `/v1/client-config`: what xdj clients are told; `None` in tests.
    pub client_config: Option<Arc<crate::client_config::ClientConfigCtl>>,
    /// `/v1/fenced`: volumes boxes back off from or gave up on; `None`
    /// in tests.
    pub fenced: Option<crate::fenced::FencedApi>,
    /// `/v1/frontdoor`: who holds the LAN front door; `None` in tests.
    pub frontdoor: Option<Arc<crate::frontdoor::Shared>>,
}

/// A ledger entry that is taken back when dropped, however the create
/// ends.
struct Reservation {
    ledger: AbeLedger,
    host: String,
    bytes: u64,
}

impl Reservation {
    fn take(ledger: &AbeLedger, host: &str, bytes: u64) -> Self {
        *ledger
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(host.to_string())
            .or_default() += bytes;
        Self {
            ledger: ledger.clone(),
            host: host.to_string(),
            bytes,
        }
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        let mut l = self.ledger.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(b) = l.get_mut(&self.host) {
            *b = b.saturating_sub(self.bytes);
            if *b == 0 {
                l.remove(&self.host);
            }
        }
    }
}

pub struct ApiErr(StatusCode, String);
impl IntoResponse for ApiErr {
    fn into_response(self) -> Response {
        (self.0, Json(ApiError { error: self.1 })).into_response()
    }
}
impl ApiErr {
    pub fn internal(msg: impl Into<String>) -> Self {
        ApiErr(StatusCode::INTERNAL_SERVER_ERROR, msg.into())
    }
    pub fn status(st: StatusCode, msg: impl Into<String>) -> Self {
        ApiErr(st, msg.into())
    }
    /// 409: the request is well formed but this box will not do it.
    pub fn refused(msg: impl Into<String>) -> Self {
        ApiErr(StatusCode::CONFLICT, msg.into())
    }
}
impl From<anyhow::Error> for ApiErr {
    fn from(e: anyhow::Error) -> Self {
        ApiErr(StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
    }
}
type R<T> = Result<T, ApiErr>;
fn nf(what: &str) -> ApiErr {
    ApiErr(StatusCode::NOT_FOUND, format!("{what} not found"))
}
fn bad(m: impl Into<String>) -> ApiErr {
    ApiErr(StatusCode::BAD_REQUEST, m.into())
}
fn conflict(m: impl Into<String>) -> ApiErr {
    ApiErr(StatusCode::CONFLICT, m.into())
}

pub fn router(app: App) -> Router {
    // Cluster state: answered by the leader only.
    let v1 = Router::new()
        .route("/hosts", get(list_hosts))
        .route(
            "/hosts/{name}",
            get(get_host).put(put_host).delete(delete_host),
        )
        .route("/hosts/{name}/cordon", post(cordon))
        .route("/hosts/{name}/uncordon", post(uncordon))
        .route("/hosts/{name}/drain", post(drain))
        .route("/failure-domains", get(failure_domains))
        .route("/schedule", post(dry_run))
        .route("/vms", get(list_vms))
        .route("/dns", get(dns::names))
        .route("/vms/{id}", get(get_vm).put(put_vm).delete(delete_vm))
        .route("/vms/{id}/start", post(start))
        .route("/vms/{id}/stop", post(stop))
        .route("/vms/{id}/reboot", post(reboot))
        .route("/vms/{id}/migrate", post(migrate))
        .route("/volumes", get(list_volumes).post(create_volume))
        .route("/volumes/{id}", get(get_volume).delete(delete_volume))
        .route("/volumes/{id}/attach", post(attach_volume))
        .route("/volumes/{id}/detach", post(detach_volume))
        .route("/volumes/{id}/grow", post(grow_volume))
        .route("/volumes/{id}/move", post(move_volume))
        .route("/volumes/{id}/copy", axum::routing::delete(drop_copy))
        .route("/qos", get(qos))
        .route("/shares", get(list_shares))
        .route("/token/rotate", post(rotate_token))
        .route("/abe/sign", post(abe_sign))
        .layer(middleware::from_fn_with_state(
            app.clone(),
            forward_to_leader,
        ));
    // Enrolment: decided by the box holding the CA key.
    let enroll = Router::new()
        .route("/enroll", get(enroll_list).post(enroll_submit))
        .route("/enroll/{id}", get(enroll_get))
        .route("/enroll/renew", post(enroll_renew))
        .route("/enroll/{id}/approve", post(enroll_approve))
        .route("/enroll/{id}/deny", post(enroll_deny))
        .layer(middleware::from_fn_with_state(app.clone(), forward_to_ca));
    let v1 = v1
        .merge(enroll)
        // This box: served wherever you ask.
        .route("/leader", get(leader_status))
        .route("/token", get(token_status).put(put_token))
        .route("/enroll/token", get(enroll_token))
        .route("/ca", get(ca_cert))
        .route("/cert", get(cert_chain))
        .route("/network", get(network))
        .route("/version", get(version_info))
        .route("/settings", get(get_settings).put(put_settings))
        .route("/config/sources", get(config_sources))
        .with_state(app.clone())
        .merge(mesh::router(mesh::MeshApi {
            mesh: app.mesh.clone(),
        }))
        // Host-local work for the leader (agent.rs): this box, never forwarded.
        .merge(match &app.agent {
            Some(a) => crate::agent::router(a.clone()),
            None => Router::new(),
        })
        // What this hub tells its xdj clients (site DNS, search, welcome):
        // this box, never forwarded.
        .merge(match &app.client_config {
            Some(c) => crate::client_config::router(c.clone()),
            None => Router::new(),
        })
        // Fenced volumes (fenced.rs): this box's, and every box's it knows
        // of, gathered here; never forwarded.
        .merge(match &app.fenced {
            Some(f) => crate::fenced::router(f.clone()),
            None => Router::new(),
        })
        // The front door (frontdoor/mod.rs): this box's view; never forwarded.
        .merge(match &app.frontdoor {
            Some(d) => crate::frontdoor::router(d.clone()),
            None => Router::new(),
        })
        .layer(middleware::from_fn_with_state(
            app.token.clone(),
            authenticate,
        ));
    Router::new()
        .route("/healthz", get(|| async { "ok" }))
        .nest("/v1", v1)
}

/// How a request proved who it is. Set on every request by [`authenticate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Authn {
    Token,
    /// Another xdebbied: client cert signed by the cluster CA.
    Cert(crate::tls::PeerIdentity),
    /// The settings-only token: `/v1/settings` and nothing else.
    Settings,
    /// The enroll-only token (the aviary page): list and decide xdj client
    /// enrolments, nothing else.
    Enroll,
    /// The boxes-only token (the aviary page): list and decide the
    /// enrolments of boxes, nothing else.
    Boxes,
    /// The dry-run-only token (the aviary page's Add node): `POST
    /// /v1/schedule` and nothing else. It creates nothing.
    Schedule,
    /// The volumes-only token (a CSI driver such as abe-csi): the volume
    /// API and `GET /v1/qos`, see [`volumes_may`].
    Volumes,
    /// The DNS-only token (a zone leader): `GET /v1/dns` and nothing else.
    Dns,
    /// An xdj client's certificate: [`client_may`] routes only.
    Client(crate::tls::PeerIdentity),
    /// Only allowed on the public enrolment routes.
    Anonymous,
}

/// Routes a box may call before it has a token or a cert: ask to be
/// enrolled, poll the answer, fetch the CA to pin, ask the version.
fn is_public(method: &axum::http::Method, path: &str) -> bool {
    let path = path.strip_prefix("/v1").unwrap_or(path);
    match (method, path) {
        (&axum::http::Method::POST, "/enroll") => true,
        (&axum::http::Method::GET, "/ca") => true,
        (&axum::http::Method::GET, "/cert") => true,
        // what version a box runs (and its name and features): xdj version asks
        // the hub over the link before it holds any certificate
        (&axum::http::Method::GET, "/version") => true,
        // what this hub tells xdj clients (zones, search, welcome): asked
        // over the link before a client holds a certificate. Nothing secret.
        (&axum::http::Method::GET, "/client-config" | "/client-config/xdj") => true,
        (&axum::http::Method::GET, p) => p
            .strip_prefix("/enroll/")
            .is_some_and(|id| !id.is_empty() && id != "token" && !id.contains('/')),
        _ => false,
    }
}

/// What an xdj client's certificate opens (path without `/v1`).
fn client_may(method: &axum::http::Method, path: &str) -> bool {
    matches!(
        (method, path.trim_end_matches('/')),
        (&axum::http::Method::GET, "/mesh")
            | (&axum::http::Method::GET, "/ca")
            | (&axum::http::Method::POST, "/enroll/renew")
    )
}

/// What the settings token (the aviary page) opens: the runtime settings,
/// and the fenced volumes with their approved retry.
fn settings_may(method: &axum::http::Method, path: &str) -> bool {
    matches!(
        (method, path.trim_end_matches('/')),
        (_, "/settings")
            | (&axum::http::Method::GET, "/fenced")
            | (&axum::http::Method::POST, "/fenced/retry")
    )
}

/// What the volumes token opens (path without `/v1`): every volume call a
/// CSI driver makes, and nothing about VMs, hosts, tokens or settings.
/// `GET/POST /volumes`, `GET/DELETE /volumes/{id}`, `POST
/// /volumes/{id}/{attach,detach,grow}`, `GET /qos`.
fn volumes_may(method: &axum::http::Method, path: &str) -> bool {
    use axum::http::Method;
    let p = path.trim_end_matches('/');
    if p == "/qos" {
        return method == Method::GET;
    }
    if p == "/volumes" {
        return method == Method::GET || method == Method::POST;
    }
    let Some(rest) = p.strip_prefix("/volumes/") else {
        return false;
    };
    match rest.split_once('/') {
        None => !rest.is_empty() && (method == Method::GET || method == Method::DELETE),
        Some((id, verb)) => {
            method == Method::POST && !id.is_empty() && matches!(verb, "attach" | "detach" | "grow")
        }
    }
}

/// What the enroll-only and the boxes-only token open: the list, one enrolment, approve, deny.
fn enroll_may(method: &axum::http::Method, path: &str) -> bool {
    let p = path.trim_end_matches('/');
    match *method {
        axum::http::Method::GET => {
            p == "/enroll"
                || p.strip_prefix("/enroll/")
                    .is_some_and(|id| !id.contains('/') && id != "token")
        }
        axum::http::Method::POST => p.strip_prefix("/enroll/").is_some_and(|rest| {
            rest.split_once('/')
                .is_some_and(|(id, verb)| !id.is_empty() && (verb == "approve" || verb == "deny"))
        }),
        _ => false,
    }
}

/// Auth middleware usable by any router: bearer token, else a client
/// certificate the TLS layer verified, else 401 unless the route is public.
/// `None` tokens = unauthenticated API (lab use only).
pub async fn authenticate(
    State(tokens): State<Option<Arc<Tokens>>>,
    mut req: Request,
    next: Next,
) -> Response {
    let presented = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(str::to_string);
    let peer = req
        .extensions()
        .get::<ClientCert>()
        .and_then(|c| c.0.clone());
    let authn = match (&tokens, presented, peer) {
        (None, _, _) => Authn::Token,
        (Some(t), Some(p), _) if t.accepts(&p).await => Authn::Token,
        (Some(t), Some(p), _) if t.accepts_settings(&p) => Authn::Settings,
        (Some(t), Some(p), _) if t.accepts_enroll(&p) => Authn::Enroll,
        (Some(t), Some(p), _) if t.accepts_boxes(&p) => Authn::Boxes,
        (Some(t), Some(p), _) if t.accepts_schedule(&p) => Authn::Schedule,
        (Some(t), Some(p), _) if t.accepts_volumes(&p) => Authn::Volumes,
        (Some(t), Some(p), _) if t.accepts_dns(&p) => Authn::Dns,
        (Some(_), _, Some(id)) if id.client => Authn::Client(id),
        (Some(_), _, Some(id)) => Authn::Cert(id),
        _ => Authn::Anonymous,
    };
    // Nested under /v1, the path may arrive with or without the prefix.
    let path = req.uri().path();
    let path = path.strip_prefix("/v1").unwrap_or(path);
    if authn == Authn::Settings && !settings_may(req.method(), path) {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the settings token opens /v1/settings and /v1/fenced only".into(),
        )
        .into_response();
    }
    if authn == Authn::Schedule
        && !(req.method() == axum::http::Method::POST && path.trim_end_matches('/') == "/schedule")
    {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the schedule token opens the POST /v1/schedule dry run only".into(),
        )
        .into_response();
    }
    if authn == Authn::Volumes && !volumes_may(req.method(), path) {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the volumes token opens /v1/volumes and GET /v1/qos only".into(),
        )
        .into_response();
    }
    if authn == Authn::Dns
        && !(req.method() == axum::http::Method::GET && path.trim_end_matches('/') == "/dns")
    {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the dns token opens GET /v1/dns only".into(),
        )
        .into_response();
    }
    if authn == Authn::Enroll && !enroll_may(req.method(), path) {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the enroll token lists and decides client enrolments only".into(),
        )
        .into_response();
    }
    if authn == Authn::Boxes && !enroll_may(req.method(), path) {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "the boxes token lists and decides the enrolments of boxes only".into(),
        )
        .into_response();
    }
    if matches!(authn, Authn::Client(_))
        && !client_may(req.method(), path)
        && !is_public(req.method(), req.uri().path())
    {
        return ApiErr(
            StatusCode::FORBIDDEN,
            "a client certificate opens the mesh view, the CA and its own renewal only".into(),
        )
        .into_response();
    }
    if authn == Authn::Anonymous && !is_public(req.method(), req.uri().path()) {
        return ApiErr(
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token (or client certificate)".into(),
        )
        .into_response();
    }
    req.extensions_mut().insert(authn);
    next.run(req).await
}

// ---------- settings (this box) ----------

fn settings_ctl(a: &App) -> R<&Arc<crate::settings::SettingsCtl>> {
    a.settings.as_ref().ok_or_else(|| {
        ApiErr(
            StatusCode::NOT_IMPLEMENTED,
            "no runtime settings on this box".into(),
        )
    })
}

async fn get_settings(State(a): State<App>) -> R<Json<crate::settings::Settings>> {
    Ok(Json(settings_ctl(&a)?.get().await))
}

async fn put_settings(
    State(a): State<App>,
    Json(c): Json<crate::settings::Change>,
) -> R<Json<crate::settings::Settings>> {
    settings_ctl(&a)?
        .set(c)
        .await
        .map(Json)
        .map_err(|e| ApiErr(StatusCode::CONFLICT, format!("{e:#}")))
}

/// Where this box's settings came from at start: `xdebbied.toml`, or a file
/// the API saved (crate::sources). This box; never forwarded.
async fn config_sources(State(a): State<App>) -> Json<crate::sources::Sources> {
    Json(a.cfg.sources.clone())
}

// ---------- tokens ----------

fn tokens(a: &App) -> R<&Arc<Tokens>> {
    a.token
        .as_ref()
        .ok_or_else(|| bad("no token_file configured: this API is unauthenticated"))
}

async fn token_status(State(a): State<App>) -> R<Json<TokenStatus>> {
    Ok(Json(tokens(&a)?.status().await))
}

/// The leader pushes its token set here; also fine to call by hand.
async fn put_token(State(a): State<App>, Json(set): Json<TokenSet>) -> R<Json<TokenStatus>> {
    if set.current.trim().is_empty() {
        return Err(bad("current token must not be empty"));
    }
    let t = tokens(&a)?;
    t.install(set).await?;
    Ok(Json(t.status().await))
}

/// Mint a new token. The old one keeps working until every peer has
/// confirmed the new one; the distributor then retires it everywhere.
async fn rotate_token(State(a): State<App>) -> R<(StatusCode, Json<TokenRotated>)> {
    let t = tokens(&a)?;
    if t.rotating().await {
        let pending: Vec<_> = t
            .status()
            .await
            .nodes
            .into_iter()
            .filter(|n| n.state != "current")
            .map(|n| n.hostname)
            .collect();
        return Err(conflict(format!(
            "a rotation is still being distributed (waiting on: {}); see GET /v1/token",
            if pending.is_empty() {
                "nobody yet checked".to_string()
            } else {
                pending.join(", ")
            }
        )));
    }
    let before = t.get().await.current;
    let token = t.rotate().await?;
    Ok((
        StatusCode::CREATED,
        Json(TokenRotated {
            id: crate::token::fingerprint(&token),
            previous: crate::token::fingerprint(&before),
            token,
        }),
    ))
}

// ---------- leader ----------

async fn leader_status(State(a): State<App>) -> Json<LeaderStatus> {
    Json(a.leadership.status().await)
}

/// Followers relay cluster routes to the leader; the leader (or a standalone
/// box) handles them itself.
async fn forward_to_leader(State(a): State<App>, req: Request, next: Next) -> Response {
    if a.leadership.is_leader().await {
        return next.run(req).await;
    }
    if let Some(from) = req.headers().get(&FORWARDED_BY) {
        let from = from.to_str().unwrap_or("?");
        return ApiErr(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{from} forwarded this request here but leadership has moved; retry"),
        )
        .into_response();
    }
    let Some(leader) = a.leadership.leader().await else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            [(header::RETRY_AFTER, "2")],
            Json(ApiError {
                error: "no leader elected yet; retry".into(),
            }),
        )
            .into_response();
    };
    let me = a.leadership.status().await.this.hostname;
    match forward(&a.http, &leader.api_url, &me, req).await {
        Ok(r) => r,
        Err(e) => ApiErr(
            StatusCode::BAD_GATEWAY,
            format!(
                "forwarding to leader {} ({}): {e:#}",
                leader.hostname, leader.api_url
            ),
        )
        .into_response(),
    }
}

async fn forward(
    http: &reqwest::Client,
    base: &str,
    me: &str,
    req: Request,
) -> anyhow::Result<Response> {
    let (parts, body) = req.into_parts();
    // Inside `nest("/v1")` the request URI is stripped; the original one
    // is what the leader must see.
    let uri = parts
        .extensions
        .get::<OriginalUri>()
        .map(|o| o.0.clone())
        .unwrap_or_else(|| parts.uri.clone());
    let pq = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let url = format!("{}{pq}", base.trim_end_matches('/'));
    let body = axum::body::to_bytes(body, FORWARD_BODY_LIMIT).await?;

    let mut out = http
        .request(parts.method.clone(), &url)
        .header(&FORWARDED_BY, me);
    for (k, v) in &parts.headers {
        if matches!(
            *k,
            header::HOST | header::CONTENT_LENGTH | header::CONNECTION | header::TRANSFER_ENCODING
        ) {
            continue;
        }
        out = out.header(k.as_str(), v.as_bytes());
    }
    let resp = out.body(body).send().await?;

    let mut r = Response::builder().status(resp.status().as_u16());
    for (k, v) in resp.headers() {
        if matches!(
            *k,
            header::CONTENT_LENGTH | header::CONNECTION | header::TRANSFER_ENCODING
        ) {
            continue;
        }
        r = r.header(k.as_str(), v.as_bytes());
    }
    Ok(r.body(Body::from(resp.bytes().await?))?)
}

// ---------- enrolment ----------

/// Enrolment routes belong to the box with the CA key. Elsewhere they are
/// forwarded to `ca_url` (set by `bootstrap --join`).
async fn forward_to_ca(State(a): State<App>, req: Request, next: Next) -> Response {
    if a.enroll.can_sign() {
        return next.run(req).await;
    }
    if let Some(from) = req.headers().get(&FORWARDED_BY) {
        let from = from.to_str().unwrap_or("?");
        return ApiErr(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("{from} forwarded this enrolment request here but this box has no CA key; check ca_url there"),
        )
        .into_response();
    }
    let Some(ca_url) = a.cfg.ca_url.clone() else {
        return ApiErr(
            StatusCode::CONFLICT,
            format!(
                "this box has no cluster CA key ({}) and no ca_url; run this against the box that was bootstrapped first",
                a.cfg.ca_key.display()
            ),
        )
        .into_response();
    };
    let me = a.leadership.status().await.this.hostname;
    match forward(&a.http, &ca_url, &me, req).await {
        Ok(r) => r,
        Err(e) => ApiErr(
            StatusCode::BAD_GATEWAY,
            format!("forwarding to CA box {ca_url}: {e:#}"),
        )
        .into_response(),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(default)]
    all: bool,
}

async fn enroll_list(
    State(a): State<App>,
    Query(q): Query<ListQuery>,
    authn: Option<axum::Extension<Authn>>,
) -> Json<Vec<Enrollment>> {
    let all = a.enroll.list(q.all).await;
    // the enroll-only token sees the clients' requests, the boxes-only
    // token the boxes'
    Json(match only_for(&authn) {
        Some(k) => all.into_iter().filter(|e| e.kind == k).collect(),
        None => all,
    })
}

/// A joiner asks for its certificate: queued until an operator approves.
async fn enroll_submit(
    State(a): State<App>,
    from: Option<axum::Extension<crate::tls::RemoteAddr>>,
    Json(req): Json<EnrollRequest>,
) -> R<(StatusCode, Json<Enrollment>)> {
    let from = from.map(|axum::Extension(crate::tls::RemoteAddr(sa))| sa.ip().to_string());
    // what the mesh uses right now, API-added peers and clients included
    let (spec, _) = a.mesh.get().await;
    let in_use: Vec<u8> = std::iter::once(spec.box_id)
        .chain(spec.peers.iter().map(|p| p.box_id))
        .chain(spec.clients.iter().map(|c| c.box_id))
        .collect();
    let e = a
        .enroll
        .submit_taking(req, from, &in_use)
        .await
        .map_err(|e| bad(e.to_string()))?;
    if e.status == EnrollStatus::Pending {
        tracing::info!(id = %e.id, host = %e.hostname, fp = %e.fingerprint, "enrolment pending: `xdctl approve {}`", e.hostname);
    }
    Ok((StatusCode::ACCEPTED, Json(e)))
}

async fn enroll_get(State(a): State<App>, Path(id): Path<String>) -> R<Json<Enrollment>> {
    a.enroll
        .get(&id)
        .await
        .map(Json)
        .ok_or_else(|| nf("enrolment"))
}

/// An xdj client renews its certificate with the one it holds (still good):
/// a new one for the same name, no approval. Client certificates only.
async fn enroll_renew(
    State(a): State<App>,
    axum::Extension(authn): axum::Extension<Authn>,
    Json(req): Json<xdebbie_core::RenewRequest>,
) -> R<Json<xdebbie_core::Renewed>> {
    let Authn::Client(peer) = authn else {
        return Err(ApiErr(
            StatusCode::FORBIDDEN,
            "renewal is for an xdj client's certificate".into(),
        ));
    };
    let (cert, ca) = a
        .enroll
        .renew_client(&peer.hostname, &req.csr)
        .map_err(|e| bad(e.to_string()))?;
    tracing::info!(client = %peer.hostname, "renewed a client certificate");
    Ok(Json(xdebbie_core::Renewed { cert, ca }))
}

/// The enroll-only token decides client enrolments only, the boxes-only
/// token those of boxes.
fn only_for(authn: &Option<axum::Extension<Authn>>) -> Option<xdebbie_core::EnrollKind> {
    match authn {
        Some(axum::Extension(Authn::Enroll)) => Some(xdebbie_core::EnrollKind::Client),
        Some(axum::Extension(Authn::Boxes)) => Some(xdebbie_core::EnrollKind::Box),
        _ => None,
    }
}

async fn enroll_approve(
    State(a): State<App>,
    Path(id): Path<String>,
    authn: Option<axum::Extension<Authn>>,
) -> R<Json<Enrollment>> {
    let e = a
        .enroll
        .decide_kind(&id, Decision::Approve, only_for(&authn))
        .await
        .map_err(|e| ApiErr(StatusCode::NOT_FOUND, e.to_string()))?;
    tracing::info!(id = %e.id, host = %e.hostname, "enrolment approved");
    Ok(Json(e))
}

async fn enroll_deny(
    State(a): State<App>,
    Path(id): Path<String>,
    authn: Option<axum::Extension<Authn>>,
) -> R<Json<Enrollment>> {
    let e = a
        .enroll
        .decide_kind(&id, Decision::Deny, only_for(&authn))
        .await
        .map_err(|e| ApiErr(StatusCode::NOT_FOUND, e.to_string()))?;
    tracing::info!(id = %e.id, host = %e.hostname, "enrolment denied");
    Ok(Json(e))
}

/// The cluster token, for a box that just got its certificate. Client
/// certificate only: a bearer token holder has it already.
async fn enroll_token(
    State(a): State<App>,
    axum::Extension(authn): axum::Extension<Authn>,
) -> R<Json<TokenSet>> {
    let Authn::Cert(peer) = authn else {
        return Err(ApiErr(
            StatusCode::FORBIDDEN,
            "a client certificate signed by the cluster CA is required".into(),
        ));
    };
    let t = tokens(&a)?;
    tracing::info!(peer = %peer.hostname, "handed the cluster token to an enrolled box");
    Ok(Json(t.get().await))
}

/// The cluster CA certificate (PEM). Public: it is what a joiner pins.
async fn ca_cert(State(a): State<App>) -> R<([(HeaderName, String); 2], String)> {
    let pem = match a.enroll.ca_pem() {
        Some(p) => p.to_string(),
        None => std::fs::read_to_string(&a.cfg.ca_file).map_err(|e| {
            ApiErr(
                StatusCode::NOT_FOUND,
                format!("no CA certificate at {}: {e}", a.cfg.ca_file.display()),
            )
        })?,
    };
    let fp = crate::bootstrap::api_tls::cert_fingerprint(&pem)?;
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-pem-file".to_string()),
            (CA_FINGERPRINT, fp),
        ],
        pem,
    ))
}

/// `GET /v1/cert`: the chain this box serves on its API port, leaf first —
/// its own certificate (`tls_cert`, which may already carry
/// intermediates) followed by the cluster CA that signed it. Box-local,
/// never forwarded: the leaf is per box. Public like `/ca`; it is what
/// any TLS client gets to see anyway. `xdctl ca --chain`.
async fn cert_chain(State(a): State<App>) -> R<Json<Vec<CertInfo>>> {
    let bad = |what: &str, e: std::io::Error| {
        ApiErr(StatusCode::NOT_FOUND, format!("no {what} certificate: {e}"))
    };
    let mut bundle = match &a.cfg.tls_cert {
        Some(p) => std::fs::read_to_string(p).map_err(|e| bad("server", e))?,
        None => {
            return Err(ApiErr(
                StatusCode::NOT_FOUND,
                "this xdebbied serves plain HTTP (no tls_cert configured)".into(),
            ));
        }
    };
    bundle.push('\n');
    match a.enroll.ca_pem() {
        Some(p) => bundle.push_str(p),
        None => {
            bundle.push_str(&std::fs::read_to_string(&a.cfg.ca_file).map_err(|e| bad("CA", e))?)
        }
    }
    let mut chain: Vec<CertInfo> = vec![];
    for c in crate::bootstrap::api_tls::describe_chain(&bundle)? {
        if !chain.iter().any(|k| k.fingerprint == c.fingerprint) {
            chain.push(c);
        }
    }
    Ok(Json(chain))
}

// ---------- hosts ----------

/// How long a merged `/qos` answer is reused: the CSI node plugins poll
/// every few seconds, abe recomputes every five.
const QOS_CACHE: std::time::Duration = std::time::Duration::from_secs(2);
/// How long one abe may take to answer before its volumes are left out.
const QOS_ABE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// `GET /v1/qos`: every host's abe IOPS arbiter report (abe >= 0.7.0
/// `GET /qos`), merged into one `{"volumes": {"<id>": {...}}}`. The abe-csi
/// node plugins apply the ceilings (they cannot ask abe themselves: its API
/// wants a cluster certificate). An abe that is down, too old or has the
/// arbiter off contributes nothing, and those volumes stay unlimited.
async fn qos(State(a): State<App>) -> Json<serde_json::Value> {
    static CACHE: std::sync::OnceLock<
        tokio::sync::Mutex<Option<(std::time::Instant, serde_json::Value)>>,
    > = std::sync::OnceLock::new();
    let cache = CACHE.get_or_init(|| tokio::sync::Mutex::new(None));
    let mut c = cache.lock().await;
    if let Some((at, v)) = c.as_ref()
        && at.elapsed() < QOS_CACHE
    {
        return Json(v.clone());
    }
    let bases: Vec<(String, String)> = a
        .store
        .read()
        .await
        .hosts
        .values()
        .filter_map(|h| h.abe.clone().map(|b| (h.name.clone(), b)))
        .collect();
    let mut volumes = serde_json::Map::new();
    let mut hosts = serde_json::Map::new();
    for (name, base) in bases {
        let r = tokio::time::timeout(QOS_ABE_TIMEOUT, a.abe.qos(&base)).await;
        let state = match r {
            Ok(Ok(v)) => {
                if let Some(m) = v.get("volumes").and_then(|m| m.as_object()) {
                    volumes.extend(m.clone());
                }
                serde_json::json!({
                    "enabled": v.get("enabled").cloned().unwrap_or(false.into()),
                    "contended": v.get("contended").cloned().unwrap_or(false.into()),
                    "capacity_iops": v.get("capacity_iops").cloned().unwrap_or_default(),
                })
            }
            Ok(Err(e)) => serde_json::json!({"error": format!("{e:#}")}),
            Err(_) => serde_json::json!({"error": "timed out"}),
        };
        hosts.insert(name, state);
    }
    // A moved volume goes by its own id, not its disk's.
    for v in a.store.read().await.volumes.values() {
        if let Some(q) = v.disk_id.as_ref().and_then(|d| volumes.remove(d)) {
            volumes.insert(v.id.clone(), q);
        }
    }
    let none = hosts.is_empty();
    let v = serde_json::json!({"volumes": volumes, "hosts": hosts});
    // nothing asked, nothing to spare: a host registered now shows at once
    if !none {
        *c = Some((std::time::Instant::now(), v.clone()));
    }
    Json(v)
}

async fn list_hosts(State(a): State<App>) -> Json<Vec<Host>> {
    Json(a.store.read().await.hosts.into_values().collect())
}
async fn get_host(State(a): State<App>, Path(n): Path<String>) -> R<Json<Host>> {
    a.store
        .read()
        .await
        .hosts
        .remove(&n)
        .map(Json)
        .ok_or_else(|| nf("host"))
}
/// Upsert. Runtime fields (capacity, last_seen) and a cordon are preserved:
/// every box re-sends its own record each minute. So is the agent when the
/// new record has none (an older release's bootstrap): without it the leader
/// would drive that box itself.
async fn put_host(
    State(a): State<App>,
    Path(n): Path<String>,
    Json(mut h): Json<Host>,
) -> R<(StatusCode, Json<Host>)> {
    if h.name != n {
        return Err(bad("name in body must match path"));
    }
    let (code, h) = a
        .store
        .update(|s| {
            let code = if let Some(old) = s.hosts.get(&n) {
                h.capacity = old.capacity;
                h.abe_capacity = old.abe_capacity.clone();
                h.last_seen = old.last_seen;
                h.cordoned |= old.cordoned;
                if h.agent.is_none() {
                    h.agent = old.agent.clone();
                }
                StatusCode::OK
            } else {
                StatusCode::CREATED
            };
            s.hosts.insert(n.clone(), h.clone());
            (code, h)
        })
        .await?;
    Ok((code, Json(h)))
}
async fn delete_host(State(a): State<App>, Path(n): Path<String>) -> R<StatusCode> {
    a.store
        .update(|s| {
            let busy = s
                .vms
                .values()
                .filter(|v| v.host.as_deref() == Some(&n))
                .count();
            if busy > 0 {
                return Err(conflict(format!("{busy} VMs still on host; drain first")));
            }
            s.hosts
                .remove(&n)
                .map(|_| StatusCode::NO_CONTENT)
                .ok_or_else(|| nf("host"))
        })
        .await?
}
async fn set_cordon(a: &App, n: &str, v: bool) -> R<Json<Host>> {
    a.store
        .update(|s| {
            s.hosts
                .get_mut(n)
                .map(|h| {
                    h.cordoned = v;
                    Json(h.clone())
                })
                .ok_or_else(|| nf("host"))
        })
        .await?
}
async fn cordon(State(a): State<App>, Path(n): Path<String>) -> R<Json<Host>> {
    set_cordon(&a, &n, true).await
}
async fn uncordon(State(a): State<App>, Path(n): Path<String>) -> R<Json<Host>> {
    set_cordon(&a, &n, false).await
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DrainPlan {
    moves: BTreeMap<String, String>,
    stuck: BTreeMap<String, String>,
}

/// Cordon, then plan a live migration for every running VM on the host.
async fn drain(State(a): State<App>, Path(n): Path<String>) -> R<Json<DrainPlan>> {
    let stale = a.cfg.host_stale_secs;
    let policy = a.cfg.policy;
    let max_vms = a.cfg.max_vms_per_box;
    let inflight = ledger_totals(&a.abe_ledger);
    a.store
        .update(|s| {
            let h = s.hosts.get_mut(&n).ok_or_else(|| nf("host"))?;
            h.cordoned = true;
            let mut plan = DrainPlan {
                moves: Default::default(),
                stuck: Default::default(),
            };
            let ids: Vec<Uuid> = s
                .vms
                .values()
                .filter(|v| v.host.as_deref() == Some(&n))
                .map(|v| v.id)
                .collect();
            for id in ids {
                let hosts = hosts_for_placement(&s.hosts, Utc::now(), stale);
                let vms: Vec<Vm> = s.vms.values().cloned().collect();
                let vm = s.vms.get_mut(&id).unwrap();
                if vm.phase != VmPhase::Running {
                    plan.stuck
                        .insert(vm.spec.name.clone(), format!("phase {:?}", vm.phase));
                    continue;
                }
                match place_capped(
                    &vm.spec,
                    &hosts,
                    &vms,
                    policy,
                    |h| h.is_healthy(Utc::now(), stale),
                    Some(id),
                    &inflight,
                    max_vms,
                ) {
                    Ok(r) => {
                        plan.moves.insert(vm.spec.name.clone(), r[0].host.clone());
                        vm.migrate_to = Some(r[0].host.clone());
                        vm.phase = VmPhase::Migrating;
                        // Count the in-flight move against the target for later decisions.
                        vm.host = Some(r[0].host.clone());
                    }
                    Err(e) => {
                        plan.stuck.insert(vm.spec.name.clone(), e.to_string());
                    }
                }
            }
            // Restore source host on the VM record; the reconciler migrates from it.
            for vm in s.vms.values_mut() {
                if vm.phase == VmPhase::Migrating && plan.moves.contains_key(&vm.spec.name) {
                    vm.host = Some(n.clone());
                }
            }
            Ok(Json(plan))
        })
        .await?
}

async fn failure_domains(State(a): State<App>) -> Json<Vec<FailureDomain>> {
    let mut m: BTreeMap<String, FailureDomain> = BTreeMap::new();
    for h in a.store.read().await.hosts.into_values() {
        let fd = m
            .entry(h.failure_domain.clone())
            .or_insert_with(|| FailureDomain {
                name: h.failure_domain.clone(),
                control_plane: false,
                hosts: vec![],
            });
        fd.control_plane |= h.control_plane_eligible;
        fd.hosts.push(h.name);
    }
    Json(m.into_values().collect())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ScoredOut {
    host: String,
    host_peers: usize,
    fd_peers: usize,
    utilization: f64,
}

async fn dry_run(State(a): State<App>, Json(spec): Json<VmSpec>) -> R<Json<Vec<ScoredOut>>> {
    let s = a.store.read().await;
    let stale = a.cfg.host_stale_secs;
    let hosts = hosts_for_placement(&s.hosts, Utc::now(), stale);
    let vms: Vec<Vm> = s.vms.into_values().collect();
    place_capped(
        &spec,
        &hosts,
        &vms,
        a.cfg.policy,
        |h| h.is_healthy(Utc::now(), stale),
        None,
        &ledger_totals(&a.abe_ledger),
        a.cfg.max_vms_per_box,
    )
    .map(|r| {
        Json(
            r.into_iter()
                .map(|x| ScoredOut {
                    host: x.host,
                    host_peers: x.host_peers,
                    fd_peers: x.fd_peers,
                    utilization: x.utilization,
                })
                .collect(),
        )
    })
    .map_err(|e| ApiErr(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))
}

// ---------- vms ----------

#[derive(Deserialize)]
struct Sel {
    selector: Option<String>,
}

async fn list_vms(State(a): State<App>, Query(q): Query<Sel>) -> R<Json<Vec<Vm>>> {
    let want: Vec<(String, String)> = match q.selector.as_deref().filter(|s| !s.is_empty()) {
        None => vec![],
        Some(s) => s
            .split(',')
            .map(|kv| {
                kv.split_once('=')
                    .map(|(k, v)| (k.into(), v.into()))
                    .ok_or_else(|| bad("selector must be k=v[,k=v]"))
            })
            .collect::<R<_>>()?,
    };
    Ok(Json(
        with_macs(a.store.read().await.vms)
            .into_values()
            .filter(|v| {
                want.iter()
                    .all(|(k, val)| v.spec.labels.get(k) == Some(val))
            })
            .collect(),
    ))
}

async fn get_vm(State(a): State<App>, Path(id): Path<Uuid>) -> R<Json<Vm>> {
    with_macs(a.store.read().await.vms)
        .remove(&id)
        .map(Json)
        .ok_or_else(|| nf("vm"))
}

/// VM records as the API shows them: every one with its MAC spelled out
/// (records from before MACs were stored derive theirs), and `macProblem`
/// on any whose MAC another record shares or that sits in the box space.
fn with_macs(mut vms: BTreeMap<Uuid, Vm>) -> BTreeMap<Uuid, Vm> {
    let mut problems = xdebbie_core::mac::problems(vms.values());
    for v in vms.values_mut() {
        v.mac = Some(v.mac());
        v.mac_problem = problems.remove(&v.id);
    }
    vms
}

fn validate(s: &VmSpec) -> R<()> {
    let ok_name = !s.name.is_empty()
        && s.name.len() <= 63
        && s.name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !s.name.starts_with('-')
        && !s.name.ends_with('-');
    if !ok_name {
        return Err(bad("name must be a DNS-1123 label"));
    }
    if s.vcpus == 0 || s.memory_mib < 256 || s.disk_gib == 0 {
        return Err(bad("vcpus>0, memoryMib>=256, diskGib>0 required"));
    }
    if s.image.contains('/') || s.image.is_empty() {
        return Err(bad("image is a volume name in the host pool"));
    }
    Ok(())
}

/// `GET /v1/version`: daemon version and feature list. Box-local; never forwarded.
/// `POST /v1/abe/sign`: the leader signs a request another box makes to
/// an abe (abe_sign.rs). Only the cluster token; a box that no longer leads
/// refuses (409), so a deposed leader's term never reaches abe again.
async fn abe_sign(
    Json(req): Json<crate::abe_sign::SignReq>,
) -> Result<Json<crate::abe_sign::Sig>, ApiErr> {
    let s = crate::abe_sign::SIGNER.get().ok_or_else(|| {
        ApiErr(
            StatusCode::SERVICE_UNAVAILABLE,
            "this box has no key to sign with (tls_key)".into(),
        )
    })?;
    s.sign_as_leader(&req)
        .await
        .map(Json)
        .map_err(|e| conflict(format!("{e:#}")))
}

async fn version_info(State(a): State<App>) -> Json<VersionInfo> {
    let hostname = a.leadership.status().await.this.hostname;
    Json(VersionInfo {
        version: env!("CARGO_PKG_VERSION"),
        hostname,
        features: vec!["mesh", "bootstrap", "volumes", "dhcp", "enroll"],
    })
}

#[derive(Serialize)]
struct VersionInfo {
    version: &'static str,
    hostname: String,
    features: Vec<&'static str>,
}

/// `GET /v1/shares`: every box's address share and the blocks in
/// quarantine (shares.rs); followers mirror it.
async fn list_shares(State(a): State<App>) -> Json<crate::shares::Shares> {
    Json(a.store.read().await.shares)
}

/// `GET /v1/network`: overlay addressing config and DHCP responder status.
async fn network(State(a): State<App>) -> R<Json<crate::dhcp::NetworkStatus>> {
    match &a.dhcp {
        Some(d) => Ok(Json(d.status())),
        None => Err(nf("network (no [network] in xdebbied.toml)")),
    }
}

/// Idempotent create. Same id + same spec = 200; same id + different spec = 409.
async fn put_vm(
    State(a): State<App>,
    Path(id): Path<Uuid>,
    Json(spec): Json<VmSpec>,
) -> R<(StatusCode, Json<Vm>)> {
    validate(&spec)?;
    let net = a.cfg.network.clone();
    if spec.ip.is_some() && net.is_none() {
        return Err(bad("spec.ip requires [network] in xdebbied.toml"));
    }
    a.store
        .update(|s| {
            if let Some(v) = s.vms.get(&id) {
                return if v.spec == spec {
                    Ok((StatusCode::OK, Json(v.clone())))
                } else {
                    Err(conflict(
                        "vm exists with a different spec; VMs are immutable, replace them",
                    ))
                };
            }
            if s.vms
                .values()
                .any(|v| v.spec.name == spec.name && v.phase != VmPhase::Deleting)
            {
                return Err(conflict(format!("a vm named {} already exists", spec.name)));
            }
            // Overlay address: bound to the record for the VM's whole life.
            let ip = match &net {
                Some(n) => {
                    let in_use = crate::dhcp::NetworkConfig::in_use(s.vms.values());
                    Some(
                        n.allocate(spec.ip, &in_use)
                            .map_err(|e| conflict(e.to_string()))?,
                    )
                }
                None => None,
            };
            let mac = assign_mac(s, &id)?;
            let addresses = ip
                .map(|ip| {
                    vec![Address {
                        kind: "InternalIP".into(),
                        address: ip.to_string(),
                    }]
                })
                .unwrap_or_default();
            let now = Utc::now();
            let vm = Vm {
                id,
                spec,
                phase: VmPhase::Pending,
                power: PowerIntent::On,
                host: None,
                addresses,
                ip,
                disks: Vec::new(),
                message: None,
                migrate_to: None,
                reboot_generation: 0,
                observed_reboot_generation: 0,
                mac: Some(mac),
                mac_problem: None,
                keep_disks: false,
                created: now,
                updated: now,
            };
            s.vms.insert(id, vm.clone());
            Ok((StatusCode::CREATED, Json(vm)))
        })
        .await?
}

/// The new VM's MAC, picked under the store's write lock together with
/// its overlay address, so two creates can never take the same one. The
/// id is the client's choice: a clash moves the MAC on rather than
/// refusing the create, which capx would retry with the same id forever.
fn assign_mac(s: &crate::store::State, id: &Uuid) -> R<String> {
    let taken = xdebbie_core::mac::taken(s.vms.values());
    let mac = xdebbie_core::mac::assign(id, &taken).ok_or_else(|| conflict("no free MAC"))?;
    if mac != xdebbie_core::mac::derived(id) {
        tracing::info!(%id, mac = %xdebbie_core::mac::format(&mac), "vm: derived MAC taken, assigned another");
    }
    Ok(xdebbie_core::mac::format(&mac))
}

async fn mutate(a: &App, id: Uuid, f: impl FnOnce(&mut Vm) -> R<()>) -> R<(StatusCode, Json<Vm>)> {
    a.store
        .update(|s| {
            let vm = s.vms.get_mut(&id).ok_or_else(|| nf("vm"))?;
            f(vm)?;
            vm.updated = Utc::now();
            Ok((StatusCode::ACCEPTED, Json(vm.clone())))
        })
        .await?
}

#[derive(Deserialize)]
struct DeleteQ {
    #[serde(default)]
    force: bool,
    /// Keep the VM's root and data disks; only the domain and seed go.
    #[serde(default)]
    keep_disks: bool,
}

/// `DELETE /v1/vms/{id}`: mark the VM for the reconciler to tear down.
/// A repeat may turn `keep_disks` on, never off: keeping is the safe
/// side, and capx replays plain deletes of VMs someone asked to keep.
async fn delete_vm(
    State(a): State<App>,
    Path(id): Path<Uuid>,
    Query(q): Query<DeleteQ>,
) -> R<(StatusCode, Json<Vm>)> {
    mutate(&a, id, |v| {
        if v.spec.is_protected() && !q.force {
            return Err(conflict(format!(
                "vm \"{}\" is protected (label {}=true); delete with ?force=true / xdctl vm rm --force",
                v.spec.name, PROTECTED_LABEL
            )));
        }
        v.phase = VmPhase::Deleting;
        v.power = PowerIntent::Off;
        v.keep_disks |= q.keep_disks;
        if v.keep_disks {
            v.message = Some(kept_disks_note(v));
        }
        Ok(())
    })
    .await
}

/// Where a VM deleted with `keep_disks` leaves its disks, for the reply.
/// abe volumes keep their ids; local disks are renamed (`Vm::kept_name`).
fn kept_disks_note(v: &Vm) -> String {
    let Some(host) = v.host.as_deref() else {
        return "never placed: it has no disks to keep".into();
    };
    if v.spec.storage == Storage::Abe {
        let ids: Vec<&str> = v.disks.iter().map(|d| d.id.as_str()).collect();
        return format!("keeping its abe volumes {}", ids.join(", "));
    }
    format!(
        "keeping its disks on {host} under the name {}",
        v.kept_name()
    )
}

async fn start(State(a): State<App>, Path(id): Path<Uuid>) -> R<(StatusCode, Json<Vm>)> {
    mutate(&a, id, |v| {
        if v.phase == VmPhase::Deleting {
            return Err(conflict("vm is deleting"));
        }
        v.power = PowerIntent::On;
        Ok(())
    })
    .await
}
async fn stop(State(a): State<App>, Path(id): Path<Uuid>) -> R<(StatusCode, Json<Vm>)> {
    mutate(&a, id, |v| {
        v.power = PowerIntent::Off;
        Ok(())
    })
    .await
}
async fn reboot(State(a): State<App>, Path(id): Path<Uuid>) -> R<(StatusCode, Json<Vm>)> {
    mutate(&a, id, |v| {
        if v.phase != VmPhase::Running {
            return Err(conflict("only running vms can reboot"));
        }
        v.reboot_generation += 1;
        Ok(())
    })
    .await
}

async fn migrate(
    State(a): State<App>,
    Path(id): Path<Uuid>,
    Json(req): Json<MigrateRequest>,
) -> R<(StatusCode, Json<Vm>)> {
    let stale = a.cfg.host_stale_secs;
    let policy = a.cfg.policy;
    let max_vms = a.cfg.max_vms_per_box;
    let inflight = ledger_totals(&a.abe_ledger);
    a.store
        .update(|s| {
            let hosts = hosts_for_placement(&s.hosts, Utc::now(), stale);
            let vms: Vec<Vm> = s.vms.values().cloned().collect();
            let vm = s.vms.get_mut(&id).ok_or_else(|| nf("vm"))?;
            if vm.phase != VmPhase::Running {
                return Err(conflict("only running vms can live-migrate"));
            }
            let spec = xdebbie_core::scheduler::migration_spec(&vm.spec, req.host.as_deref());
            let cur = vm.host.clone();
            let target = place_capped(
                &spec,
                &hosts,
                &vms,
                policy,
                |h| h.is_healthy(Utc::now(), stale) && Some(&h.name) != cur.as_ref(),
                Some(id),
                &inflight,
                max_vms,
            )
            .map_err(|e| ApiErr(StatusCode::UNPROCESSABLE_ENTITY, e.to_string()))?;
            vm.migrate_to = Some(target[0].host.clone());
            vm.phase = VmPhase::Migrating;
            vm.updated = Utc::now();
            Ok((StatusCode::ACCEPTED, Json(vm.clone())))
        })
        .await?
}

// ---------- volumes ----------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateVolume {
    /// Caller's name; a second POST with the same name returns the
    /// existing volume (200) instead of making another.
    name: String,
    bytes: u64,
    /// Which host's ABE should hold it; default: any healthy host with one.
    #[serde(default)]
    host: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AttachVolume {
    vm: Uuid,
    /// Take the volume away from a VM that still has it (data loss if the
    /// guest is using it).
    #[serde(default)]
    force: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GrowVolume {
    /// The size to grow to; a volume already this big (or bigger) is left
    /// as it is.
    bytes: u64,
}

async fn list_volumes(State(a): State<App>) -> Json<Vec<Volume>> {
    Json(a.store.read().await.volumes.into_values().collect())
}

async fn get_volume(State(a): State<App>, Path(id): Path<String>) -> R<Json<Volume>> {
    a.store
        .read()
        .await
        .volumes
        .remove(&id)
        .map(Json)
        .ok_or_else(|| nf("volume"))
}

/// Where a standalone volume of `bytes` should go: the ABE host with the
/// most headroom (ties by name), or the pinned one if it fits. `Err` is
/// the 507 message listing every host's reason.
fn choose_abe_host(
    st: &crate::store::State,
    pinned: Option<&str>,
    bytes: u64,
    now: chrono::DateTime<Utc>,
    stale: i64,
    inflight: &BTreeMap<String, u64>,
) -> Result<Host, ApiErr> {
    let hosts = hosts_for_placement(&st.hosts, now, stale);
    let vms: Vec<Vm> = st.vms.values().cloned().collect();
    let mut pending = abe_pending(&hosts, &vms);
    for (h, b) in inflight {
        if let Some(p) = pending.get_mut(h) {
            *p += b;
        }
    }
    let mut reasons = vec![];
    let mut best: Option<(u64, Host)> = None;
    for h in hosts {
        if pinned.is_some_and(|p| p != h.name) {
            continue;
        }
        if !h.is_healthy(now, stale) {
            reasons.push(format!("{}: unhealthy", h.name));
            continue;
        }
        if h.abe.is_none() {
            // Not an ABE host at all; only worth a line when pinned.
            if pinned.is_some() {
                reasons.push(format!("{}: no abe", h.name));
            }
            continue;
        }
        match h.abe_fit(pending.get(&h.name).copied().unwrap_or(0), bytes) {
            Ok(room) => {
                let better = match &best {
                    None => true,
                    Some((r, b)) => room > *r || (room == *r && h.name < b.name),
                };
                if better {
                    best = Some((room, h));
                }
            }
            Err(r) => reasons.push(format!("{}: {r}", h.name)),
        }
    }
    if let Some((_, h)) = best {
        return Ok(h);
    }
    if let Some(p) = pinned
        && !st.hosts.contains_key(p)
    {
        return Err(nf("host"));
    }
    if reasons.is_empty() {
        return Err(ApiErr(
            StatusCode::SERVICE_UNAVAILABLE,
            "no healthy host with an ABE ([[hosts]].abe)".into(),
        ));
    }
    Err(ApiErr(
        StatusCode::INSUFFICIENT_STORAGE,
        format!("no ABE host fits {bytes} bytes: {}", reasons.join(", ")),
    ))
}

/// Create on ABE now (the id is ABE's), then record it. Idempotent on
/// name, and serialized per name so concurrent POSTs make one ABE call:
/// the second sees the record the first inserted. The ABE host is chosen
/// by capacity (3.4) and the bytes are held in the ledger until the record
/// exists, so the scheduler cannot promise them twice.
async fn create_volume(
    State(a): State<App>,
    Json(req): Json<CreateVolume>,
) -> R<(StatusCode, Json<Volume>)> {
    to_the_end(make_volume(a, req)).await
}

/// Run `f` to its end even if the client stops waiting: abe can take a
/// minute or two to make a disk, and the record has to follow.
async fn to_the_end<T: Send + 'static>(f: impl Future<Output = R<T>> + Send + 'static) -> R<T> {
    tokio::spawn(f)
        .await
        .map_err(|e| ApiErr(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?
}

async fn make_volume(a: App, req: CreateVolume) -> R<(StatusCode, Json<Volume>)> {
    if req.name.is_empty() || req.name.len() > 253 {
        return Err(bad("name is required"));
    }
    if req.bytes == 0 {
        return Err(bad("bytes must be > 0"));
    }
    let _g = a.volume_names.lock(req.name.clone()).await;
    let st = a.store.read().await;
    if let Some(v) = st.volumes.values().find(|v| v.name == req.name) {
        return if v.bytes >= req.bytes {
            Ok((StatusCode::OK, Json(v.clone())))
        } else {
            Err(conflict(format!(
                "volume {} exists with {} bytes (< {} requested)",
                req.name, v.bytes, req.bytes
            )))
        };
    }
    let stale = a.cfg.host_stale_secs;
    let now = Utc::now();
    let host = choose_abe_host(
        &st,
        req.host.as_deref(),
        req.bytes,
        now,
        stale,
        &ledger_totals(&a.abe_ledger),
    )?;
    drop(st);
    let server = host.abe.clone().unwrap_or_default();
    let _res = Reservation::take(&a.abe_ledger, &host.name, req.bytes);
    let named = a
        .abe
        .has(&server, "name")
        .await
        .map_err(|e| ApiErr(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    let e = if named {
        a.abe
            .create_named(&server, req.bytes, &abe::volume_abe_name(&req.name))
            .await
    } else {
        a.abe.create(&server, req.bytes).await
    }
    .map_err(|e| {
        let code = match abe::http_status(&e) {
            Some(503) | Some(507) => StatusCode::INSUFFICIENT_STORAGE,
            Some(409) => StatusCode::CONFLICT,
            _ => StatusCode::BAD_GATEWAY,
        };
        ApiErr(code, format!("{e:#}"))
    })?;
    let bytes = e.bytes.unwrap_or(req.bytes);
    tracing::info!(name = %req.name, id = %e.id, %server, host = %host.name, bytes, existing = e.existing, "created volume");
    let vol = Volume {
        id: e.id,
        name: req.name,
        server,
        traddr: e.traddr,
        port: e.port,
        bytes,
        perf: e.perf,
        attach_to: None,
        attached: None,
        message: None,
        deleting: false,
        disk_id: None,
        moving: None,
        spare: None,
        created: now,
        updated: now,
    };
    a.store
        .update(|s| {
            s.volumes.insert(vol.id.clone(), vol.clone());
        })
        .await?;
    Ok((StatusCode::CREATED, Json(vol)))
}

/// Delete on ABE and forget. Refused while attached (detach first); a
/// volume that is already gone is a success. The record is marked
/// `deleting` first, in the same store update as the attachment check, so
/// nothing can attach it meanwhile and a retry after an ABE failure (502)
/// carries on from there.
async fn delete_volume(State(a): State<App>, Path(id): Path<String>) -> R<StatusCode> {
    let vol = a
        .store
        .update(|s| {
            let Some(v) = s.volumes.get_mut(&id) else {
                return Ok(None);
            };
            if v.attach_to.is_some() || v.attached.is_some() {
                return Err(conflict(format!(
                    "volume {id} is attached (to {}); detach it first",
                    v.attached
                        .as_ref()
                        .map(|a| a.vm)
                        .or(v.attach_to)
                        .unwrap_or_default()
                )));
            }
            if !v.deleting {
                v.deleting = true;
                v.updated = Utc::now();
            }
            Ok(Some(v.clone()))
        })
        .await??;
    let Some(vol) = vol else {
        return Ok(StatusCode::NO_CONTENT);
    };
    let copies = vol.moving.iter().chain(vol.spare.iter().map(|s| &s.disk));
    for d in copies.chain([&vol.disk()]) {
        a.abe
            .delete(&d.server, &d.id)
            .await
            .map_err(|e| ApiErr(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    }
    a.store
        .update(|s| {
            s.volumes.remove(&id);
        })
        .await?;
    tracing::info!(%id, server = %vol.server, "deleted volume");
    Ok(StatusCode::NO_CONTENT)
}

/// Grow a volume to `bytes`, never shrinking it. ABE extends it and its
/// NVMe namespace re-reads the size (abe >= 0.7.2, feature `grow`); the
/// record's `bytes` becomes the new size. Where it is attached, the
/// reconciler on the VM's host then has QEMU pass the new size to the
/// guest (`virsh blockresize`, see `Virsh::attach_volume`): the guest sees
/// a bigger disk within a tick or two. The filesystem on it is the
/// caller's to grow. Idempotent: no bigger than it is answers 200 with the
/// volume unchanged, without asking ABE.
async fn grow_volume(
    State(a): State<App>,
    Path(id): Path<String>,
    Json(req): Json<GrowVolume>,
) -> R<(StatusCode, Json<Volume>)> {
    if req.bytes == 0 {
        return Err(bad("bytes must be > 0"));
    }
    let vol = a
        .store
        .read()
        .await
        .volumes
        .remove(&id)
        .ok_or_else(|| nf("volume"))?;
    if vol.deleting {
        return Err(conflict("volume is being deleted"));
    }
    if req.bytes <= vol.bytes {
        return Ok((StatusCode::OK, Json(vol)));
    }
    if vol.other_disk().is_some() {
        return Err(conflict("volume is being moved; grow it after that"));
    }
    let can = a
        .abe
        .has(&vol.server, "grow")
        .await
        .map_err(|e| ApiErr(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    if !can {
        return Err(ApiErr(
            StatusCode::NOT_IMPLEMENTED,
            format!(
                "abe at {} cannot grow volumes (needs abe 0.7.2 or later)",
                vol.server
            ),
        ));
    }
    let g = a
        .abe
        .grow(&vol.server, &vol.disk().id, req.bytes)
        .await
        .map_err(|e| {
            let code = match abe::http_status(&e) {
                Some(404) => StatusCode::NOT_FOUND,
                Some(409) => StatusCode::CONFLICT,
                Some(503) | Some(507) => StatusCode::INSUFFICIENT_STORAGE,
                _ => StatusCode::BAD_GATEWAY,
            };
            ApiErr(code, format!("{e:#}"))
        })?;
    if g.bytes < req.bytes {
        return Err(ApiErr(
            StatusCode::BAD_GATEWAY,
            format!(
                "abe at {} grew {id} to {} bytes, less than the {} asked for",
                vol.server, g.bytes, req.bytes
            ),
        ));
    }
    let grown = a
        .store
        .update(|s| {
            let v = s.volumes.get_mut(&id).ok_or_else(|| nf("volume"))?;
            if g.bytes > v.bytes {
                v.bytes = g.bytes;
                v.updated = Utc::now();
            }
            Ok::<_, ApiErr>(v.clone())
        })
        .await??;
    tracing::info!(%id, server = %vol.server, from = g.from, bytes = grown.bytes, "grew volume");
    Ok((StatusCode::OK, Json(grown)))
}

#[derive(Deserialize)]
struct MoveVolume {
    /// The host whose ABE should hold it.
    host: String,
}

/// Move an attached volume to another host's ABE while its VM uses it. The
/// reconciler copies it and switches the VM over; `message` has the progress.
/// The old disk stays until [`drop_copy`].
async fn move_volume(
    State(a): State<App>,
    Path(id): Path<String>,
    Json(req): Json<MoveVolume>,
) -> R<(StatusCode, Json<Volume>)> {
    to_the_end(start_move(a, id, req)).await
}

async fn start_move(a: App, id: String, req: MoveVolume) -> R<(StatusCode, Json<Volume>)> {
    let find = || async {
        a.store
            .read()
            .await
            .volumes
            .remove(&id)
            .ok_or_else(|| nf("volume"))
    };
    let name = find().await?.name;
    let _g = a.volume_names.lock(name.clone()).await;
    let vol = find().await?;
    if vol.deleting {
        return Err(conflict("volume is being deleted"));
    }
    if vol.moving.is_some() || vol.spare.is_some() {
        return Err(conflict(
            "it has a copy from another move: delete that first (xdctl volume drop-copy)",
        ));
    }
    if vol.attached.is_none() {
        return Err(conflict(
            "attach it to a running VM first: the VM's box copies it",
        ));
    }
    let st = a.store.read().await;
    let host = choose_abe_host(
        &st,
        Some(&req.host),
        vol.bytes,
        Utc::now(),
        a.cfg.host_stale_secs,
        &ledger_totals(&a.abe_ledger),
    )?;
    let server = host.abe.clone().unwrap_or_default();
    if server == vol.server {
        return Err(conflict(format!("it is on {} already", host.name)));
    }
    let _res = Reservation::take(&a.abe_ledger, &host.name, vol.bytes);
    let gone = |e: anyhow::Error| ApiErr(StatusCode::BAD_GATEWAY, format!("{e:#}"));
    let e = a
        .abe
        .create_named(&server, vol.bytes, &abe::volume_abe_name(&name))
        .await
        .map_err(gone)?;
    let to = xdebbie_core::Disk {
        id: e.id,
        traddr: e.traddr,
        port: e.port,
        bytes: e.bytes.unwrap_or(vol.bytes),
        server,
        ..vol.disk()
    };
    // QEMU copies to a disk of the same size only.
    if to.bytes != vol.bytes {
        if !e.existing {
            a.abe.delete(&to.server, &to.id).await.map_err(gone)?;
        }
        return Err(conflict(format!(
            "{} made it {} bytes, not {}",
            host.name, to.bytes, vol.bytes
        )));
    }
    tracing::info!(%id, from = %vol.server, to = %to.server, disk = %to.id, "moving volume");
    mutate_volume(&a, &id, |_, v| {
        v.moving = Some(to);
        Ok(())
    })
    .await
}

/// Delete the disk a move left, or stop the move. 202: the VM's box has to
/// let go of it first, ask again.
async fn drop_copy(State(a): State<App>, Path(id): Path<String>) -> R<StatusCode> {
    let spare = a
        .store
        .update(|s| {
            let v = s.volumes.get_mut(&id).ok_or_else(|| nf("volume"))?;
            if let Some(disk) = v.moving.take() {
                let free = v.attached.is_none() && v.attach_to.is_none();
                v.spare = Some(xdebbie_core::Spare { disk, free });
                v.updated = Utc::now();
            }
            Ok::<_, ApiErr>(v.spare.clone())
        })
        .await??;
    let Some(spare) = spare else {
        return Ok(StatusCode::NO_CONTENT);
    };
    if !spare.free {
        return Ok(StatusCode::ACCEPTED);
    }
    a.abe
        .delete(&spare.disk.server, &spare.disk.id)
        .await
        .map_err(|e| ApiErr(StatusCode::BAD_GATEWAY, format!("{e:#}")))?;
    a.store
        .update(|s| {
            if let Some(v) = s.volumes.get_mut(&id) {
                v.spare = None;
            }
        })
        .await?;
    tracing::info!(%id, server = %spare.disk.server, disk = %spare.disk.id, "deleted the disk a move left");
    Ok(StatusCode::NO_CONTENT)
}

async fn mutate_volume(
    a: &App,
    id: &str,
    f: impl FnOnce(&crate::store::State, &mut Volume) -> R<()>,
) -> R<(StatusCode, Json<Volume>)> {
    a.store
        .update(|s| {
            let snapshot = s.clone();
            let v = s.volumes.get_mut(id).ok_or_else(|| nf("volume"))?;
            f(&snapshot, v)?;
            v.updated = Utc::now();
            Ok((StatusCode::ACCEPTED, Json(v.clone())))
        })
        .await?
}

/// Ask for the volume to be plugged into a VM. The reconciler does it;
/// poll `GET /volumes/{id}` until `attached.vm` matches.
async fn attach_volume(
    State(a): State<App>,
    Path(id): Path<String>,
    Json(req): Json<AttachVolume>,
) -> R<(StatusCode, Json<Volume>)> {
    mutate_volume(&a, &id, |st, v| {
        if v.deleting {
            return Err(conflict("volume is being deleted"));
        }
        let vm = st.vms.get(&req.vm).ok_or_else(|| nf("vm"))?;
        if vm.phase == VmPhase::Deleting {
            return Err(conflict("vm is deleting"));
        }
        if let Some(att) = &v.attached
            && att.vm != req.vm
            && !req.force
        {
            let live = st.vms.get(&att.vm).is_some_and(|o| o.phase == VmPhase::Running);
            if live {
                return Err(conflict(format!(
                    "volume is attached to running vm {}; detach it there first or attach with force=true",
                    att.vm
                )));
            }
        }
        v.attach_to = Some(req.vm);
        Ok(())
    })
    .await
}

async fn detach_volume(
    State(a): State<App>,
    Path(id): Path<String>,
) -> R<(StatusCode, Json<Volume>)> {
    mutate_volume(&a, &id, |_, v| {
        v.attach_to = None;
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::{net::Ipv4Addr, time::Duration};

    use tokio::sync::RwLock;

    use super::*;
    use crate::{
        discovery::peer::{PeerInfo, PeerTable},
        election::state::ElectionStateMachine,
        leader::Leadership,
        mesh::{FakeNetOps, MeshManager},
        token::Tokens,
    };

    /// Serve a router on an ephemeral port; returns its base URL.
    async fn spawn(leadership: Leadership, store: Store) -> String {
        let tokens = Arc::new(Tokens::in_memory(TokenSet {
            current: "secret".into(),
            previous: None,
        }));
        spawn_with(leadership, store, tokens).await
    }

    async fn spawn_with(leadership: Leadership, store: Store, tokens: Arc<Tokens>) -> String {
        let dir = tempfile::tempdir().unwrap();
        let f = FakeNetOps::new();
        f.add_bridge("br-int", 1500, "52:54:00:23:00:fe");
        f.add_underlay("ul0", 1420, Ipv4Addr::new(10, 22, 0, 1));
        let mesh = MeshManager::new_for_test(Arc::new(f), dir.path().into(), None).unwrap();
        let app = App {
            store,
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            token: Some(tokens),
            mesh,
            dhcp: None,
            abe: abe::Client::new(),
            leadership,
            http: reqwest::Client::new(),
            enroll: Arc::new(
                Enrollments::load(dir.path().join("enroll.json"), None, vec![]).unwrap(),
            ),
            volume_names: Arc::default(),
            abe_ledger: Arc::default(),
            agent: None,
            settings: None,
            client_config: None,
            fenced: None,
            frontdoor: None,
        };
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(l, router(app)).await.unwrap();
            drop(dir);
        });
        url
    }

    /// PUT a small VM; the record the leader answers with.
    async fn put_small_vm(url: &str, id: &str, name: &str) -> Vm {
        let r = reqwest::Client::new()
            .put(format!("{url}/v1/vms/{id}"))
            .bearer_auth("secret")
            .json(&serde_json::json!({
                "name": name, "vcpus": 1, "memoryMib": 512, "diskGib": 1, "image": "debian-13"
            }))
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.status());
        r.json().await.unwrap()
    }

    /// Ids that share their first three bytes, or start in the boxes' MAC
    /// space, still get unique MACs outside it; the create never fails.
    #[tokio::test]
    async fn every_new_vm_gets_a_mac_no_other_record_has() {
        let store = Store::in_memory(Default::default());
        let url = spawn(Leadership::standalone("box", "http://box:23443"), store).await;
        let a = put_small_vm(&url, "6ba7b810-9dad-11d1-80b4-00c04fd430c8", "a").await;
        let b = put_small_vm(&url, "6ba7b8ff-0000-4000-8000-000000000000", "b").await;
        let c = put_small_vm(&url, "23010500-0000-4000-8000-000000000000", "c").await;
        assert_eq!(a.mac.as_deref(), Some("52:54:00:6b:a7:b8"));
        assert_ne!(b.mac(), a.mac());
        assert!(
            !xdebbie_core::mac::in_box_space(&c.mac_bytes()),
            "{}",
            c.mac()
        );
        let again = put_small_vm(&url, "6ba7b8ff-0000-4000-8000-000000000000", "b").await;
        assert_eq!(again.mac, b.mac, "an idempotent PUT keeps the MAC");
    }

    /// Two old records (no stored MAC) whose ids derive the same MAC: the
    /// API spells both MACs out and marks both with `macProblem`.
    #[tokio::test]
    async fn records_sharing_a_mac_are_shown_with_a_problem() {
        let mut st = crate::store::State::default();
        for (id, name) in [
            ("6ba7b810-9dad-11d1-80b4-00c04fd430c8", "a"),
            ("6ba7b8ff-0000-4000-8000-000000000000", "b"),
        ] {
            let v = old_record(id, name);
            st.vms.insert(v.id, v);
        }
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            Store::in_memory(st),
        )
        .await;
        let r = reqwest::Client::new()
            .get(format!("{url}/v1/vms/6ba7b810-9dad-11d1-80b4-00c04fd430c8"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        let v: serde_json::Value = r.json().await.unwrap();
        assert_eq!(v["mac"], "52:54:00:6b:a7:b8");
        assert!(
            v["macProblem"].as_str().unwrap().contains("shared with b"),
            "{v}"
        );
    }

    fn old_record(id: &str, name: &str) -> Vm {
        serde_json::from_value(serde_json::json!({
            "id": id, "phase": "Running", "power": "On",
            "created": "2026-12-01T00:00:00Z", "updated": "2026-12-01T00:00:00Z",
            "spec": {"name": name, "vcpus": 1, "memoryMib": 512, "diskGib": 1, "image": "debian-13"}
        }))
        .unwrap()
    }

    /// `/v1/qos` merges every host's abe `/qos`; a host whose abe does not
    /// answer is reported, and its volumes are simply absent.
    #[tokio::test]
    async fn qos_merges_every_abes_report() {
        let fake = axum::Router::new().route(
            "/qos",
            get(|| async {
                Json(serde_json::json!({
                    "enabled": true, "contended": false, "capacity_iops": 32000,
                    "volumes": {"fbe30945cb6e477db3307c8caa91a43f":
                        {"ceiling_iops": 3520, "guarantee_iops": 352, "demand_iops": 10, "active": true}}
                }))
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let abe_url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, fake).await.unwrap() });

        let dir = tempfile::tempdir().unwrap();
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            Store::open(dir.path().join("s.json")).unwrap(),
        )
        .await;
        let c = reqwest::Client::new();
        for (name, abe) in [("a", abe_url.as_str()), ("b", "http://127.0.0.1:9")] {
            let r = c
                .put(format!("{url}/v1/hosts/{name}"))
                .bearer_auth("secret")
                .json(&serde_json::json!({"name": name, "uri": "qemu:///system", "abe": abe}))
                .send()
                .await
                .unwrap();
            assert!(r.status().is_success(), "{}", r.text().await.unwrap());
        }
        let v: serde_json::Value = c
            .get(format!("{url}/v1/qos"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            v["volumes"]["fbe30945cb6e477db3307c8caa91a43f"]["ceiling_iops"], 3520,
            "{v}"
        );
        assert_eq!(v["hosts"]["a"]["enabled"], true);
        assert!(v["hosts"]["b"]["error"].is_string(), "{v}");
    }

    #[tokio::test]
    async fn a_volume_request_goes_on_when_its_client_leaves() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let slow = to_the_end(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            tx.send(()).unwrap();
            Ok(())
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(10), slow)
                .await
                .is_err()
        );
        rx.await.unwrap();
    }

    /// A fake abe for grow: `/version` lists `grow` when `can`, and
    /// `/grow/<id>` grows to what is asked (counting the calls).
    async fn fake_grow_abe(can: bool) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        let features = if can {
            vec!["name", "grow"]
        } else {
            vec!["name"]
        };
        let fake = axum::Router::new()
            .route(
                "/version",
                get(move || {
                    let f = features.clone();
                    async move { Json(serde_json::json!({"version": "0.7.3", "features": f})) }
                }),
            )
            .route(
                "/grow/{id}",
                get(
                    move |Path(id): Path<String>,
                          axum::extract::Query(q): axum::extract::Query<std::collections::HashMap<String, u64>>| {
                        let c = c2.clone();
                        async move {
                            c.fetch_add(1, Ordering::SeqCst);
                            Json(serde_json::json!({"id": id, "from": 1u64 << 30, "bytes": q["bytes"], "revalidated": 1}))
                        }
                    },
                ),
            );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, fake).await.unwrap() });
        (url, calls)
    }

    async fn store_with_volume(dir: &std::path::Path, server: &str) -> Store {
        let store = Store::open(dir.join("s.json")).unwrap();
        let now = Utc::now();
        store
            .update(|s| {
                s.volumes.insert(
                    "v1".into(),
                    Volume {
                        id: "v1".into(),
                        name: "pvc-1".into(),
                        server: server.into(),
                        traddr: "10.22.0.1".into(),
                        port: "44001".into(),
                        bytes: 1 << 30,
                        perf: None,
                        attach_to: None,
                        attached: None,
                        message: None,
                        deleting: false,
                        disk_id: None,
                        moving: None,
                        spare: None,
                        created: now,
                        updated: now,
                    },
                );
            })
            .await
            .unwrap();
        store
    }

    #[tokio::test]
    async fn grow_grows_never_shrinks_and_is_idempotent() {
        use std::sync::atomic::Ordering;
        let (abe_url, calls) = fake_grow_abe(true).await;
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_volume(dir.path(), &abe_url).await;
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            store.clone(),
        )
        .await;
        let c = reqwest::Client::new();
        let grow = |b: u64| {
            c.post(format!("{url}/v1/volumes/v1/grow"))
                .bearer_auth("secret")
                .json(&serde_json::json!({"bytes": b}))
                .send()
        };
        // smaller or the same: nothing asked of abe, the volume as it is
        for b in [1u64 << 29, 1 << 30] {
            let r = grow(b).await.unwrap();
            assert_eq!(r.status(), 200);
            let v: serde_json::Value = r.json().await.unwrap();
            assert_eq!(v["bytes"], 1u64 << 30);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        // bigger: abe grows it, the record follows
        let r = grow(2 << 30).await.unwrap();
        assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
        assert_eq!(store.read().await.volumes["v1"].bytes, 2 << 30);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // again: already that big
        assert_eq!(grow(2 << 30).await.unwrap().status(), 200);
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // no such volume, and a zero size
        let r = c
            .post(format!("{url}/v1/volumes/nope/grow"))
            .bearer_auth("secret")
            .json(&serde_json::json!({"bytes": 5}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        assert_eq!(grow(0).await.unwrap().status(), 400);
    }

    #[tokio::test]
    async fn grow_on_an_abe_that_cannot_says_so() {
        let (abe_url, _) = fake_grow_abe(false).await;
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_volume(dir.path(), &abe_url).await;
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            store.clone(),
        )
        .await;
        let r = reqwest::Client::new()
            .post(format!("{url}/v1/volumes/v1/grow"))
            .bearer_auth("secret")
            .json(&serde_json::json!({"bytes": 2u64 << 30}))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 501);
        assert!(r.text().await.unwrap().contains("0.7.2"));
        assert_eq!(store.read().await.volumes["v1"].bytes, 1 << 30);
    }

    #[tokio::test]
    async fn settings_token_opens_settings_only() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Arc::new(
            Tokens::in_memory(TokenSet {
                current: "secret".into(),
                previous: None,
            })
            .with_settings_token(Some("knobs".into())),
        );
        let url = spawn_with(
            Leadership::standalone("box", "http://box:23443"),
            Store::open(dir.path().join("s.json")).unwrap(),
            tokens,
        )
        .await;
        let c = reqwest::Client::new();
        let get = |p: &str, t: Option<&str>| {
            let r = c.get(format!("{url}{p}"));
            match t {
                Some(t) => r.bearer_auth(t),
                None => r,
            }
            .send()
        };
        // Past auth: this test app has no settings controller.
        assert_eq!(
            get("/v1/settings", Some("knobs")).await.unwrap().status(),
            501
        );
        assert_eq!(get("/v1/vms", Some("knobs")).await.unwrap().status(), 403);
        assert_eq!(get("/v1/token", Some("knobs")).await.unwrap().status(), 403);
        assert_eq!(get("/v1/settings", None).await.unwrap().status(), 401);
        assert_eq!(
            get("/v1/settings", Some("secret")).await.unwrap().status(),
            501
        );
        assert_eq!(get("/v1/vms", Some("secret")).await.unwrap().status(), 200);
    }

    #[test]
    fn volumes_token_opens_the_volume_api_and_qos_only() {
        use axum::http::Method;
        for (m, p) in [
            (Method::GET, "/volumes"),
            (Method::GET, "/volumes/"),
            (Method::POST, "/volumes"),
            (Method::GET, "/volumes/abc"),
            (Method::DELETE, "/volumes/abc"),
            (Method::POST, "/volumes/abc/attach"),
            (Method::POST, "/volumes/abc/detach"),
            (Method::POST, "/volumes/abc/grow"),
            (Method::GET, "/qos"),
        ] {
            assert!(volumes_may(&m, p), "{m} {p} should be open");
        }
        for (m, p) in [
            (Method::DELETE, "/volumes"),
            (Method::PUT, "/volumes/abc"),
            (Method::GET, "/volumes/abc/attach"),
            (Method::POST, "/volumes/abc/shrink"),
            (Method::POST, "/volumes//detach"),
            (Method::POST, "/volumes/a/b/detach"),
            (Method::POST, "/qos"),
            (Method::GET, "/vms"),
            (Method::DELETE, "/vms/abc"),
            (Method::GET, "/hosts"),
            (Method::GET, "/settings"),
            (Method::GET, "/token"),
            (Method::POST, "/token/rotate"),
            (Method::GET, "/fenced"),
            (Method::POST, "/agent/attach-volume"),
            (Method::GET, "/volumesx"),
        ] {
            assert!(!volumes_may(&m, p), "{m} {p} should be closed");
        }
    }

    /// A standalone box whose DNS token is `names`: its folder (keep it
    /// for the test's length) and its address.
    async fn dns_box() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Tokens::in_memory(TokenSet {
            current: "secret".into(),
            previous: None,
        })
        .with_dns_token(Some("names".into()));
        let store = Store::open(dir.path().join("s.json")).unwrap();
        let leadership = Leadership::standalone("box", "http://box:23443");
        let url = spawn_with(leadership, store, Arc::new(tokens)).await;
        (dir, url)
    }

    #[tokio::test]
    async fn dns_token_opens_get_dns() {
        let (_dir, url) = dns_box().await;
        let c = reqwest::Client::new();
        let r = c
            .get(format!("{url}/v1/dns"))
            .bearer_auth("names")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200);
        let body: serde_json::Value = r.json().await.unwrap();
        for key in ["vms", "hosts", "mesh", "network"] {
            assert!(body.get(key).is_some(), "{key}");
        }
        let r = c
            .get(format!("{url}/v1/dns"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 200, "the cluster token opens it too");
    }

    #[tokio::test]
    async fn dns_token_opens_nothing_else() {
        let (_dir, url) = dns_box().await;
        let c = reqwest::Client::new();
        let get = |p: &str| c.get(format!("{url}{p}")).bearer_auth("names").send();
        for p in [
            "/v1/vms",
            "/v1/hosts",
            "/v1/mesh",
            "/v1/network",
            "/v1/settings",
            "/v1/token",
        ] {
            let r = get(p).await.unwrap();
            assert_eq!(r.status(), 403, "{p}");
            assert!(r.text().await.unwrap().contains("dns token"), "{p}");
        }
        let post = c
            .post(format!("{url}/v1/dns"))
            .bearer_auth("names")
            .send()
            .await
            .unwrap();
        assert_eq!(post.status(), 403);
    }

    #[tokio::test]
    async fn volumes_token_reaches_volumes_and_qos_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Arc::new(
            Tokens::in_memory(TokenSet {
                current: "secret".into(),
                previous: None,
            })
            .with_volumes_token(Some("disks".into())),
        );
        let url = spawn_with(
            Leadership::standalone("box", "http://box:23443"),
            Store::open(dir.path().join("s.json")).unwrap(),
            tokens,
        )
        .await;
        let c = reqwest::Client::new();
        let call = |m: reqwest::Method, p: &str, t: &str| {
            c.request(m, format!("{url}{p}")).bearer_auth(t).send()
        };
        use reqwest::Method;
        // Past auth: an empty store lists nothing and has no volume "nope"
        // (deleting what is gone is 204, so a retried DeleteVolume succeeds).
        assert_eq!(
            call(Method::GET, "/v1/volumes", "disks")
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            call(Method::GET, "/v1/qos", "disks")
                .await
                .unwrap()
                .status(),
            200
        );
        for (m, p, want) in [
            (Method::GET, "/v1/volumes/nope", 404),
            (Method::DELETE, "/v1/volumes/nope", 204),
            (Method::POST, "/v1/volumes/nope/detach", 404),
        ] {
            let r = call(m.clone(), p, "disks").await.unwrap();
            assert_eq!(r.status(), want, "{m} {p}");
        }
        // Everything else is closed to it, reads included.
        for (m, p) in [
            (Method::GET, "/v1/vms"),
            (Method::DELETE, "/v1/vms/x"),
            (Method::GET, "/v1/hosts"),
            (Method::GET, "/v1/settings"),
            (Method::GET, "/v1/token"),
            (Method::POST, "/v1/token/rotate"),
            (Method::POST, "/v1/schedule"),
        ] {
            let r = call(m.clone(), p, "disks").await.unwrap();
            assert_eq!(r.status(), 403, "{m} {p}");
            assert!(r.text().await.unwrap().contains("volumes token"), "{m} {p}");
        }
        // The cluster token still opens everything; no token is 401.
        assert_eq!(
            call(Method::GET, "/v1/vms", "secret")
                .await
                .unwrap()
                .status(),
            200
        );
        assert_eq!(
            c.get(format!("{url}/v1/volumes"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            call(Method::GET, "/v1/volumes", "wrong")
                .await
                .unwrap()
                .status(),
            401
        );
    }

    #[tokio::test]
    async fn schedule_token_opens_the_dry_run_only() {
        let dir = tempfile::tempdir().unwrap();
        let tokens = Arc::new(
            Tokens::in_memory(TokenSet {
                current: "secret".into(),
                previous: None,
            })
            .with_schedule_token(Some("fit".into())),
        );
        let url = spawn_with(
            Leadership::standalone("box", "http://box:23443"),
            Store::open(dir.path().join("s.json")).unwrap(),
            tokens,
        )
        .await;
        let c = reqwest::Client::new();
        let spec = serde_json::json!({
            "name": "dry", "vcpus": 2, "memoryMib": 8192, "diskGib": 20, "image": "img"
        });
        let dry = |t: &str| {
            c.post(format!("{url}/v1/schedule"))
                .bearer_auth(t)
                .json(&spec)
                .send()
        };
        // Past auth: no hosts here, so the scheduler refuses with its reason.
        let r = dry("fit").await.unwrap();
        assert_eq!(r.status(), 422);
        assert!(r.text().await.unwrap().contains("no host"));
        assert_eq!(dry("secret").await.unwrap().status(), 422);
        let get = |p: &str| c.get(format!("{url}{p}")).bearer_auth("fit").send();
        for p in [
            "/v1/vms",
            "/v1/hosts",
            "/v1/settings",
            "/v1/token",
            "/v1/schedule",
        ] {
            assert_eq!(get(p).await.unwrap().status(), 403, "{p}");
        }
        let del = c
            .delete(format!("{url}/v1/vms/x"))
            .bearer_auth("fit")
            .send()
            .await
            .unwrap();
        assert_eq!(del.status(), 403);
        let put = c
            .put(format!("{url}/v1/hosts/h"))
            .bearer_auth("fit")
            .json(&serde_json::json!({"name": "h", "uri": "qemu:///system"}))
            .send()
            .await
            .unwrap();
        assert_eq!(put.status(), 403);
    }

    /// A box re-sends its record every minute, and its bootstrap once per
    /// upgrade (before 0.28.2 without the agent): neither may undo a cordon
    /// or leave the leader driving that box itself.
    #[tokio::test]
    async fn re_registering_keeps_the_agent_and_the_cordon() {
        let dir = tempfile::tempdir().unwrap();
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            Store::open(dir.path().join("s.json")).unwrap(),
        )
        .await;
        let c = reqwest::Client::new();
        let put = |agent: Option<&str>| {
            c.put(format!("{url}/v1/hosts/b5"))
                .bearer_auth("secret")
                .json(&serde_json::json!({
                    "name": "b5", "uri": "qemu+tls://203.0.113.5/system", "agent": agent}))
                .send()
        };
        assert_eq!(put(Some("https://b5:23443")).await.unwrap().status(), 201);
        let r = c
            .post(format!("{url}/v1/hosts/b5/cordon"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success());
        for agent in [None, Some("https://b5:23443")] {
            let h: Host = put(agent).await.unwrap().json().await.unwrap();
            assert_eq!(h.agent.as_deref(), Some("https://b5:23443"));
            assert!(h.cordoned);
        }
    }

    /// The real thing: HTTPS with client certificates, this box holding the
    /// CA. A joiner needs no credentials to enrol and poll; once approved,
    /// its certificate alone gets it the token and every other route.
    #[tokio::test]
    async fn enrolment_over_mtls_ends_with_the_cluster_token() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::bootstrap::api_tls::generate_localhost(dir.path());
        let signer = crate::bootstrap::api_tls::CaSigner::load(&paths.ca_cert, &paths.ca_key, None)
            .unwrap()
            .unwrap();
        let ca_pem = signer.ca_pem().to_string();
        let f = FakeNetOps::new();
        f.add_bridge("br-int", 1500, "52:54:00:23:00:fe");
        f.add_underlay("ul0", 1420, Ipv4Addr::new(10, 22, 0, 1));
        let mesh = MeshManager::new_for_test(Arc::new(f), dir.path().into(), None).unwrap();
        let app = App {
            store: Store::open(dir.path().join("state.json")).unwrap(),
            cfg: Arc::new(toml::from_str("state_file = 'unused'").unwrap()),
            token: Some(Arc::new(
                Tokens::in_memory(TokenSet {
                    current: "secret".into(),
                    previous: None,
                })
                .with_enroll_token(Some("clients".into()))
                .with_boxes_token(Some("boxes".into())),
            )),
            mesh,
            dhcp: None,
            abe: abe::Client::new(),
            leadership: Leadership::standalone("ca-box", "https://unused"),
            http: reqwest::Client::new(),
            enroll: Arc::new(
                Enrollments::load(dir.path().join("enroll.json"), Some(signer), vec![0]).unwrap(),
            ),
            volume_names: Arc::default(),
            abe_ledger: Arc::default(),
            agent: None,
            settings: None,
            client_config: None,
            fenced: None,
            frontdoor: None,
        };
        let roots = crate::tls::client_roots(&paths.ca_cert, &dir.path().join("nonexistent"));
        let sc = crate::tls::server_config(&paths.server_cert, &paths.server_key, roots).unwrap();
        let handle: axum_server::Handle<std::net::SocketAddr> = axum_server::Handle::new();
        let h = handle.clone();
        tokio::spawn(async move {
            axum_server::bind("127.0.0.1:0".parse().unwrap())
                .acceptor(crate::tls::PeerCertAcceptor::new(sc))
                .handle(h)
                .serve(router(app).into_make_service())
                .await
                .unwrap();
        });
        let addr = handle.listening().await.unwrap();
        let url = format!("https://127.0.0.1:{}", addr.port());
        let ca = reqwest::Certificate::from_pem(ca_pem.as_bytes()).unwrap();
        let anon = reqwest::Client::builder()
            .use_rustls_tls()
            .add_root_certificate(ca.clone())
            .build()
            .unwrap();

        // No credentials: public routes only.
        assert_eq!(
            anon.get(format!("{url}/v1/leader"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            anon.get(format!("{url}/v1/enroll"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        assert_eq!(
            anon.get(format!("{url}/v1/enroll/token"))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );
        let served_ca = anon
            .get(format!("{url}/v1/ca"))
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        assert_eq!(served_ca, ca_pem);

        // Joiner: key + CSR, submit, poll.
        let csr = crate::bootstrap::api_tls::make_csr("joiner.test").unwrap();
        let req = EnrollRequest {
            kind: xdebbie_core::EnrollKind::Box,
            hostname: "joiner.test".into(),
            box_id: None,
            api_url: "https://joiner.test:23443".into(),
            csr: csr.csr_pem,
            wg_pubkey: None,
        };
        let r = anon
            .post(format!("{url}/v1/enroll"))
            .json(&req)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 202);
        let e: Enrollment = r.json().await.unwrap();
        assert_eq!(
            (e.status, e.fingerprint.as_str()),
            (EnrollStatus::Pending, csr.fingerprint.as_str())
        );
        assert_eq!(e.box_id, 1, "assigned by the CA box (which is 0)");
        let polled: Enrollment = anon
            .get(format!("{url}/v1/enroll/{}", e.id))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(polled.status, EnrollStatus::Pending);
        assert_eq!(
            anon.post(format!("{url}/v1/enroll/{}/approve", e.id))
                .send()
                .await
                .unwrap()
                .status(),
            401
        );

        // The clients' token neither sees a box nor approves it, and the
        // boxes' token opens nothing but enrolments.
        let as_token = |m: reqwest::Method, p: String, t: &str| {
            anon.request(m, format!("{url}/v1/{p}"))
                .bearer_auth(t)
                .send()
        };
        let (get, post) = (reqwest::Method::GET, reqwest::Method::POST);
        let seen =
            |r: reqwest::Response| async { r.json::<Vec<Enrollment>>().await.unwrap().len() };
        let list = || "enroll".to_string();
        assert_eq!(
            seen(as_token(get.clone(), list(), "clients").await.unwrap()).await,
            0
        );
        assert_eq!(
            seen(as_token(get.clone(), list(), "boxes").await.unwrap()).await,
            1
        );
        let approve = format!("enroll/{}/approve", e.id);
        let r = as_token(post.clone(), approve.clone(), "clients")
            .await
            .unwrap();
        assert_eq!(r.status(), 404);
        for p in ["hosts", "vms", "token", "settings", "enroll/token"] {
            let r = as_token(get.clone(), p.into(), "boxes").await.unwrap();
            assert_eq!(r.status(), 403, "{p}");
        }

        // An operator lists with the cluster token; the page approves.
        let pending: Vec<Enrollment> = anon
            .get(format!("{url}/v1/enroll"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(pending.len(), 1);
        let r = as_token(post, approve, "boxes").await.unwrap();
        assert_eq!(r.status(), 200);
        let approved: Enrollment = anon
            .get(format!("{url}/v1/enroll/{}", e.id))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(approved.status, EnrollStatus::Approved);
        let cert = approved.cert.unwrap();
        assert_eq!(approved.ca.as_deref(), Some(ca_pem.as_str()));

        // Token holders do not get the token route; the new member does,
        // and everything else, on its certificate alone.
        assert_eq!(
            anon.get(format!("{url}/v1/enroll/token"))
                .bearer_auth("secret")
                .send()
                .await
                .unwrap()
                .status(),
            403
        );
        let ident =
            reqwest::Identity::from_pem(format!("{cert}\n{}", csr.key_pem).as_bytes()).unwrap();
        let member = reqwest::Client::builder()
            .use_rustls_tls()
            .add_root_certificate(ca)
            .identity(ident)
            .build()
            .unwrap();
        let set: TokenSet = member
            .get(format!("{url}/v1/enroll/token"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(set.current, "secret");
        let st: LeaderStatus = member
            .get(format!("{url}/v1/leader"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(st.is_leader);
        let status: TokenStatus = member
            .get(format!("{url}/v1/token"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(status.id, crate::token::fingerprint("secret"));
    }

    #[tokio::test]
    async fn follower_forwards_cluster_routes_to_the_leader() {
        let dir = tempfile::tempdir().unwrap();
        let leader_store = Store::open(dir.path().join("leader.json")).unwrap();
        let follower_store = Store::open(dir.path().join("follower.json")).unwrap();

        // Leader: standalone is enough, it answers for itself.
        let leader_id = Uuid::new_v4();
        let leader_url = spawn(
            Leadership::standalone("leader", "http://unused"),
            leader_store.clone(),
        )
        .await;

        // Follower: election says `leader_id` leads and the peer table knows its URL.
        let me = Uuid::new_v4();
        let election = Arc::new(RwLock::new(ElectionStateMachine::new(
            me,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )));
        election.write().await.activate();
        election
            .write()
            .await
            .received_leader_heartbeat(leader_id, 1e9);
        let peers = Arc::new(RwLock::new(PeerTable::new()));
        peers.write().await.insert(PeerInfo::new(
            leader_id,
            "leader".into(),
            leader_url.clone(),
            1e9,
        ));
        let me_ref = LeaderRef {
            node_id: Some(me),
            hostname: "follower".into(),
            api_url: "http://unused".into(),
        };
        let follower_url = spawn(
            Leadership::for_test(me_ref, election.clone(), peers),
            follower_store.clone(),
        )
        .await;

        let c = reqwest::Client::new();
        let auth = |r: reqwest::RequestBuilder| r.bearer_auth("secret");

        // /v1/leader is answered locally and points at the leader.
        let st: LeaderStatus = auth(c.get(format!("{follower_url}/v1/leader")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st.state, "follower");
        assert_eq!(st.leader.unwrap().api_url, leader_url);

        // A write through the follower lands in the leader's store only.
        let host = serde_json::json!({"name": "h1", "uri": "test:///", "failureDomain": "r1"});
        let r = auth(c.put(format!("{follower_url}/v1/hosts/h1")))
            .json(&host)
            .send()
            .await
            .unwrap();
        assert!(r.status().is_success(), "{}", r.text().await.unwrap());
        assert!(leader_store.read().await.hosts.contains_key("h1"));
        assert!(follower_store.read().await.hosts.is_empty());

        // Reads through the follower see the leader's data.
        let hosts: Vec<Host> = auth(c.get(format!("{follower_url}/v1/hosts")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(hosts.len(), 1);

        // Status codes and bodies come back verbatim.
        let r = auth(c.get(format!("{follower_url}/v1/hosts/nope")))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::NOT_FOUND);
        assert_eq!(r.json::<ApiError>().await.unwrap().error, "host not found");

        // Auth is checked before forwarding.
        let r = c
            .get(format!("{follower_url}/v1/hosts"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED);

        // A request that was already forwarded is not bounced again.
        let r = auth(c.get(format!("{follower_url}/v1/hosts")))
            .header(FORWARDED_BY.as_str(), "other")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);

        // No leader known: 503 with Retry-After.
        election.write().await.start_election();
        let r = auth(c.get(format!("{follower_url}/v1/hosts")))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(r.headers().get(header::RETRY_AFTER).unwrap(), "2");

        // Once this box leads it answers from its own store.
        election.write().await.become_leader();
        let hosts: Vec<Host> = auth(c.get(format!("{follower_url}/v1/hosts")))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(hosts.is_empty());
    }

    #[tokio::test]
    async fn rotation_overlaps_until_every_peer_took_the_new_token() {
        use crate::token::{Distributor, Seen};
        let dir = tempfile::tempdir().unwrap();
        let shared = || {
            Arc::new(Tokens::in_memory(TokenSet {
                current: "secret".into(),
                previous: None,
            }))
        };

        // Follower first, so the leader's peer table can name it.
        let f_tokens = shared();
        let follower_url = spawn_with(
            Leadership::standalone("follower", "http://unused"),
            Store::open(dir.path().join("f.json")).unwrap(),
            f_tokens.clone(),
        )
        .await;

        let me = Uuid::new_v4();
        let election = Arc::new(RwLock::new(ElectionStateMachine::new(
            me,
            Duration::from_secs(10),
            Duration::from_secs(5),
        )));
        election.write().await.activate();
        election.write().await.become_leader();
        let peers = Arc::new(RwLock::new(PeerTable::new()));
        peers.write().await.insert(PeerInfo::new(
            Uuid::new_v4(),
            "follower".into(),
            follower_url.clone(),
            1.0,
        ));
        let leadership = Leadership::for_test(
            LeaderRef {
                node_id: Some(me),
                hostname: "leader".into(),
                api_url: "http://unused".into(),
            },
            election,
            peers,
        );
        let l_tokens = shared();
        let leader_url = spawn_with(
            leadership.clone(),
            Store::open(dir.path().join("l.json")).unwrap(),
            l_tokens.clone(),
        )
        .await;

        let c = reqwest::Client::new();
        let get = |url: &str, tok: &str| c.get(format!("{url}/v1/token")).bearer_auth(tok).send();

        // Rotate on the leader: new token returned once, old still accepted there.
        let r = c
            .post(format!("{leader_url}/v1/token/rotate"))
            .bearer_auth("secret")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let rotated: TokenRotated = r.json().await.unwrap();
        assert_eq!(rotated.previous, crate::token::fingerprint("secret"));
        assert!(
            get(&leader_url, "secret")
                .await
                .unwrap()
                .status()
                .is_success()
        );
        assert!(
            get(&leader_url, &rotated.token)
                .await
                .unwrap()
                .status()
                .is_success()
        );
        // ...but the follower has not heard yet.
        assert_eq!(
            get(&follower_url, &rotated.token).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        // A second rotation while this one is out is refused.
        let r = c
            .post(format!("{leader_url}/v1/token/rotate"))
            .bearer_auth(&rotated.token)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CONFLICT);

        // Sweep 1: the follower rejects the new token, so the pair is pushed with the old one.
        let d = Distributor {
            tokens: l_tokens.clone(),
            leadership,
            http: reqwest::Client::new(),
        };
        let seen = d.sweep().await;
        assert_eq!(seen[&follower_url], Seen::Installing);
        assert!(
            f_tokens.accepts("secret").await && f_tokens.accepts(&rotated.token).await,
            "overlap on the follower"
        );
        assert!(
            l_tokens.rotating().await,
            "not retired until the follower is confirmed"
        );
        let st: TokenStatus = get(&leader_url, "secret")
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(
            (st.rotating, st.nodes[0].state.as_str()),
            (true, "installing")
        );

        // Sweep 2: confirmed with the new token on the follower -> previous retired everywhere.
        let seen = d.sweep().await;
        assert_eq!(seen[&follower_url], Seen::Current { overlap: true });
        assert!(!l_tokens.rotating().await);
        assert!(!f_tokens.rotating().await);
        assert_eq!(
            get(&follower_url, "secret").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            get(&leader_url, "secret").await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert!(
            get(&follower_url, &rotated.token)
                .await
                .unwrap()
                .status()
                .is_success()
        );

        // Steady state: a peer still holding a retired token gets tidied.
        f_tokens
            .install(TokenSet {
                current: rotated.token.clone(),
                previous: Some("stray".into()),
            })
            .await
            .unwrap();
        let seen = d.sweep().await;
        assert_eq!(seen[&follower_url], Seen::Current { overlap: true });
        assert!(!f_tokens.rotating().await);
        assert_eq!(
            d.sweep().await[&follower_url],
            Seen::Current { overlap: false }
        );

        // A peer that missed the rotation entirely is reported, not fixed.
        f_tokens
            .install(TokenSet {
                current: "else".into(),
                previous: None,
            })
            .await
            .unwrap();
        assert_eq!(d.sweep().await[&follower_url], Seen::Stale);
        let st: TokenStatus = get(&leader_url, &rotated.token)
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(st.nodes[0].state, "stale");
    }

    /// `DELETE ?keep_disks=true` records the wish on the VM, combines with
    /// `force` for a protected VM, says where the disks stay, and a plain
    /// repeat (capx replays deletes) never turns it off again.
    #[tokio::test]
    async fn a_delete_can_keep_the_disks() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path().join("s.json")).unwrap();
        let url = spawn(
            Leadership::standalone("box", "http://box:23443"),
            store.clone(),
        )
        .await;
        let id = Uuid::new_v4();
        let del = |q: &'static str| {
            let url = format!("{url}/v1/vms/{id}{q}");
            async move {
                let r = reqwest::Client::new()
                    .delete(url)
                    .bearer_auth("secret")
                    .send()
                    .await
                    .unwrap();
                (r.status(), r.json::<serde_json::Value>().await.unwrap())
            }
        };
        let spec = serde_json::json!({"name": "db1", "vcpus": 1, "memoryMib": 512, "diskGib": 8,
            "image": "debian-13", "labels": {PROTECTED_LABEL: "true"}});
        let r = reqwest::Client::new()
            .put(format!("{url}/v1/vms/{id}"))
            .bearer_auth("secret")
            .json(&spec)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::CREATED);
        let v: serde_json::Value = r.json().await.unwrap();
        assert!(v.get("keepDisks").is_none(), "absent unless set: {v}");
        store
            .update(|s| s.vms.get_mut(&id).unwrap().host = Some("a".into()))
            .await
            .unwrap();

        let (st, _) = del("?keep_disks=true").await;
        assert_eq!(st, StatusCode::CONFLICT, "protected still needs force");
        let (st, v) = del("?force=true&keep_disks=true").await;
        assert_eq!(st, StatusCode::ACCEPTED);
        assert_eq!(
            (v["phase"].as_str(), v["keepDisks"].as_bool()),
            (Some("Deleting"), Some(true))
        );
        let note = format!("keeping its disks on a under the name db1-kept-{id}");
        assert_eq!(v["message"].as_str(), Some(note.as_str()));
        let (_, v) = del("?force=true").await;
        assert_eq!(v["keepDisks"], true, "a plain repeat keeps it on");
        assert!(store.read().await.vms[&id].keep_disks);
    }
}
