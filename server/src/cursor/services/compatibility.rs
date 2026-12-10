//! Routes Cursor metadata calls according to the supplied authentication token.
use axum::{
    body::Body,
    extract::{Extension, Request},
    http::Response,
};
use prost::Message;

use crate::{
    api::cursor::proxy::{self, CursorProxy},
    cursor::protocol::proto::agent::v1 as agent,
    local_app, Result,
};

#[path = "../protocol/respond.rs"]
pub(super) mod respond;
use respond::{consume_body, proto};

#[derive(Clone, Copy, PartialEq, Message)]
struct EmptyResponse {}

pub async fn available_docs(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    route(&proxy, request, EmptyResponse {}).await
}

pub async fn effective_user_plugins(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    route(&proxy, request, EmptyResponse {}).await
}

pub async fn user_privacy_mode(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    route(&proxy, request, EmptyResponse {}).await
}

pub async fn update_conversation_metadata(
    Extension(proxy): Extension<CursorProxy>,
    request: Request<Body>,
) -> Result<Response<Body>> {
    route(
        &proxy,
        request,
        agent::UpdateConversationMetadataResponse {},
    )
    .await
}

async fn route<M: Message>(
    proxy: &CursorProxy,
    request: Request<Body>,
    mock: M,
) -> Result<Response<Body>> {
    let local = local_app::request_uses_local_cursor_token(request.headers());
    if local {
        consume_body(request).await?;
        return proto(mock);
    }
    proxy::forward(Extension(proxy.clone()), request).await
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use axum::{
        body::{to_bytes, Bytes},
        http::header,
    };
    use futures_util::stream;

    use super::*;

    #[tokio::test]
    async fn local_response_consumes_request_body_before_replying() {
        let polled = Arc::new(AtomicBool::new(false));
        let observed = polled.clone();
        let body = Body::from_stream(stream::once(async move {
            observed.store(true, Ordering::SeqCst);
            Ok::<_, std::convert::Infallible>(Bytes::from_static(b"request"))
        }));

        consume_body(Request::new(body)).await.unwrap();

        assert!(polled.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn empty_unary_mock_is_bare_protobuf_without_connect_frame() {
        let response = proto(EmptyResponse {}).unwrap();
        assert_eq!(response.headers()[header::CONTENT_LENGTH], "0");
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(body.is_empty());
    }
}
