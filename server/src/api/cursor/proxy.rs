//! Selects local handling or the configured official Cursor upstream.
use std::{sync::Arc, time::Instant};

use axum::{
    body::{Body, Bytes},
    extract::{rejection::BytesRejection, DefaultBodyLimit, Extension, FromRequest},
    http::{header, Request, Response, StatusCode},
    middleware::Next,
    response::IntoResponse,
};
use futures_util::StreamExt;
use parking_lot::Mutex;

use crate::{Error, Result};

const CURSOR_UPSTREAM: &str = "https://api2.cursor.sh";
// Large contexts can include multiple inline screenshots. Match the existing 64 MiB
// backend envelope budget, measured after HTTP decompression rather than on the wire.
const MAX_BUFFERED_BYTES: usize = 64 * 1024 * 1024;
pub const UPSTREAM_URL_HEADER: &str = "x-server-upstream-url";

#[derive(Clone)]
pub struct CursorProxy {
    clients: crate::network::NetworkClients,
    upstream: String,
    pub(super) buffer_limit: usize,
}

pub struct BufferedResponse {
    pub status: axum::http::StatusCode,
    pub headers: axum::http::HeaderMap,
    pub body: Bytes,
}

impl BufferedResponse {
    pub fn into_response(self) -> Response<Body> {
        let body = self.body.clone();
        self.with_body(body)
    }

    pub fn with_body(mut self, body: Bytes) -> Response<Body> {
        self.headers.insert(
            header::CONTENT_LENGTH,
            body.len()
                .to_string()
                .parse()
                .expect("body length is always a valid header value"),
        );
        let mut response = Response::new(Body::from(body));
        *response.status_mut() = self.status;
        *response.headers_mut() = self.headers;
        response
    }
}

impl CursorProxy {
    pub fn cursor(clients: crate::network::NetworkClients) -> Self {
        Self {
            clients,
            upstream: CURSOR_UPSTREAM.into(),
            buffer_limit: MAX_BUFFERED_BYTES,
        }
    }

    /// Points at a fixed upstream so tests never depend on the network. A
    /// developer machine with Cursor takeover running would otherwise answer
    /// `api2.cursor.sh` from its own local backend.
    pub fn testing(clients: crate::network::NetworkClients, upstream: String) -> Self {
        Self {
            upstream,
            ..Self::cursor(clients)
        }
    }

    async fn client(&self) -> Result<reqwest::Client> {
        self.clients.cursor_client().await
    }
}

#[derive(Clone, Copy)]
enum BufferState {
    Reading,
    Streaming,
    RequestTooLarge,
    UpstreamTooLarge,
}

type SharedBufferState = Arc<Mutex<BufferState>>;

fn oversized_request(limit: usize) -> BufferedResponse {
    BufferedResponse {
        status: StatusCode::PAYLOAD_TOO_LARGE,
        headers: axum::http::HeaderMap::new(),
        body: Bytes::from(format!(
            "buffered Cursor request exceeds {limit} decoded bytes"
        )),
    }
}

fn oversized_upstream(limit: usize) -> Error {
    Error::Provider(format!(
        "buffered Cursor upstream response exceeds {limit} decoded bytes"
    ))
}

// Some services read raw bodies rather than using an extractor; some also replace ordinary
// upstream failures with local replies. A size violation must not become a 400 or a local 200.
pub(super) async fn guard_buffered_bodies(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
    next: Next,
) -> Response<Body> {
    let limit = proxy.buffer_limit;
    let (mut parts, body) = request.into_parts();
    let state = Arc::new(Mutex::new(BufferState::Reading));
    parts.extensions.insert(state.clone());
    let reader = state.clone();
    let body = Body::from_stream(async_stream::stream! {
        // The streaming proxy selects passthrough before polling the first chunk.
        let mut remaining = matches!(*reader.lock(), BufferState::Reading).then_some(limit);
        let mut chunks = body.into_data_stream();
        while let Some(chunk) = chunks.next().await {
            if let (Some(left), Ok(data)) = (&mut remaining, &chunk) {
                if data.len() > *left {
                    *reader.lock() = BufferState::RequestTooLarge;
                    yield Err(axum::Error::new("buffered Cursor request exceeds byte limit"));
                    break;
                }
                *left -= data.len();
            }
            yield chunk;
        }
    });
    let response = next.run(Request::from_parts(parts, body)).await;
    let outcome = *state.lock();
    match outcome {
        BufferState::RequestTooLarge => oversized_request(limit).into_response(),
        BufferState::UpstreamTooLarge => oversized_upstream(limit).into_response(),
        _ => response,
    }
}

async fn bounded_bytes(body: Body, limit: usize) -> Result<Bytes, BytesRejection> {
    let mut request = Request::new(body);
    DefaultBodyLimit::max(limit).apply(&mut request);
    Bytes::from_request(request, &()).await
}

pub async fn forward(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    forward_request(&proxy, request, None).await
}

pub(crate) async fn forward_to_service(
    proxy: &CursorProxy,
    request: Request<Body>,
    service_url: &str,
) -> Result<Response<Body>> {
    forward_request(proxy, request, Some(service_url)).await
}

async fn forward_request(
    proxy: &CursorProxy,
    request: Request<Body>,
    service_url: Option<&str>,
) -> Result<Response<Body>> {
    let started = Instant::now();
    let (parts, body) = request.into_parts();
    if let Some(state) = parts.extensions.get::<SharedBufferState>() {
        *state.lock() = BufferState::Streaming;
    }
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |value| value.as_str())
        .to_owned();
    let url = match service_url {
        Some(service_url) => format!("{}{}", service_url.trim_end_matches('/'), path),
        None => upstream_url(&parts.headers, &proxy.upstream, &path)?,
    };

    let mut headers = parts.headers;
    headers.remove(UPSTREAM_URL_HEADER);
    headers.remove(header::HOST);
    remove_hop_by_hop_headers(&mut headers);

    let client = proxy.client().await?;
    let upstream = client
        .request(parts.method.clone(), url)
        .headers(headers)
        .body(reqwest::Body::wrap_stream(body.into_data_stream()))
        .send()
        .await;

    let upstream = match upstream {
        Ok(response) => response,
        Err(error) => {
            let error = error.without_url();
            tracing::error!(
                method = %parts.method,
                path,
                elapsed_ms = started.elapsed().as_millis(),
                %error,
                "Cursor upstream request failed"
            );
            return Err(error.into());
        }
    };

    let status = upstream.status();
    let mut response_headers = upstream.headers().clone();
    remove_hop_by_hop_headers(&mut response_headers);
    let mut response = Response::new(Body::from_stream(upstream.bytes_stream()));
    *response.status_mut() = status;
    *response.headers_mut() = response_headers;

    tracing::info!(
        method = %parts.method,
        path,
        %status,
        elapsed_ms = started.elapsed().as_millis(),
        "forwarded Cursor backend request"
    );
    Ok(response)
}

pub async fn forward_buffered(
    proxy: &CursorProxy,
    request: Request<Body>,
) -> Result<BufferedResponse> {
    let (parts, body) = request.into_parts();
    let path = parts
        .uri
        .path_and_query()
        .map_or("/", |value| value.as_str());
    let url = upstream_url(&parts.headers, &proxy.upstream, path)?;
    let mut headers = parts.headers;
    headers.remove(UPSTREAM_URL_HEADER);
    headers.remove(header::HOST);
    remove_hop_by_hop_headers(&mut headers);
    headers.insert(
        "connect-accept-encoding",
        axum::http::HeaderValue::from_static("identity"),
    );
    headers.insert(
        header::ACCEPT_ENCODING,
        axum::http::HeaderValue::from_static("identity"),
    );
    let limit = proxy.buffer_limit;
    let body = match bounded_bytes(body, limit).await {
        Ok(bytes) => bytes,
        Err(error) if error.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            return Ok(oversized_request(limit));
        }
        Err(error) => {
            return Err(Error::Protocol(format!(
                "cannot read buffered Cursor request: {error}"
            )))
        }
    };
    let upstream = proxy
        .client()
        .await?
        .request(parts.method, url)
        .headers(headers)
        .body(body)
        .send()
        .await?;
    let status = upstream.status();
    let mut headers = upstream.headers().clone();
    remove_hop_by_hop_headers(&mut headers);
    let body = bounded_bytes(Body::from_stream(upstream.bytes_stream()), limit)
        .await
        .map_err(|error| {
            if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
                if let Some(state) = parts.extensions.get::<SharedBufferState>() {
                    *state.lock() = BufferState::UpstreamTooLarge;
                }
                oversized_upstream(limit)
            } else {
                Error::Provider(format!(
                    "cannot read buffered Cursor upstream response: {error}"
                ))
            }
        })?;
    Ok(BufferedResponse {
        status,
        headers,
        body,
    })
}

fn upstream_url(headers: &axum::http::HeaderMap, fallback: &str, path: &str) -> Result<String> {
    let Some(value) = headers.get(UPSTREAM_URL_HEADER) else {
        return Ok(format!("{fallback}{path}"));
    };
    let value = value
        .to_str()
        .map_err(|error| crate::Error::Protocol(format!("invalid upstream URL header: {error}")))?;
    let url = reqwest::Url::parse(value)
        .map_err(|error| crate::Error::Protocol(format!("invalid upstream URL: {error}")))?;
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https" || !crate::local_app::proxy_host_allowed(host) {
        return Err(crate::Error::Protocol(
            "upstream URL must target a Cursor HTTPS host".into(),
        ));
    }
    Ok(url.into())
}

fn remove_hop_by_hop_headers(headers: &mut axum::http::HeaderMap) {
    let connection_headers = headers
        .get(header::CONNECTION)
        .and_then(|value| value.to_str().ok())
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    for name in connection_headers {
        headers.remove(name);
    }
    for name in [
        header::CONNECTION,
        header::PROXY_AUTHENTICATE,
        header::PROXY_AUTHORIZATION,
        header::TE,
        header::TRAILER,
        header::TRANSFER_ENCODING,
        header::UPGRADE,
    ] {
        headers.remove(name);
    }
    headers.remove("keep-alive");
}
