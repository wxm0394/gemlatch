use std::fs;
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use gemlatch::local_request::VerifiedLocalRequest;
use subtle::ConstantTimeEq;
use tempfile::NamedTempFile;

use super::{AppResult, KEY_LENGTH};

// Intentionally no Debug/Display: neither the key nor the private URL is logged.
pub(super) struct SecretKey(pub(super) [u8; KEY_LENGTH]);

impl SecretKey {
    pub(super) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).expect("canonical base64 key")
    }

    fn parse(text: &str) -> AppResult<Self> {
        let text = text.trim_end_matches(['\r', '\n']);
        let invalid = || {
            io::Error::other(
                "key file must contain a canonical 43-character URL-safe base64 256-bit key",
            )
        };
        if text.len() != KEY_LENGTH {
            return Err(invalid().into());
        }
        let bytes = URL_SAFE_NO_PAD.decode(text).map_err(|_| invalid())?;
        if bytes.len() != 32 || URL_SAFE_NO_PAD.encode(&bytes) != text {
            return Err(invalid().into());
        }
        Ok(Self(text.as_bytes().try_into().map_err(|_| invalid())?))
    }

    fn generate() -> Self {
        // rand's thread-local generator is a CSPRNG seeded from the OS.
        let mut random = [0u8; 32];
        rand::fill(&mut random);
        let encoded = URL_SAFE_NO_PAD.encode(random);
        Self(
            encoded
                .as_bytes()
                .try_into()
                .expect("32 bytes encode to 43 characters"),
        )
    }

    pub(super) fn matches(&self, candidate: &str) -> bool {
        // Always compare 43 bytes, with no early exit on a mismatching prefix.
        let mut received = [0u8; KEY_LENGTH];
        for (index, byte) in received.iter_mut().enumerate() {
            *byte = candidate.as_bytes().get(index).copied().unwrap_or(0);
        }
        let equal = received.ct_eq(&self.0);
        let same_length = (candidate.len() as u64).ct_eq(&(KEY_LENGTH as u64));
        bool::from(equal & same_length)
    }
}

pub(super) fn load_key(path: &Path, rotate: bool) -> AppResult<SecretKey> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if !metadata.file_type().is_file() {
                return Err(io::Error::other(
                    "key file must be a regular file, not a symlink or directory",
                )
                .into());
            }
            if !rotate {
                return SecretKey::parse(&fs::read_to_string(path)?);
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    let key = SecretKey::generate();
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    temporary.write_all(&key.0)?;
    temporary.write_all(b"\n")?;
    temporary.as_file().sync_all()?;
    if rotate {
        temporary.persist(path).map_err(|error| error.error)?;
    } else if let Err(error) = temporary.persist_noclobber(path) {
        if error.error.kind() == io::ErrorKind::AlreadyExists {
            // A concurrently starting instance won creation. Reuse its key.
            return load_key(path, false);
        }
        return Err(error.error.into());
    }
    Ok(key)
}

#[derive(Clone)]
pub(super) struct McpAuthState {
    pub(super) key: Arc<SecretKey>,
    pub(super) max_body_bytes: usize,
}

async fn authenticate_mcp_with_limit(
    key: &SecretKey,
    max_body_bytes: usize,
    mut request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    let candidate = request.uri().path().strip_prefix("/mcp/").unwrap_or("");
    if !key.matches(candidate) {
        return Err(StatusCode::NOT_FOUND);
    }
    if let Some(version) = request.headers().get("mcp-protocol-version")
        && !matches!(version.to_str(), Ok("2025-11-25" | "2025-03-26"))
    {
        return Err(StatusCode::BAD_REQUEST);
    }
    let verified_local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback())
        && local_headers(request.headers());
    if verified_local {
        request.extensions_mut().insert(VerifiedLocalRequest);
    }
    if matches!(
        *request.method(),
        axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH
    ) {
        if let Some(content_length) = request
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.trim().parse::<usize>().ok())
            && content_length > max_body_bytes
        {
            return Err(StatusCode::PAYLOAD_TOO_LARGE);
        }
        let (parts, body) = request.into_parts();
        let bytes = axum::body::to_bytes(body, max_body_bytes)
            .await
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        let request = Request::from_parts(parts, axum::body::Body::from(bytes));
        return Ok(next.run(request).await);
    }
    Ok(next.run(request).await)
}

pub(super) async fn authenticate_mcp(
    State(auth): State<McpAuthState>,
    request: Request,
    next: Next,
) -> Result<Response, StatusCode> {
    authenticate_mcp_with_limit(&auth.key, auth.max_body_bytes, request, next).await
}

pub(super) fn local_headers(headers: &HeaderMap) -> bool {
    gemlatch::local_request::local_headers(headers)
}

pub(super) async fn local_only(request: Request, next: Next) -> Result<Response, StatusCode> {
    let peer_is_local = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ConnectInfo(peer)| peer.ip().is_loopback());
    if !peer_is_local || !local_headers(request.headers()) {
        return Err(StatusCode::FORBIDDEN);
    }
    Ok(next.run(request).await)
}
