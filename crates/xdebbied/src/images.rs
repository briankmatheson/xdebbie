// SPDX-License-Identifier: GPL-3.0-or-later
//! Base images come from the leader.
//!
//! A box asked to make a VM from an image it lacks downloads it from the
//! leader (`GET /v1/agent/image/NAME`) and keeps it where its other base
//! images are. So an image is imported once, on the leader.

use std::{
    io::SeekFrom,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result, bail};
use axum::{
    body::Body,
    http::header::CONTENT_LENGTH,
    response::{IntoResponse, Response},
};
use futures::{Stream, StreamExt};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};

use crate::{leader::Leadership, token::Tokens};

/// `raw` or `qcow2`.
const FORMAT: &str = "x-xdebbie-image-format";

/// Set once at start; unset in tests and `--mesh-only`, where nothing is
/// downloaded.
pub static PULLER: OnceLock<Puller> = OnceLock::new();

pub struct Puller {
    pub leadership: Leadership,
    pub http: reqwest::Client,
    pub tokens: Option<Arc<Tokens>>,
    /// Where downloads wait until they are whole.
    pub dir: PathBuf,
}

/// The name as `base-NAME` and `NAME.qcow2` use it. It ends up in paths and
/// LVM commands, on both boxes.
pub fn name(image: &str) -> Result<&str> {
    let n = image.strip_prefix("base-").unwrap_or(image);
    let ok = |c: char| c.is_ascii_alphanumeric() || "+_.-".contains(c);
    if n.is_empty() || n.len() > 100 || n.starts_with(['-', '.']) || !n.chars().all(ok) {
        bail!("{image:?} is not an image name");
    }
    Ok(n)
}

/// The image at `path` (a file or a block device) as a response.
pub async fn send(path: &str, format: &str) -> Result<Response> {
    let mut f = tokio::fs::File::open(path)
        .await
        .with_context(|| path.to_string())?;
    let bytes = f.seek(SeekFrom::End(0)).await?;
    f.rewind().await?;
    let body = tokio_util::io::ReaderStream::with_capacity(f.take(bytes), 1 << 20);
    let head = [
        (CONTENT_LENGTH.as_str(), bytes.to_string()),
        (FORMAT, format.to_string()),
    ];
    Ok((head, Body::from_stream(body)).into_response())
}

impl Puller {
    /// Download `image` from the leader. The file goes when it is dropped.
    pub async fn fetch(&self, image: &str) -> Result<(tempfile::NamedTempFile, String)> {
        let image = name(image)?;
        if self.leadership.is_leader().await {
            bail!("this box leads, and the leader's images are the ones the others copy");
        }
        let leader = self.leadership.leader().await.context("no leader now")?;
        tracing::info!(%image, leader = %leader.hostname, "downloading the base image");
        let token = match &self.tokens {
            Some(t) => Some(t.get().await.current),
            None => None,
        };
        fetch_from(&self.http, &leader.api_url, token, image, &self.dir)
            .await
            .with_context(|| format!("downloading image {image} from {}", leader.hostname))
    }
}

async fn fetch_from(
    http: &reqwest::Client,
    url: &str,
    token: Option<String>,
    image: &str,
    dir: &Path,
) -> Result<(tempfile::NamedTempFile, String)> {
    let mut r = http.get(format!(
        "{}/v1/agent/image/{image}",
        url.trim_end_matches('/')
    ));
    if let Some(t) = token {
        r = r.bearer_auth(t);
    }
    let r = r.send().await?;
    let status = r.status();
    if !status.is_success() {
        bail!("{status}: {}", r.text().await.unwrap_or_default().trim());
    }
    let format = r
        .headers()
        .get(FORMAT)
        .and_then(|v| v.to_str().ok())
        .filter(|f| ["raw", "qcow2"].contains(f))
        .context("the reply names no image format")?
        .to_string();
    let bytes = r.content_length().context("the reply has no length")?;
    let tmp = tempfile::Builder::new()
        .prefix("image-")
        .tempfile_in(dir)
        .with_context(|| dir.display().to_string())?;
    let out = tokio::fs::File::from_std(tmp.reopen()?);
    let got = write_sparse(out, r.bytes_stream()).await?;
    if got != bytes {
        bail!("got {got} of {bytes} bytes");
    }
    Ok((tmp, format))
}

/// Write `body`, leaving holes where it is zero. Returns its length.
async fn write_sparse(
    mut out: tokio::fs::File,
    body: impl Stream<Item = reqwest::Result<bytes::Bytes>>,
) -> Result<u64> {
    let mut body = std::pin::pin!(body);
    let mut n = 0u64;
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if chunk.iter().all(|b| *b == 0) {
            out.seek(SeekFrom::Current(chunk.len() as i64)).await?;
        } else {
            out.write_all(&chunk).await?;
        }
        n += chunk.len() as u64;
    }
    out.flush().await?;
    out.set_len(n).await?;
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_that_could_leave_the_pool_are_refused() {
        assert_eq!(name("base-debian-13").unwrap(), "debian-13");
        assert_eq!(
            name("debian-13-k8s-v1.37.3").unwrap(),
            "debian-13-k8s-v1.37.3"
        );
        for bad in ["", "base-", "..", "../x", "a/b", "-f", "a b", "a;b"] {
            assert!(name(bad).is_err(), "{bad:?}");
        }
    }

    #[tokio::test]
    async fn an_image_arrives_whole_or_not_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut image = vec![0u8; 5 << 20];
        image[..4].copy_from_slice(b"boot");
        image[3 << 20] = 7;
        let src = dir.path().join("src.raw");
        std::fs::write(&src, &image).unwrap();
        let src = src.to_str().unwrap().to_string();
        let app = axum::Router::new().route(
            "/v1/agent/image/{name}",
            axum::routing::get(
                move |axum::extract::Path(n): axum::extract::Path<String>| async move {
                    match n.as_str() {
                        "debian-13" => send(&src, "raw").await.unwrap(),
                        _ => axum::http::StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await });

        let http = reqwest::Client::new();
        let (f, format) = fetch_from(&http, &url, None, "debian-13", dir.path())
            .await
            .unwrap();
        assert_eq!(format, "raw");
        assert!(std::fs::read(f.path()).unwrap() == image);
        drop(f);
        assert!(
            fetch_from(&http, &url, None, "missing", dir.path())
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            1,
            "no leftovers"
        );
    }
}
