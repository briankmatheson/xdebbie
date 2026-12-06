// SPDX-License-Identifier: GPL-3.0-or-later
//! The shared state in Postgres (on eyrie, CloudNativePG, as step-ca's).
//! The usual libpq variables say where: `PGHOST`, `PGPORT` (default 5432),
//! `PGUSER`, `PGPASSWORD`, `PGDATABASE`, and `PGSSLROOTCERT`, the CA the
//! server's certificate must chain to. TLS is required, and the server's
//! name is checked.
//!
//! Three small tables, made at the first connection:
//! - `zones`: each zone's content and serial. The serial moves in the same
//!   statement that stores new content, so replicas agree on it.
//! - `challenges`: the DNS-01 TXT records (challenges.rs keeps the rules).
//! - `seen`: the MACs of updates already done.

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject;
use rustls::{ClientConfig, RootCertStore};
use tokio::sync::{Mutex, MutexGuard};
use tokio_postgres::config::SslMode;
use tokio_postgres::{Client, Config, GenericClient, Row};
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::challenges::{Challenges, Change, KEEP};
use crate::keys::FUDGE;

const SCHEMA: &str = "BEGIN;
SELECT pg_advisory_xact_lock(7243);
CREATE TABLE IF NOT EXISTS zones (origin text PRIMARY KEY,
    content text NOT NULL, serial bigint NOT NULL);
CREATE TABLE IF NOT EXISTS challenges (origin text NOT NULL, owner text NOT NULL,
    value text NOT NULL, added bigint NOT NULL, PRIMARY KEY (origin, owner, value));
CREATE TABLE IF NOT EXISTS seen (mac bytea PRIMARY KEY, at bigint NOT NULL);
COMMIT;";

/// New content gets a new serial: the time, or one more than before.
const BUMP: &str = "INSERT INTO zones (origin, content, serial) VALUES ($1, $2, $3)
ON CONFLICT (origin) DO UPDATE
    SET content = excluded.content, serial = greatest(excluded.serial, zones.serial + 1)
    WHERE zones.content <> excluded.content
RETURNING serial";

const ALL_CHALLENGES: &str = "SELECT origin, owner, value, added FROM challenges";

pub struct Pg {
    config: Config,
    tls: MakeRustlsConnect,
    client: Mutex<Option<Client>>,
}

fn env(key: &str) -> Result<String> {
    std::env::var(key).with_context(|| format!("{key} is not set"))
}

/// TLS that trusts only the CA in `ca_path`.
fn tls(ca_path: &str) -> Result<MakeRustlsConnect> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_file_iter(ca_path).context("PGSSLROOTCERT")? {
        roots.add(cert.context("PGSSLROOTCERT")?)?;
    }
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

impl Pg {
    /// From the environment; None when `PGHOST` is unset (then: memory).
    pub fn from_env() -> Result<Option<Pg>> {
        let Ok(host) = std::env::var("PGHOST") else {
            return Ok(None);
        };
        let port = std::env::var("PGPORT").unwrap_or_else(|_| "5432".into());
        let mut config = Config::new();
        config
            .host(&host)
            .port(port.parse().context("PGPORT")?)
            .user(env("PGUSER")?)
            .password(env("PGPASSWORD")?)
            .dbname(env("PGDATABASE")?)
            .ssl_mode(SslMode::Require)
            .connect_timeout(Duration::from_secs(5));
        let tls = tls(&env("PGSSLROOTCERT")?)?;
        let client = Mutex::new(None);
        Ok(Some(Pg {
            config,
            tls,
            client,
        }))
    }

    async fn connect(&self) -> Result<Client> {
        let (client, connection) = self.config.connect(self.tls.clone()).await?;
        tokio::spawn(async move {
            if let Err(e) = connection.await {
                eprintln!("postgres: {e}");
            }
        });
        client.batch_execute(SCHEMA).await?;
        Ok(client)
    }

    /// The connection, made again if it was lost.
    async fn client(&self) -> Result<MutexGuard<'_, Option<Client>>> {
        let mut guard = self.client.lock().await;
        if guard.as_ref().is_none_or(Client::is_closed) {
            *guard = Some(self.connect().await.context("postgres")?);
        }
        Ok(guard)
    }
}

fn connected<'a>(guard: &'a mut MutexGuard<'_, Option<Client>>) -> Result<&'a mut Client> {
    guard.as_mut().context("postgres: not connected")
}

fn row_of(row: &Row) -> (String, String, String, u32) {
    let added: i64 = row.get(3);
    let added = u32::try_from(added).unwrap_or(0);
    (row.get(0), row.get(1), row.get(2), added)
}

async fn read_challenges(client: &impl GenericClient) -> Result<Challenges> {
    let rows = client.query(ALL_CHALLENGES, &[]).await?;
    Ok(Challenges::from_rows(rows.iter().map(row_of)))
}

impl Pg {
    pub async fn serial(&self, origin: &str, content: &str, now: u32) -> Result<u32> {
        let mut guard = self.client().await?;
        let client = connected(&mut guard)?;
        let moved = client
            .query_opt(BUMP, &[&origin, &content, &i64::from(now)])
            .await?;
        let row = match moved {
            Some(row) => row,
            None => {
                let same = "SELECT serial FROM zones WHERE origin = $1";
                client.query_one(same, &[&origin]).await?
            }
        };
        Ok(u32::try_from(row.get::<_, i64>(0))?)
    }

    pub async fn challenges(&self, now: u32) -> Result<Challenges> {
        let mut guard = self.client().await?;
        let client = connected(&mut guard)?;
        let too_old = i64::from(now) - i64::from(KEEP);
        let expire = "DELETE FROM challenges WHERE added <= $1";
        client.execute(expire, &[&too_old]).await?;
        read_challenges(client).await
    }

    /// Every change or none: the rules run on the table, locked, as it is.
    pub async fn apply(&self, changes: &[Change], now: u32) -> Result<bool> {
        let mut guard = self.client().await?;
        let tx = connected(&mut guard)?.transaction().await?;
        tx.batch_execute("LOCK TABLE challenges IN EXCLUSIVE MODE")
            .await?;
        let mut challenges = read_challenges(&tx).await?;
        if !challenges.apply_all(changes, now) {
            return Ok(false);
        }
        tx.execute("DELETE FROM challenges", &[]).await?;
        let insert = "INSERT INTO challenges VALUES ($1, $2, $3, $4)";
        for (origin, owner, value, added) in challenges.rows() {
            let added = i64::from(added);
            tx.execute(insert, &[&origin, &owner, &value, &added])
                .await?;
        }
        tx.commit().await?;
        Ok(true)
    }

    /// True the first time a MAC is seen; forgets MACs too old to pass.
    pub async fn first(&self, mac: &[u8], now: u32) -> Result<bool> {
        let mut guard = self.client().await?;
        let client = connected(&mut guard)?;
        let too_old = i64::from(now) - 2 * i64::from(FUDGE);
        client
            .execute("DELETE FROM seen WHERE at < $1", &[&too_old])
            .await?;
        let insert = "INSERT INTO seen VALUES ($1, $2) ON CONFLICT DO NOTHING";
        let added = client.execute(insert, &[&mac, &i64::from(now)]).await?;
        Ok(added == 1)
    }
}
