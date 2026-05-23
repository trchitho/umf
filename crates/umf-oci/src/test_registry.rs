//! In-process OCI distribution v2 server for test fixtures.
//!
//! Replaces the `registry:2` container the round-trip tests used to
//! boot via podman with an HTTP server that runs inside the test
//! binary. Storage is in-memory — blobs and tag maps live in
//! `BTreeMap`s — so the server is fast, deterministic, and leaves no
//! state behind when the test finishes.
//!
//! ## Scope
//!
//! Implements the minimal subset of [OCI distribution spec v2][spec]
//! the workspace's pull + push path exercises:
//!
//! - `GET /v2/` → 200 (root readiness check).
//! - `HEAD/GET /v2/<name>/manifests/<ref>` → manifest fetch + headers.
//! - `PUT /v2/<name>/manifests/<ref>` → publish manifest.
//! - `HEAD/GET /v2/<name>/blobs/<digest>` → blob fetch.
//! - `POST /v2/<name>/blobs/uploads/` → start upload (returns
//!   `Location: /v2/<name>/blobs/uploads/<uuid>`).
//! - `PATCH /v2/<name>/blobs/uploads/<uuid>` → append chunk.
//! - `PUT /v2/<name>/blobs/uploads/<uuid>?digest=<sha256:hex>` →
//!   finalise upload, validate the digest.
//!
//! Not implemented (deliberately — not exercised by our tests):
//!
//! - Auth (`/v2/` is unconditionally open).
//! - Cross-repo blob mounts.
//! - Catalog / tag-list endpoints.
//! - Range-resume uploads.
//!
//! ## Usage
//!
//! ```no_run
//! # async fn run() -> Result<(), Box<dyn std::error::Error>> {
//! use umf_oci::test_registry::TestRegistry;
//!
//! let registry = TestRegistry::start().await?;
//! let endpoint = registry.endpoint();  // e.g. "127.0.0.1:32812"
//! // ... push/pull against `http://{endpoint}/v2/...` ...
//! registry.shutdown().await;
//! # Ok(())
//! # }
//! ```
//!
//! [spec]: https://github.com/opencontainers/distribution-spec/blob/main/spec.md

// `Response::builder().body(...)` returns Result but the error path is
// unreachable for the inputs the response handlers construct (status
// codes + well-formed header values from string literals). The lint
// policy treats `.expect` as a warn-to-deny in production code, but
// this module is test infrastructure (gated on the `test-server`
// feature, used only by round-trip integration tests) and the
// expect-on-infallible-builder shape is the idiomatic axum response.
#![allow(clippy::expect_used)]

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::Response;
use axum::routing::{any, get};
use bytes::Bytes;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, oneshot};
use tracing::debug;

/// Handle to a running in-process OCI distribution v2 server.
///
/// Dropping the handle without calling [`Self::shutdown`] keeps the
/// server alive until the tokio runtime that owns the task is dropped
/// — fine for `#[tokio::test]`s where the runtime is per-test.
pub struct TestRegistry {
    endpoint: String,
    shutdown_tx: Option<oneshot::Sender<()>>,
    handle: Option<tokio::task::JoinHandle<()>>,
}

impl TestRegistry {
    /// Bind to a random localhost port and spawn the server in the
    /// background. The future resolves once the listener is ready to
    /// accept connections.
    ///
    /// # Errors
    /// Filesystem / socket errors during listener bind.
    pub async fn start() -> std::io::Result<Self> {
        let state = Arc::new(Mutex::new(RegistryState::default()));
        let app = router(state);

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let local_addr = listener.local_addr()?;
        let endpoint = format!("{}:{}", local_addr.ip(), local_addr.port());

        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        debug!(%endpoint, "in-process OCI test registry listening");
        Ok(Self {
            endpoint,
            shutdown_tx: Some(shutdown_tx),
            handle: Some(handle),
        })
    }

    /// Endpoint string in `host:port` form. Construct URLs as
    /// `http://{endpoint}/v2/...`.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Send the shutdown signal and wait for the server task to exit.
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for TestRegistry {
    fn drop(&mut self) {
        // Best-effort shutdown on drop — the join handle outlives this
        // when the caller didn't explicitly await `shutdown()`; tokio
        // cleans up when the runtime ends.
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

// ── State + routing ─────────────────────────────────────────────────────────

/// In-memory state. Blobs are keyed by their full
/// `sha256:<hex>` digest; tags map `(repo, reference)` → manifest
/// digest (the manifest itself is stored as a blob under that
/// digest). Uploads are keyed by the UUID we hand back via
/// `Location`.
#[derive(Debug, Default)]
struct RegistryState {
    blobs: BTreeMap<String, Bytes>,
    /// `(repo, reference)` → manifest digest. Reference is either a
    /// tag (`latest`) or a digest (`sha256:...`).
    tags: BTreeMap<(String, String), String>,
    /// Pending uploads. UUID → accumulated bytes.
    uploads: BTreeMap<String, Vec<u8>>,
}

type Shared = Arc<Mutex<RegistryState>>;

fn router(state: Shared) -> Router {
    Router::new()
        .route("/v2/", get(v2_root))
        .route("/v2", get(v2_root))
        // Catch-all on `/v2/*` so we can use a single dispatch function
        // that parses the trailing path. The OCI distribution endpoints
        // overlap in shape (`manifests/<ref>`, `blobs/<digest>`,
        // `blobs/uploads/<uuid>`) and axum's path-parameter matching
        // is fine for that.
        .route("/v2/{*tail}", any(dispatch))
        .with_state(state)
}

async fn v2_root() -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header("Docker-Distribution-API-Version", "registry/2.0")
        .body(Body::empty())
        .expect("response builder")
}

#[derive(Debug, Deserialize)]
struct PutBlobQuery {
    digest: Option<String>,
}

async fn dispatch(
    State(state): State<Shared>,
    method: Method,
    AxumPath(tail): AxumPath<String>,
    Query(query): Query<PutBlobQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    debug!(?method, %tail, body_len = body.len(), "test_registry: dispatch");
    let segments: Vec<&str> = tail.split('/').collect();
    // Repository name in distribution-spec is the path components up
    // to a known terminator (`manifests`, `blobs`). Find the
    // terminator index; everything before is the repo.
    let term_idx = segments
        .iter()
        .position(|s| *s == "manifests" || *s == "blobs");
    let Some(term_idx) = term_idx else {
        debug!("test_registry: no terminator, 404");
        return not_found();
    };
    let repo = segments[..term_idx].join("/");
    let rest = &segments[term_idx..];
    debug!(repo = %repo, ?rest, "test_registry: matched");

    match (method, rest) {
        // ── Manifests ───────────────────────────────────────────────
        (Method::HEAD, ["manifests", reference]) => head_manifest(state, &repo, reference).await,
        (Method::GET, ["manifests", reference]) => get_manifest(state, &repo, reference).await,
        (Method::PUT, ["manifests", reference]) => {
            put_manifest(state, &repo, reference, &headers, body).await
        }

        // ── Blobs ────────────────────────────────────────────────────
        (Method::HEAD, ["blobs", digest]) => head_blob(state, digest).await,
        (Method::GET, ["blobs", digest]) => get_blob(state, digest).await,

        // ── Uploads ──────────────────────────────────────────────────
        (Method::POST, ["blobs", "uploads"]) | (Method::POST, ["blobs", "uploads", ""]) => {
            start_upload(state, &repo).await
        }
        (Method::PATCH, ["blobs", "uploads", uuid]) => append_chunk(state, &repo, uuid, body).await,
        (Method::PUT, ["blobs", "uploads", uuid]) => {
            finalise_upload(state, &repo, uuid, query.digest.as_deref(), body).await
        }

        _ => not_found(),
    }
}

// ── Manifest endpoints ──────────────────────────────────────────────────────

async fn head_manifest(state: Shared, repo: &str, reference: &str) -> Response {
    let s = state.lock().await;
    let Some(digest) = s
        .tags
        .get(&(repo.to_string(), reference.to_string()))
        .cloned()
        .or_else(|| {
            reference
                .starts_with("sha256:")
                .then(|| reference.to_string())
        })
    else {
        return not_found();
    };
    let Some(bytes) = s.blobs.get(&digest).cloned() else {
        return not_found();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, manifest_content_type(&bytes))
        .header(header::CONTENT_LENGTH, bytes.len())
        .header("Docker-Content-Digest", digest)
        .body(Body::empty())
        .expect("response builder")
}

async fn get_manifest(state: Shared, repo: &str, reference: &str) -> Response {
    let s = state.lock().await;
    let Some(digest) = s
        .tags
        .get(&(repo.to_string(), reference.to_string()))
        .cloned()
        .or_else(|| {
            reference
                .starts_with("sha256:")
                .then(|| reference.to_string())
        })
    else {
        return not_found();
    };
    let Some(bytes) = s.blobs.get(&digest).cloned() else {
        return not_found();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, manifest_content_type(&bytes))
        .header(header::CONTENT_LENGTH, bytes.len())
        .header("Docker-Content-Digest", digest)
        .body(Body::from(bytes))
        .expect("response builder")
}

async fn put_manifest(
    state: Shared,
    repo: &str,
    reference: &str,
    headers: &HeaderMap,
    body: Bytes,
) -> Response {
    let digest = compute_digest(&body);
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/vnd.oci.image.manifest.v1+json")
        .to_string();
    let mut s = state.lock().await;
    s.blobs.insert(digest.clone(), body);
    s.tags
        .insert((repo.to_string(), reference.to_string()), digest.clone());
    drop(s);
    let location = format!("/v2/{repo}/manifests/{reference}");
    Response::builder()
        .status(StatusCode::CREATED)
        .header(header::LOCATION, location)
        .header(header::CONTENT_TYPE, content_type)
        .header("Docker-Content-Digest", digest)
        .body(Body::empty())
        .expect("response builder")
}

fn manifest_content_type(bytes: &[u8]) -> &'static str {
    // Sniff the JSON for the `mediaType` field. Falls back to the OCI
    // image-manifest media type when nothing is recognised — the
    // pull client doesn't strictly require it but it's the polite
    // default.
    if let Ok(s) = std::str::from_utf8(bytes)
        && s.contains("application/vnd.oci.image.index.v1+json")
    {
        return "application/vnd.oci.image.index.v1+json";
    }
    "application/vnd.oci.image.manifest.v1+json"
}

// ── Blob endpoints ──────────────────────────────────────────────────────────

async fn head_blob(state: Shared, digest: &str) -> Response {
    let s = state.lock().await;
    let Some(bytes) = s.blobs.get(digest) else {
        return not_found();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, bytes.len())
        .header("Docker-Content-Digest", digest)
        .body(Body::empty())
        .expect("response builder")
}

async fn get_blob(state: Shared, digest: &str) -> Response {
    let s = state.lock().await;
    let Some(bytes) = s.blobs.get(digest).cloned() else {
        return not_found();
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, bytes.len())
        .header("Docker-Content-Digest", digest)
        .body(Body::from(bytes))
        .expect("response builder")
}

// ── Upload endpoints ────────────────────────────────────────────────────────

async fn start_upload(state: Shared, repo: &str) -> Response {
    let uuid = uuid::Uuid::new_v4().to_string();
    {
        let mut s = state.lock().await;
        s.uploads.insert(uuid.clone(), Vec::new());
    }
    let location = format!("/v2/{repo}/blobs/uploads/{uuid}");
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header(header::LOCATION, location)
        .header(
            "Docker-Upload-UUID",
            HeaderValue::from_str(&uuid).expect("uuid"),
        )
        .header("Range", "0-0")
        .body(Body::empty())
        .expect("response builder")
}

async fn append_chunk(state: Shared, repo: &str, uuid: &str, body: Bytes) -> Response {
    let mut s = state.lock().await;
    let Some(buf) = s.uploads.get_mut(uuid) else {
        return not_found();
    };
    buf.extend_from_slice(&body);
    let range = format!("0-{}", buf.len().saturating_sub(1));
    // The distribution spec requires PATCH to return a Location header
    // pointing at the upload session URL so the client knows where to
    // send the next chunk (or the final PUT).
    let location = format!("/v2/{repo}/blobs/uploads/{uuid}");
    Response::builder()
        .status(StatusCode::ACCEPTED)
        .header(header::LOCATION, location)
        .header("Range", range)
        .header("Docker-Upload-UUID", uuid)
        .body(Body::empty())
        .expect("response builder")
}

async fn finalise_upload(
    state: Shared,
    repo: &str,
    uuid: &str,
    digest_query: Option<&str>,
    body: Bytes,
) -> Response {
    let Some(expected_digest) = digest_query else {
        return bad_request("missing digest query param");
    };
    let mut s = state.lock().await;
    let mut buf = match s.uploads.remove(uuid) {
        Some(buf) => buf,
        None => return not_found(),
    };
    if !body.is_empty() {
        buf.extend_from_slice(&body);
    }
    let actual = compute_digest(&buf);
    if actual != expected_digest {
        return bad_request(&format!(
            "digest mismatch: expected {expected_digest}, actual {actual}"
        ));
    }
    s.blobs.insert(actual.clone(), Bytes::from(buf));
    drop(s);
    // Distribution spec: blob upload finalisation must return Location
    // pointing at the blob's pull URL (`/v2/<repo>/blobs/<digest>`).
    let blob_url = format!("/v2/{repo}/blobs/{actual}");
    Response::builder()
        .status(StatusCode::CREATED)
        .header(header::LOCATION, blob_url)
        .header("Docker-Content-Digest", actual)
        .body(Body::empty())
        .expect("response builder")
}

// ── Helpers ─────────────────────────────────────────────────────────────────

fn compute_digest(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("sha256:{}", hex::encode(hasher.finalize()))
}

fn not_found() -> Response {
    Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .expect("response builder")
}

fn bad_request(msg: &str) -> Response {
    Response::builder()
        .status(StatusCode::BAD_REQUEST)
        .body(Body::from(msg.to_string()))
        .expect("response builder")
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn v2_root_responds_with_distribution_header() {
        let registry = TestRegistry::start().await.expect("start");
        let endpoint = registry.endpoint().to_string();
        assert!(endpoint.starts_with("127.0.0.1:"));
        // Hit it with a raw TCP HTTP/1.1 request so we don't pull
        // reqwest into umf-oci just for a sanity check.
        let req = format!("GET /v2/ HTTP/1.1\r\nHost: {endpoint}\r\nConnection: close\r\n\r\n");
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(&endpoint)
            .await
            .expect("tcp connect");
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 200"), "got: {text}");
        // HTTP headers are case-insensitive; axum normalizes to lowercase.
        assert!(
            text.to_lowercase()
                .contains("docker-distribution-api-version: registry/2.0"),
            "got: {text}",
        );
        registry.shutdown().await;
    }

    #[tokio::test]
    async fn post_upload_returns_202_with_location_header() {
        let registry = TestRegistry::start().await.expect("start");
        let endpoint = registry.endpoint().to_string();
        // POST /v2/myrepo/blobs/uploads/ — distribution-spec start-upload.
        let req = format!(
            "POST /v2/myrepo/blobs/uploads/ HTTP/1.1\r\nHost: {endpoint}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(&endpoint)
            .await
            .expect("tcp connect");
        stream.write_all(req.as_bytes()).await.expect("write");
        let mut buf = Vec::new();
        stream.read_to_end(&mut buf).await.expect("read");
        let text = String::from_utf8_lossy(&buf);
        assert!(text.starts_with("HTTP/1.1 202"), "got: {text}");
        assert!(text.to_lowercase().contains("location:"), "got: {text}");
        registry.shutdown().await;
    }

    #[test]
    fn digest_is_sha256_of_payload() {
        let d = compute_digest(b"hello");
        assert_eq!(
            d,
            "sha256:2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }
}
